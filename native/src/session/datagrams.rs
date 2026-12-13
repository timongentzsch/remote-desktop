//! The session's video and sound on their way over UDP, with spare datagrams for what the link loses, and
//! what the link's state says about room for more.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::capture::Frame;
use crate::fec;
use crate::quic::{self, Link};
use crate::stream;

/// Budget for occasional bursts even on a clean link.
const LEAST_LOSS: f64 = 0.01;
/// Raise parity on a confirmed gap without inflating measured loss.
const BURST_STEP: f64 = 0.10;
const BURST_LIMIT: f64 = 0.20;
/// Allow this many milliseconds of unacknowledged packets awaiting loss detection.
const STRAGGLERS: u64 = 30;
/// Jitter allowance in multiples of measured RTT variation.
const SWINGS: u32 = 4;
/// Extra wait beyond one RTT for a lost tail or an unanswered repair request.
const STUCK: Duration = Duration::from_millis(150);
const ASKED: Duration = Duration::from_millis(50);

/// Per-piece decay of the measured payload and wire sizes.
const KEPT: f64 = 0.95;
const MEASURE: Duration = Duration::from_secs(1);
const LOSS_KEPT: f64 = 0.8;
/// Try shared repair briefly after ordinary parity failed.
const PAIR_WINDOW: Duration = MEASURE.saturating_mul(3);
/// Match the browser’s recovery history (MOST_OPEN).
const MOST_CARRIED: usize = 512;

/// What a client that lost its place in the stream needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Need {
    /// A frame to begin with,
    Keyframe,
    /// or one that goes on from the latest frame it has (`Datagrams::confirmed`).
    Recover,
}

/// The frames sent lately, each with the piece that carried it, oldest first: what tells from the pieces the
/// client says it used which frames it has.
#[derive(Default)]
struct Carried(VecDeque<(u32, u64)>);

impl Carried {
    fn note(&mut self, piece: u32, frame: u64) {
        if self.0.len() == MOST_CARRIED {
            self.0.pop_front();
        }
        self.0.push_back((piece, frame));
    }

    /// The latest frame carried by piece `used` or one before it.
    fn latest(&self, used: u32) -> Option<u64> {
        self.0.iter().rev().find(|&&(piece, _)| piece <= used).map(|&(_, frame)| frame)
    }

    fn piece(&self, frame: u64) -> Option<u32> {
        self.0.iter().find(|&&(_, id)| id == frame).map(|&(piece, _)| piece)
    }

    /// Forgets the frames after `frame`: a frame that goes on from it leaves them out, and a client that
    /// takes that way never has them.
    fn forget_after(&mut self, frame: u64) {
        self.0.retain(|&(_, id)| id <= frame);
    }
}

/// The session's video on its way over UDP.
pub(super) struct Datagrams<'a> {
    pub(super) link: &'a Link,
    paired_repair: bool,
    pair_until: Instant,
    previous: Vec<u8>,
    configuration: Option<Vec<u8>>,
    /// How many bytes were handed to the link, and the number of the next piece.
    written: u64,
    pub(super) pieces: u32,
    /// Of the pieces sent lately, how many bytes they had and how many their datagrams took, spares included.
    plain: f64,
    cut: f64,
    /// The share of what was sent that the link lost lately, that share in the last second alone, and the
    /// connection's counts when that was last worked out.
    loss: f64,
    pub(super) lately: f64,
    counted: (Instant, u64, u64),
    /// The piece from which on the frame to begin or go on with that was last asked for makes good what is
    /// lost, and if that was one to go on with, the last piece the client had used then.
    fresh_from: u32,
    recovering: Option<u32>,
    carried: Carried,
    /// The number of the next packet of sound, and the packet before it, which goes along once more.
    spoken: (u32, Vec<u8>),
    /// What the client last said of the pieces it has, and since when it should have said something else.
    status: (u32, u32),
    since: Instant,
    /// How much the link had been given in all at moments in the last round trip or so.
    given: VecDeque<(Instant, u64)>,
}

impl<'a> Datagrams<'a> {
    pub(super) fn new(link: &'a Link, paired_repair: bool) -> Self {
        let now = Instant::now();
        Self {
            link,
            paired_repair,
            pair_until: now,
            previous: Vec::new(),
            configuration: None,
            written: 0,
            pieces: 0,
            plain: 1.0,
            cut: 1.0,
            loss: 0.0,
            lately: 0.0,
            counted: (now, 0, 0),
            fresh_from: 0,
            recovering: None,
            carried: Carried::default(),
            spoken: (0, Vec::new()),
            status: link.status(),
            since: now,
            given: VecDeque::new(),
        }
    }

    /// Across path changes keep sequence numbers, byte totals and audio continuity.
    /// Start a new video reference chain and discard old congestion samples.
    pub(super) fn begin(&mut self, now: Instant) {
        *self = Self {
            fresh_from: self.pieces,
            pieces: self.pieces,
            written: self.written,
            spoken: std::mem::take(&mut self.spoken),
            ..Self::new(self.link, self.paired_repair)
        };
        if let Some(fared) = self.link.fared(now) {
            self.counted = (now, fared.sent, fared.lost);
        }
    }

    pub(super) fn send(&mut self, datagrams: Vec<Vec<u8>>, kbps: u32) -> usize {
        let bytes = self.link.send(datagrams, kbps);
        self.written += bytes as u64;
        bytes
    }

    /// Substitute parity for probe padding. Exclude it from the normal repair budget.
    /// Prefix recovery frames with the piece number of their reference.
    pub(super) fn piece(&mut self, mut piece: Vec<u8>, frame: Option<Frame>, kbps: u32, surplus: f64) {
        // UDP starts at a configuration, skipping the file header. Deliver each decoder
        // reset with its keyframe so a lost picture cannot acknowledge an empty reset.
        let Some(Frame { id, after }) = frame else {
            self.configuration = (piece.first() == Some(&crate::ws::VIDEO)).then_some(piece);
            return;
        };
        if !self.behind() {
            self.since = Instant::now();
        }
        let standalone = self.configuration.is_some() || after.is_some();
        let prefix = if let Some(after) = after {
            self.carried.forget_after(after);
            self.carried.piece(after).map(stream::resume)
        } else {
            self.configuration.take()
        };
        if let Some(mut prefix) = prefix {
            prefix.extend_from_slice(&piece);
            piece = prefix;
        }
        self.carried.note(self.pieces, id);
        let mut datagrams = fec::cut(self.pieces, &piece, self.link.room(), self.loss.max(LEAST_LOSS), surplus);
        if !standalone && self.paired_repair && Instant::now() < self.pair_until {
            fec::pair(&mut self.previous, &mut datagrams);
        } else {
            self.previous.clear();
        }
        let took = self.send(datagrams, kbps);
        if surplus == 0.0 {
            (self.plain, self.cut) = (KEPT * self.plain + piece.len() as f64, KEPT * self.cut + took as f64);
        }
        self.pieces += 1;
    }

    /// Include the preceding audio packet so a single loss costs no playback time.
    pub(super) fn sound(&mut self, message: &[u8], kbps: u32) -> u64 {
        let (kind, packet) = message.split_at(1);
        let (number, before) = &mut self.spoken;
        let datagram = [kind, &number.to_be_bytes(), &(packet.len() as u16).to_be_bytes(), packet, before].concat();
        *number += 1;
        before.clear();
        before.extend_from_slice(packet);
        let bytes = datagram.len() as u64;
        self.written += bytes;
        self.link.send_ahead(datagram, kbps);
        bytes
    }

    /// The share of the rate that is left for video itself, beside its spares and what datagrams begin with.
    pub(super) fn share(&self) -> f64 {
        self.plain / self.cut
    }

    /// Use the same snapshot for congestion control and the once-per-second loss estimate.
    pub(super) fn measure(&mut self, now: Instant) -> Option<(u64, quic::Fared)> {
        let fared = self.link.fared(now)?;
        let (at, sent, lost) = self.counted;
        if now.duration_since(at) >= MEASURE {
            // Another connection may have taken the link, whose counts begin anew.
            let (more_sent, more_lost) = (fared.sent.saturating_sub(sent), fared.lost.saturating_sub(lost));
            let lately = more_lost as f64 / (more_sent as f64).max(1.0);
            (self.loss, self.lately) = (lately.min(BURST_LIMIT).max(LOSS_KEPT * self.loss), lately);
            self.counted = (now, fared.sent, fared.lost);
        }
        Some((self.written, fared))
    }

    /// Whether the link has taken what it was given, but for the latest and for stragglers.
    pub(super) fn has_room(&mut self, now: Instant, kbps: u32, patience: Duration) -> bool {
        let Some(fared) = self.link.fared(now) else { return true };
        // Repeated polls while blocked add no new delivery deadline.
        if self.given.back().is_none_or(|&(_, bytes)| bytes != self.written) {
            self.given.push_back((now, self.written));
        }
        // Of the moments noted, the latest that is long enough ago says what should be done with by now.
        // A growing queue also increases measured jitter. Do not let it extend its own deadline indefinitely.
        let slack = patience.max((SWINGS * fared.swing).min(STUCK));
        let long_ago = |at: Instant| now.duration_since(at) >= fared.shortest + slack;
        while self.given.get(1).is_some_and(|&(at, _)| long_ago(at)) {
            self.given.pop_front();
        }
        let done =
            self.written.saturating_sub(fared.under_way) + crate::rate::bytes_per_second(kbps) * STRAGGLERS / 1000;
        self.given.front().is_none_or(|&(at, given)| !long_ago(at) || done >= given)
            || self.given.back().is_some_and(|&(at, _)| {
                // Lost tails can stay in flight for several RTTs. Allow one new frame to elicit
                // an acknowledgement after both sending and delivery have fallen silent.
                now.duration_since(at.max(fared.arrived.0)) >= fared.round_trip.max(ASKED)
            })
    }

    /// Whether the client has not got all that was sent.
    fn behind(&self) -> bool {
        let (used, missing) = self.status;
        missing != quic::NOTHING || (self.pieces > 0 && used != self.pieces - 1)
    }

    /// Detect explicit gaps and silent tail loss. Escalate a failed recovery to a keyframe.
    pub(super) fn needs(&mut self, now: Instant, round_trip: Duration) -> Option<Need> {
        let status = self.link.status();
        if status != self.status {
            (self.status, self.since) = (status, now);
        }
        let gap = status.1 != quic::NOTHING && status.1 >= self.fresh_from;
        if gap {
            self.pair_until = now + PAIR_WINDOW;
            self.loss = self.loss.max((self.loss + BURST_STEP).min(BURST_LIMIT));
        }
        let patience = if status.1 == quic::NOTHING { STUCK } else { ASKED };
        let stuck = self.behind() && now.duration_since(self.since) > patience + round_trip;
        if !gap && !stuck {
            return None;
        }
        (self.fresh_from, self.since) = (self.pieces, now);
        let used = status.0;
        let need =
            if self.confirmed().is_none() || self.recovering == Some(used) { Need::Keyframe } else { Need::Recover };
        self.recovering = (need == Need::Recover).then_some(used);
        Some(need)
    }

    /// The latest frame the client has, as far as its last word says.
    pub(super) fn confirmed(&self) -> Option<u64> {
        let used = self.status.0;
        if used == quic::NOTHING { None } else { self.carried.latest(used) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pieces_a_client_used_tell_the_latest_frame_it_has() {
        let mut carried = Carried::default();
        // Pieces 0 and 3 carry no frame (the stream's header and a configuration).
        for (piece, frame) in [(1, 10), (2, 11), (4, 12), (5, 13)] {
            carried.note(piece, frame);
        }
        assert_eq!(carried.latest(0), None, "nothing before the first frame");
        assert_eq!(carried.latest(3), Some(11));
        assert_eq!(carried.latest(9), Some(13));
        assert_eq!(carried.piece(12), Some(4));
        // A frame goes on from frame 11: a client that takes that way never has 12 and 13.
        carried.forget_after(11);
        assert_eq!(carried.latest(9), Some(11));
        assert_eq!(carried.piece(12), None);
    }

    #[test]
    fn only_the_latest_frames_are_remembered() {
        let mut carried = Carried::default();
        for frame in 0..MOST_CARRIED as u64 + 10 {
            carried.note(frame as u32, frame);
        }
        assert_eq!(carried.piece(9), None);
        assert_eq!(carried.piece(10), Some(10));
    }
}
