//! Adapt bitrate to measured delivery and delay gradient.
//! Uses QUIC acknowledgements on UDP and browser byte counts on TCP.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const BYTES_PER_KBIT: u64 = 1000 / 8;

pub fn bytes_per_second(kbps: u32) -> u64 {
    u64::from(kbps) * BYTES_PER_KBIT
}

pub fn kbps(bytes: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 { 0.0 } else { bytes as f64 / BYTES_PER_KBIT as f64 / secs }
}

pub const LOWEST: u32 = 500;
pub const HIGHEST: u32 = 80_000;
pub const DEFAULT_PATIENCE: u32 = 100;
const START: u32 = 4_000;
const DISTANT_START: u32 = START / 2;
const LONG_RTT: Duration = Duration::from_millis(150);
const LAN_RTT: Duration = Duration::from_millis(15);

const SHARE: f64 = 0.85;
const USED: f64 = 0.70;
const CARRIED: f64 = 0.90;
const HEAVY_LOSS: f64 = 0.10;
const SHALLOW_LOSS: f64 = 0.25;
/// `Reading::lost` tells of a burst for as long as this.
const LOSS_TOLD: Duration = Duration::from_secs(2);

const BASE_MEMORY: Duration = Duration::from_secs(15);
const REBASE_AFTER: Duration = Duration::from_millis(1500);
const REBASE_DELTA: Duration = Duration::from_millis(20);
const STANDING_WINDOW: Duration = Duration::from_millis(100);
const MAX_JITTER: Duration = Duration::from_millis(100);
const JITTERY_SWING: Duration = Duration::from_millis(8);
const OVERUSE_CONFIRM: Duration = Duration::from_millis(100);
const TREND_SAMPLES: usize = 16;
const TREND_OVERUSE: f64 = 0.04;

const STARTUP_MIN_SPAN: Duration = Duration::from_millis(100);
const CRUISE_STEP_SPAN: Duration = Duration::from_millis(500);
const DELIVERY_MAX_SPAN: Duration = Duration::from_millis(1500);
const DRAIN_MIN: Duration = Duration::from_millis(250);
const REST_INITIAL: Duration = Duration::from_secs(2);
const REST_LIMIT: Duration = Duration::from_secs(30);
const REPORT_INTERVAL: Duration = Duration::from_millis(50);
const STALE_FEEDBACK: Duration = Duration::from_millis(500);
const SHORTEST_MEASURE: Duration = Duration::from_millis(80);

/// Datagrams leave at least this many times as fast as the rate, so that a frame does not take until the next.
const PACE: u32 = 2;
/// What has to get through cleanly before they may leave faster, and at how much loss they no longer do.
const PACE_PROOF: u64 = 32 * 1024;
const PACE_LOSS: f64 = 0.01;

/// Allow a burst between UDP acknowledgements, on a slow link no more than it carries in a tenth of a second.
fn udp_headroom(kbps: u32) -> u64 {
    (bytes_per_second(kbps) / 10).min(32 * 1024)
}

pub fn start(ceiling: u32) -> u32 {
    START.min(ceiling)
}

pub type Mark = (Instant, u64);

pub fn trim_history<T>(history: &mut VecDeque<(Instant, T)>, now: Instant, span: Duration) {
    while history.get(1).is_some_and(|&(at, _)| now.saturating_duration_since(at) >= span) {
        history.pop_front();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    ResponseFirst,
    Response,
    Balanced,
    Quality,
    QualityFirst,
}

impl Priority {
    const THRESHOLDS: [(u64, u64, u64); 5] =
        [(25, 150, 25), (35, 200, 45), (45, 250, 75), (80, 350, 140), (130, 500, 220)];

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
        Duration::from_millis(Self::THRESHOLDS[self as usize].0)
    }

    pub fn queue_limit(self) -> Duration {
        self.queue_warning() * 2
    }

    pub fn late_limit(self) -> Duration {
        Duration::from_millis(Self::THRESHOLDS[self as usize].1)
    }

    pub fn flight_slack(self) -> Duration {
        Duration::from_millis(Self::THRESHOLDS[self as usize].2)
    }
}

pub struct Reading {
    pub now: Instant,
    pub written: u64,
    pub received: Option<Mark>,
    pub round_trip: Option<Duration>,
    pub swing: Option<Duration>,
    pub lost: Option<f64>,
    pub lost_bytes: u64,
    pub frames: u32,
    pub coarse: u32,
    pub held_up: Duration,
    pub ceiling: u32,
    pub patience: Duration,
}

pub struct Verdict {
    pub kbps: u32,
    /// How fast datagrams may leave, in kbit/s: a frame after a pause then arrives as soon as the link allows,
    /// however low the rate is.
    pub pace: u32,
    pub probing: bool,
    pub surplus: f64,
    pub held_back: bool,
    pub climbing: bool,
}

/// Sliding minimum RTT over two half-windows with explicit rebase on route shifts.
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

    pub fn note(&mut self, now: Instant, rtt: Option<Duration>) {
        let elapsed = now.saturating_duration_since(self.turned);
        if elapsed >= self.memory {
            self.earlier = self.recent.take().filter(|_| elapsed < 2 * self.memory);
            self.turned = now;
        }
        if let Some(rtt) = rtt {
            self.recent = Some(self.recent.map_or(rtt, |min| min.min(rtt)));
        }
    }

    pub fn reset(&mut self, now: Instant, rtt: Duration) {
        self.recent = Some(rtt);
        self.earlier = None;
        self.turned = now;
    }

    pub fn get(&self) -> Option<Duration> {
        [self.recent, self.earlier].into_iter().flatten().min()
    }
}

#[derive(Default)]
struct Trendline {
    samples: VecDeque<(f64, f64)>, // (time_ms, queue_delay_ms)
    origin: Option<Instant>,
}

impl Trendline {
    fn push(&mut self, now: Instant, q_delay: Duration) {
        let origin = *self.origin.get_or_insert(now);
        let t = now.saturating_duration_since(origin).as_secs_f64() * 1000.0;
        let q = q_delay.as_secs_f64() * 1000.0;
        if self.samples.len() == TREND_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((t, q));
    }

    fn slope(&self) -> f64 {
        let n = self.samples.len();
        if n < 5 {
            return 0.0;
        }
        let (sum_x, sum_y) = self.samples.iter().fold((0.0, 0.0), |(sx, sy), &(x, y)| (sx + x, sy + y));
        let (mx, my) = (sum_x / n as f64, sum_y / n as f64);
        let (num, den) =
            self.samples.iter().fold((0.0, 0.0), |(nu, de), &(x, y)| (nu + (x - mx) * (y - my), de + (x - mx).powi(2)));
        if den <= 1e-6 { 0.0 } else { num / den }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.origin = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Startup,
    Cruise,
    Drain,
}

struct Window {
    since: Instant,
    written: u64,
    arrived: Option<Mark>,
    frames: u32,
    coarse: u32,
    held_up: Duration,
}

impl Window {
    fn from_reading(r: &Reading) -> Self {
        Self { since: r.now, written: r.written, arrived: r.received, frames: 0, coarse: 0, held_up: Duration::ZERO }
    }
}

/// A round trip longer than the base: since when, how long, and then what had arrived, how long video has waited
/// since, and the bitrate then.
struct Elevated {
    since: Instant,
    level: Duration,
    arrived: u64,
    held_up: Duration,
    kbps: u32,
}

pub struct Controller {
    kbps: u32,
    pace: u32,
    ceiling: u32,
    state: State,
    limited: bool,
    window: Window,
    deliveries: VecDeque<(Instant, (u64, u64))>,
    standing: VecDeque<(Instant, Duration)>,
    trend: Trendline,
    base_rtt: Fastest,
    srtt: Option<Duration>,
    jitter: Duration,
    elevated: Option<Elevated>,
    overuse_since: Option<Instant>,
    drain_until: Instant,
    /// The last cut: when, and what had been written and lost by then.
    cut: Option<(Instant, u64, u64)>,
    rest_until: Instant,
    backoff: Duration,
    prev_cap: Option<u32>,
    surplus_until: Instant,
}

impl Controller {
    pub fn new(now: Instant, ceiling: u32, written: u64) -> Self {
        Self {
            kbps: start(ceiling),
            pace: 0,
            ceiling,
            state: State::Startup,
            limited: false,
            window: Window { since: now, written, arrived: None, frames: 0, coarse: 0, held_up: Duration::ZERO },
            deliveries: VecDeque::new(),
            standing: VecDeque::new(),
            trend: Trendline::default(),
            base_rtt: Fastest::new(now, BASE_MEMORY),
            srtt: None,
            jitter: Duration::ZERO,
            elevated: None,
            overuse_since: None,
            drain_until: now,
            cut: None,
            rest_until: now,
            backoff: REST_INITIAL,
            prev_cap: None,
            surplus_until: now,
        }
    }

    #[cfg(test)]
    pub fn base_rtt(&self) -> Option<Duration> {
        self.base_rtt.get()
    }

    /// Unified flight budget for both TCP (unacked bytes vs browser report) and UDP (in-flight vs QUIC ACKs).
    pub fn has_room(
        &self,
        now: Instant,
        under_way: u64,
        rtt: Option<Duration>,
        swing: Option<Duration>,
        last_ack: Option<Instant>,
        patience: Duration,
    ) -> bool {
        let Some(base) = self.base_rtt.get().or(rtt) else { return true };
        let stale = last_ack.is_some_and(|at| now.saturating_duration_since(at) >= STALE_FEEDBACK);
        if let Some(swing) = swing {
            let prio = Priority::from_duration(patience);
            let eff_jitter = swing.max(self.jitter).min(MAX_JITTER);
            let eff_rtt = base + eff_jitter * 2 + prio.flight_slack() / 2;
            let budget = (bytes_per_second(self.kbps) as f64 * eff_rtt.as_secs_f64()) as u64 + udp_headroom(self.kbps);
            // What a full queue dropped counts as under way for long. While one drains, acknowledgements keep coming.
            under_way <= budget || (stale && now.saturating_duration_since(last_ack.unwrap()) >= base)
        } else {
            if stale {
                return true;
            }
            let slack = Priority::from_duration(patience).flight_slack() + self.jitter_allowance();
            let budget = (bytes_per_second(self.kbps) as f64 * (base + REPORT_INTERVAL + slack).as_secs_f64()) as u64;
            let stalled = last_ack.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_millis(200));
            under_way <= budget || (stalled && under_way <= budget.saturating_add(32 * 1024))
        }
    }

    pub fn tcp_room(&self, now: Instant, written: u64, received: Option<Mark>, patience: Duration) -> bool {
        let Some((at, bytes)) = received else { return true };
        self.has_room(now, written.saturating_sub(bytes), self.srtt, None, Some(at), patience)
    }

    fn jitter_allowance(&self) -> Duration {
        (self.jitter * 2).min(MAX_JITTER)
    }

    fn standing_rtt(&self) -> Option<Duration> {
        self.standing.iter().map(|&(_, r)| r).min().or(self.srtt)
    }

    fn update_model(&mut self, r: &Reading) {
        if let Some(sample) = r.round_trip {
            self.base_rtt.note(r.now, Some(sample));
            let base = self.base_rtt.get().unwrap_or(sample);
            let srtt = match self.srtt {
                Some(prev) => (prev * 2 + sample) / 3,
                None => sample,
            };
            let late_cap = Priority::from_duration(r.patience).late_limit() + MAX_JITTER;
            let congested = sample > base + late_cap || self.trend.slope() > TREND_OVERUSE;
            // Only update baseline jitter on non-congested samples so bufferbloat cannot mask itself.
            if let Some(swing) = r.swing {
                if !congested {
                    self.jitter = swing.min(MAX_JITTER);
                }
            } else if self.srtt.is_some() && !congested {
                let diff = sample.abs_diff(srtt).min(MAX_JITTER);
                self.jitter = (self.jitter * 3 + diff) / 4;
            }
            self.srtt = Some(srtt);
            let stand_span = (base * 2).clamp(STANDING_WINDOW, STANDING_WINDOW * 2);
            trim_history(&mut self.standing, r.now, stand_span);
            self.standing.push_back((r.now, sample));
            if let Some(stand) = self.standing_rtt() {
                self.trend.push(r.now, stand.saturating_sub(base));
            }
        }
        if let Some(mark) = r.received {
            let min_span = Duration::from_millis(40);
            if self.deliveries.back().is_none_or(|&(at, _)| mark.0.saturating_duration_since(at) >= min_span) {
                self.deliveries.push_back((mark.0, (mark.1, r.lost_bytes)));
            }
            trim_history(&mut self.deliveries, mark.0, DELIVERY_MAX_SPAN);
        }
    }

    fn recent_delivery(&self, r: &Reading, min_span: Duration) -> Option<(f64, f64)> {
        let to = r.received?;
        if r.now.saturating_duration_since(to.0) >= STALE_FEEDBACK {
            return None;
        }
        let max_span = min_span.max(SHORTEST_MEASURE) * 3;
        let &(at, (bytes, lost)) = self
            .deliveries
            .iter()
            .rev()
            .find(|&&(t, _)| to.0.saturating_duration_since(t) >= min_span)
            .or_else(|| self.deliveries.front())?;
        let span = to.0.checked_duration_since(at)?;
        if span < min_span || span > max_span {
            return None;
        }
        let rate = kbps(to.1.saturating_sub(bytes), span);
        let lost_rate = kbps(r.lost_bytes.saturating_sub(lost), span);
        (rate >= LOWEST as f64).then_some((rate, lost_rate))
    }

    fn window_delivery(&self, r: &Reading) -> Option<f64> {
        let (from, to) = (self.window.arrived?, r.received?);
        let span = to.0.checked_duration_since(from.0)?;
        (span >= SHORTEST_MEASURE).then(|| kbps(to.1.saturating_sub(from.1), span))
    }

    /// A queue of ours shrinks as the rate is cut, or grows. A round trip that is longer than it was and stays so is
    /// that of another route, as from Wi-Fi to mobile: what that one carries is found out as at the start, if the
    /// bitrate suffered. Where video waits for a link that carries less than the bitrate, the queue is ours still.
    fn maybe_rebase_rtt(&mut self, r: &Reading) {
        let (Some(base), Some(stand)) = (self.base_rtt.get(), self.standing_rtt()) else {
            self.elevated = None;
            return;
        };
        if stand <= base + REBASE_DELTA || r.lost.is_some_and(|lost| lost > HEAVY_LOSS) {
            self.elevated = None;
            return;
        }
        let arrived = r.received.map_or(0, |mark| mark.1);
        let kbps_now = self.kbps;
        let begin = || Elevated { since: r.now, level: stand, arrived, held_up: Duration::ZERO, kbps: kbps_now };
        let elevated = self.elevated.get_or_insert_with(begin);
        elevated.held_up += r.held_up;
        let lasted = r.now.saturating_duration_since(elevated.since);
        if stand.abs_diff(elevated.level) > REBASE_DELTA.max(self.jitter) {
            *elevated = begin();
        } else if lasted >= REBASE_AFTER {
            let delivered = kbps(arrived.saturating_sub(elevated.arrived), lasted);
            if elevated.held_up > REPORT_INTERVAL && delivered < f64::from(self.kbps) * CARRIED {
                *elevated = begin();
                return;
            }
            let suffered = self.kbps < elevated.kbps || self.kbps == LOWEST;
            self.base_rtt.reset(r.now, stand);
            self.trend.clear();
            (self.elevated, self.overuse_since) = (None, None);
            if suffered {
                (self.state, self.limited, self.prev_cap) = (State::Startup, false, None);
            }
            (self.rest_until, self.backoff) = (r.now, REST_INITIAL);
            self.window = Window::from_reading(r);
        }
    }

    pub fn step(&mut self, r: &Reading) -> Verdict {
        if self.base_rtt.get().is_none() && r.round_trip.is_some_and(|rtt| rtt > LONG_RTT) {
            self.kbps = self.kbps.min(DISTANT_START);
        }
        self.update_model(r);
        self.maybe_rebase_rtt(r);
        if !r.held_up.is_zero() && self.window.held_up.is_zero() {
            self.window = Window::from_reading(r);
        }
        self.window.frames += r.frames;
        self.window.coarse += r.coarse;
        self.window.held_up += r.held_up;
        if r.ceiling != self.ceiling {
            self.ceiling = r.ceiling;
            self.rest_until = r.now;
            self.backoff = REST_INITIAL;
            self.prev_cap = None;
        }
        if self.kbps >= r.ceiling {
            self.kbps = r.ceiling;
            self.limited = false;
            if self.state == State::Startup {
                self.state = State::Cruise;
            }
        }

        let lasted = r.now.saturating_duration_since(self.window.since);
        let written = kbps(r.written.saturating_sub(self.window.written), lasted);
        let backed_up = self.window.held_up > r.patience;
        let base = self.base_rtt.get().or(self.srtt).unwrap_or(Duration::from_millis(20));
        let stand = self.standing_rtt().unwrap_or(base);
        let prio = Priority::from_duration(r.patience);
        let jitter = self.jitter_allowance();
        let queue_warn = prio.queue_warning() + jitter;
        let queue_limit = prio.queue_limit() + jitter;
        let late_limit = prio.late_limit() + jitter * 2;
        let q_delay = stand.saturating_sub(base);
        let target = self.kbps as f64;
        let demand = if backed_up { target } else { written.min(target) };
        let active = self.window.frames > 0 || backed_up;
        let busy = written >= USED * target;
        let coarse = self.window.frames > 0 && self.window.coarse * 2 > self.window.frames;

        let min_span = SHORTEST_MEASURE.max(base.min(DRAIN_MIN));
        let short_deliv = self.recent_delivery(r, min_span);
        let win_deliv = self.window_delivery(r);
        let arrived = short_deliv.map(|(d, _)| d).or(win_deliv);

        // Overuse detection: trendline slope + standing queue + shallow-queue loss shedding.
        let trend_up = active && q_delay > queue_warn && self.trend.slope() > TREND_OVERUSE;
        let queued = active && (q_delay > queue_limit || trend_up);
        if queued || (active && q_delay > queue_warn) {
            self.overuse_since.get_or_insert(r.now);
        } else {
            self.overuse_since = None;
        }
        let jittery = self.jitter >= JITTERY_SWING;
        let confirmed =
            !jittery || self.overuse_since.is_some_and(|s| r.now.saturating_duration_since(s) >= OVERUSE_CONFIRM);
        let shedding = active
            && short_deliv.is_some_and(|(rate, dropped)| {
                dropped > SHALLOW_LOSS * target && rate < USED * target && rate + dropped >= USED * target
            });
        let heavy_loss = self.window.frames > 0
            && (lasted >= self.step_span(base) || q_delay > queue_warn)
            && r.lost.is_some_and(|l| l > HEAVY_LOSS)
            && self.lost_since_cut(r);
        let late = self.window.frames > 0 && q_delay > late_limit;
        let deficit = win_deliv.or(arrived).is_some_and(|rate| rate < demand * USED);
        // Over UDP frames also wait for the rate itself, as a whole picture does at a low one. That is the link's
        // doing only if it delivers less, or nothing, or has a queue.
        let silent = r.received.is_none_or(|(at, _)| r.now.saturating_duration_since(at) >= STALE_FEEDBACK);
        let behind = deficit && lasted >= (base * 2).max(STARTUP_MIN_SPAN); // a raised rate shows a round trip later
        let backed_up = backed_up && (r.lost.is_none() || q_delay > queue_warn || behind || silent);
        let win_deficit =
            confirmed && win_deliv.is_some_and(|rate| active && rate < written * SHARE && q_delay > queue_warn);
        let overuse = backed_up
            || shedding
            || heavy_loss
            || late
            || win_deficit
            || (confirmed && queued && (deficit || q_delay > late_limit));

        // Demand begins, as after a still desktop, on a link that has not failed yet: how much it carries is as
        // open as at the start, and found out as quickly.
        if self.state == State::Cruise && !self.limited && busy && self.kbps < r.ceiling {
            self.state = State::Startup;
        }
        if overuse || r.lost.is_none_or(|lost| lost > PACE_LOSS) {
            self.pace = 0;
        }
        if overuse && (r.now >= self.drain_until || shedding || backed_up) {
            self.enter_drain(r, arrived, written, backed_up, shedding, q_delay > queue_warn);
        } else if self.state == State::Drain {
            if r.now >= self.drain_until && q_delay <= queue_warn {
                self.state = State::Cruise;
                self.window = Window::from_reading(r);
            }
        } else if lasted >= self.step_span(base) {
            if self.limited
                && q_delay <= queue_warn / 2
                && r.lost.is_none_or(|l| l < 0.04)
                && ((self.kbps <= LOWEST * 2) || (arrived.is_some_and(|d| d >= target * CARRIED) && (busy || coarse)))
            {
                // Link clearly drained and kept up cleanly (or is pinned near LOWEST on a clean queue): shorten backoff.
                let soon = if self.kbps <= LOWEST * 2 { REST_INITIAL / 2 } else { REST_INITIAL };
                self.rest_until = self.rest_until.min(r.now + soon);
                if self.kbps <= LOWEST * 2 {
                    self.backoff = REST_INITIAL;
                }
            }
            if q_delay <= queue_warn / 2 && r.written.saturating_sub(self.window.written) >= PACE_PROOF {
                self.pace = self.pace().saturating_mul(3) / 2;
            }
            self.advance_growth(r, (base, q_delay, queue_warn), (busy, coarse), arrived);
            self.window = Window::from_reading(r);
        }

        let below = self.kbps < r.ceiling;
        let surplus = if r.lost.is_some() && r.now < self.surplus_until && below { 0.25 } else { 0.0 };
        Verdict {
            kbps: self.kbps,
            pace: self.pace(),
            probing: r.now < self.surplus_until,
            surplus,
            held_back: self.limited && below,
            climbing: (self.state == State::Startup || r.now < self.surplus_until) && below && !self.limited,
        }
    }

    /// No faster than the client's ceiling or the rate the link last failed at.
    fn pace(&self) -> u32 {
        self.pace.min(self.prev_cap.unwrap_or(HIGHEST)).min(self.ceiling).max(self.kbps * PACE)
    }

    fn step_span(&self, base_rtt: Duration) -> Duration {
        match self.state {
            State::Startup => (base_rtt * 2).max(STARTUP_MIN_SPAN),
            State::Cruise => (base_rtt * 4).max(CRUISE_STEP_SPAN),
            State::Drain => DRAIN_MIN,
        }
    }

    /// Whether the loss goes on at the bitrate it was answered with: one burst must not cut it again and again.
    fn lost_since_cut(&self, r: &Reading) -> bool {
        self.cut.is_none_or(|(at, written, lost)| {
            r.now.saturating_duration_since(at) >= LOSS_TOLD
                || r.lost_bytes.saturating_sub(lost) as f64 > HEAVY_LOSS * r.written.saturating_sub(written) as f64
        })
    }

    fn enter_drain(
        &mut self,
        r: &Reading,
        arrived: Option<f64>,
        written: f64,
        backed_up: bool,
        shedding: bool,
        queued_cut: bool,
    ) {
        let was = self.kbps;
        let halved = (was / 2).max(LOWEST);
        let trust_delivery = arrived.is_some_and(|rate| {
            rate >= LOWEST as f64 && (shedding || backed_up || (queued_cut && rate < written * USED))
        });
        let (base_rate, floor) = if trust_delivery {
            (arrived.unwrap(), LOWEST)
        } else if backed_up && r.lost.is_none() {
            (written.max(f64::from(halved)), LOWEST)
        } else {
            (f64::from(was) * 0.85, halved)
        };
        let max_next = (was.saturating_mul(9) / 10).max(floor);
        let next = ((base_rate * SHARE) as u32).clamp(floor, max_next);
        let was_draining = self.state == State::Drain;
        self.kbps = next.max(LOWEST);
        self.limited = true;
        self.state = State::Drain;
        if self.kbps < was {
            self.elevated = None; // the queue has yet to answer
        }
        self.prev_cap = Some(self.prev_cap.unwrap_or(0).max(was));
        let drain = (self.srtt.unwrap_or_default() * 2).max(DRAIN_MIN);
        self.drain_until = r.now + drain;
        self.cut = Some((r.now, r.written, r.lost_bytes));
        self.rest_until = self.rest_until.max(r.now + self.backoff);
        if !was_draining {
            let cap = if r.lost.is_none_or(|l| l < 0.02) { Duration::from_secs(6) } else { REST_LIMIT };
            self.backoff = (self.backoff * 2).min(cap);
        }
        self.surplus_until = r.now;
        self.window = Window::from_reading(r);
    }

    fn advance_growth(
        &mut self,
        r: &Reading,
        (base_rtt, q_delay, queue_warn): (Duration, Duration, Duration),
        (busy, coarse): (bool, bool),
        arrived: Option<f64>,
    ) {
        let clean = q_delay <= queue_warn / 2 && self.trend.slope() <= TREND_OVERUSE / 2.0;
        let loss_free = r.lost.is_none_or(|l| l < 0.04);
        let delivered_ok = arrived.is_some_and(|rate| rate >= self.kbps as f64 * CARRIED);
        if self.kbps >= r.ceiling || !clean || !loss_free {
            if self.state == State::Startup && !clean {
                self.state = State::Cruise;
            }
            return;
        }
        // Only grow on coarse demand when the link is not already below our rate.
        let demand_ok = busy || (coarse && arrived.is_some_and(|d| d >= self.kbps as f64 * USED));
        match self.state {
            State::Startup => {
                if base_rtt <= LAN_RTT && delivered_ok {
                    // Fast LAN packet-train jump straight to measured capacity.
                    let jump = (arrived.unwrap_or(0.0) * CARRIED) as u32;
                    let step = (self.kbps as f64 * 1.5) as u32;
                    self.kbps = jump.max(step).min(r.ceiling);
                } else if busy || (coarse && delivered_ok) {
                    let step = (self.kbps as f64 * if self.jitter >= JITTERY_SWING { 1.25 } else { 1.5 }) as u32;
                    self.kbps = step.min(r.ceiling);
                } else if !demand_ok {
                    self.state = State::Cruise;
                }
            }
            State::Cruise => {
                let can_grow = busy || coarse;
                let headroom_ok = !self.limited || delivered_ok || busy || (coarse && self.kbps <= LOWEST * 2);
                if can_grow && r.now >= self.rest_until && headroom_ok {
                    let factor = if !busy {
                        1.15
                    } else if self.prev_cap.is_some_and(|c| self.kbps < c) {
                        1.25
                    } else if self.limited || self.jitter >= JITTERY_SWING {
                        1.15
                    } else {
                        1.25
                    };
                    let next = ((self.kbps as f64 * factor) as u32).min(r.ceiling);
                    if next > self.kbps {
                        self.kbps = next;
                        if r.lost.is_some() && !busy && coarse {
                            self.surplus_until = r.now + Duration::from_millis(120);
                        }
                        if self.prev_cap.is_some_and(|c| next >= c) {
                            self.prev_cap = None;
                            self.backoff = REST_INITIAL;
                        }
                    }
                }
            }
            State::Drain => {}
        }
    }

    pub fn recovering(&mut self, reading: &Reading) {
        let pause = (reading.round_trip.unwrap_or_default() * 2).clamp(DRAIN_MIN, Duration::from_millis(1500));
        self.rest_until = self.rest_until.max(reading.now + pause);
        self.surplus_until = reading.now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(20);
    const PATIENCE: Duration = Duration::from_millis(100);

    fn reading(now: Instant) -> Reading {
        Reading {
            now,
            written: 0,
            received: None,
            round_trip: Some(RTT),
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

    #[test]
    fn drain_at_lowest_rate_never_panics() {
        let start = Instant::now();
        let mut cc = Controller::new(start, LOWEST, 0);
        let r = Reading {
            now: start + Duration::from_millis(500),
            written: 50_000,
            received: Some((start + Duration::from_millis(500), 10_000)),
            round_trip: Some(Duration::from_millis(120)),
            swing: Some(Duration::from_millis(10)),
            lost: Some(0.25),
            lost_bytes: 5_000,
            frames: 30,
            coarse: 30,
            held_up: Duration::from_millis(200),
            ceiling: 10_000,
            patience: Duration::from_millis(100),
        };
        let v = cc.step(&r);
        assert_eq!(v.kbps, LOWEST);
    }

    /// The bitrate two seconds after a fifth was lost for 0.7 s, of which a reading tells for a second, and `later` since.
    fn after_a_burst(later: f64) -> u32 {
        let start = Instant::now();
        let mut cc = Controller::new(start, HIGHEST, 0);
        (cc.kbps, cc.state) = (16_000, State::Cruise);
        let (mut written, mut lost) = (0u64, 0f64);
        for step in 0..320u32 {
            let now = start + Duration::from_millis(10) * step;
            let bytes = f64::from(cc.kbps) * BYTES_PER_KBIT as f64 / 100.0;
            written += bytes as u64;
            lost += bytes
                * if (50..120).contains(&step) {
                    0.2
                } else if step >= 120 {
                    later
                } else {
                    0.0
                };
            let told = if step < 120 {
                0.0
            } else if step < 220 {
                0.14
            } else {
                later
            };
            let received = Some((now, written - lost as u64));
            cc.step(&Reading { written, received, lost: Some(told), lost_bytes: lost as u64, ..reading(now) });
        }
        cc.kbps
    }

    #[test]
    fn one_burst_of_loss_cuts_the_bitrate_once() {
        let (once, lasting) = (after_a_burst(0.0), after_a_burst(0.2));
        assert!(once >= HIGHEST * 7 / 10, "{once} kbit/s after one burst");
        assert!(lasting < once / 4, "{lasting} kbit/s where the loss goes on, {once} where it ended");
    }

    #[test]
    fn jittery_link_does_not_collapse_to_lowest() {
        let start = Instant::now();
        let mut cc = Controller::new(start, 16_000, 0);
        let mut written = 0u64;
        let mut received = 0u64;
        let mut lost_bytes = 0u64;
        let mut last = cc.step(&Reading {
            now: start,
            written: 0,
            received: Some((start, 0)),
            round_trip: Some(Duration::from_millis(29)),
            swing: Some(Duration::from_millis(13)),
            lost: Some(0.003),
            lost_bytes: 0,
            frames: 0,
            coarse: 0,
            held_up: Duration::ZERO,
            ceiling: 16_000,
            patience: Duration::from_millis(100),
        });
        // Simulate 12 s of 20 ms +/- 13 ms jitter with 0.3% random loss on an unconstrained link.
        let mut seed = 42u64;
        for step_idx in 1..=240u64 {
            let now = start + Duration::from_millis(step_idx * 50);
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let jitter_ms = ((seed >> 33) % 27) as i64 - 13; // -13..=+13 ms
            let rtt_ms = (29 + jitter_ms).max(12) as u64;
            let sent_bytes = bytes_per_second(last.kbps) / 20; // 50 ms at target rate
            written += sent_bytes;
            let burst_drop = (seed >> 48).is_multiple_of(333);
            let drop_bytes = if burst_drop { sent_bytes / 10 } else { 0 };
            lost_bytes += drop_bytes;
            received += sent_bytes - drop_bytes;
            last = cc.step(&Reading {
                now,
                written,
                received: Some((now, received)),
                round_trip: Some(Duration::from_millis(rtt_ms)),
                swing: Some(Duration::from_millis(13)),
                lost: Some(if burst_drop { 0.03 } else { 0.003 }),
                lost_bytes,
                frames: 3,
                coarse: 3,
                held_up: Duration::ZERO,
                ceiling: 16_000,
                patience: Duration::from_millis(100),
            });
        }
        assert!(last.kbps >= 2_000, "jittery link stayed pinned too low: {} kbps", last.kbps);
    }

    #[test]
    fn datagrams_leave_faster_once_the_link_proved_it_and_not_after_loss() {
        let start = Instant::now();
        let run = |chunk: u64, ceiling: u32| {
            let mut c = Controller::new(start, ceiling, 0);
            let (mut sent, mut now) = (0, start);
            let mut v = c.step(&Reading { ceiling, ..udp(now, 0) });
            for _ in 0..160 {
                now += Duration::from_millis(25);
                sent += chunk;
                v = c.step(&Reading { written: sent, ceiling, ..udp(now, sent) });
            }
            (c, v, now, sent)
        };
        // A tenth of the starting rate: not enough to raise it, yet enough to show that the link is clean.
        let (mut c, v, now, sent) = run(3 * 1024, HIGHEST);
        assert_eq!(v.kbps, START);
        assert!(v.pace > 5 * v.kbps, "{}", v.pace);
        let lossy = Reading { written: sent, lost: Some(0.02), ..udp(now + Duration::from_millis(25), sent) };
        let v = c.step(&lossy);
        assert_eq!(v.pace, v.kbps * PACE);
        // A few small updates prove nothing, and a ceiling holds.
        assert_eq!(run(100, HIGHEST).1.pace, START * PACE);
        assert_eq!(run(3 * 1024, 5_000).1.pace, START * PACE);
    }

    #[test]
    fn route_switch_from_lan_to_derp_rebases_base_rtt() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        c.step(&Reading { round_trip: Some(Duration::from_millis(2)), ..udp(start, 0) });
        let mut sent = 0u64;
        let mut min_after_rebase = u32::MAX;
        for step in 1..=200u64 {
            let now = start + Duration::from_millis(step * 25);
            let chunk = bytes_per_second(3000) / 40;
            sent += chunk;
            let v = c.step(&Reading {
                written: sent,
                round_trip: Some(Duration::from_millis(50)),
                coarse: 1,
                ..udp(now, sent)
            });
            if step > 140 {
                min_after_rebase = min_after_rebase.min(v.kbps);
            }
        }
        assert!(c.base_rtt().unwrap() >= Duration::from_millis(45), "base_rtt stayed pinned at {:?}", c.base_rtt());
        assert!(min_after_rebase >= 3000, "route switch starved stream to {min_after_rebase}");
    }

    #[test]
    fn lan_startup_ramps_quickly() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let mut sent = 0u64;
        let mut v = c.step(&Reading { round_trip: Some(Duration::from_millis(2)), ..udp(start, 0) });
        for step in 1..=10u64 {
            let now = start + Duration::from_millis(step * 25);
            sent += bytes_per_second(40_000) / 40;
            v = c.step(&Reading {
                written: sent,
                round_trip: Some(Duration::from_millis(2)),
                coarse: 1,
                ..udp(now, sent)
            });
        }
        assert!(v.kbps >= 25_000, "expected fast LAN ramp, got {}", v.kbps);
    }

    #[test]
    fn climbs_quickly_when_demand_begins_after_a_still_desktop() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let mut sent = 0u64;
        let mut at = |ms: u64, bytes: u64| {
            sent += bytes;
            let r = Reading { written: sent, coarse: 1, ..udp(start + Duration::from_millis(ms), sent) };
            c.step(&Reading { frames: u32::from(bytes > 0), ..r })
        };
        assert!((0..100).map(|step| at(step * 50, 0)).last().is_some_and(|still| !still.climbing));
        let mut rate = START;
        for step in 100..130 {
            rate = at(step * 50, bytes_per_second(rate) / 20).kbps;
        }
        assert!(rate >= 30_000, "only {rate} after 1.5 s");
    }

    #[test]
    fn finds_the_rate_anew_when_the_route_changes_to_a_slower_uneven_one() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        let (mut sent, mut got, mut rate, mut lowest) = (0u64, 0u64, START, u32::MAX);
        for step in 0..320u64 {
            let far = step >= 80;
            let round_trip = if far { 88 + step * 7 % 13 } else { 1 };
            sent += bytes_per_second(rate) / 40;
            got += bytes_per_second(rate.min(if far { 8_000 } else { HIGHEST })) / 40;
            let now = start + Duration::from_millis(step * 25);
            let r = Reading { written: sent, lost: Some(if far { 0.02 } else { 0.0 }), coarse: 1, ..udp(now, got) };
            rate = c.step(&Reading { round_trip: Some(Duration::from_millis(round_trip)), ..r }).kbps;
            if step >= 200 {
                lowest = lowest.min(rate);
            }
        }
        assert!(lowest >= 3_000, "still at {lowest} after 3 s on the new route");
    }

    #[test]
    fn cuts_that_change_nothing_do_not_put_off_the_new_route() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        c.step(&udp(start, 0));
        c.kbps = LOWEST;
        for step in 1..100u64 {
            let got = bytes_per_second(LOWEST) * step / 40;
            let now = start + Duration::from_millis(step * 25);
            let r = Reading { written: got, round_trip: Some(Duration::from_millis(90)), ..udp(now, got) };
            c.kbps = LOWEST;
            if step % 20 == 0 {
                c.enter_drain(&r, None, 0.0, true, false, false);
            }
            c.step(&r);
        }
        assert!(c.base_rtt.get().unwrap() > Duration::from_millis(80));
    }

    #[test]
    fn a_queue_that_cannot_shrink_is_not_another_route() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        c.step(&udp(start, 0));
        c.kbps = LOWEST;
        for step in 1..400u64 {
            let got = bytes_per_second(300) * step / 40;
            let r = Reading { written: got, held_up: Duration::from_millis(25), coarse: 1, ..udp(start, got) };
            let now = start + Duration::from_millis(step * 25);
            c.step(&Reading { now, round_trip: Some(Duration::from_millis(900)), ..r });
        }
        assert!(c.base_rtt.get().unwrap() < Duration::from_millis(500), "300 kbit/s, and the lowest bitrate is 500");
    }

    #[test]
    fn frames_that_wait_for_a_low_rate_do_not_keep_it_low() {
        let start = Instant::now();
        let run = |capacity: u32| {
            let mut c = Controller::new(start, HIGHEST, 0);
            c.kbps = LOWEST;
            let (mut sent, mut rate) = (0u64, LOWEST);
            for step in 0..200u64 {
                sent += bytes_per_second(rate.min(capacity)) / 40;
                let now = start + Duration::from_millis(step * 25);
                let r = Reading { written: sent, held_up: Duration::from_millis(25), ..udp(now, sent) };
                rate = c.step(&r).kbps;
            }
            rate
        };
        assert!(run(HIGHEST) >= 8_000);
        assert!(run(2_000) <= 4_000, "a link that carries less still holds the rate back");
    }

    #[test]
    fn shallow_queue_drops_cut_rate_even_with_flat_rtt() {
        let start = Instant::now();
        let mut c = Controller::new(start, HIGHEST, 0);
        c.step(&udp(start, 0));
        let mut lost = 0u64;
        let mut got = 0u64;
        let mut sent = 0u64;
        let mut last = START;
        for step in 1..=20u64 {
            let now = start + Duration::from_millis(step * 20);
            sent += bytes_per_second(4000) / 50;
            got += bytes_per_second(2000) / 50;
            lost += bytes_per_second(2000) / 50;
            last = c.step(&Reading { written: sent, lost_bytes: lost, ..udp(now, got) }).kbps;
        }
        assert!(last < 2500, "shallow queue loss missed: left at {last}");
    }

    #[test]
    fn priority_levels_and_room_budget_behave_monotonically() {
        let levels = [25, 50, 100, 200, 400];
        let priorities: Vec<_> = levels.into_iter().map(Priority::from_patience).collect();
        for pair in priorities.windows(2) {
            assert!(pair[0].queue_warning() < pair[1].queue_warning());
            assert!(pair[0].flight_slack() < pair[1].flight_slack());
        }
        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        c.step(&reading(now));
        let unacked = bytes_per_second(START) * 140 / 1000;
        assert!(!c.tcp_room(now, unacked, Some((now, 0)), Duration::from_millis(25)));
        assert!(c.tcp_room(now, unacked, Some((now, 0)), Duration::from_millis(400)));
    }

    #[test]
    fn a_slow_link_is_not_given_half_a_second_of_video() {
        let now = Instant::now();
        let mut c = Controller::new(now, LOWEST, 0);
        c.step(&reading(now));
        let room = |ms: u64| {
            let bytes = bytes_per_second(LOWEST) * ms / 1000;
            c.has_room(now, bytes, Some(RTT), Some(Duration::ZERO), Some(now), PATIENCE)
        };
        assert!(room(100));
        assert!(!room(400));
        // The queue has drained when no acknowledgement comes for as long as the link takes without one.
        let (lost, inflated) = (bytes_per_second(LOWEST), Duration::from_millis(1500));
        let later = now + STALE_FEEDBACK;
        assert!(c.has_room(later, lost, Some(inflated), Some(Duration::ZERO), Some(now), PATIENCE));
    }

    #[test]
    fn a_distant_link_starts_gently_over_udp_too() {
        let now = Instant::now();
        let mut c = Controller::new(now, HIGHEST, 0);
        assert_eq!(c.step(&Reading { round_trip: Some(LONG_RTT * 2), ..udp(now, 0) }).kbps, DISTANT_START);
    }
}
