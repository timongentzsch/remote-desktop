//! The UDP side: a QUIC endpoint that the client page opens a WebTransport session to, so that video need not
//! wait behind a lost packet. One thread owns the socket and every connection; a session reaches its client
//! through a `Link`.
//!
//! Of HTTP/3 it speaks only what a browser needs before it opens the session: the settings that allow one, and
//! "200" to the request for it. It does not read that request. Who a client is, is told by the token its
//! datagrams begin with, which only a logged-in session's page has been given.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use quinn_proto::congestion::{Controller, ControllerFactory};
use quinn_proto::crypto::rustls::QuicServerConfig;
use quinn_proto::{
    Connection, ConnectionHandle, DatagramEvent, Dir, EndpointConfig, Event, ServerConfig, StreamEvent,
    TransportConfig, VarInt,
};
use rcgen::{CertificateParams, KeyPair};
use ring::rand::SecureRandom;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use time::OffsetDateTime;

use crate::certificate::{self, RENEWAL};
use crate::platform::Waker;
use crate::rate::{Fastest, Mark};

/// Browsers accept a certificate by its fingerprint alone, without anyone having to trust it first, if it is
/// valid for no more than two weeks. So the endpoint makes its own, and a new one every day.
const VALID_DAYS: i64 = 12;

/// What a client may send that waits to be read, in bytes: on a stream, and four times that over all.
const RECEIVED: usize = 1 << 16;
/// The largest UDP packet there can be, and the size every path takes, which QUIC begins with.
const LARGEST_PACKET: usize = 1 << 16;
const SMALLEST_DATAGRAM: u16 = 1200;

/// The first bytes on the stream that carries this side's HTTP/3 settings: the stream's kind (control), then a
/// SETTINGS frame of pairs: what a browser asks for before it opens a session. Chrome speaks WebTransport's
/// draft 02, and the later drafts' sessions at a time are there for when it moves on.
#[rustfmt::skip]
const SETTINGS: &[u8] = &[
    0x00, 0x04, 18,
    0x08, 1,                                              // extended CONNECT
    0x33, 1,                                              // datagrams
    0xAB, 0x60, 0x37, 0x42, 1,                            // WebTransport, as draft 02 names it
    0xC0, 0x00, 0x00, 0x00, 0xC6, 0x71, 0x70, 0x6A, 1,    // sessions at a time
];
/// The answer to a browser's request for a session: a HEADERS frame saying ":status: 200" and that this side
/// speaks draft 02.
const ACCEPTED: &[u8] = b"\x01\x29\x00\x00\xD9\x27\x15sec-webtransport-http3-draft\x07draft02";
/// A session's datagrams begin with the number of the stream it was asked for on, divided by four. A browser
/// asks on its first stream, so that is 0.
const SESSION: u8 = 0;
/// About what a packet adds to the datagram it carries, in bytes.
const WRAPPING: u64 = 30;

/// A client's datagrams begin with the token and a byte that says what follows. How it is doing: the number
/// of the last piece of video it could use, and that of the first it is missing (`NOTHING` if none). Or where
/// the pointer goes: the count of this move, then x and y. Or a key or button, with where the pointer was then:
/// its place among the client's messages, its code, whether it is down, and that move. A key is known by its
/// length, so the moves of a page from before there were keys still count.
/// client/shared.js makes them alike.
const TOKEN: usize = 16;
const TOLD: usize = 8;
const STATUS: u8 = 0;
const SCROLL: u8 = 1;
const REL: u8 = 2;
const GAMEPAD: u8 = 3;
const FIRST_MOVE: u8 = 4;
pub const NOTHING: u32 = u32::MAX;

/// What a session does with a move of the pointer that came over UDP: its count, x and y.
pub type Moved = Box<dyn Fn(u32, u16, u16) + Send + Sync>;
/// What a session does with a scroll or relative pointer delta that came over UDP: (dx/h, dy/v).
pub type Delta = Box<dyn Fn(i32, i32) + Send + Sync>;
/// What a session does with a key that came over UDP: its place, its code, whether it is down, and the move
/// before it. The WebSocket has it as well.
pub type Pressed = Box<dyn Fn(u32, u16, bool, (u32, u16, u16)) + Send + Sync>;
/// What a session does with a gamepad state datagram: (buttons, [lx, ly, rx, ry], [lt, rt]).
pub type Gamepad = Box<dyn Fn(u16, [i8; 4], [u8; 2]) + Send + Sync>;
/// What a session does once its client says that a piece is missing.
pub type Missed = Box<dyn Fn() + Send + Sync>;
/// A client says how it is doing many times a second. One that has said nothing for this long cannot be
/// reached this way any more, or its page is hidden and its browser lets it do little; one whose page is in
/// sight, as it says over its connection, cannot be reached this way after a shorter silence.
const SILENCE: Duration = Duration::from_millis(1500);
const SILENCE_IN_SIGHT: Duration = Duration::from_millis(500);
/// How long a connection may take to show a token before it is closed, how many connections there may be at a
/// time, and how many of them without a token, so that strangers cannot take every place from the clients of
/// sessions. Further ones go unanswered.
const STRANGER: Duration = Duration::from_secs(10);
const MOST_CLIENTS: usize = 64;
const MOST_STRANGERS: usize = 16;
/// A connection that takes no datagrams of at least this size cannot carry video.
const LEAST_ROOM: usize = 600;
/// How often a quiet connection is asked whether it is still there, which also keeps it open while its page
/// is hidden and says nothing.
const KEEP_ALIVE: Duration = Duration::from_secs(5);

/// The most that may leave at once, in bytes: small burst avoids shallow Wi-Fi/netem queue drops.
const BURST: f64 = 6.0 * 1024.0;
/// How much may wait to be sent to one client. More than this is older than is worth sending.
const WAITING: usize = 4 << 20;

/// How many round trips late a packet is given up as lost, and how many later ones may arrive before it.
const LATE: f32 = 2.25;
const OVERTAKEN: u32 = 24;

/// Larger than any amount under way, and large enough that the connection does not pace by it either.
const WINDOW: u64 = 1 << 40;

/// What the connection knows of how its packets fare, kept where the session can read it.
#[derive(Default)]
struct Counts {
    sent: AtomicU64,
    acknowledged: AtomicU64,
    /// When the latest acknowledgement came, in microseconds since the endpoint started.
    acknowledged_at: AtomicU64,
    lost: AtomicU64,
    /// How many bytes are sent and neither acknowledged nor given up: the connection's own count as of the
    /// latest acknowledgement, and what was handed to it since.
    flight: AtomicU64,
    /// The round trip as it is now, and the shortest of late.
    round_trip_micros: AtomicU32,
    shortest_micros: AtomicU32,
    /// Non-congested RTT jitter, excluding standing queue growth.
    swing_micros: AtomicU32,
}

/// QUIC's own congestion control is left out of it: the session decides how much it sends (see rate.rs). This
/// only counts.
struct Counting {
    counts: Arc<Counts>,
    started: Instant,
    fastest: Fastest,
}

/// How long a stretch is of which the shortest round trip is remembered.
const MEMORY: Duration = Duration::from_secs(10);

impl Controller for Counting {
    fn on_sent(&mut self, _: Instant, bytes: u64, _: u64) {
        self.counts.sent.fetch_add(bytes, Ordering::Relaxed);
    }
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, _: bool, rtt: &quinn_proto::RttEstimator) {
        self.counts.acknowledged.fetch_add(bytes, Ordering::Relaxed);
        self.counts.acknowledged_at.store(now.duration_since(self.started).as_micros() as u64, Ordering::Relaxed);
        let srtt = rtt.get();
        self.counts.round_trip_micros.store(srtt.as_micros() as u32, Ordering::Relaxed);
        let took = now.duration_since(sent);
        self.fastest.note(now, Some(took));
        let shortest = self.fastest.get().unwrap_or(took);
        self.counts.shortest_micros.store(shortest.as_micros() as u32, Ordering::Relaxed);
        // Only fold non-congested samples into swing so standing queues cannot masquerade as jitter.
        let swing = self.counts.swing_micros.load(Ordering::Relaxed);
        let cap = shortest + Duration::from_micros((swing as u64 * 3).max(35_000));
        if took <= cap {
            let off = took.abs_diff(srtt).as_micros() as u32;
            self.counts.swing_micros.store(swing - swing / 8 + off / 8, Ordering::Relaxed);
        }
    }
    fn on_end_acks(&mut self, _: Instant, in_flight: u64, _: bool, _: Option<u64>) {
        self.counts.flight.store(in_flight, Ordering::Relaxed);
    }
    fn on_congestion_event(&mut self, _: Instant, _: Instant, _: bool, lost_bytes: u64) {
        self.counts.lost.fetch_add(lost_bytes, Ordering::Relaxed);
        let less = |flight: u64| Some(flight.saturating_sub(lost_bytes));
        let _ = self.counts.flight.try_update(Ordering::Relaxed, Ordering::Relaxed, less);
    }
    fn on_mtu_update(&mut self, _: u16) {}
    fn window(&self) -> u64 {
        WINDOW
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self { counts: self.counts.clone(), ..*self })
    }
    fn initial_window(&self) -> u64 {
        WINDOW
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// Makes each new connection's counter and keeps hold of its counts until the endpoint's thread, which is
/// what accepts the connection, takes them.
struct Counters {
    started: Instant,
    latest: Mutex<Option<Arc<Counts>>>,
}

impl ControllerFactory for Counters {
    fn build(self: Arc<Self>, now: Instant, _: u16) -> Box<dyn Controller> {
        let counts = Arc::new(Counts::default());
        *self.latest.lock().unwrap() = Some(counts.clone());
        Box::new(Counting { counts, started: self.started, fastest: Fastest::new(now, MEMORY) })
    }
}

/// A certificate made for this endpoint alone, and its SHA-256 fingerprint.
fn certificate() -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, [u8; 32]), String> {
    // From a day ago on, so that a client whose clock is a little behind takes it too. Chrome takes it by its
    // fingerprint whatever name it has, but not one without any.
    let mut parameters = CertificateParams::new(vec!["localhost".to_string()]).map_err(|error| error.to_string())?;
    let now = OffsetDateTime::now_utc();
    parameters.not_before = now - time::Duration::days(1);
    parameters.not_after = now + time::Duration::days(VALID_DAYS);
    let key = KeyPair::generate().map_err(|error| error.to_string())?;
    let certificate = parameters.self_signed(&key).map_err(|error| error.to_string())?;
    let fingerprint = ring::digest::digest(&ring::digest::SHA256, certificate.der());
    let key = PrivateKeyDer::try_from(key.serialize_der()).map_err(|error| error.to_string())?;
    Ok((certificate.der().clone(), key, fingerprint.as_ref().try_into().unwrap()))
}

/// The endpoint's setup with a new certificate, and that certificate's fingerprint.
fn configuration(counters: &Arc<Counters>) -> Result<(Arc<ServerConfig>, [u8; 32]), String> {
    let (certificate, key, fingerprint) = certificate()?;
    let mut tls = certificate::tls_builder()
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .map_err(|error| error.to_string())?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut transport = TransportConfig::default();
    transport.congestion_controller_factory(counters.clone());
    transport.datagram_receive_buffer_size(Some(RECEIVED));
    transport.datagram_send_buffer_size(WAITING);
    transport.keep_alive_interval(Some(KEEP_ALIVE));
    // A browser opens a handful of streams and says little on them, and nothing here reads them. A stranger is
    // given no more room than that to fill.
    transport.max_concurrent_bidi_streams(VarInt::from_u32(4));
    transport.max_concurrent_uni_streams(VarInt::from_u32(8));
    transport.stream_receive_window(VarInt::from_u32(RECEIVED as u32));
    transport.receive_window(VarInt::from_u32(4 * RECEIVED as u32));
    // Packets stay at the size every path takes. Trying larger ones pays little, and the connection takes
    // lost large packets for a path that drops them, which a link that merely loses packets is not.
    transport.mtu_discovery_config(None);
    // Allow reordering, but retire losses promptly. They count against the video
    // budget until declared lost and can otherwise delay the recovery frame.
    transport.time_threshold(LATE);
    transport.packet_threshold(OVERTAKEN);
    let mut configuration =
        ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).map_err(|error| error.to_string())?));
    configuration.transport_config(Arc::new(transport));
    // A client whose address changes opens a new connection (its page tries again by itself). Following it
    // would make the connection count anew, apart from the link.
    configuration.migration(false);
    Ok((Arc::new(configuration), fingerprint))
}

/// What the endpoint's thread and the sessions share.
struct Shared {
    fingerprint: Mutex<[u8; 32]>,
    links: Mutex<Vec<Arc<Link>>>,
    links_dirty: AtomicBool,
    /// Woken when a link has something for the thread.
    waker: Waker,
    started: Instant,
}

#[derive(Default)]
struct Waiting {
    sound: VecDeque<Vec<u8>>,
    video: VecDeque<Vec<u8>>,
    sound_bytes: usize,
    video_bytes: usize,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.sound.is_empty() && self.video.is_empty()
    }

    fn total_bytes(&self) -> u64 {
        (self.sound_bytes + self.video_bytes) as u64
    }

    fn pop_front(&mut self) -> Option<Vec<u8>> {
        if let Some(packet) = self.sound.pop_front() {
            self.sound_bytes -= packet.len();
            Some(packet)
        } else if let Some(packet) = self.video.pop_front() {
            self.video_bytes -= packet.len();
            Some(packet)
        } else {
            None
        }
    }
}

/// The way from one session to its client, once the client has opened it.
pub struct Link {
    pub token: [u8; TOKEN],
    shared: Arc<Shared>,
    waiting: Mutex<Waiting>,
    /// How many bytes are waiting there.
    queued: AtomicU64,
    /// The session's bitrate in kbit/s, and how fast datagrams may leave (see `rate::Verdict`).
    kbps: AtomicU32,
    pace: AtomicU32,
    /// What the client's connection counts, while one is bound to this link.
    counts: Mutex<Option<Arc<Counts>>>,
    /// The largest datagram the connection takes, in bytes.
    room: AtomicU32,
    /// What the client last said: the last piece it could use, the first it is missing, and when it said so,
    /// in microseconds since the endpoint started.
    status: AtomicU64,
    heard: AtomicU64,
    moved: Mutex<Option<(u8, Moved)>>,
    scrolled: Mutex<Option<Delta>>,
    reled: Mutex<Option<Delta>>,
    gamepad: Mutex<Option<Gamepad>>,
    pressed: Mutex<Option<Pressed>>,
    missed: Mutex<Option<Missed>>,
    over: AtomicBool,
}

/// What a link's connection knows at one moment, for the bitrate to be set by (see `rate::Reading`).
pub struct Fared {
    /// How many bytes are on their way: waiting to leave, or sent and neither acknowledged nor given up.
    pub under_way: u64,
    /// How many bytes were sent, and how many of them count as lost.
    pub sent: u64,
    pub lost: u64,
    pub arrived: Mark,
    pub round_trip: Duration,
    /// How far single round trips lie from the usual one, on average: what the way does by itself, as a relay
    /// or a radio link along it does, with nothing of ours queued.
    pub swing: Duration,
}

/// Adapt the active silence limit so jittery relays do not flap UDP <-> TCP on RTT spikes.
fn in_sight_silence(round_trip: Duration, swing: Duration) -> Duration {
    (round_trip * 4 + swing * 2).clamp(SILENCE_IN_SIGHT, SILENCE)
}

impl Link {
    /// Whether the client, whose page is `in_sight` or not, can be reached this way right now.
    pub fn is_up(&self, in_sight: bool, now: Instant) -> bool {
        let guard = self.counts.lock().unwrap();
        let Some(counts) = guard.as_ref() else {
            return false;
        };
        let silence = if in_sight {
            let round_trip = Duration::from_micros(counts.round_trip_micros.load(Ordering::Relaxed).into());
            let swing = Duration::from_micros(counts.swing_micros.load(Ordering::Relaxed).into());
            in_sight_silence(round_trip, swing)
        } else {
            SILENCE
        };
        drop(guard);
        let heard = Duration::from_micros(self.heard.load(Ordering::Relaxed));
        self.room() >= LEAST_ROOM
            && !heard.is_zero()
            && now.saturating_duration_since(self.shared.started) < heard + silence
    }

    pub fn room(&self) -> usize {
        self.room.load(Ordering::Relaxed) as usize
    }

    /// Whether the link has room to send another frame without exceeding the target delay budget.
    pub fn send(&self, datagrams: impl IntoIterator<Item = Vec<u8>>, kbps: u32, pace: u32) -> usize {
        self.kbps.store(kbps, Ordering::Relaxed);
        self.pace.store(pace, Ordering::Relaxed);
        let mut waiting = self.waiting.lock().unwrap();
        let mut bytes = 0;
        for datagram in datagrams {
            bytes += datagram.len();
            waiting.video.push_back(datagram);
        }
        waiting.video_bytes += bytes;
        // What the pace does not get out in time is not worth sending any more: the oldest video goes.
        while waiting.sound_bytes + waiting.video_bytes > WAITING
            && let Some(old) = waiting.video.pop_front()
        {
            waiting.video_bytes -= old.len();
        }
        self.queued.store(waiting.total_bytes(), Ordering::Relaxed);
        drop(waiting);
        self.shared.waker.wake();
        bytes
    }

    /// How what was sent has fared. `None` while no client is bound.
    pub fn fared(&self, now: Instant) -> Option<Fared> {
        let guard = self.counts.lock().unwrap();
        let counts = guard.as_ref()?;
        let (sent, acknowledged) = (counts.sent.load(Ordering::Relaxed), counts.acknowledged.load(Ordering::Relaxed));
        let lost = counts.lost.load(Ordering::Relaxed);
        let under_way = self.queued.load(Ordering::Relaxed) + counts.flight.load(Ordering::Relaxed);
        let at = self.shared.started + Duration::from_micros(counts.acknowledged_at.load(Ordering::Relaxed));
        Some(Fared {
            under_way,
            sent,
            lost,
            // With nothing under way the count is as fresh as can be, however long ago the last word came.
            arrived: (if under_way == 0 { now } else { at }, acknowledged),
            round_trip: Duration::from_micros(counts.round_trip_micros.load(Ordering::Relaxed).into()),
            swing: Duration::from_micros(counts.swing_micros.load(Ordering::Relaxed).into()),
        })
    }

    /// How many bytes of the video handed to `send` have not left yet.
    pub fn video_waiting(&self) -> u64 {
        self.waiting.lock().unwrap().video_bytes as u64
    }

    /// A restart or repair only depends on pictures the client already has.
    /// Drop stale video, preserving prioritized audio.
    pub fn discard_video(&self) {
        let mut waiting = self.waiting.lock().unwrap();
        waiting.video.clear();
        waiting.video_bytes = 0;
        self.queued.store(waiting.total_bytes(), Ordering::Relaxed);
    }

    /// Prioritize sound over video without reversing a burst of audio packets.
    pub fn send_sound(&self, datagram: Vec<u8>, kbps: u32, pace: u32) {
        self.kbps.store(kbps, Ordering::Relaxed);
        self.pace.store(pace, Ordering::Relaxed);
        let mut waiting = self.waiting.lock().unwrap();
        waiting.sound_bytes += datagram.len();
        waiting.sound.push_back(datagram);
        self.queued.store(waiting.total_bytes(), Ordering::Relaxed);
        drop(waiting);
        self.shared.waker.wake();
    }

    pub fn on_move(&self, moved: Moved) {
        *self.moved.lock().unwrap() = Some((FIRST_MOVE, moved));
    }

    pub fn on_scroll(&self, scrolled: Delta) {
        *self.scrolled.lock().unwrap() = Some(scrolled);
    }

    pub fn on_rel(&self, reled: Delta) {
        *self.reled.lock().unwrap() = Some(reled);
    }

    pub fn on_key(&self, pressed: Pressed) {
        *self.pressed.lock().unwrap() = Some(pressed);
    }

    pub fn on_gamepad(&self, gamepad: Gamepad) {
        *self.gamepad.lock().unwrap() = Some(gamepad);
    }

    pub fn on_missed(&self, missed: Missed) {
        *self.missed.lock().unwrap() = Some(missed);
    }

    /// Only accept moves following this button transition once the reliable input has been injected.
    /// A premature datagram still has its ordered copy on the WebSocket.
    pub fn button(&self) {
        if let Some((kind, _)) = &mut *self.moved.lock().unwrap() {
            *kind = kind.checked_add(1).unwrap_or(FIRST_MOVE);
        }
    }

    /// The last piece of video the client could use, and the first it is missing (`NOTHING` if none).
    pub fn status(&self) -> (u32, u32) {
        let status = self.status.load(Ordering::Relaxed);
        ((status >> 32) as u32, status as u32)
    }

    /// The session is over: the client's connection is closed and the link forgotten.
    pub fn close(&self) {
        *self.moved.lock().unwrap() = None;
        *self.scrolled.lock().unwrap() = None;
        *self.reled.lock().unwrap() = None;
        *self.gamepad.lock().unwrap() = None;
        *self.pressed.lock().unwrap() = None;
        *self.missed.lock().unwrap() = None;
        self.over.store(true, Ordering::Relaxed);
        self.shared.links_dirty.store(true, Ordering::Relaxed);
        self.shared.waker.wake();
    }
}

/// The endpoint, as the rest of the host sees it.
pub struct Endpoint {
    pub port: u16,
    shared: Arc<Shared>,
}

impl Endpoint {
    /// Serves the bound UDP socket on a thread of its own; `tailnet_only` as in `server::Host`.
    pub fn open(socket: UdpSocket, tailnet_only: bool) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        // Best-effort larger socket buffers prevent silent kernel drops on high-rate keyframes or probe bursts.
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let buf: libc::c_int = 2 * 1024 * 1024;
            for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
                unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::SOL_SOCKET,
                        opt,
                        (&raw const buf).cast(),
                        size_of::<libc::c_int>() as libc::socklen_t,
                    );
                }
            }
        }
        let port = socket.local_addr()?.port();
        let started = Instant::now();
        let counters = Arc::new(Counters { started, latest: None.into() });
        let (configuration, fingerprint) = configuration(&counters).map_err(io::Error::other)?;
        let shared = Arc::new(Shared {
            fingerprint: fingerprint.into(),
            links: Vec::new().into(),
            links_dirty: AtomicBool::new(false),
            waker: Waker::new()?,
            started,
        });
        thread::spawn({
            let shared = shared.clone();
            move || {
                if let Err(error) = serve(socket, &shared, &counters, configuration, tailnet_only) {
                    warn!("the UDP side ended: {error}");
                }
            }
        });
        Ok(Self { port, shared })
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        *self.shared.fingerprint.lock().unwrap()
    }

    /// A link for a new session, which a client opens by showing its token.
    pub fn link(&self) -> Arc<Link> {
        let mut token = [0; TOKEN];
        ring::rand::SystemRandom::new().fill(&mut token).expect("the system gives random bytes");
        let link = Arc::new(Link {
            token,
            shared: self.shared.clone(),
            waiting: Waiting::default().into(),
            queued: 0.into(),
            kbps: 0.into(),
            pace: 0.into(),
            counts: None.into(),
            room: u32::from(SMALLEST_DATAGRAM).into(),
            status: u64::MAX.into(),
            heard: 0.into(),
            moved: None.into(),
            scrolled: None.into(),
            reled: None.into(),
            gamepad: None.into(),
            pressed: None.into(),
            missed: None.into(),
            over: false.into(),
        });
        self.shared.links.lock().unwrap().push(link.clone());
        link
    }
}

/// One browser's connection.
struct Client {
    quic: Connection,
    counts: Arc<Counts>,
    since: Instant,
    /// Whether it has asked for the session and was told yes.
    accepted: bool,
    link: Option<Arc<Link>>,
    /// How many bytes may leave now, and when that was last worked out.
    allowance: f64,
    paced: Instant,
}

impl Client {
    /// Takes what the client sent: its token, then how it is doing or where its pointer goes.
    fn hear(&mut self, datagram: &[u8], shared: &Shared) {
        let [SESSION, said @ ..] = datagram else { return };
        let Some((token, [kind, rest @ ..])) = said.split_at_checked(TOKEN) else { return };
        if self.link.is_none() {
            let links = shared.links.lock().unwrap();
            let Some(link) = links.iter().find(|link| link.token == token) else { return };
            // The newest connection to show a link's token has it: a page may have opened a second one.
            *link.counts.lock().unwrap() = Some(self.counts.clone());
            self.link = Some(link.clone());
        }
        let Some(link) = &self.link else { return };
        if let Ok(bytes) = <[u8; 2 * TOLD]>::try_from(rest) {
            if let Some(pressed) = &*link.pressed.lock().unwrap() {
                let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
                let (key, place) = (word(4), word(12));
                pressed(word(0), (key >> 16) as u16, key & 1 != 0, (word(8), (place >> 16) as u16, place as u16));
            }
            return;
        }
        let Ok(bytes) = <[u8; TOLD]>::try_from(rest) else { return };
        let value = u64::from_be_bytes(bytes);
        match *kind {
            STATUS => {
                let before = link.status.swap(value, Ordering::Relaxed);
                link.heard.store(shared.started.elapsed().as_micros() as u64, Ordering::Relaxed);
                if value as u32 != NOTHING
                    && value as u32 != before as u32
                    && let Some(missed) = &*link.missed.lock().unwrap()
                {
                    missed();
                }
            }
            SCROLL => {
                if let Some(scrolled) = &*link.scrolled.lock().unwrap() {
                    scrolled((value >> 32) as u32 as i32, value as u32 as i32);
                }
            }
            REL => {
                if let Some(reled) = &*link.reled.lock().unwrap() {
                    reled((value >> 32) as u32 as i32, value as u32 as i32);
                }
            }
            GAMEPAD => {
                if let Some(gamepad) = &*link.gamepad.lock().unwrap() {
                    let buttons = u16::from_be_bytes([bytes[0], bytes[1]]);
                    let axes = [bytes[2] as i8, bytes[3] as i8, bytes[4] as i8, bytes[5] as i8];
                    let triggers = [bytes[6], bytes[7]];
                    gamepad(buttons, axes, triggers);
                }
            }
            kind => {
                if let Some((expected, moved)) = &*link.moved.lock().unwrap()
                    && kind == *expected
                {
                    moved((value >> 32) as u32, (value >> 16) as u16, value as u16);
                }
            }
        }
    }

    /// Whether this connection is the one its link counts on.
    fn has_its_link(&self) -> bool {
        self.link.as_ref().is_some_and(|link| {
            link.counts.lock().unwrap().as_ref().is_some_and(|counts| Arc::ptr_eq(counts, &self.counts))
        })
    }

    /// Hands the connection as many of the link's waiting datagrams as the pace allows. Says when the next is
    /// due, if any are left.
    fn pass_on(&mut self, owns_link: bool, now: Instant) -> Option<Instant> {
        if self.quic.is_closed() || !owns_link {
            return None; // what waits is for the connection that has the link
        }
        let link = self.link.as_ref()?;
        // A burst of recovery packets can overflow the same queue that lost the picture.
        let kbps = link.kbps.load(Ordering::Relaxed);
        let pace = if link.status().1 == NOTHING {
            crate::rate::bytes_per_second(link.pace.load(Ordering::Relaxed))
        } else {
            crate::rate::bytes_per_second(kbps) * 5 / 4
        } as f64;
        self.allowance = (self.allowance + pace * now.duration_since(self.paced).as_secs_f64()).min(BURST);
        self.paced = now;
        if let Some(room) = self.quic.datagrams().max_size() {
            link.room.store((room as u32).saturating_sub(1), Ordering::Relaxed); // less the byte that names the session
        }
        let mut waiting = link.waiting.lock().unwrap();
        while !waiting.is_empty() {
            if self.allowance < 0.0 {
                // The debt is paid off at the pace, a millisecond at the least.
                let wait = Duration::from_secs_f64(-self.allowance / pace.max(1.0));
                return Some(now + wait.max(Duration::from_millis(1)));
            }
            let mut datagram = waiting.pop_front().unwrap();
            let size = datagram.len();
            self.allowance -= size as f64;
            link.queued.fetch_sub(size as u64, Ordering::Relaxed);
            datagram.reserve_exact(1); // video already reserved the prefix
            datagram.insert(0, SESSION);
            // One too large for the path is simply lost.
            if self.quic.datagrams().send(datagram.into(), true).is_ok() {
                self.counts.flight.fetch_add(size as u64 + WRAPPING, Ordering::Relaxed);
            }
            // Do not let QUIC pack a small update and its repair shard in the same UDP packet.
            if size * 2 <= link.room() && !waiting.is_empty() {
                return Some(now);
            }
        }
        None
    }
}

fn serve(
    socket: UdpSocket,
    shared: &Arc<Shared>,
    counters: &Arc<Counters>,
    configuration: Arc<ServerConfig>,
    tailnet_only: bool,
) -> io::Result<()> {
    let mut endpoint = quinn_proto::Endpoint::new(Arc::new(EndpointConfig::default()), Some(configuration), true, None);
    let mut clients: HashMap<ConnectionHandle, Client> = HashMap::new();
    let (mut packet, mut out) = (vec![0; LARGEST_PACKET], Vec::new());
    let mut renewed = Instant::now();
    // The earliest moment something is due without a packet arriving.
    let mut due: Option<Instant> = None;
    loop {
        let patience = due.map_or(RENEWAL, |due| due.saturating_duration_since(Instant::now())).min(RENEWAL);
        shared.waker.wait(&socket, patience);
        let now = Instant::now();
        loop {
            let (size, remote) = match socket.recv_from(&mut packet) {
                Ok(received) => received,
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                // A packet that could not be delivered earlier is reported on a later call.
                Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionRefused) => continue,
                Err(error) => return Err(error),
            };
            out.clear();
            match endpoint.handle(now, remote, None, None, BytesMut::from(&packet[..size]), &mut out) {
                Some(DatagramEvent::NewConnection(incoming))
                    if clients.len() >= MOST_CLIENTS
                        || clients.values().filter(|client| client.link.is_none()).count() >= MOST_STRANGERS
                        || (tailnet_only && !crate::server::on_tailnet(remote.ip())) =>
                {
                    endpoint.ignore(incoming)
                }
                Some(DatagramEvent::NewConnection(incoming)) => match endpoint.accept(incoming, now, &mut out, None) {
                    Ok((handle, quic)) => {
                        // Accepting made the connection's counter, on this thread.
                        let counts = counters.latest.lock().unwrap().take().unwrap_or_default();
                        let client = Client {
                            quic,
                            counts,
                            since: now,
                            accepted: false,
                            link: None,
                            allowance: 0.0,
                            paced: now,
                        };
                        clients.insert(handle, client);
                    }
                    Err(refused) => {
                        if let Some(reply) = refused.response {
                            let _ = socket.send_to(&out[..reply.size], reply.destination);
                        }
                    }
                },
                Some(DatagramEvent::ConnectionEvent(handle, event)) => {
                    if let Some(client) = clients.get_mut(&handle) {
                        client.quic.handle_event(event);
                    }
                }
                Some(DatagramEvent::Response(reply)) => {
                    let _ = socket.send_to(&out[..reply.size], reply.destination);
                }
                None => {}
            }
        }
        if renewed.elapsed() >= RENEWAL {
            match self::configuration(counters) {
                Ok((fresh, fingerprint)) => {
                    endpoint.set_server_config(Some(fresh));
                    *shared.fingerprint.lock().unwrap() = fingerprint;
                }
                Err(error) => warn!("could not renew the UDP side's certificate: {error}"),
            }
            renewed = Instant::now();
        }
        if shared.links_dirty.swap(false, Ordering::Relaxed) {
            shared.links.lock().unwrap().retain(|link| !link.over.load(Ordering::Relaxed));
        }
        due = None;
        clients.retain(|&handle, client| {
            if client.quic.poll_timeout().is_some_and(|due| due <= now) {
                client.quic.handle_timeout(now);
            }
            while let Some(event) = client.quic.poll() {
                match event {
                    Event::Connected => {
                        if let Some(control) = client.quic.streams().open(Dir::Uni) {
                            let _ = client.quic.send_stream(control).write(SETTINGS);
                        }
                    }
                    Event::Stream(StreamEvent::Opened { dir: Dir::Bi }) => {
                        while let Some(stream) = client.quic.streams().accept(Dir::Bi) {
                            client.accepted |=
                                !client.accepted && client.quic.send_stream(stream).write(ACCEPTED).is_ok();
                        }
                    }
                    Event::DatagramReceived => {
                        while let Some(datagram) = client.quic.datagrams().recv() {
                            client.hear(&datagram, shared);
                        }
                    }
                    _ => {}
                }
            }
            // A link that another connection took over, or whose session is over, has no use for this one, and
            // a connection that shows no token has none at all.
            let owns_link = client.has_its_link();
            let stale = client.link.as_ref().is_some_and(|link| !owns_link || link.over.load(Ordering::Relaxed));
            let stranger = client.link.is_none() && now.duration_since(client.since) > STRANGER;
            if (stale || stranger) && !client.quic.is_closed() {
                client.quic.close(now, VarInt::from_u32(0), Bytes::new());
            }
            let mut there = true;
            let next = loop {
                let next = client.pass_on(owns_link, now);
                while let Some(event) = client.quic.poll_endpoint_events() {
                    there &= !event.is_drained();
                    if let Some(event) = endpoint.handle_event(handle, event) {
                        client.quic.handle_event(event);
                    }
                }
                loop {
                    out.clear();
                    match client.quic.poll_transmit(now, 1, &mut out) {
                        Some(packet) => {
                            let _ = socket.send_to(&out[..packet.size], packet.destination);
                        }
                        None => break,
                    }
                }
                if next != Some(now) {
                    break next;
                }
            };
            if !there
                && owns_link
                && let Some(link) = &client.link
            {
                *link.counts.lock().unwrap() = None;
            }
            due = [due, next, client.quic.poll_timeout()].into_iter().flatten().min();
            there
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_sight_silence_adapts_to_rtt_and_jitter() {
        assert_eq!(in_sight_silence(Duration::from_millis(10), Duration::from_millis(2)), SILENCE_IN_SIGHT);
        assert_eq!(in_sight_silence(Duration::from_millis(120), Duration::from_millis(60)), Duration::from_millis(600));
        assert_eq!(in_sight_silence(Duration::from_millis(400), Duration::from_millis(200)), SILENCE);
    }
}
