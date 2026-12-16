//! Adapt bitrate to measured delivery. Probe with padding only when motion or quality demands it.
//! Use browser feedback for TCP (a proxy may acknowledge early) and QUIC acknowledgements for UDP.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Bytes per second at one kilobit per second.
const BYTES_PER_KBIT: u64 = 1000 / 8;

pub fn bytes_per_second(kbps: u32) -> u64 {
    u64::from(kbps) * BYTES_PER_KBIT
}

pub fn kbps(bytes: u64, elapsed: Duration) -> f64 {
    bytes as f64 / BYTES_PER_KBIT as f64 / elapsed.as_secs_f64()
}

/// Bitrate limits and startup rates in kbit/s. Start lower on distant TCP paths.
pub const LOWEST: u32 = 500;
pub const HIGHEST: u32 = 30000;
const START: u32 = 4000;
const LONG_RTT: Duration = Duration::from_millis(150);
const DISTANT_START: u32 = START / 2;

/// Cut a window short on backpressure or confirmed queue growth.
const WINDOW: Duration = Duration::from_millis(750);
const SHORTEST_WINDOW: Duration = Duration::from_millis(250);
/// A busy UDP stream can react before the queue fills and starts losing packets.
const HEAVY_LOSS: f64 = 0.1;
/// Fraction of measured capacity to use after congestion.
const SHARE: f64 = 0.85;
/// Bound jitter allowance so real bufferbloat cannot hide behind extreme spikes.
const MAX_JITTER_ALLOWANCE: Duration = Duration::from_millis(100);
/// Require sustained queue growth before cutting on jittery links.
const JITTERY_SWING: Duration = Duration::from_millis(15);
const OVERUSE_CONFIRM: Duration = Duration::from_millis(150);

/// User preference along the Response-to-Quality slider (`patience` in milliseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    ResponseFirst,
    Response,
    Balanced,
    Quality,
    QualityFirst,
}

/// How automatic 4:4:4 colour behaves under the chosen priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoChroma {
    Off,
    IdleOnly,
    PreferFull,
    AlwaysFull,
}

impl Priority {
    pub fn from_patience(patience_ms: u32) -> Self {
        match patience_ms {
            0 => Self::Balanced,
            1..=35 => Self::ResponseFirst,
            36..=75 => Self::Response,
            76..=150 => Self::Balanced,
            151..=300 => Self::Quality,
            _ => Self::QualityFirst,
        }
    }

    pub fn from_duration(patience: Duration) -> Self {
        Self::from_patience(patience.as_millis() as u32)
    }

    pub fn queue_warning(self) -> Duration {
        Duration::from_millis(match self {
            Self::ResponseFirst => 25,
            Self::Response => 35,
            Self::Balanced => 45,
            Self::Quality => 80,
            Self::QualityFirst => 130,
        })
    }

    pub fn queue_limit(self) -> Duration {
        self.queue_warning() * 2
    }

    pub fn late_limit(self) -> Duration {
        Duration::from_millis(match self {
            Self::ResponseFirst => 150,
            Self::Response => 200,
            Self::Balanced => 250,
            Self::Quality => 350,
            Self::QualityFirst => 500,
        })
    }

    pub fn flight_slack(self) -> Duration {
        Duration::from_millis(match self {
            Self::ResponseFirst => 25,
            Self::Response => 45,
            Self::Balanced => 75,
            Self::Quality => 140,
            Self::QualityFirst => 220,
        })
    }

    pub fn qp_offset(self) -> i32 {
        match self {
            Self::ResponseFirst => 4,
            Self::Response => 2,
            Self::Balanced => 0,
            Self::Quality => -2,
            Self::QualityFirst => -4,
        }
    }

    pub fn allow_auto_size(self) -> bool {
        self != Self::QualityFirst
    }

    pub fn prefer_fps_drop(self) -> bool {
        matches!(self, Self::Quality | Self::QualityFirst)
    }

    pub fn min_auto_fps(self) -> u32 {
        match self {
            Self::QualityFirst => 15,
            Self::Quality => 30,
            _ => 60,
        }
    }

    pub fn min_auto_height(self, kbps: u32) -> Option<usize> {
        match self {
            Self::QualityFirst => None,
            Self::Quality => Some(720),
            Self::Balanced => Some(if kbps < 1000 { 360 } else { 540 }),
            Self::Response | Self::ResponseFirst => Some(360),
        }
    }

    pub fn auto_chroma_mode(self) -> AutoChroma {
        match self {
            Self::ResponseFirst => AutoChroma::Off,
            Self::Response | Self::Balanced => AutoChroma::IdleOnly,
            Self::Quality => AutoChroma::PreferFull,
            Self::QualityFirst => AutoChroma::AlwaysFull,
        }
    }

    pub fn chroma_min_kbps(self) -> u32 {
        match self {
            Self::ResponseFirst => u32::MAX,
            Self::Response => 4000,
            Self::Balanced => 2500,
            Self::Quality | Self::QualityFirst => 0,
        }
    }

    pub fn restore_native_after(self) -> Duration {
        Duration::from_secs(match self {
            Self::ResponseFirst => 10,
            Self::Response => 8,
            Self::Balanced => 5,
            Self::Quality => 3,
            Self::QualityFirst => 0,
        })
    }

    pub fn restore_colour_after(self) -> Duration {
        Duration::from_millis(match self {
            Self::ResponseFirst => 0,
            Self::Response => 8000,
            Self::Balanced => 5000,
            Self::Quality => 2500,
            Self::QualityFirst => 0,
        })
    }

    pub fn still_quality(self) -> u32 {
        match self {
            Self::ResponseFirst => 20,
            Self::Response => 18,
            Self::Balanced => 16,
            Self::Quality => 14,
            Self::QualityFirst => 12,
        }
    }

    pub fn downscale_dwell(self) -> Duration {
        match self {
            Self::ResponseFirst => Duration::from_millis(3000),
            Self::Response => Duration::from_millis(3500),
            Self::Balanced => Duration::from_millis(4000),
            Self::Quality => Duration::from_millis(6000),
            Self::QualityFirst => Duration::MAX,
        }
    }
}

/// Probe on sustained use. Poor quality alone warrants a smaller step.
const USED: f64 = 0.7;
const STEP: f64 = 2.0;
const FLAKY_STEP: f64 = 1.35;
const QUALITY_STEP: f64 = 1.2;
/// TCP needs time to ramp up. QUIC reports delivery directly.
const PROBE_TIME: Duration = Duration::from_millis(600);
const PROBE_LIMIT: Duration = Duration::from_secs(3);
const UDP_PROBE_TIME: Duration = Duration::from_millis(350);
const UDP_PROBE_LIMIT: Duration = Duration::from_millis(1350);
/// Fraction of the probe target required to accept it in full.
const CARRIED: f64 = 0.9;
/// Minimum improvement that clears the retry backoff.
const GAIN: f64 = 1.1;
/// Ignore residual queues after a failed probe unless delivery collapses.
const SETTLING: Duration = Duration::from_millis(1500);
/// Browser reporting interval, minimum delivery sample and feedback expiry.
const REPORT: Duration = Duration::from_millis(50);
const SHORTEST_MEASURE: Duration = Duration::from_millis(150);
const STALE: Duration = Duration::from_millis(500);
/// Check the most recent two delivery samples for a sudden drop on a busy UDP path.
const DELIVERY_INTERVAL: Duration = Duration::from_millis(40);
const DELIVERY_SPAN: Duration = DELIVERY_INTERVAL.saturating_mul(2);
/// Allow a burst between UDP acknowledgements, including during a probe.
pub(crate) const UDP_HEADROOM: u64 = 32 * 1024;

/// Retry after a cut. Back off exponentially on unsuccessful probes.
const RETRY: Duration = Duration::from_secs(3);
const REST: Duration = Duration::from_secs(10);
const REST_LIMIT: Duration = Duration::from_secs(60);
/// Blame congestion this soon after a gain on the probe.
const TRIAL: Duration = Duration::from_secs(5);
/// Expire the best RTT so a change of route can settle.
const MEMORY: Duration = Duration::from_secs(60);

/// The rate a session starts at under `ceiling`.
pub fn start(ceiling: u32) -> u32 {
    START.min(ceiling)
}

/// How many bytes the client said had arrived, and when it said so.
pub type Mark = (Instant, u64);

/// Keep one anchor at or before the window boundary, plus all newer samples.
pub fn trim_history<T>(history: &mut VecDeque<(Instant, T)>, now: Instant, span: Duration) {
    while history.get(1).is_some_and(|&(at, _)| now.saturating_duration_since(at) >= span) {
        history.pop_front();
    }
}

pub struct Reading {
    pub now: Instant,
    pub written: u64,
    /// Latest browser count on TCP or QUIC acknowledgement on UDP.
    pub received: Option<Mark>,
    pub round_trip: Option<Duration>,
    /// Measured RTT variation (QUIC swing) on UDP, None on TCP.
    pub swing: Option<Duration>,
    /// UDP loss fraction over the last second. None for TCP.
    pub lost: Option<f64>,
    /// Cumulative QUIC bytes declared lost, independent of the one-second loss average.
    pub lost_bytes: u64,
    pub frames: u32,
    /// Frames that need more bandwidth.
    pub coarse: u32,
    /// Time capture spent waiting for a previous frame to leave.
    pub held_up: Duration,
    pub ceiling: u32,
    /// Maximum acceptable delay before reducing the rate.
    pub patience: Duration,
}

impl Reading {
    /// UDP has direct acknowledgements. TCP needs room for the browser's reports.
    fn probe_limit(&self, queue_warn: Duration, queue_limit: Duration) -> Duration {
        if self.lost.is_some() { queue_warn } else { queue_limit }
    }
}

pub struct Verdict {
    pub kbps: u32,
    /// Target bitrate offered to the path, including any active probe.
    pub offer: u32,
    pub padding: usize,
    pub probing: bool,
    /// Fraction of the video budget available for extra repair packets during a probe.
    pub surplus: f64,
    pub held_back: bool,
    /// Suspend quality decisions during startup and probing.
    pub climbing: bool,
}

pub struct Controller {
    kbps: u32,
    ceiling: u32,
    limited: bool,
    /// Probe multiplier requested by the last window.
    growth: Option<f64>,
    window: Window,
    /// Short delivery history independent of the longer demand and probe windows.
    deliveries: VecDeque<(Instant, (u64, u64))>,
    probe: Option<Probe>,
    resting_until: Instant,
    settled_at: Instant,
    /// Backoff after an unsuccessful probe.
    patience: Duration,
    raised: Option<Instant>,
    /// Last sustainable rate to retry after congestion.
    before: Option<u32>,
    fastest: Fastest,
    /// Smoothed round-trip time and RTT variation for jitter-aware thresholds.
    srtt: Option<Duration>,
    rtt_var: Duration,
    /// When sustained queue growth began, to reject single-sample jitter spikes.
    overuse_since: Option<Instant>,
    /// Peak RTT during the last cut. Spent on the next probe.
    congested_rtt: Option<Duration>,
}

struct Window {
    since: Instant,
    written: u64,
    arrived: Option<Mark>,
    frames: u32,
    /// Frames that need more bandwidth.
    coarse: u32,
    /// Time capture spent waiting for a previous frame to leave.
    held_up: Duration,
}

impl Window {
    fn new(since: Instant, written: u64, arrived: Option<Mark>) -> Self {
        Self { since, written, arrived, frames: 0, coarse: 0, held_up: Duration::ZERO }
    }
}

impl From<&Reading> for Window {
    fn from(r: &Reading) -> Self {
        Self::new(r.now, r.written, r.received)
    }
}

struct Probe {
    /// The rate offered, in kbit/s.
    kbps: u32,
    since: Instant,
    length: Duration,
    /// What had been written and had arrived when it began, and the round trip then.
    written: u64,
    arrived: Mark,
    round_trip: Option<Duration>,
    /// What had arrived when its second half began, and by the last count before its end. Only that half
    /// shows the speed the connection worked up to.
    halfway: Option<Mark>,
    latest: Mark,
}

/// The shortest round trip of the last stretch of `memory` and the one before it. Older ones are forgotten:
/// the way may have become longer for good, as when a relay takes over from a direct path.
#[derive(Clone, Copy)]
pub struct Fastest {
    memory: Duration,
    recent: Option<Duration>,
    earlier: Option<Duration>,
    turned: Instant,
}

impl Fastest {
    pub fn new(now: Instant, memory: Duration) -> Self {
        Self { memory, recent: None, earlier: None, turned: now }
    }

    pub fn note(&mut self, now: Instant, round_trip: Option<Duration>) {
        let elapsed = now.duration_since(self.turned);
        if elapsed >= self.memory {
            self.earlier = self.recent.take().filter(|_| elapsed < 2 * self.memory);
            self.turned = now;
        }
        if let Some(round_trip) = round_trip {
            self.recent = Some(self.recent.map_or(round_trip, |shortest| shortest.min(round_trip)));
        }
    }

    pub fn get(&self) -> Option<Duration> {
        [self.recent, self.earlier].into_iter().flatten().min()
    }
}

/// Whether `now` exceeds `before` by more than `limit`, where both are known.
fn rose(now: Option<Duration>, before: Option<Duration>, limit: Duration) -> bool {
    matches!((now, before), (Some(now), Some(before)) if now > before + limit)
}

/// The rate in kbit/s at which bytes arrived between two marks, if they are far enough apart to tell.
fn delivered((began, before): Mark, (ended, after): Mark) -> Option<f64> {
    let span = ended.checked_duration_since(began)?;
    (span >= SHORTEST_MEASURE).then(|| kbps(after.saturating_sub(before), span))
}

impl Controller {
    /// A controller for a connection that has been given `written` bytes so far.
    pub fn new(now: Instant, ceiling: u32, written: u64) -> Self {
        Self {
            kbps: start(ceiling),
            ceiling,
            limited: false,
            growth: None,
            window: Window::new(now, written, None),
            deliveries: VecDeque::new(),
            probe: None,
            resting_until: now + SHORTEST_WINDOW,
            settled_at: now,
            patience: REST,
            raised: None,
            before: None,
            congested_rtt: None,
            fastest: Fastest::new(now, MEMORY),
            srtt: None,
            rtt_var: Duration::ZERO,
            overuse_since: None,
        }
    }

    fn jitter_allowance(&self) -> Duration {
        (self.rtt_var * 2).min(MAX_JITTER_ALLOWANCE)
    }

    fn thresholds(&self, patience: Duration) -> (Duration, Duration, Duration) {
        let priority = Priority::from_duration(patience);
        let jitter = self.jitter_allowance();
        (priority.queue_warning() + jitter, priority.queue_limit() + jitter, priority.late_limit() + jitter * 2)
    }

    /// A proxy can drain the socket while the browser falls behind. Allow one round trip,
    /// one browser report and a bounded margin. TCP must drain queued bytes even after a cut.
    pub fn tcp_room(&self, now: Instant, written: u64, received: Option<Mark>, patience: Duration) -> bool {
        let (Some((at, bytes)), Some(rtt)) = (received, self.fastest.get()) else { return true };
        let rate = self.probe.as_ref().map_or(self.kbps, |probe| probe.kbps);
        let slack = Priority::from_duration(patience).flight_slack() + self.jitter_allowance();
        let budget = bytes_per_second(rate) as f64 * (rtt + REPORT + slack).as_secs_f64();
        now.saturating_duration_since(at) >= STALE || written.saturating_sub(bytes) <= budget as u64
    }

    /// Takes the connection's state and decides. The writer calls this after everything it sends and at least
    /// a few times a second.
    pub fn step(&mut self, reading: &Reading) -> Verdict {
        // A distant TCP relay can absorb the initial burst before the browser reports a queue.
        // Start it conservatively, then probe as usual. UDP has its own delivery feedback.
        if self.fastest.get().is_none()
            && reading.lost.is_none()
            && reading.round_trip.is_some_and(|rtt| rtt > LONG_RTT)
        {
            self.kbps = self.kbps.min(DISTANT_START);
        }
        if reading.lost.is_some() {
            self.srtt = reading.round_trip;
            if let Some(swing) = reading.swing {
                self.rtt_var = swing;
            }
            self.fastest.note(reading.now, reading.round_trip);
        } else {
            if let Some(sample) = reading.round_trip {
                let new_srtt = match self.srtt {
                    Some(prev) => (prev * 2 + sample) / 3,
                    None => sample,
                };
                if self.srtt.is_some() {
                    let late_cap = Priority::from_duration(reading.patience).late_limit() + MAX_JITTER_ALLOWANCE;
                    if self.fastest.get().is_none_or(|fastest| sample <= fastest + late_cap) {
                        let diff = sample.abs_diff(new_srtt).min(MAX_JITTER_ALLOWANCE);
                        self.rtt_var = (self.rtt_var * 3 + diff) / 4;
                    }
                }
                self.srtt = Some(new_srtt);
            }
            self.fastest.note(reading.now, self.srtt);
        }
        if reading.lost.is_some()
            && let Some(mark) = reading.received
        {
            let min_span = self.delivery_min_span(reading);
            trim_history(&mut self.deliveries, mark.0, min_span);
            if self.deliveries.back().is_none_or(|&(at, _)| mark.0.saturating_duration_since(at) >= DELIVERY_INTERVAL) {
                self.deliveries.push_back((mark.0, (mark.1, reading.lost_bytes)));
            }
        }
        if !reading.held_up.is_zero() && self.window.held_up.is_zero() {
            // Frames begin to wait: what the link takes is told from here on, not from a still screen before.
            self.window = Window::from(reading);
        }
        self.window.frames += reading.frames;
        self.window.coarse += reading.coarse;
        self.window.held_up += reading.held_up;
        if reading.ceiling != self.ceiling {
            // The client chose anew: what the link carries is found out afresh.
            (self.ceiling, self.resting_until, self.patience) = (reading.ceiling, reading.now, REST);
            if self.probe.as_ref().is_some_and(|probe| probe.kbps > reading.ceiling) {
                self.cancel_probe(reading);
            }
        }
        if self.kbps >= reading.ceiling {
            (self.kbps, self.limited) = (reading.ceiling, false);
        }
        let padding = match self.probe.take() {
            Some(probe) => self.continue_probe(probe, reading),
            None => {
                self.judge_window(reading);
                self.probe = self.begin_probe(reading);
                0
            }
        };
        let below = self.kbps < reading.ceiling;
        let probing = self.probe.is_some();
        Verdict {
            kbps: self.kbps,
            offer: self.probe.as_ref().map_or(self.kbps, |probe| probe.kbps),
            padding,
            probing,
            surplus: self
                .probe
                .as_ref()
                .map_or(0.0, |probe| probe.kbps as f64 / self.kbps as f64 - 1.0)
                .clamp(0.0, 1.0),
            held_back: self.limited && below,
            climbing: probing || (below && !self.limited && self.raised.is_none() && reading.now < self.resting_until),
        }
    }

    /// Half the rate, the most one short measurement may take away.
    fn halved(&self) -> u32 {
        (self.kbps / 2).max(LOWEST)
    }

    /// Minimum delivery sampling span: at least the uncongested base RTT (up to SHORTEST_WINDOW) so sub-RTT ACK clumps
    /// on high-RTT relay paths do not look like capacity drops, without blinding queue growth on short paths.
    fn delivery_min_span(&self, reading: &Reading) -> Duration {
        let base_rtt = self.fastest.get().or(self.srtt).or(reading.round_trip).unwrap_or_default();
        DELIVERY_SPAN.max(base_rtt.min(SHORTEST_WINDOW))
    }

    /// Delivery and loss over the same short UDP interval. An ACK drought or a
    /// gap in the samples is not a measurement of a new, lower capacity.
    fn recent_delivery(&self, reading: &Reading) -> Option<(f64, f64)> {
        let &(at, (bytes, lost)) = self.deliveries.front()?;
        let to = reading.received?;
        let span = to.0.checked_duration_since(at)?;
        let min_span = self.delivery_min_span(reading);
        let max_span = min_span.max(SHORTEST_MEASURE) * 2;
        if !(min_span..max_span).contains(&span) || reading.now.saturating_duration_since(to.0) >= min_span {
            return None;
        }
        let rate = kbps(to.1.saturating_sub(bytes), span);
        (rate >= LOWEST as f64).then(|| (rate, kbps(reading.lost_bytes.saturating_sub(lost), span)))
    }

    /// Once the window is over, or frames were held up for too long in it already, cuts the rate if it lagged.
    fn judge_window(&mut self, reading: &Reading) {
        let settling = reading.now < self.settled_at;
        if settling && reading.lost.is_none() {
            // TCP reports whole messages. Discard every sample while the probe drains.
            self.window = Window::from(reading);
            return;
        }
        let lasted = reading.now.duration_since(self.window.since);
        if lasted < DELIVERY_SPAN {
            return;
        }
        let (queue_warn, queue_limit, late_limit) = self.thresholds(reading.patience);
        let mut arrived = self.window.arrived.zip(reading.received).and_then(|(from, to)| delivered(from, to));
        let written = kbps(reading.written.saturating_sub(self.window.written), lasted);
        // Once the writer is blocked its send rate can fall to zero. Use the target
        // as demand in that case, still requiring a growing queue and a delivery sample.
        let backed_up = self.window.held_up > reading.patience;
        let target = self.kbps as f64;
        let demand = if backed_up { target } else { written.min(target) };
        let active = self.window.frames > 0 || backed_up;
        let fastest = self.fastest.get();
        let observed_rtt = self.srtt;
        let queued = |limit| active && reading.lost.is_some() && rose(observed_rtt, fastest, limit);
        let building = queued(queue_warn);
        if building {
            self.overuse_since.get_or_insert(reading.now);
        } else {
            self.overuse_since = None;
        }
        let jittery = self.rtt_var >= JITTERY_SWING;
        let overuse_confirmed =
            !jittery || self.overuse_since.is_some_and(|since| reading.now.duration_since(since) >= OVERUSE_CONFIRM);
        let busy = written >= USED * target;
        // A shallow queue drops excess packets without raising RTT. Require
        // both substantial new loss and a delivery deficit under load.
        let mut shedding = false;
        let mut falling = false;
        let delivery = self.recent_delivery(reading);
        if active && let Some((rate, dropped)) = delivery {
            shedding = dropped > (1.0 - USED) * target && rate < USED * target && rate + dropped >= USED * target;
            // After a cut, short ACK gaps can reflect the old queue draining.
            // Require fresh loss or a deficit over the whole window to cut again.
            if shedding || !settling || !self.limited {
                falling = overuse_confirmed && queued(queue_limit) && rate < demand * USED;
                if shedding || falling {
                    arrived = Some(rate);
                }
            }
        }
        let collapse =
            shedding || falling || (overuse_confirmed && building && arrived.is_some_and(|rate| rate < demand / 2.0));
        if !collapse {
            if lasted < SHORTEST_WINDOW {
                return;
            }
            // Do not let an insufficient first cut overrun a still busy queue for the
            // entire settling interval. Ignore old losses and sparse or stalled ACKs.
            if settling
                && !(overuse_confirmed
                    && building
                    && busy
                    && arrived.is_some_and(|rate| rate >= LOWEST as f64 && rate < demand * SHARE))
            {
                self.window = Window::from(reading);
                return;
            }
        }
        // A shared link can keep delivering almost the entire stream while the queue grows.
        // Below target, require a larger queue before acting on a small deficit.
        let contested = overuse_confirmed
            && ((busy && building) || queued(queue_limit))
            && arrived.is_some_and(|rate| rate < written);
        let congested = collapse || contested;
        // Train early on clean motion, or when a confirmed step towards a
        // previous rate still leaves most pictures short of bits.
        let coarse = self.window.coarse * 2 > self.window.frames;
        let trained = !building
            && !self.limited
            && self.window.frames > 0
            && observed_rtt.is_some_and(|rtt| rtt <= DELIVERY_SPAN)
            && ((coarse && self.before.is_some() && reading.lost.is_some())
                || (busy && delivery.is_some_and(|(rate, lost)| rate >= target * CARRIED && lost == 0.0)));
        if !backed_up && !congested && !trained && lasted < WINDOW {
            return;
        }
        let window = std::mem::replace(&mut self.window, Window::from(reading));
        // Let an underused UDP stream spend its last gain on pictures before filling
        // the link with padding again. Busy streams and recovery still train immediately.
        let trying = self.raised.is_some_and(|at| reading.now.duration_since(at) < TRIAL);
        let spare = trying && reading.lost.is_some() && self.before.is_none() && written > 0.0;
        self.growth = if busy { Some(STEP) } else { (coarse && !spare).then_some(QUALITY_STEP) };
        // Without frames the round trip says nothing about what the video does to the link.
        let late = window.frames > 0 && rose(observed_rtt, fastest, late_limit);
        let dropping = window.frames > 0 && reading.lost.is_some_and(|lost| lost > HEAVY_LOSS);
        if !backed_up && !late && !dropping && !congested {
            // Only retry early after a full window of useful delivery and a
            // clear RTT drop. The probe still has to prove the higher rate.
            if self.limited
                && !settling
                && !building
                && window.frames > 0
                && demand > 0.0
                && self.growth.is_some()
                && reading.lost.is_some()
                && rose(self.congested_rtt, observed_rtt, queue_warn)
                && arrived.is_some_and(|rate| rate >= demand * CARRIED)
            {
                self.resting_until = reading.now;
            }
            return;
        }
        // TCP writes measure backpressure. UDP can stop writing while earlier packets drain.
        // Trust the first usable delivery sample, but halve at most on an ACK drought or
        // a second cut while the previous one is still settling.
        let trust_udp = reading.lost.is_some()
            && (busy || backed_up || collapse)
            && (shedding || !(settling && self.limited))
            && (!jittery || shedding || lasted >= SHORTEST_WINDOW);
        let (link_rate, least) = match arrived {
            Some(rate) if trust_udp && rate >= LOWEST as f64 => (rate, LOWEST),
            // The browser may still be draining a proxy when tcp_room blocks every write.
            _ if backed_up && reading.lost.is_none() => {
                let fresh = reading
                    .received
                    .is_some_and(|(at, _)| reading.now.saturating_duration_since(at) < SHORTEST_MEASURE);
                (arrived.filter(|&rate| fresh && rate >= LOWEST as f64).unwrap_or(written), LOWEST)
            }
            _ => (arrived.unwrap_or(0.0), self.halved()),
        };
        // Leave headroom for competing traffic even when the measured window includes a burst.
        let was = self.kbps;
        let most = if contested { (was as f64 * SHARE) as u32 } else { was };
        self.kbps = ((SHARE * link_rate) as u32).clamp(least, most.max(least));
        self.limited = true;
        // A confirmed collapse below even the pre-probe rate cannot be explained by
        // a doubling probe alone. Retain the previous capacity for a stepped retry.
        let collapsed = (backed_up || congested) && self.kbps < was / 2;
        if collapsed && !trying && !settling {
            // An unsuccessful probe at the old rate says little about this much lower one.
            // Restart the backoff here. Further failed probes still double the delay.
            self.resting_until = reading.now;
            self.patience = RETRY;
        }
        let blamed_on_raise = !collapsed && trying;
        if reading.lost.is_some() {
            // The loss measurement still includes traffic at the old rate.
            if dropping || self.kbps < was {
                self.settled_at = reading.now + SETTLING;
            }
            // Only external congestion earns an early RTT-drop retry; a rejected raise must respect backoff.
            self.congested_rtt = if blamed_on_raise { None } else { self.congested_rtt.max(observed_rtt) };
        }
        // Remember the last sustainable rate across cuts, except for a raise the link rejected.
        if !blamed_on_raise {
            self.before = Some(self.before.unwrap_or(0).max(was));
        }
        self.rest(reading.now, RETRY, blamed_on_raise);
    }

    fn cancel_probe(&mut self, reading: &Reading) {
        if self.probe.take().is_some() {
            self.window = Window::from(reading); // ignore the interrupted probe's padding
        }
        self.growth = None;
    }

    /// Let repairs clear before probing. A fixed long pause after every gap can starve
    /// the encoder even when delivery keeps up. Preserve any congestion backoff.
    pub fn recovering(&mut self, reading: &Reading) {
        self.cancel_probe(reading);
        let pause = (2 * reading.round_trip.unwrap_or_default()).clamp(SHORTEST_WINDOW, WINDOW * 2);
        self.resting_until = self.resting_until.max(reading.now + pause);
    }

    /// A probe, if the video could do with more than a rate below the ceiling, the rate has rested, and the
    /// client's reports are fresh and show no queue building up already.
    fn begin_probe(&mut self, reading: &Reading) -> Option<Probe> {
        let growth = self.growth?;
        let arrived = reading.received.filter(|(at, _)| reading.now.saturating_duration_since(*at) < STALE)?;
        let (queue_warn, queue_limit, _) = self.thresholds(reading.patience);
        let observed_rtt = self.srtt;
        let queueing = rose(observed_rtt, self.fastest.get(), reading.probe_limit(queue_warn, queue_limit));
        if self.kbps >= reading.ceiling || reading.now < self.resting_until || queueing {
            return None;
        }
        self.growth = None;
        self.congested_rtt = None;
        self.window = Window::from(reading); // from here it shows what the probe does
        let mut factor = if self.before.is_none() { growth } else { STEP };
        // On constrained or jittery paths, probe gently unless stepping back up toward a previously proven rate.
        if self.before.is_none() && (self.limited || self.rtt_var >= JITTERY_SWING) {
            factor = factor.min(FLAKY_STEP);
        }
        // A doubled probe can build a full RTT of queue before the first ACK.
        // Limit the extra UDP traffic in flight to the queue warning budget.
        let rtt = observed_rtt.unwrap_or_default();
        if reading.lost.is_some() && rtt > queue_warn {
            factor = factor.min(1.0 + queue_warn.div_duration_f64(rtt));
        }
        let step = (self.kbps as f64 * factor) as u32;
        // Approach the previous rate in steps on both transports. A single jump
        // can queue seconds of TCP data before the first report arrives.
        self.before = self.before.filter(|&previous| previous > self.kbps);
        let target = self.before.map_or(step, |previous| step.min(previous));
        let length = if reading.lost.is_some() {
            (UDP_PROBE_TIME + 4 * rtt).min(UDP_PROBE_LIMIT)
        } else {
            (PROBE_TIME + 8 * rtt).min(PROBE_LIMIT)
        };
        Some(Probe {
            kbps: target.min(reading.ceiling),
            since: reading.now,
            length,
            written: reading.written,
            arrived,
            round_trip: observed_rtt,
            halfway: None,
            latest: arrived,
        })
    }

    /// Carries a probe on: says how much padding is due, or ends it and takes what it showed.
    fn continue_probe(&mut self, mut probe: Probe, reading: &Reading) -> usize {
        let elapsed = reading.now.duration_since(probe.since);
        let pace = bytes_per_second(probe.kbps) as f64; // bytes a second
        let due = (pace * elapsed.min(probe.length).as_secs_f64()) as u64;
        let sent = reading.written.saturating_sub(probe.written);
        let arrived = reading.received.unwrap_or(probe.latest);
        // With a queue building up along the way, or more under way than the way explains, the link is full and
        // going on would only add delay. So would going on once the padding holds frames up.
        let (queue_warn, queue_limit, _) = self.thresholds(reading.patience);
        let slack = reading.probe_limit(queue_warn, queue_limit);
        let observed_rtt = self.srtt;
        let (margin, burst) =
            if reading.lost.is_some() { (2 * REPORT + queue_limit, UDP_HEADROOM) } else { (REPORT + slack, 0) };
        let explained = (pace * (observed_rtt.unwrap_or_default() + margin).as_secs_f64()) as u64;
        let under_way = sent.saturating_sub(arrived.1.saturating_sub(probe.arrived.1));
        let full = rose(observed_rtt, probe.round_trip, slack) || under_way > explained + burst;
        let clear = !full && self.window.held_up <= reading.patience;
        if elapsed < probe.length && clear {
            if probe.halfway.is_none() && arrived.0 >= probe.since + probe.length / 2 {
                probe.halfway = Some(arrived);
            }
            probe.latest = arrived;
            self.probe = Some(probe);
            return due.saturating_sub(sent) as usize;
        }

        // A probe that ran its time is measured in its second half, one cut short in what there was of it.
        // Fall back to the full probe span if the second half ended before reaching SHORTEST_MEASURE.
        let arrival_rate = match probe.halfway {
            Some(halfway) if clear => delivered(halfway, arrived).or_else(|| delivered(probe.arrived, arrived)),
            _ => delivered(probe.arrived, arrived),
        };
        let kept_pace = clear && arrival_rate.is_some_and(|rate| rate >= CARRIED * probe.kbps as f64);
        // What arrived while the link was full is all it carries, even where that is less than the rate so
        // far, which a still screen may never have put to the test. One short measurement halves it at most.
        // Otherwise the rate does not go down.
        let least = if full { self.halved() } else { self.kbps };
        let shown = arrival_rate.map_or(self.kbps, |rate| ((SHARE * rate) as u32).clamp(least, probe.kbps));
        let reached = if kept_pace { probe.kbps } else { shown };
        let gained = reached as f64 >= self.kbps as f64 * GAIN;
        self.kbps = reached;
        self.limited = !kept_pace;
        self.window = Window::from(reading); // frames that waited behind padding are not judged
        // Reaching the previous rate tells us it fits. Fresh demand can justify a higher probe.
        self.before = self.before.filter(|&previous| reached < previous);
        if !kept_pace {
            self.settled_at = reading.now + SETTLING;
            // A capacity collapse can leave us several steps below a known rate. Retry the
            // first failed recovery sooner, retaining exponential backoff on repeated failures.
            let recovering = self.before.is_some_and(|prev| prev > probe.kbps);
            if recovering && self.patience == REST {
                self.patience = RETRY;
            }
            self.rest(reading.now, if recovering { RETRY } else { REST }, !gained);
        }
        if kept_pace {
            self.patience = REST;
        }
        if gained {
            self.raised = Some(reading.now);
        }
        0
    }

    /// Puts the next probe off: for the `usual` time, or for the patience that doubles with each such rest. A
    /// rest already under way is not cut short.
    fn rest(&mut self, now: Instant, usual: Duration, longer: bool) {
        self.resting_until = self.resting_until.max(now + if longer { self.patience } else { usual });
        if longer {
            self.patience = (self.patience * 2).min(REST_LIMIT);
        }
        self.raised = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUEUE_WARNING: Duration = Duration::from_millis(40);
    const QUEUE_LIMIT: Duration = QUEUE_WARNING.saturating_mul(2);

    const TICK: Duration = Duration::from_millis(5);
    const ROUND_TRIP: Duration = Duration::from_millis(20);

    const PATIENCE: Duration = Duration::from_millis(75);
    fn reading(now: Instant) -> Reading {
        Reading {
            now,
            written: 0,
            received: None,
            round_trip: Some(ROUND_TRIP),
            swing: None,
            lost: None,
            lost_bytes: 0,
            frames: 1,
            coarse: 0,
            held_up: Duration::ZERO,
            ceiling: HIGHEST,
            patience: PATIENCE,
        }
    }

    fn udp(now: Instant, bytes: u64) -> Reading {
        Reading { received: Some((now, bytes)), lost: Some(0.0), ..reading(now) }
    }

    fn measured(start: Instant) -> Controller {
        let mut c = Controller::new(start, HIGHEST, 0);
        c.step(&reading(start));
        c.window = Window::new(start, 0, Some((start, 0)));
        c
    }

    #[test]
    fn a_shallow_queue_can_drop_most_of_the_stream_without_raising_rtt() {
        for (lost, received, expected) in [
            (24_000, 16_000, 1360),
            (0, 16_000, START),
            (24_000, 0, START),
            (4_000, 36_000, START),
            (12_000, 5_000, START),
        ] {
            let start = Instant::now();
            let mut c = measured(start);
            c.step(&udp(start, 0));
            c.settled_at = start + SETTLING;
            c.limited = true;
            let result = c.step(&Reading { written: 40_000, lost_bytes: lost, ..udp(start + DELIVERY_SPAN, received) });
            assert_eq!(result.kbps, expected, "lost {lost}, received {received}");
        }
    }

    #[test]
    fn tcp_limits_unacknowledged_video_until_the_browser_catches_up() {
        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        let written = bytes_per_second(START);
        let room = |c: &Controller, report| c.tcp_room(now, written, report, PATIENCE);
        assert!(room(&c, None));
        c.step(&reading(now));
        assert!(!room(&c, Some((now, 1))));
        let allowed = written
            * (ROUND_TRIP + REPORT + Priority::from_duration(PATIENCE).flight_slack()).as_millis() as u64
            / 1000;
        assert!(room(&c, Some((now, written - allowed))));
        assert!(!room(&c, Some((now, written - allowed - 1))));
        assert!(room(&c, Some((now, written))));
        assert!(!room(&c, Some((now - STALE + TICK, 1))));
        assert!(room(&c, Some((now - STALE, 1))));
        assert!(room(&c, Some((now, written + 1))));
    }

    #[test]
    fn a_blocked_tcp_writer_can_still_measure_browser_delivery() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let blocked = |now, bytes| Reading {
            written: 140_000,
            received: Some((now, bytes)),
            frames: 0,
            held_up: PATIENCE,
            ..reading(now)
        };
        c.step(&blocked(start, 0));
        assert!(!c.tcp_room(start, 140_000, Some((start, 0)), PATIENCE));
        let delivered = 50_000;
        let result = c.step(&blocked(start + SHORTEST_WINDOW, delivered));
        assert_eq!(result.kbps, (SHARE * kbps(delivered, SHORTEST_WINDOW)) as u32);
    }

    #[test]
    fn a_tcp_retry_cannot_jump_back_to_the_old_ceiling() {
        let start = Instant::now();
        let at = start + WINDOW;
        let mut c = Controller::new(start, HIGHEST, 0);
        c.before = Some(HIGHEST);
        c.step(&Reading { received: Some((at, 0)), coarse: 1, ..reading(at) });
        assert_eq!(c.probe.unwrap().kbps, START * 2);
        assert_eq!(c.before, Some(HIGHEST));
    }

    #[test]
    fn only_clean_sustained_delivery_can_train_early() {
        for (rtt, delivered, lost, early) in [
            (ROUND_TRIP, 40_000, 0, true),
            (ROUND_TRIP, 20_000, 0, false),
            (ROUND_TRIP, 40_000, 1000, false),
            (DELIVERY_SPAN * 2, 40_000, 0, false),
        ] {
            let start = Instant::now();
            let mut c = Controller::new(start, HIGHEST, 0);
            let at = start + SHORTEST_WINDOW;
            c.step(&Reading { round_trip: Some(rtt), ..udp(at - DELIVERY_SPAN, 0) });
            let trained = c.step(&Reading {
                written: bytes_per_second(START) / 4,
                round_trip: Some(rtt),
                lost_bytes: lost,
                ..udp(at, delivered)
            });
            assert_eq!(trained.probing, early);
            assert_eq!(trained.kbps, START);
        }
    }

    #[test]
    fn a_recent_raise_defers_only_redundant_udp_probes() {
        let start = Instant::now();
        for (age, udp_path, recovering, busy, probe) in [
            (WINDOW, true, false, false, false),
            (WINDOW, true, false, true, true),
            (WINDOW, true, true, false, true),
            (WINDOW, false, false, false, true),
            (TRIAL, true, false, false, true),
        ] {
            let mut c = measured(start);
            c.raised = Some(start);
            c.before = recovering.then_some(HIGHEST);
            let at = start + age;
            let written = bytes_per_second(START) * age.as_millis() as u64 / 1000 / if busy { 1 } else { 2 };
            let result = c.step(&Reading {
                written,
                lost: udp_path.then_some(0.01),
                frames: 20,
                coarse: 20,
                ..udp(at, written)
            });
            assert_eq!(result.probing, probe);
            assert_eq!(result.kbps, START);
        }
    }

    #[test]
    fn a_clear_udp_window_after_an_rtt_drop_earns_one_probe() {
        let start = Instant::now();
        let now = start + WINDOW;
        let bytes = bytes_per_second(START) * 3 / 4;
        for (udp, rtt, delivered, probe) in [
            (true, ROUND_TRIP, bytes, true),
            (true, ROUND_TRIP, bytes / 2, false),
            (true, ROUND_TRIP + QUEUE_WARNING, bytes, false),
            (false, ROUND_TRIP, bytes, false),
        ] {
            let mut c = measured(start);
            c.limited = true;
            c.before = Some(HIGHEST);
            c.congested_rtt = Some(ROUND_TRIP + QUEUE_LIMIT);
            c.resting_until = start + REST;
            let sample = Reading {
                written: bytes,
                received: Some((now, delivered)),
                round_trip: Some(rtt),
                lost: udp.then_some(0.0),
                ..reading(now)
            };
            let verdict = c.step(&sample);
            assert_eq!(verdict.probing, probe);
            assert_eq!(verdict.kbps, START);
            if probe {
                assert_eq!(c.congested_rtt, None);
                assert_eq!(c.probe.unwrap().kbps, START * 2);
            }
        }
    }

    #[test]
    fn probes_account_for_unused_capacity_and_feedback_delay() {
        let start = Instant::now();
        let at = start + WINDOW;
        let busy = bytes_per_second(START);
        let warn = Priority::from_duration(PATIENCE).queue_warning();
        for (written, rtt, target) in [(1, ROUND_TRIP, 4800), (busy, ROUND_TRIP, 8000), (busy, warn * 2, 6000)] {
            let mut c = Controller::new(start, HIGHEST, 0);
            c.step(&Reading { written, coarse: 1, round_trip: Some(rtt), ..udp(at, written) });
            assert_eq!(c.probe.unwrap().kbps, target);
        }
    }

    #[test]
    fn only_a_confirmed_capacity_drop_interrupts_settling() {
        let start = Instant::now();
        let queued = ROUND_TRIP + QUEUE_LIMIT;
        for (rtt, is_udp, delivered, cut) in [
            (queued, true, 20_000, true),
            (ROUND_TRIP, true, 20_000, false),
            (queued, true, 50_000, false),
            (queued, false, 20_000, false),
        ] {
            let mut c = measured(start);
            c.settled_at = start + SETTLING;
            c.raised = Some(start);
            let at = start + SHORTEST_MEASURE;
            let verdict = c.step(&Reading {
                round_trip: Some(rtt),
                lost: is_udp.then_some(0.0),
                written: 100_000,
                ..udp(at, delivered)
            });
            assert_eq!(verdict.kbps < START, cut);
            if cut {
                assert_eq!(c.before, Some(START));
                assert_eq!(c.resting_until, at + RETRY);
            }
            if !is_udp {
                assert_eq!(c.window.since, at, "TCP drops even a short sample while settling");
            }
        }
    }

    #[test]
    fn a_below_target_stream_can_overrun_a_smaller_uplink() {
        let start = Instant::now();
        let sent = bytes_per_second(START / 2) * DELIVERY_SPAN.as_millis() as u64 / 1000;
        let warn = Priority::from_duration(PATIENCE).queue_warning();
        let limit = Priority::from_duration(PATIENCE).queue_limit();
        for (queue, delivered, expected) in [
            (warn, sent * 3 / 5, START),
            (limit, sent * 3 / 5, START),
            (limit + TICK, sent, START),
            (limit + TICK, sent * 3 / 5, 1020),
        ] {
            let mut c = measured(start);
            c.step(&udp(start, 0));
            let result = c.step(&Reading {
                written: sent,
                round_trip: Some(ROUND_TRIP + queue),
                ..udp(start + DELIVERY_SPAN, delivered)
            });
            assert_eq!(result.kbps, expected);
        }
    }

    #[test]
    fn recent_delivery_detects_a_drop_hidden_by_earlier_fast_frames() {
        let start = Instant::now();
        let queued = ROUND_TRIP + QUEUE_LIMIT;
        for (rtt, draining, expected) in [(ROUND_TRIP, false, START), (queued, false, 850), (queued, true, START)] {
            let mut c = measured(start);
            if draining {
                c.limited = true;
                c.settled_at = start + SETTLING;
            }
            c.rest(start, REST, true);
            for i in 1..=10 {
                let bytes = i * 20_000;
                c.step(&Reading { written: bytes, ..udp(start + DELIVERY_INTERVAL * i as u32, bytes) });
            }
            let now = start + DELIVERY_INTERVAL * 12;
            let v = c.step(&Reading { round_trip: Some(rtt), written: 240_000, ..udp(now, 210_000) });
            assert_eq!(v.kbps, expected);
            assert_eq!(c.resting_until, if expected < START { now + RETRY } else { start + REST });
            assert!(c.deliveries.len() <= 3);
        }
    }

    #[test]
    fn udp_ack_gap_after_a_cut_does_not_pin_the_encoder_to_the_floor() {
        let start = Instant::now();
        for delivered in [None, Some(0), Some(16), Some(16_000)] {
            let mut c = Controller::new(start, HIGHEST, 0);
            c.step(&reading(start));
            let blocked = |now, received| Reading {
                round_trip: Some(ROUND_TRIP + QUEUE_LIMIT),
                lost: Some(0.0),
                held_up: SHORTEST_WINDOW,
                received,
                ..reading(now)
            };
            c.step(&blocked(start, Some((start, 0))));
            let cut = start + SHORTEST_WINDOW;
            let sample = blocked(cut, Some((cut, 50_000)));
            let first = c.step(&sample).kbps;
            assert_eq!(first, (SHARE * kbps(50_000, SHORTEST_WINDOW)) as u32);
            c.step(&sample); // the next blocked write starts a fresh measurement
            let at = cut + SHORTEST_WINDOW;
            let next = c.step(&blocked(at, delivered.map(|bytes| (at, 50_000 + bytes)))).kbps;
            assert_eq!(next, if delivered.is_some() { first / 2 } else { first }, "{delivered:?}");
        }
    }

    #[test]
    fn a_blocked_udp_sender_can_detect_a_collapse_without_a_new_frame() {
        let start = Instant::now();
        let at = start + SHORTEST_MEASURE;
        for (rtt, expected) in [(ROUND_TRIP, START), (ROUND_TRIP + QUEUE_LIMIT, 850)] {
            let mut c = Controller::new(start, HIGHEST, 0);
            c.step(&reading(start));
            c.settled_at = start + SETTLING;
            let blocked =
                |now, bytes, held_up| Reading { frames: 0, held_up, round_trip: Some(rtt), ..udp(now, bytes) };
            c.step(&blocked(start, 0, TICK));
            let delivered = bytes_per_second(1000) * SHORTEST_MEASURE.as_millis() as u64 / 1000;
            assert_eq!(c.step(&blocked(at, delivered, PATIENCE)).kbps, expected);
        }
    }

    #[test]
    fn a_recovered_udp_rate_allows_fresh_demand_to_probe_higher() {
        let start = Instant::now();
        let previous = 4700;
        for (delivered, demand) in [(previous, true), (previous, false), (START, true)] {
            let mut c = Controller::new(start, HIGHEST, 0);
            c.before = Some(previous);
            let at = start + WINDOW;
            let sample = |now, bytes, coarse| Reading { lost: Some(0.02), coarse, ..udp(now, bytes) };
            c.step(&sample(at, 0, 1));
            let probe = c.probe.as_ref().unwrap();
            assert_eq!(probe.kbps, previous);
            let end = at + probe.length;
            let bytes = |rate| (bytes_per_second(rate) as f64 * probe.length.as_secs_f64()) as u64;
            let (sent, arrived) = (bytes(previous), bytes(delivered));
            let verdict = c.step(&Reading { written: sent, ..sample(end, arrived, 1) });
            assert_eq!(verdict.kbps, delivered);
            let next = c.step(&Reading { written: sent, ..sample(end + WINDOW, arrived, demand as u32) });
            assert_eq!(next.probing, demand && delivered == previous);
            if delivered != previous {
                assert!(c.resting_until >= end + REST);
            }
        }
    }

    #[test]
    fn lowering_the_ceiling_below_a_probe_stops_its_padding() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let at = start + WINDOW;
        let busy = |now| Reading { received: Some((now, 0)), coarse: 1, ..reading(now) };
        assert!(c.step(&busy(at)).probing);
        let verdict = c.step(&Reading { ceiling: START + 1, ..busy(at + TICK) });
        assert_eq!((verdict.kbps, verdict.probing, verdict.padding), (START, false, 0));
        assert_eq!(c.window.since, at + TICK);
    }

    #[test]
    fn isolated_loss_on_a_quiet_desktop_cannot_collapse_the_rate() {
        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        c.window = Window::new(now, 0, Some((now, 0)));
        let end = now + WINDOW;
        let result = c.step(&Reading { written: 10_000, lost: Some(0.2), ..udp(end, 8_000) });
        assert_eq!(result.kbps, START / 2);
    }

    #[test]
    fn early_udp_cut_needs_both_queue_and_delivery_deficit() {
        let now = Instant::now();
        let growing = ROUND_TRIP + QUEUE_WARNING + TICK;
        for (rtt, written, delivered, cut) in [
            (ROUND_TRIP, 100_000, 20_000, false),
            (growing, 100_000, 100_000, false),
            (growing, 100_000, 95_000, true),
            (growing, 20_000, 19_000, false),
            (ROUND_TRIP + QUEUE_LIMIT + TICK, 20_000, 19_000, true),
            (ROUND_TRIP + QUEUE_LIMIT + TICK, 20_000, 20_000, false),
            (ROUND_TRIP * 6, 100_000, 20_000, true),
        ] {
            let mut c = measured(now);
            let at = now + SHORTEST_WINDOW;
            c.step(&Reading { round_trip: Some(rtt), written, ..udp(at, delivered) });
            assert_eq!(c.kbps < START, cut);
        }
    }

    /// A session on a made-up link that carries `capacity` kbit/s, with a client that reports ten times a
    /// second. A link that `queues` takes everything at once and delivers it late, as a path with a large
    /// buffer or a relay does; otherwise the writer has to wait, as it does when the kernel holds data back.
    struct Session {
        controller: Controller,
        now: Instant,
        capacity: u32,
        queues: bool,
        report: Option<Mark>,
        ceiling: u32,
        /// Whether the screen moves, producing a frame of the allowed size 50 times a second.
        moving: bool,
        round_trip: Duration,
        written: u64,
        delivered: f64,
        /// A frame the capture has made and cannot hand over yet. Meanwhile it makes no other.
        made: Option<u64>,
        /// The frame waiting to be written and the one being written, as bytes left.
        waiting: Option<u64>,
        writing: Option<u64>,
        kbps: u32,
        held_back: bool,
        padding: u64,
        /// How often the rate went down.
        cuts: u32,
        /// The longest that anything queued along the way.
        worst_delay: Duration,
    }

    impl Session {
        fn new(capacity: u32) -> Self {
            let now = Instant::now();
            Self {
                controller: Controller::new(now, HIGHEST, 0),
                now,
                capacity,
                queues: false,
                report: None,
                ceiling: HIGHEST,
                moving: true,
                round_trip: ROUND_TRIP,
                written: 0,
                delivered: 0.0,
                made: None,
                waiting: None,
                writing: None,
                kbps: start(HIGHEST),
                held_back: false,
                padding: 0,
                cuts: 0,
                worst_delay: Duration::ZERO,
            }
        }

        fn run(&mut self, time: Duration) {
            for tick in 0..(time.as_millis() / TICK.as_millis()) {
                self.now += TICK;
                let per_tick = bytes_per_second(self.capacity) as f64 * TICK.as_secs_f64();
                self.delivered = (self.delivered + per_tick).min(self.written as f64);
                let outstanding = self.written - self.delivered as u64;
                // The kernel takes what a round trip carries and a little more, a queueing path anything.
                let in_flight = (bytes_per_second(self.capacity) as f64 * ROUND_TRIP.as_secs_f64()) as u64 + 16 * 1024;
                let mut room = if self.queues { u64::MAX } else { in_flight.saturating_sub(outstanding) };
                if tick % 20 == 0 {
                    self.report = Some((self.now, self.delivered as u64));
                }
                if self.moving && tick % 4 == 0 && self.made.is_none() {
                    self.made = Some(bytes_per_second(self.kbps) / 50);
                }
                self.waiting = self.waiting.take().or_else(|| self.made.take());
                let held_up = if self.made.is_some() { TICK } else { Duration::ZERO };
                self.writing = self.writing.take().or_else(|| self.waiting.take());
                let mut frames = 0;
                if let Some(left) = self.writing.take() {
                    let wrote = left.min(room);
                    (self.written, room) = (self.written + wrote, room - wrote);
                    if wrote == left {
                        frames = 1;
                    } else {
                        self.writing = Some(left - wrote);
                    }
                }
                let queued = Duration::from_secs_f64(outstanding as f64 / (bytes_per_second(self.capacity) as f64));
                let delay = if self.queues { queued } else { Duration::ZERO };
                self.worst_delay = self.worst_delay.max(delay);
                let verdict = self.controller.step(&Reading {
                    written: self.written,
                    received: self.report,
                    round_trip: Some(self.round_trip + delay),
                    frames,
                    held_up,
                    ceiling: self.ceiling,
                    ..reading(self.now)
                });
                let padding = (verdict.padding as u64).min(room);
                self.written += padding;
                self.padding += padding;
                self.cuts += (verdict.kbps < self.kbps) as u32;
                (self.kbps, self.held_back) = (verdict.kbps, verdict.held_back);
            }
        }
    }

    const fn seconds(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn spare_capacity_does_not_suspend_picture_adaptation() {
        let now = Instant::now();
        let mut controller = Controller::new(now, HIGHEST, 0);
        assert!(controller.step(&reading(now)).climbing);
        let at = now + WINDOW;
        let settled = Reading { received: Some((at, 0)), ..reading(at) };
        assert!(!controller.step(&settled).climbing);
        let at = at + WINDOW;
        let probe = controller.step(&Reading { received: Some((at, 0)), coarse: 2, ..reading(at) });
        assert!(probe.climbing && probe.probing);
    }

    #[test]
    fn recovery_stops_padding_until_fresh_demand() {
        let start = Instant::now();
        let mut controller = Controller::new(start, HIGHEST, 0);
        let busy = |now| Reading { lost: Some(0.02), coarse: 1, ..udp(now, 0) };
        let at = start + WINDOW;
        assert!(controller.step(&busy(at)).probing);
        controller.recovering(&busy(at));
        let repair = controller.step(&busy(at + SHORTEST_WINDOW));
        assert!(!repair.probing);
        assert_eq!(repair.padding, 0);
        assert_eq!(repair.surplus, 0.0);
        assert!(controller.step(&busy(at + WINDOW)).probing);
    }

    #[test]
    fn recovery_respects_round_trips_and_existing_backoff() {
        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        let at = now + WINDOW;
        for (rtt, pause) in [(ROUND_TRIP, SHORTEST_WINDOW), (WINDOW / 2, WINDOW), (REST, WINDOW * 2)] {
            c.recovering(&Reading { round_trip: Some(rtt), ..reading(at) });
            assert_eq!(c.resting_until, at + pause);
        }
        c.rest(at, RETRY, false);
        c.recovering(&reading(at));
        assert_eq!(c.resting_until, at + RETRY);
    }

    #[test]
    fn blamed_raise_clears_congested_rtt_and_keeps_backoff() {
        let start = Instant::now();
        let mut c = measured(start);
        c.raised = Some(start);
        let at = start + WINDOW;
        let busy_bytes = bytes_per_second(START) * WINDOW.as_millis() as u64 / 1000;
        let cut = c.step(&Reading {
            written: busy_bytes,
            round_trip: Some(ROUND_TRIP + QUEUE_LIMIT + TICK),
            coarse: 1,
            ..udp(at, busy_bytes * 4 / 5)
        });
        assert!(cut.kbps < START && cut.kbps >= START / 2);
        assert_eq!(c.congested_rtt, None);
        let rested_until = c.resting_until;
        assert!(rested_until >= at + REST);
        c.window = Window::new(at, busy_bytes, Some((at, busy_bytes * 4 / 5)));
        let later = at + WINDOW;
        c.step(&Reading {
            written: busy_bytes * 2,
            round_trip: Some(ROUND_TRIP),
            coarse: 1,
            ..udp(later, busy_bytes * 4 / 5 + busy_bytes)
        });
        assert_eq!(c.resting_until, rested_until);
    }

    #[test]
    fn transient_wifi_blip_does_not_collapse_sparse_or_busy_rate() {
        let start = Instant::now();
        let mut c = measured(start);
        let at = start + SHORTEST_WINDOW;
        let sparse_written = bytes_per_second(640) * SHORTEST_WINDOW.as_millis() as u64 / 1000;
        let sparse_delivered = bytes_per_second(608) * SHORTEST_WINDOW.as_millis() as u64 / 1000;
        let sparse = c.step(&Reading {
            written: sparse_written,
            round_trip: Some(ROUND_TRIP + QUEUE_LIMIT + TICK),
            ..udp(at, sparse_delivered)
        });
        assert_eq!(sparse.kbps, START / 2);

        let start = Instant::now();
        let mut c = measured(start);
        c.step(&udp(start, 0));
        let busy_written = bytes_per_second(START) * DELIVERY_SPAN.as_millis() as u64 / 1000;
        let dip_delivered = bytes_per_second(START / 3) * DELIVERY_SPAN.as_millis() as u64 / 1000;
        let dip = c.step(&Reading {
            written: busy_written,
            round_trip: Some(ROUND_TRIP + QUEUE_WARNING + TICK),
            ..udp(start + DELIVERY_SPAN, dip_delivered)
        });
        assert_eq!(dip.kbps, START);
    }

    #[test]
    fn clean_probe_uses_closing_delivery_and_full_span_fallback() {
        let start = Instant::now();
        let mut c = measured(start);
        let at = start + WINDOW;
        let busy = |now, bytes| Reading { written: bytes, coarse: 1, ..udp(now, bytes) };
        let base_bytes = bytes_per_second(START);
        let start_verdict = c.step(&busy(at, base_bytes));
        assert!(start_verdict.probing);
        assert_eq!(start_verdict.offer, START * 2);
        let length = c.probe.as_ref().unwrap().length;
        // Halfway arrives late enough that (length - halfway) < SHORTEST_MEASURE, and the final
        // bytes arrive on the closing tick itself.
        let late_half = at + length - SHORTEST_MEASURE / 2;
        let half_bytes = base_bytes + (bytes_per_second(START * 2) as f64 * (late_half - at).as_secs_f64()) as u64;
        assert!(c.step(&busy(late_half, half_bytes)).probing);
        let total_bytes = base_bytes + (bytes_per_second(START * 2) as f64 * length.as_secs_f64()) as u64;
        let done = c.step(&busy(at + length, total_bytes));
        assert!(!done.probing);
        assert_eq!(done.kbps, START * 2);
        assert_eq!(done.offer, START * 2);
    }

    #[test]
    fn a_fast_link_is_given_the_ceiling_within_seconds() {
        let mut session = Session::new(100_000);
        session.run(seconds(6));
        assert_eq!(session.kbps, HIGHEST);
        assert!(!session.held_back);
        assert_eq!(session.cuts, 0);
        let spent = session.padding;
        session.run(seconds(60));
        assert_eq!(session.padding, spent, "nothing is probed once the ceiling is reached");
    }

    #[test]
    fn a_slow_link_gets_a_little_less_than_it_carries_and_is_left_alone() {
        let mut session = Session::new(2000);
        session.run(seconds(5));
        assert!((1400..=1900).contains(&session.kbps), "settled at {}", session.kbps);
        assert!(session.held_back);
        let (cuts, spent) = (session.cuts, session.padding);
        session.run(seconds(600));
        assert!((1400..=1900).contains(&session.kbps), "stayed at {}", session.kbps);
        assert_eq!(session.cuts, cuts, "the rate does not see-saw");
        // Ten minutes at this rate are about 130 MB of video.
        assert!(session.padding - spent < 2_000_000, "probing cost {} bytes", session.padding - spent);
    }

    #[test]
    fn the_rate_follows_the_link_down_and_up_again() {
        let mut session = Session::new(100_000);
        session.run(seconds(8));
        session.capacity = 2000;
        session.run(seconds(3));
        assert!((1000..=1900).contains(&session.kbps), "after the link slowed: {}", session.kbps);
        session.run(seconds(20));
        session.capacity = 100_000;
        session.run(seconds(30));
        assert_eq!(session.kbps, HIGHEST, "after the link recovered");
    }

    #[test]
    fn a_screen_that_needs_no_more_is_not_probed_for_more() {
        let mut session = Session::new(2000);
        session.run(seconds(5));
        let (rate, spent) = (session.kbps, session.padding);
        (session.moving, session.capacity) = (false, 100_000);
        session.run(seconds(120));
        assert_eq!((session.kbps, session.padding), (rate, spent), "a still screen is left alone");
        session.moving = true;
        session.run(seconds(12));
        assert_eq!(session.kbps, HIGHEST, "and gets what the link carries once it moves");
    }

    #[test]
    fn coarse_frames_ask_for_more_even_where_the_rate_is_not_used() {
        let now = Instant::now();
        let mut controller = Controller::new(now, HIGHEST, 0);
        let mut probed = false;
        for tick in 0..600 {
            let at = now + tick * TICK;
            let verdict = controller.step(&Reading { received: Some((at, 0)), coarse: 1, ..reading(at) });
            probed |= verdict.probing;
        }
        assert!(probed, "an encoder that cannot make do with its rate gets the link probed");
    }

    #[test]
    fn a_link_that_queues_is_not_overrun() {
        let mut session = Session::new(3000);
        session.queues = true;
        session.run(seconds(60));
        assert!((1500..=2900).contains(&session.kbps), "settled at {}", session.kbps);
        assert!(session.worst_delay < seconds(1), "queued for {:?}", session.worst_delay);
        session.capacity = 100_000;
        session.run(seconds(70));
        assert_eq!(session.kbps, HIGHEST);
    }

    #[test]
    fn a_client_that_reports_nothing_keeps_its_rate() {
        let now = Instant::now();
        let mut controller = Controller::new(now, HIGHEST, 0);
        for tick in 0..2000 {
            let verdict = controller.step(&Reading { round_trip: None, ..reading(now + tick * TICK) });
            assert_eq!((verdict.kbps, verdict.padding), (start(HIGHEST), 0));
        }
    }

    #[test]
    fn a_link_that_drops_what_it_does_not_carry_is_held_to_what_arrives() {
        // 4000 kbit/s are sent, half of it gets lost, and nothing is held up or late.
        let (start, mut controller) = (Instant::now(), Controller::new(Instant::now(), HIGHEST, 0));
        let mut kbps = 0;
        for tick in 1..=600u64 {
            let (now, written) = (start + TICK * tick as u32, tick * 2500);
            let verdict = controller.step(&Reading {
                written,
                received: Some((now, written / 2)),
                lost: Some(0.5),
                ..reading(now)
            });
            kbps = verdict.kbps;
        }
        assert!((1500..=1800).contains(&kbps), "left at {kbps}");
    }

    #[test]
    fn only_a_distant_tcp_start_is_limited() {
        let now = Instant::now();
        for (lost, first, expected) in
            [(None, LONG_RTT, START), (Some(0.0), WINDOW, START), (None, WINDOW, DISTANT_START)]
        {
            let mut c = Controller::new(now, HIGHEST, 0);
            let verdict = c.step(&Reading { lost, round_trip: Some(first), ..reading(now) });
            assert_eq!(verdict.kbps, expected);
            assert!(!verdict.held_back);
        }
    }

    #[test]
    fn a_long_round_trip_is_not_lag() {
        let mut session = Session::new(100_000);
        session.round_trip = Duration::from_millis(600);
        session.run(seconds(20));
        assert_eq!(session.kbps, HIGHEST);
    }

    #[test]
    fn the_ceiling_is_kept_and_followed() {
        let mut session = Session::new(100_000);
        session.ceiling = 2000;
        session.run(seconds(3));
        assert_eq!(session.kbps, 2000);
        session.ceiling = 10_000;
        session.run(seconds(6));
        assert_eq!(session.kbps, 10_000);
        session.ceiling = 1000;
        session.run(TICK);
        assert_eq!(session.kbps, 1000);
    }

    #[test]
    fn the_shortest_round_trip_is_forgotten_after_a_while() {
        let start = Instant::now();
        let mut fastest = Fastest::new(start, MEMORY);
        fastest.note(start, Some(Duration::from_millis(20)));
        let mut idle = fastest;
        idle.note(start + 2 * MEMORY, Some(Duration::from_millis(300)));
        assert_eq!(idle.get(), Some(Duration::from_millis(300)), "a route can change while idle");
        fastest.note(start + MEMORY, Some(Duration::from_millis(300)));
        assert_eq!(fastest.get(), Some(Duration::from_millis(20)));
        fastest.note(start + 2 * MEMORY, Some(Duration::from_millis(300)));
        assert_eq!(fastest.get(), Some(Duration::from_millis(300)));
    }

    /// Runs a settled session on a still screen, then gives it one frame of `milliseconds` of its rate with
    /// motion behind it. Says the rate before and two seconds after.
    fn after_a_large_frame(milliseconds: u64) -> (u32, u32) {
        let mut session = Session::new(10_000);
        session.run(seconds(40));
        let settled = session.kbps;
        session.moving = false;
        session.run(Duration::from_millis(600));
        (session.made, session.moving) = (Some(bytes_per_second(session.kbps) * milliseconds / 1000), true);
        session.run(seconds(2));
        (settled, session.kbps)
    }

    #[test]
    fn a_large_frame_after_a_still_screen_is_not_lag() {
        let (settled, after) = after_a_large_frame(50);
        assert_eq!(after, settled, "a frame of half the patience holds nothing up for long");
        // A fifth of a second holds up what is behind it for longer than the client's patience, which counts
        // as lag: but the link is measured from then on, and is found to carry what it did.
        let (settled, after) = after_a_large_frame(200);
        assert!(after * 10 >= settled * 8, "little lost: {settled} to {after}");
    }

    #[test]
    fn a_link_that_lagged_for_a_moment_is_soon_given_its_rate_back() {
        let mut session = Session::new(25_000);
        session.run(seconds(40));
        let settled = session.kbps;
        session.capacity = 3000;
        session.run(seconds(2));
        assert!(session.kbps < 3000, "followed the link down to {}", session.kbps);
        session.capacity = 25_000;
        session.run(seconds(6));
        assert!(session.kbps * 10 >= settled * 9, "{} of {settled} after six seconds", session.kbps);
    }

    #[test]
    fn derp_jitter_and_outlier_spikes_do_not_collapse_or_seesaw_bitrate() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let mut written = 0_u64;
        let mut received = 0_u64;
        let rate_kbps = 7000_u32;
        // Simulate 15 seconds over a jittery Tailscale DERP path: 50 ms min RTT, ~45 ms swing,
        // SRTT hovering 85-165 ms with occasional 450 ms spikes, and 6000 kbps steady delivery.
        let mut min_kbps = u32::MAX;
        for step in 0..750_u64 {
            let now = start + Duration::from_millis(step * 20);
            let chunk = bytes_per_second(6000) / 50;
            written += chunk;
            // Periodic 60 ms ACK clump followed by catch-up, plus normal jitter.
            if step % 3 != 1 {
                received = written;
            }
            let rtt_ms = if step == 0 {
                50
            } else if step % 97 == 0 {
                450
            } else {
                95 + ((step * 17) % 70)
            };
            let verdict = c.step(&Reading {
                now,
                written,
                received: Some((now, received)),
                round_trip: Some(Duration::from_millis(rtt_ms)),
                swing: Some(Duration::from_millis(45)),
                lost: Some(0.0),
                lost_bytes: 0,
                frames: 1,
                coarse: u32::from(c.kbps < rate_kbps),
                held_up: Duration::ZERO,
                ceiling: HIGHEST,
                patience: Duration::from_millis(100),
            });
            if step > 100 {
                min_kbps = min_kbps.min(verdict.kbps);
            }
        }
        assert!(min_kbps >= 4000, "jitter collapsed bitrate to {min_kbps}");
    }

    #[test]
    fn priority_levels_differentiate_thresholds_and_tcp_room() {
        let levels = [25, 50, 100, 200, 400];
        let priorities: Vec<_> = levels.into_iter().map(Priority::from_patience).collect();
        for pair in priorities.windows(2) {
            assert!(pair[0].queue_warning() < pair[1].queue_warning());
            assert!(pair[0].flight_slack() < pair[1].flight_slack());
            assert!(pair[0].qp_offset() > pair[1].qp_offset());
        }
        assert_eq!(Priority::from_patience(0), Priority::Balanced);
        assert!(!Priority::QualityFirst.allow_auto_size());
        assert!(Priority::Quality.prefer_fps_drop());
        assert_eq!(Priority::ResponseFirst.auto_chroma_mode(), AutoChroma::Off);
        assert_eq!(Priority::QualityFirst.auto_chroma_mode(), AutoChroma::AlwaysFull);

        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        c.step(&reading(now));
        let unacked = bytes_per_second(START) * 140 / 1000; // 140 ms in flight (20 ms RTT + 50 ms report + 70 ms excess)
        assert!(!c.tcp_room(now, unacked, Some((now, 0)), Duration::from_millis(25)));
        assert!(c.tcp_room(now, unacked, Some((now, 0)), Duration::from_millis(400)));
    }

    #[test]
    fn flaky_or_limited_probes_use_gentle_step() {
        let start = Instant::now();
        let at = start + WINDOW;
        let busy = bytes_per_second(START);
        // Clean unconstrained path probes at 2.0x.
        let mut clean = Controller::new(start, HIGHEST, 0);
        clean.step(&Reading { written: busy, coarse: 1, ..udp(at, busy) });
        assert_eq!(clean.probe.unwrap().kbps, START * 2);

        // Constrained (limited) or jittery path without a prior rate probes gently at 1.35x.
        let mut limited = Controller::new(start, HIGHEST, 0);
        limited.limited = true;
        limited.step(&Reading { written: busy, coarse: 1, ..udp(at, busy) });
        assert_eq!(limited.probe.unwrap().kbps, (START as f64 * FLAKY_STEP) as u32);

        let mut jittery = Controller::new(start, HIGHEST, 0);
        jittery.step(&Reading { written: busy, coarse: 1, swing: Some(JITTERY_SWING), ..udp(at, busy) });
        assert_eq!(jittery.probe.unwrap().kbps, (START as f64 * FLAKY_STEP) as u32);

        assert_eq!([25, 50, 100, 200, 400].map(|p| Priority::from_patience(p).still_quality()), [20, 18, 16, 14, 12]);
    }
}
