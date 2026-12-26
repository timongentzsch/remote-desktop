//! What is waiting to be sent to one client, and in which order it goes out.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::capture::Frame;
use crate::ws;

/// How many packets of sound may wait, at 20 ms each a fifth of a second; the oldest give way beyond that.
const AUDIO_BACKLOG: usize = 10;
/// How much of a file may wait to be sent: its reader waits beyond that, so that it reads only as fast as the
/// link takes it.
const BULK_BACKLOG: usize = 512 << 10;

/// Control and audio always have priority. Transfers share the TCP video budget,
/// but can continue while only the datagram path is full.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Room {
    All,
    TcpOnly,
    Priority,
}

/// The queue between a session's sources and its writer. It holds at most one piece of video, so a slow link makes the
/// capture skip frames instead of queueing them, while control messages and sound are never stuck behind video.
/// Sound that cannot leave in time is dropped: late sound is worse than a gap. The pieces of a large transfer, such
/// as an image on the clipboard, take turns with video, so that neither holds the other up for long.
#[derive(Default)]
pub struct Outbox {
    pending: Mutex<Pending>,
    readable: Condvar,
    writable: Condvar,
}

#[derive(Default)]
struct Pending {
    /// The piece, when it was ready, and the frame it carries, if it carries one.
    video: Option<(Vec<u8>, Instant, Option<Frame>)>,
    /// For how long video has been held up since that was last asked, each piece waiting for the one before
    /// it to be taken, and since when a piece is waiting right now.
    held_up: Duration,
    waiting_since: Option<Instant>,
    audio: VecDeque<Vec<u8>>,
    control: VecDeque<Vec<u8>>,
    /// The pieces of the transfers under way, each with its kind (ws.rs's first byte), and whether the last thing
    /// taken was one of them.
    bulk: VecDeque<(u8, Vec<u8>)>,
    bulk_last: bool,
    woken: bool,
    closed: bool,
}

/// What `Outbox::next` found.
#[derive(Debug, PartialEq)]
pub enum Next {
    /// A message to send as it is.
    Send(Vec<u8>),
    /// A piece of video, when it was ready, and the frame it carries, if it carries one.
    Video(Vec<u8>, Instant, Option<Frame>),
    /// A packet of sound, which may take another way than the rest.
    Sound(Vec<u8>),
    /// Nothing came up in the time given, or before `wake`.
    Nothing,
    Closed,
}

impl Outbox {
    /// Waits until the previous piece of video has gone out. False once the session is over.
    pub fn push_video(&self, piece: Vec<u8>, frame: Option<Frame>) -> bool {
        let ready = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        if pending.video.is_some() && !pending.closed {
            pending.waiting_since = Some(ready);
            pending = self.writable.wait_while(pending, |pending| pending.video.is_some() && !pending.closed).unwrap();
            let waited = pending.waiting_since.take().map_or(Duration::ZERO, |since| since.elapsed());
            pending.held_up += waited;
        }
        pending.video = Some((piece, ready, frame));
        let open = !pending.closed;
        drop(pending);
        self.readable.notify_one();
        open
    }

    /// Queues a packet of sound, dropping the oldest when more than a fifth of a second is waiting.
    pub fn push_audio(&self, packet: Vec<u8>) {
        let mut pending = self.pending.lock().unwrap();
        if pending.audio.len() >= AUDIO_BACKLOG {
            pending.audio.pop_front();
        }
        pending.audio.push_back(packet);
        drop(pending);
        self.readable.notify_one();
    }

    pub fn push_control(&self, message: Vec<u8>) {
        self.pending.lock().unwrap().control.push_back(message);
        self.readable.notify_one();
    }

    pub fn push_json(&self, message: &Value) {
        self.push_control(ws::json(message));
    }

    /// Starts a transfer of `kind` whose pieces are all at hand: `header` goes out as a control message, then
    /// `pieces` in turns with video. What is left of an earlier transfer of that kind is dropped, as it is out of
    /// date.
    pub fn push_transfer(&self, kind: u8, header: Vec<u8>, pieces: impl IntoIterator<Item = Vec<u8>>) {
        let mut pending = self.pending.lock().unwrap();
        pending.control.push_back(header);
        pending.bulk.retain(|(queued, _)| *queued != kind);
        pending.bulk.extend(pieces.into_iter().map(|piece| (kind, piece)));
        drop(pending);
        self.readable.notify_one();
        self.writable.notify_all();
    }

    /// Queues the next message of a transfer of `kind` that is read as it goes, its headers included, so that
    /// they keep their order. Waits while much of it is still to go out; false once the session is over.
    pub fn push_piece(&self, kind: u8, message: Vec<u8>) -> bool {
        let pending = self.pending.lock().unwrap();
        let waiting = |pending: &mut Pending| {
            !pending.closed
                && pending
                    .bulk
                    .iter()
                    .filter(|(queued, _)| *queued == kind)
                    .map(|(_, piece)| piece.len())
                    .sum::<usize>()
                    >= BULK_BACKLOG
        };
        let mut pending = self.writable.wait_while(pending, waiting).unwrap();
        pending.bulk.push_back((kind, message));
        let open = !pending.closed;
        drop(pending);
        self.readable.notify_one();
        open
    }

    pub fn drop_transfer(&self, kind: u8) {
        self.pending.lock().unwrap().bulk.retain(|(queued, _)| *queued != kind);
        self.writable.notify_all();
    }

    /// Ends the wait in `next`, for the writer to look at what else has changed.
    pub fn wake(&self) {
        self.pending.lock().unwrap().woken = true;
        self.readable.notify_one();
    }

    /// Wait up to `patience` for a message that can leave on its transport.
    pub fn next(&self, patience: Duration, room: Room) -> Next {
        let video = room == Room::All;
        let bulk = room != Room::Priority;
        let idle = |pending: &mut Pending| {
            (pending.video.is_none() || !video)
                && pending.audio.is_empty()
                && pending.control.is_empty()
                && (pending.bulk.is_empty() || !bulk)
                && !pending.woken
                && !pending.closed
        };
        let (mut guard, _) = self.readable.wait_timeout_while(self.pending.lock().unwrap(), patience, idle).unwrap();
        let pending = &mut *guard;
        pending.woken = false;
        // What a session has yet to say as it closes, such as why it does, still goes out.
        let mut woke_writer = false;
        let next = if let Some(message) = pending.control.pop_front() {
            Next::Send(message)
        } else if pending.closed {
            return Next::Closed;
        } else if let Some(packet) = pending.audio.pop_front() {
            Next::Sound(packet)
        } else if bulk
            && !(pending.bulk_last && video && pending.video.is_some())
            && let Some((_, piece)) = pending.bulk.pop_front()
        {
            pending.bulk_last = true;
            woke_writer = true;
            Next::Send(piece)
        } else if let Some((piece, ready, frame)) = pending.video.take_if(|_| video) {
            pending.bulk_last = false;
            woke_writer = true;
            Next::Video(piece, ready, frame)
        } else {
            return Next::Nothing;
        };
        drop(guard);
        if woke_writer {
            self.writable.notify_all();
        }
        next
    }

    /// For how long video was held up since this was last asked: time in which the capture could not hand a
    /// piece over, and so did not capture, because the link is slower than the stream.
    pub fn take_held_up(&self) -> Duration {
        let mut pending = self.pending.lock().unwrap();
        let mut held_up = std::mem::take(&mut pending.held_up);
        if let Some(since) = &mut pending.waiting_since {
            held_up += since.elapsed();
            *since = Instant::now();
        }
        held_up
    }

    pub fn close(&self) {
        self.pending.lock().unwrap().closed = true;
        self.readable.notify_all();
        self.writable.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn what_was_to_be_said_still_goes_out_when_the_outbox_closes() {
        let outbox = Outbox::default();
        outbox.push_control(vec![1]);
        outbox.close();
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Send(vec![1]));
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Closed);
    }

    #[test]
    fn outbox_sends_control_before_video_and_holds_one_piece() {
        let outbox = Arc::new(Outbox::default());
        assert!(outbox.push_video(vec![1], None));
        outbox.push_control(vec![2]);
        // A second piece of video has to wait until the first was taken, and its wait is counted as it goes.
        let second = thread::spawn({
            let outbox = outbox.clone();
            move || outbox.push_video(vec![3], None)
        });
        while outbox.take_held_up().is_zero() {
            thread::yield_now();
        }
        let next = || match outbox.next(Duration::from_millis(10), Room::All) {
            Next::Send(bytes) => Some((bytes, false)),
            Next::Video(bytes, _, _) => Some((bytes, true)),
            other => {
                assert_eq!(other, Next::Nothing);
                None
            }
        };
        assert_eq!(outbox.next(Duration::ZERO, Room::Priority), Next::Send(vec![2]));
        assert_eq!(outbox.next(Duration::ZERO, Room::Priority), Next::Nothing, "video waits where it is told to");
        assert_eq!(next(), Some((vec![1], true)));
        assert!(second.join().unwrap());
        assert_eq!(next(), Some((vec![3], true)));
        assert_eq!(next(), None, "an empty outbox is not waited on for longer than asked");
        outbox.wake();
        assert_eq!(outbox.next(Duration::from_secs(60), Room::All), Next::Nothing);
        outbox.close();
        assert_eq!(outbox.next(Duration::from_secs(60), Room::All), Next::Closed);
        assert!(!outbox.push_video(vec![4], None));
    }

    #[test]
    fn a_full_tcp_path_pauses_bulk_transfers_but_a_full_udp_path_does_not() {
        let outbox = Outbox::default();
        outbox.push_transfer(1, vec![0], [vec![1], vec![2]]);
        let take = |room| outbox.next(Duration::ZERO, room);
        assert_eq!(take(Room::Priority), Next::Send(vec![0]));
        assert_eq!(take(Room::Priority), Next::Nothing);
        assert_eq!(take(Room::TcpOnly), Next::Send(vec![1]));
        assert_eq!(take(Room::All), Next::Send(vec![2]));
    }

    #[test]
    fn a_transfer_takes_turns_with_video_and_a_newer_one_replaces_it() {
        let outbox = Outbox::default();
        outbox.push_transfer(1, vec![0], [vec![1], vec![2]]);
        outbox.push_transfer(1, vec![10], [vec![11], vec![12], vec![13]]);
        assert!(outbox.push_video(vec![20], None));
        let mut sent = Vec::new();
        loop {
            match outbox.next(Duration::ZERO, Room::All) {
                Next::Send(bytes) => sent.push(bytes[0]),
                Next::Video(bytes, _, _) => {
                    sent.push(bytes[0]);
                    assert!(outbox.push_video(vec![bytes[0] + 1], None));
                }
                _ => break,
            }
            if sent.len() == 8 {
                break;
            }
        }
        // Both headers, then pieces of the newer transfer only, never two in a row while video waits.
        assert_eq!(sent, [0, 10, 11, 20, 12, 21, 13, 22]);
    }

    #[test]
    fn a_file_read_as_it_goes_waits_for_room_and_keeps_its_place_beside_an_image() {
        let outbox = Arc::new(Outbox::default());
        let piece = vec![2; BULK_BACKLOG / 2];
        assert!(outbox.push_piece(2, piece.clone()));
        assert!(outbox.push_piece(2, piece.clone()));
        // A third piece of the file waits until one has gone out.
        let third = thread::spawn({
            let (outbox, piece) = (outbox.clone(), piece.clone());
            move || outbox.push_piece(2, piece)
        });
        thread::sleep(Duration::from_millis(50));
        assert!(!third.is_finished());
        // A new image replaces only images.
        outbox.push_transfer(1, vec![0], [vec![1]]);
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Send(vec![0]));
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Send(piece));
        assert!(third.join().unwrap());
        outbox.drop_transfer(2);
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Send(vec![1]));
        assert_eq!(outbox.next(Duration::ZERO, Room::All), Next::Nothing);
    }
}
