//! The session's video and sound on their way over UDP, with spare datagrams for what the link loses, and
//! what the link's state says about room for more.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::capture::Frame;
use crate::fec;
use crate::quic::{self, Link};
use crate::{rate, stream};

/// Minimal parity floor on clean links; rely on zero-overhead paired repair first.
const LEAST_LOSS: f64 = 0.0005;
/// Raise parity gently on a confirmed gap without inflating measured loss.
const BURST_STEP: f64 = 0.04;
const BURST_LIMIT: f64 = 0.12;
/// Allow this many milliseconds of unacknowledged packets awaiting loss detection.
const STRAGGLERS: u64 = 30;
/// Jitter allowance in multiples of measured RTT variation.
const SWINGS: u32 = 4;
/// Extra wait beyond one RTT for a lost tail or an unanswered repair request.
const STUCK: Duration = Duration::from_millis(150);
pub(super) const ASKED: Duration = Duration::from_millis(50);

// Only bytes that take longer than the normal retry allowance need extra time.
fn repair_delay(bytes: usize, kbps: u32) -> Duration {
    Duration::from_secs_f64(bytes as f64 / rate::bytes_per_second(kbps).max(1) as f64).min(STUCK).saturating_sub(ASKED)
}

/// Bound packets in flight to one uncongested round trip at `pace` plus a burst headroom.
fn flight_budget(pace: u64, shortest: Duration) -> u64 {
    (u128::from(pace) * shortest.as_micros() / 1_000_000) as u64 + rate::UDP_HEADROOM
}

/// Per-piece decay of the measured payload and wire sizes.
const KEPT: f64 = 0.95;
const MEASURE: Duration = Duration::from_secs(1);
const LOSS_KEPT: f64 = 0.8;
const LOSS_CLEAN_KEPT: f64 = 0.6;
/// Try shared repair briefly after ordinary parity failed.
const PAIR_WINDOW: Duration = MEASURE.saturating_mul(3);
/// Match the browser’s recovery history (MOST_OPEN).
const MOST_CARRIED: usize = 512;

/// What a client that lost its place in the stream needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Need {
    /// A frame to begin with,
    Keyframe,
    /// or one that goes on from the latest frame it has.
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
    spoken: Audio,
    /// What the client last said of the pieces it has, and since when it should have said something else.
    status: (u32, u32),
    since: Instant,
    /// How much the link had been given in all at moments in the last round trip or so.
    given: VecDeque<rate::Mark>,
}

impl<'a> Datagrams<'a> {
    pub(super) fn new(link: &'a Link) -> Self {
        let now = Instant::now();
        Self {
            link,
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
            spoken: Audio::default(),
            status: link.status(),
            since: now,
            given: VecDeque::new(),
        }
    }

    /// Preserve sequence numbers across path changes, but never replay old audio after TCP.
    /// Start a new video reference chain and discard old congestion samples.
    pub(super) fn begin(&mut self, now: Instant) {
        *self = Self {
            fresh_from: self.pieces,
            pieces: self.pieces,
            written: self.written,
            spoken: Audio { next: self.spoken.next, ..Audio::default() },
            ..Self::new(self.link)
        };
        if let Some(fared) = self.link.fared(now) {
            self.counted = (now, fared.sent, fared.lost);
        }
    }

    pub(super) fn send(&mut self, datagrams: impl IntoIterator<Item = Vec<u8>>, kbps: u32, offer: u32) -> usize {
        let bytes = self.link.send(datagrams, kbps, offer);
        self.written += bytes as u64;
        bytes
    }

    /// Substitute parity for probe padding. Exclude it from the normal repair budget.
    /// Prefix recovery frames with the piece number of their reference.
    pub(super) fn piece(
        &mut self,
        mut piece: Vec<u8>,
        frame: Option<Frame>,
        kbps: u32,
        offer: u32,
        surplus: f64,
        now: Instant,
    ) {
        // UDP starts at a configuration, skipping the file header. Deliver each decoder
        // reset with its keyframe so a lost picture cannot acknowledge an empty reset.
        let Some(Frame { id, after }) = frame else {
            self.configuration = (piece.first() == Some(&crate::ws::VIDEO)).then_some(piece);
            return;
        };
        let standalone = self.configuration.is_some() || after.is_some();
        if let Some(after) = after {
            self.carried.forget_after(after);
            if let Some(at) = self.carried.piece(after) {
                let prefix = stream::resume(at);
                let mut joined = Vec::with_capacity(prefix.len() + piece.len());
                joined.extend_from_slice(&prefix);
                joined.extend_from_slice(&piece);
                piece = joined;
            }
        } else if let Some(mut config) = self.configuration.take() {
            config.extend_from_slice(&piece);
            piece = config;
        }
        self.carried.note(self.pieces, id);
        let mut datagrams = fec::cut(self.pieces, &piece, self.link.room(), self.loss.max(LEAST_LOSS), surplus);
        if !standalone && now < self.pair_until {
            fec::pair(&mut self.previous, &mut datagrams);
        } else {
            self.previous.clear();
        }
        if standalone {
            self.link.discard_video();
        }
        let took = self.send(datagrams, kbps, offer);
        if standalone {
            self.since = now + repair_delay(took, kbps);
        } else if !self.behind() {
            self.since = now;
        }
        if surplus == 0.0 {
            (self.plain, self.cut) = (KEPT * self.plain + piece.len() as f64, KEPT * self.cut + took as f64);
        }
        self.pieces += 1;
    }

    pub(super) fn sound(&mut self, message: Vec<u8>, kbps: u32, offer: u32, now: Instant) -> u64 {
        let copies = if now < self.pair_until {
            3
        } else if self.loss > 0.0 {
            2
        } else {
            1
        };
        let datagram = self.spoken.pack(message, self.link.room(), copies);
        let bytes = datagram.len() as u64;
        self.written += bytes;
        self.link.send_sound(datagram, kbps, offer);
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
            let decay = if lately < 0.005 { LOSS_CLEAN_KEPT } else { LOSS_KEPT };
            (self.loss, self.lately) = (lately.min(BURST_LIMIT).max(decay * self.loss), lately);
            self.counted = (now, fared.sent, fared.lost);
        }
        Some((self.written, fared))
    }

    /// Whether the link has taken what it was given, but for the latest and for stragglers.
    pub(super) fn has_room(&mut self, now: Instant, kbps: u32, patience: Duration) -> bool {
        let Some(fared) = self.link.fared(now) else { return true };
        check_room(&mut self.given, self.written, &fared, now, kbps, patience)
    }

    /// Whether the client has not got all that was sent.
    pub(super) fn behind(&self) -> bool {
        let (used, missing) = self.status;
        missing != quic::NOTHING || (self.pieces > 0 && used != self.pieces - 1)
    }

    /// Resolve one status report into the latest usable frame and any repair it needs.
    pub(super) fn feedback(&mut self, now: Instant, round_trip: Duration, cut: bool) -> (Option<u64>, Option<Need>) {
        let (used, missing) = self.link.status();
        if (used, missing) != self.status {
            self.status = (used, missing);
            self.since = now;
        }
        let confirmed = if used == quic::NOTHING { None } else { self.carried.latest(used) };
        if cut && missing != quic::NOTHING {
            // Retire the old delivery deadlines with the unusable video. Waiting for
            // those packets to expire would also block the first affordable repair.
            self.given.clear();
            self.link.discard_video();
        }
        if missing != quic::NOTHING && (cut || missing >= self.fresh_from) {
            self.pair_until = now + PAIR_WINDOW;
            let bump = if self.lately >= 0.005 { BURST_STEP } else { BURST_STEP / 2.0 };
            self.loss = (self.loss + bump).min(BURST_LIMIT);
        } else {
            // A lost tail may leave no later packet to reveal the gap.
            let patience = if missing == quic::NOTHING { STUCK } else { ASKED };
            if !self.behind() || now <= self.since + patience + round_trip {
                return (confirmed, None);
            }
        }
        (self.fresh_from, self.since) = (self.pieces, now);
        // Escalate to a keyframe if the last repair failed.
        let recover = confirmed.is_some() && self.recovering != Some(used);
        self.recovering = recover.then_some(used);
        (confirmed, Some(if recover { Need::Recover } else { Need::Keyframe }))
    }
}

/// Repeat one Opus packet, or two after a burst. Never displace fresh audio for a copy.
#[derive(Default)]
struct Audio {
    next: u32,
    previous: [Vec<u8>; 2],
}

impl Audio {
    fn pack(&mut self, message: Vec<u8>, room: usize, copies: usize) -> Vec<u8> {
        let [older, last] = &self.previous;
        let packets = [&message, last, older];
        let mut size = 1 + size_of::<u32>();
        let mut count = 0;
        for packet in packets.iter().take(copies.clamp(1, packets.len())) {
            if packet.is_empty() {
                break;
            }
            let next = size + size_of::<u16>() + packet.len() - 1;
            if count > 0 && next > room {
                break;
            }
            size = next;
            count += 1;
        }
        self.next += 1;
        let mut data = Vec::with_capacity(size + 1);
        data.push(crate::ws::SOUND);
        data.extend((self.next - count as u32).to_be_bytes());
        for packet in packets[..count].iter().rev() {
            data.extend(((packet.len() - 1) as u16).to_be_bytes());
            data.extend_from_slice(&packet[1..]);
        }
        self.previous.rotate_left(1);
        self.previous[1] = message;
        data
    }
}

fn check_room(
    given: &mut VecDeque<rate::Mark>,
    written: u64,
    fared: &quic::Fared,
    now: Instant,
    kbps: u32,
    patience: Duration,
) -> bool {
    // Repeated polls while blocked add no new delivery deadline.
    if given.back().is_none_or(|&(_, bytes)| bytes != written) {
        given.push_back((now, written));
    }
    let priority = rate::Priority::from_duration(patience);
    let flight_slack = priority.flight_slack();
    let slack = match priority {
        rate::Priority::ResponseFirst => (2 * fared.swing).clamp(Duration::from_millis(25), Duration::from_millis(80)),
        _ => flight_slack.max((SWINGS * fared.swing).min(Duration::from_millis(180))),
    };
    // Of the moments noted, the latest that is long enough ago says what should be done with by now.
    // A growing queue also increases measured jitter. Do not let it extend its own deadline indefinitely.
    let deadline = fared.shortest + slack;
    rate::trim_history(given, now, deadline);
    let pace = rate::bytes_per_second(kbps);
    let done = written.saturating_sub(fared.under_way) + pace * STRAGGLERS / 1000;
    let overdue = given.front().is_some_and(|&(at, given)| now.duration_since(at) >= deadline && done < given);
    // Bound the queue even before the deadline, allowing for measured jitter and the user's latency budget.
    let effective_rtt = fared.shortest + (fared.swing * 2).min(Duration::from_millis(100)) + flight_slack / 2;
    let budget = flight_budget(pace, effective_rtt);
    (!overdue && fared.under_way <= budget)
        || given.back().is_some_and(|&(at, _)| {
            // Lost tails can stay in flight for several RTTs. Allow one new frame to elicit
            // an acknowledgement after both sending and delivery have fallen silent.
            now.duration_since(at.max(fared.arrived.0)) >= fared.round_trip.max(ASKED)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flight_budget_preserves_submillisecond_lan_rtt() {
        let pace = rate::bytes_per_second(30_000);
        let sub_ms = Duration::from_micros(900);
        assert!(flight_budget(pace, sub_ms) > rate::UDP_HEADROOM);
    }

    #[test]
    fn repair_wait_tracks_the_wire_size_but_has_a_deadline() {
        assert_eq!(repair_delay(1_000, 1000), Duration::ZERO);
        assert_eq!(repair_delay(10_000, 1000), Duration::from_millis(80) - ASKED);
        assert_eq!(repair_delay(100_000, 500), STUCK - ASKED);
    }

    #[test]
    fn sound_protects_bursts_without_crowding_out_the_current_packet() {
        let mut audio = Audio::default();
        let mut send = |byte, room, copies| audio.pack(vec![crate::ws::SOUND, byte], room, copies);
        assert_eq!(send(10, 20, 1), [8, 0, 0, 0, 0, 0, 1, 10]);
        assert_eq!(send(11, 20, 1), [8, 0, 0, 0, 1, 0, 1, 11]);
        assert_eq!(send(12, 20, 2)[5..], [0, 1, 11, 0, 1, 12]);
        assert_eq!(send(13, 14, 3)[5..], [0, 1, 11, 0, 1, 12, 0, 1, 13]);
        assert_eq!(send(14, 13, 3), [8, 0, 0, 0, 3, 0, 1, 13, 0, 1, 14]);
        assert_eq!(send(15, 8, 3), [8, 0, 0, 0, 5, 0, 1, 15]);
    }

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
        let carried = carried;
        assert_eq!(carried.piece(9), None);
        assert_eq!(carried.piece(10), Some(10));
    }

    #[test]
    fn has_room_scales_with_patience_and_absorbs_jitter() {
        let now = Instant::now();
        let kbps = 8000; // 1000 B/ms
        let fared = quic::Fared {
            under_way: 110_000, // ~110 ms of data in flight (32 KB headroom + 78 ms)
            sent: 110_000,
            lost: 0,
            arrived: (now, 0),
            round_trip: Duration::from_millis(60),
            shortest: Duration::from_millis(20),
            swing: Duration::from_millis(20),
        };
        let mut given_fast = VecDeque::from([(now, 110_000)]);
        assert!(!check_room(&mut given_fast, 110_000, &fared, now, kbps, Duration::from_millis(25)));
        let mut given_quality = VecDeque::from([(now, 110_000)]);
        assert!(check_room(&mut given_quality, 110_000, &fared, now, kbps, Duration::from_millis(400)));

        // At 120 ms elapsed with 50 ms shortest + 40 ms swing (deadline 160 ms under Quality vs 105 ms under ResponseFirst)
        let later = now + Duration::from_millis(120);
        let queued = quic::Fared {
            under_way: 40_000,
            arrived: (later, 70_000),
            shortest: Duration::from_millis(50),
            swing: Duration::from_millis(20),
            round_trip: Duration::from_millis(90),
            ..fared
        };
        let mut g_resp = VecDeque::from([(now, 110_000)]);
        assert!(!check_room(&mut g_resp, 110_000, &queued, later, kbps, Duration::from_millis(25)));
        let mut g_qual = VecDeque::from([(now, 110_000)]);
        assert!(check_room(&mut g_qual, 110_000, &queued, later, kbps, Duration::from_millis(400)));
    }
}
