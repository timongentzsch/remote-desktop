//! Adaptive bitrate/resolution/FPS/chroma policy and cooldown state for `Stream`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::capture::{HEIGHTS, Settings, Shared};
use crate::rate::{self, DEFAULT_PATIENCE, Priority};

use super::encode::{EFFORTS, LONGEST_BUFFER, STILL_QUALITY};

pub(super) const MILLIS_PER_SECOND: u32 = 1000;
pub(super) const EFFORT_FRAMES: u32 = 60;
pub(super) const STEADY_FPS: u32 = 60;
const FIRST_EFFORT: u32 = 1;
const STEP_COST: u32 = 2;
pub(super) const IDR_WARMUP_FRAMES: u32 = 10;
const AUTO_FPS_STEPS: [u32; 5] = [120, 60, 30, 20, 15];

const MIN_MOTION_FPS: u32 = 20;
const EXIT_COLOUR_FPS: u32 = 10;
pub(super) const CHROMA_EXIT_STREAK: u32 = 5;
const CHROMA_REST: Duration = Duration::from_secs(8);
const CHROMA_REST_LIMIT: Duration = Duration::from_secs(30);
const CHROMA_SETTLE_DURATION: Duration = Duration::from_secs(20);
const FPS_REST: Duration = Duration::from_secs(6);
const FPS_REST_LIMIT: Duration = Duration::from_secs(30);

/// Pixel limits for stacked H.264 level 5.1 and HEVC levels 5.0/5.1.
const STACKED_MOST: usize = 36864 * 256;
const STACKED_MOST_HEVC: usize = 8912896;

/// Back off after repeated size or effort reductions to avoid costly keyframes.
const REST: Duration = Duration::from_secs(30);
const REST_LIMIT: Duration = Duration::from_secs(600);

/// Leave room for motion and a keyframe when growing. Tolerate the same
/// margin before forcing a resize on a slower source.
const RESIZE_SHARE: f64 = 0.8;
/// Require slightly more headroom before upscaling resolution or frame rate.
const UPSCALE_SHARE: f64 = 0.7;
/// A larger budget can shorten the cooldown for a size that proved too expensive.
const RECOVERY_GAIN: f64 = 1.5;

/// How automatic 4:4:4 colour behaves under the chosen priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutoChroma {
    Off,
    IdleOnly,
    PreferFull,
    AlwaysFull,
}

/// Stream quality, chroma, resolution, and FPS rules indexed by `rate::Priority as usize`.
pub(super) struct Policy {
    pub(super) qp_offset: i32,
    pub(super) allow_auto_size: bool,
    pub(super) prefer_fps_drop: bool,
    pub(super) min_auto_fps: u32,
    min_auto_height_low: Option<usize>,
    min_auto_height_high: Option<usize>,
    pub(super) auto_chroma: AutoChroma,
    pub(super) chroma_min_kbps: u32,
    pub(super) restore_native_ms: u64,
    pub(super) restore_colour_ms: u64,
    pub(super) still_quality: u32,
    pub(super) downscale_dwell: Duration,
}

impl Policy {
    pub(super) fn min_auto_height(&self, kbps: u32) -> Option<usize> {
        if kbps < 1000 { self.min_auto_height_low } else { self.min_auto_height_high }
    }
}

const POLICIES: [Policy; 5] = [
    // ResponseFirst (<= 35 ms)
    Policy {
        qp_offset: 4,
        allow_auto_size: true,
        prefer_fps_drop: false,
        min_auto_fps: 60,
        min_auto_height_low: Some(360),
        min_auto_height_high: Some(360),
        auto_chroma: AutoChroma::Off,
        chroma_min_kbps: u32::MAX,
        restore_native_ms: 10_000,
        restore_colour_ms: 0,
        still_quality: 20,
        downscale_dwell: Duration::from_millis(3000),
    },
    // Response (36..=75 ms)
    Policy {
        qp_offset: 2,
        allow_auto_size: true,
        prefer_fps_drop: false,
        min_auto_fps: 60,
        min_auto_height_low: Some(360),
        min_auto_height_high: Some(360),
        auto_chroma: AutoChroma::IdleOnly,
        chroma_min_kbps: 4000,
        restore_native_ms: 8000,
        restore_colour_ms: 8000,
        still_quality: 18,
        downscale_dwell: Duration::from_millis(3500),
    },
    // Balanced (0 or 76..=150 ms)
    Policy {
        qp_offset: 0,
        allow_auto_size: true,
        prefer_fps_drop: false,
        min_auto_fps: 60,
        min_auto_height_low: Some(360),
        min_auto_height_high: Some(540),
        auto_chroma: AutoChroma::IdleOnly,
        chroma_min_kbps: 2500,
        restore_native_ms: 5000,
        restore_colour_ms: 5000,
        still_quality: 16,
        downscale_dwell: Duration::from_millis(4000),
    },
    // Quality (151..=300 ms)
    Policy {
        qp_offset: -2,
        allow_auto_size: true,
        prefer_fps_drop: true,
        min_auto_fps: 30,
        min_auto_height_low: Some(720),
        min_auto_height_high: Some(720),
        auto_chroma: AutoChroma::PreferFull,
        chroma_min_kbps: 0,
        restore_native_ms: 3000,
        restore_colour_ms: 2500,
        still_quality: 14,
        downscale_dwell: Duration::from_millis(6000),
    },
    // QualityFirst (> 300 ms)
    Policy {
        qp_offset: -4,
        allow_auto_size: false,
        prefer_fps_drop: true,
        min_auto_fps: 15,
        min_auto_height_low: None,
        min_auto_height_high: None,
        auto_chroma: AutoChroma::AlwaysFull,
        chroma_min_kbps: 0,
        restore_native_ms: 0,
        restore_colour_ms: 0,
        still_quality: 12,
        downscale_dwell: Duration::MAX,
    },
];

pub(super) fn policy(priority: Priority) -> &'static Policy {
    &POLICIES[priority as usize]
}

pub(super) fn priority_of(shared: &Shared) -> Priority {
    Priority::from_patience(shared.patience.load(Ordering::Relaxed))
}

pub(super) fn moving_patience(shared: &Shared) -> u32 {
    match shared.patience.load(Ordering::Relaxed) {
        0 => DEFAULT_PATIENCE,
        ms => ms,
    }
}

/// Bound moving frames to 40% of the user's latency budget or at least one frame.
pub(super) fn moving_buffer(patience: u32, fps: u32) -> u32 {
    (patience * 2 / 5).clamp(MILLIS_PER_SECOND.div_ceil(fps), LONGEST_BUFFER)
}

/// Shift the encoder's moving quantiser target according to the user's Response/Quality preference.
pub(super) fn target_quality(base: u32, priority: Priority) -> u32 {
    ((base as i32) + policy(priority).qp_offset).clamp((STILL_QUALITY + 2) as i32, 28) as u32
}

/// Full colour doubles the encoded height and must still fit the decoder.
pub(super) fn can_stack(hevc: bool, width: usize, height: usize) -> bool {
    let most = if hevc { STACKED_MOST_HEVC } else { STACKED_MOST };
    2 * width * height <= most
}

/// A rest before trying again what had to be given up (see `REST`).
pub(super) struct Rest {
    pub(super) until: Instant,
    next: Duration,
    limit: Duration,
}

impl Rest {
    fn new(now: Instant, initial: Duration, limit: Duration) -> Self {
        Self { until: now, next: initial, limit }
    }

    pub(super) fn over(&self, now: Instant) -> bool {
        now >= self.until
    }

    fn begin(&mut self, now: Instant) {
        self.until = now + self.next;
        self.next = (self.next * 2).min(self.limit);
    }
}

/// Cooldown and bitrate at which the next larger picture failed.
pub(super) struct SizeStep {
    pub(super) rest: Rest,
    pub(super) failed: u32,
    /// True once the next larger size actually produced poor motion at `failed`,
    /// rather than being estimated while skipping steps in `fit_cut`.
    measured: bool,
}

impl SizeStep {
    fn new(now: Instant) -> Self {
        Self { rest: Rest::new(now, REST, REST_LIMIT), failed: u32::MAX, measured: false }
    }
}

/// Frame costs and quality since the last adaptation.
#[derive(Default)]
pub(super) struct Weighed {
    pub(super) frames: u32,
    pub(super) coarse: u32,
    pub(super) poor: u32,
    pub(super) time: Duration,
    pub(super) bytes: u64,
    pub(super) span: Duration,
}

impl Weighed {
    // Estimate sustained source demand, not the viewer's maximum. A pause or a
    // few keystrokes must not make the next resolution look cheap.
    fn cadence(&self, limit: u32) -> Option<u32> {
        let fps = self.frames as f64 / self.span.as_secs_f64();
        (fps >= MIN_MOTION_FPS.min(limit) as f64 && fps.is_finite()).then(|| limit.min(fps.ceil() as u32))
    }

    // Let slower motion spend up to two frame intervals. Ignore idle time.
    fn motion_fps(&self, limit: u32) -> u32 {
        self.cadence(limit).unwrap_or(limit).max(limit.div_ceil(2))
    }

    fn fits(&self, height: usize, next: usize, fps: u32, kbps: u32) -> bool {
        // Edges grow with the side, textures with the area. Use their geometric mean.
        let ratio = next as f64 / height as f64;
        let growth = ratio * ratio.sqrt();
        let per_second = self.bytes as f64 * fps as f64 / self.frames as f64;
        per_second * growth <= rate::bytes_per_second(kbps) as f64 * UPSCALE_SHARE
    }
}

/// The next meaningful height for a moving picture (at most 85% of `screen_height` and at least `min_height`).
/// Step down when most frames are poor at a settled bitrate, and up after a rest when they are fine.
fn next_height(
    height: Option<usize>,
    screen_height: usize,
    min_height: Option<usize>,
    poor: bool,
    fine: bool,
    rested: bool,
) -> Option<usize> {
    let min_h = min_height.unwrap_or(usize::MAX);
    let meaningful = |&step: &usize| step * 100 <= screen_height * 85 && step >= min_h;
    let now = height.unwrap_or(screen_height);
    if poor {
        HEIGHTS.into_iter().filter(meaningful).find(|&step| step < now).or(height)
    } else if fine && rested && height.is_some() {
        HEIGHTS.into_iter().filter(meaningful).rev().find(|&step| step > now)
    } else {
        height
    }
}

fn next_fps_down(fps: u32, min_fps: u32) -> Option<u32> {
    AUTO_FPS_STEPS.into_iter().find(|&step| step < fps && step >= min_fps)
}

fn next_fps_up(fps: u32, max_fps: u32) -> Option<u32> {
    AUTO_FPS_STEPS.into_iter().rev().find(|&step| step > fps && step <= max_fps)
}

/// Give software encoding another chance after a transient load spike.
fn next_effort(effort: u32, average: Duration, budget: Duration, coarse: bool, rested: bool) -> u32 {
    if average > budget {
        effort.saturating_sub(1)
    } else if coarse && rested && effort + 1 < EFFORTS && average * STEP_COST < budget {
        effort + 1
    } else {
        effort
    }
}

pub(super) struct Context<'a> {
    pub(super) settings: &'a mut Settings,
    pub(super) shared: &'a Shared,
    pub(super) native_height: usize,
    pub(super) stacked: bool,
}

pub(super) struct Adapter {
    requested_fps: u32,
    pub(super) settled: Option<usize>,
    pub(super) effort: u32,
    pub(super) effort_rest: Rest,
    pub(super) weighed: Weighed,
    pub(super) motion_fps: u32,
    pub(super) last_picture: Option<Instant>,
    pub(super) last_motion: Instant,
    pub(super) sizes: [SizeStep; HEIGHTS.len()],
    pub(super) needs_rate: bool,
    pub(super) opened_at: Instant,
    pub(super) warmup_frames: u32,
    fps_rest: Rest,
    fps_failed: Option<u32>,
    fps_changed_at: Instant,
    motion_streak: u32,
    chroma_rest: Rest,
    chroma_entered_at: Option<Instant>,
    pub(super) native_restore_delay: Duration,
    last_priority: Priority,
}

impl Adapter {
    pub(super) fn new(fps: u32, shared: &Shared, now: Instant) -> Self {
        let priority = priority_of(shared);
        Self {
            requested_fps: fps,
            settled: None,
            effort: FIRST_EFFORT,
            effort_rest: Rest::new(now, REST, REST_LIMIT),
            weighed: Weighed::default(),
            motion_fps: 0,
            last_picture: None,
            last_motion: now,
            sizes: std::array::from_fn(|_| SizeStep::new(now)),
            needs_rate: false,
            opened_at: now,
            warmup_frames: 0,
            fps_rest: Rest::new(now, FPS_REST, FPS_REST_LIMIT),
            fps_failed: None,
            fps_changed_at: now,
            motion_streak: 0,
            chroma_rest: Rest::new(now, CHROMA_REST, CHROMA_REST_LIMIT),
            chroma_entered_at: None,
            native_restore_delay: Duration::from_millis(policy(priority).restore_native_ms),
            last_priority: priority,
        }
    }

    pub(super) fn reset_on_open(&mut self, fps: u32, stacked: bool, now: Instant) {
        self.needs_rate = false;
        self.weighed = Weighed::default();
        self.opened_at = now;
        self.warmup_frames = 0;
        self.chroma_entered_at = stacked.then_some(now);
        self.motion_fps = fps;
    }

    fn set_fps(&mut self, settings: &mut Settings, fps: u32, now: Instant) {
        settings.fps = fps;
        self.motion_fps = fps;
        self.fps_changed_at = now;
    }

    fn drop_chroma(&mut self, settings: &mut Settings, now: Instant) -> bool {
        settings.full_chroma = false;
        if self.chroma_entered_at.is_some_and(|at| now.duration_since(at) >= CHROMA_SETTLE_DURATION) {
            self.chroma_rest = Rest::new(now, CHROMA_REST, CHROMA_REST_LIMIT);
        }
        self.chroma_rest.begin(now);
        self.chroma_entered_at = None;
        true
    }

    /// Apply changes to the Response/Quality preference immediately, both on login and mid-stream.
    /// Returns true if the encoder must reopen.
    pub(super) fn sync_priority(
        &mut self,
        settings: &mut Settings,
        shared: &Shared,
        native_height: usize,
        full_size: (usize, usize),
        now: Instant,
    ) -> bool {
        let priority = priority_of(shared);
        if priority == self.last_priority {
            return false;
        }
        self.last_priority = priority;
        let pol = policy(priority);
        self.native_restore_delay = Duration::from_millis(pol.restore_native_ms);
        self.chroma_rest = Rest::new(now, CHROMA_REST, CHROMA_REST_LIMIT);
        let mut reopen = false;
        if settings.auto_size {
            if !pol.allow_auto_size && settings.height.is_some() {
                settings.height = None;
                self.settled = None;
                reopen = true;
            } else if let Some(min_h) = pol.min_auto_height(settings.kbps)
                && settings.height.is_some_and(|h| h < min_h)
            {
                settings.height = (min_h < native_height && min_h * 100 <= native_height * 85).then_some(min_h);
                self.settled = None;
                reopen = true;
            }
        }
        if !pol.prefer_fps_drop && settings.fps < self.requested_fps.min(STEADY_FPS) {
            self.set_fps(settings, self.requested_fps.min(STEADY_FPS), now);
        }
        if settings.auto_chroma {
            match pol.auto_chroma {
                AutoChroma::Off if settings.full_chroma => {
                    settings.full_chroma = false;
                    reopen = true;
                }
                AutoChroma::AlwaysFull
                    if !settings.full_chroma
                        && settings.height.is_none()
                        && can_stack(settings.hevc, full_size.0, full_size.1) =>
                {
                    settings.full_chroma = true;
                    reopen = true;
                }
                _ => {}
            }
        }
        reopen
    }

    pub(super) fn apply_open_chroma(
        &self,
        settings: &mut Settings,
        shared: &Shared,
        width: usize,
        height: usize,
    ) -> bool {
        if settings.auto_chroma {
            match policy(priority_of(shared)).auto_chroma {
                AutoChroma::Off => settings.full_chroma = false,
                AutoChroma::AlwaysFull if can_stack(settings.hevc, width, height) => settings.full_chroma = true,
                _ => {}
            }
        }
        settings.full_chroma && can_stack(settings.hevc, width, height)
    }

    /// Re-evaluate native size and stacked colour restores while idle. Returns true if reopen is needed.
    pub(super) fn maybe_restore_idle(
        &mut self,
        cx: &mut Context<'_>,
        full_size: (usize, usize),
        current_size: (usize, usize),
        level_frames: bool,
        idle: bool,
        now: Instant,
    ) -> bool {
        let pol = policy(priority_of(cx.shared));
        let still = self.last_picture.map_or(Duration::ZERO, |source| source.elapsed());
        let climbing = cx.shared.climbing.load(Ordering::Relaxed);
        let mut reopen = false;
        if idle
            && cx.settings.auto_size
            && pol.allow_auto_size
            && cx.settings.height.is_some_and(|height| height < cx.native_height)
            && !climbing
            && level_frames
            && still >= self.native_restore_delay
            && self.opened_at.elapsed() >= self.native_restore_delay
        {
            self.settled = cx.settings.height.take();
            reopen = true;
        }
        // Check target dimensions after any native-size restore so both changes coalesce into one reopen.
        let (target_w, target_h) = if cx.settings.height.is_none() { full_size } else { current_size };
        let restore_colour = match pol.auto_chroma {
            AutoChroma::Off => false,
            AutoChroma::AlwaysFull => cx.settings.height.is_none() && can_stack(cx.settings.hevc, target_w, target_h),
            mode @ (AutoChroma::IdleOnly | AutoChroma::PreferFull) => {
                idle && cx.settings.height.is_none()
                    && !climbing
                    && (mode == AutoChroma::PreferFull || !cx.shared.held_back.load(Ordering::Relaxed))
                    && cx.settings.kbps >= pol.chroma_min_kbps
                    && self.last_motion.elapsed() >= Duration::from_millis(pol.restore_colour_ms)
                    && self.chroma_rest.over(now)
                    && can_stack(cx.settings.hevc, target_w, target_h)
            }
        };
        if cx.settings.auto_chroma && !cx.settings.full_chroma && restore_colour {
            cx.settings.full_chroma = true;
            reopen = true;
        }
        reopen
    }

    /// A large rate cut can leave even a single full-size keyframe too big for the new link.
    /// Returns true if the encoder must reopen.
    pub(super) fn fit_cut(&mut self, cx: &mut Context<'_>, has_h264_vaapi: bool, rate: u32) -> bool {
        if !cx.settings.auto_size || rate == 0 || rate >= cx.settings.kbps || rate >= cx.settings.kbps / 2 {
            return false;
        }
        let now = Instant::now();
        let pol = policy(priority_of(cx.shared));
        let repair = cx.shared.fresh.load(Ordering::Acquire) || cx.shared.recover.load(Ordering::Acquire);
        let demand = if self.weighed.span.is_zero() { 0.0 } else { rate::kbps(self.weighed.bytes, self.weighed.span) };
        if pol.prefer_fps_drop {
            if let Some(next_fps) = next_fps_down(cx.settings.fps, pol.min_auto_fps) {
                if now.duration_since(self.fps_changed_at) >= Duration::from_secs(2)
                    && (repair || demand > rate as f64 * 1.25)
                {
                    self.fps_failed = Some(self.fps_failed.map_or(rate, |prev| prev.min(rate)));
                    self.set_fps(cx.settings, next_fps, now);
                    self.fps_rest.begin(now);
                }
                return false;
            }
            if pol.auto_chroma == AutoChroma::PreferFull && cx.stacked && cx.settings.auto_chroma {
                cx.settings.kbps = rate;
                return self.drop_chroma(cx.settings, now);
            }
            if !pol.allow_auto_size {
                return false;
            }
        }
        // At the floor a further cut has no smaller step to record its cost.
        if cx.settings.height == HEIGHTS.last().copied() {
            let step = self.sizes.last_mut().unwrap();
            if !step.measured {
                step.failed = step.failed.min(rate);
            }
            return false;
        }
        if now.duration_since(self.opened_at) < Duration::from_secs(2) {
            return false;
        }
        // VA-API budgets each frame at the viewer's cap. For slower motion near the new budget,
        // try the measured cadence before paying for a resize and a keyframe.
        let fps = self.weighed.motion_fps(cx.settings.fps);
        if fps < cx.settings.fps
            && demand * RESIZE_SHARE <= rate as f64
            && has_h264_vaapi
            && !cx.shared.fresh.load(Ordering::Acquire)
            && cx.shared.confirmed.load(Ordering::Relaxed) != 0
        {
            self.motion_fps = fps;
            return false;
        }
        // A repair can cost a full keyframe even when preceding motion was cheap.
        if !repair && demand <= rate as f64 * 1.25 {
            return false;
        }
        let min_h = pol.min_auto_height(rate);
        if let Some(wanted) = next_height(cx.settings.height, cx.native_height, min_h, true, false, false)
            && Some(wanted) != cx.settings.height
        {
            self.settled = None;
            cx.settings.height = Some(wanted);
            if let Some(i) = HEIGHTS.iter().position(|&h| h == wanted) {
                let step = &mut self.sizes[i];
                step.rest.begin(now);
                if !step.measured {
                    step.failed = rate;
                }
            }
            cx.settings.kbps = rate;
            return true;
        }
        false
    }

    /// Track picture cadence and drop out of stacked 4:4:4 only after sustained motion.
    pub(super) fn note_motion(
        &mut self,
        settings: &mut Settings,
        shared: &Shared,
        stacked: bool,
        started: Instant,
    ) -> (Option<Duration>, bool) {
        let gap = self.last_picture.replace(started).map(|previous| started - previous);
        let exit_threshold = Duration::from_secs(1) / EXIT_COLOUR_FPS.min(settings.fps);
        let mut reopen = false;
        if gap.is_some_and(|gap| gap <= exit_threshold) {
            self.last_motion = started;
            self.motion_streak = self.motion_streak.saturating_add(1);
            if stacked
                && settings.auto_chroma
                && policy(priority_of(shared)).auto_chroma == AutoChroma::IdleOnly
                && self.motion_streak >= CHROMA_EXIT_STREAK
            {
                reopen = self.drop_chroma(settings, started);
            }
        } else if gap.is_some_and(|gap| gap > Duration::from_millis(250)) {
            self.motion_streak = 0;
        }
        if gap.is_some_and(|gap| gap < Duration::from_secs(1) / settings.fps * 5 / 4) {
            self.motion_fps = settings.fps;
        }
        (gap, reopen)
    }

    /// Reconsider the frame rate, resolution and software preset over a window of new pictures.
    /// Returns true if the encoder must reopen.
    pub(super) fn weigh_effort(
        &mut self,
        cx: &mut Context<'_>,
        is_gpu: bool,
        gap: Option<Duration>,
        took: Duration,
        coarse: bool,
        poor: bool,
    ) -> bool {
        let now = Instant::now();
        let interval = Duration::from_secs(1) / cx.settings.fps;
        self.weighed.span += gap.unwrap_or(interval);
        let climbing = cx.shared.climbing.load(Ordering::Relaxed);
        if climbing {
            self.needs_rate = false;
        }
        self.warmup_frames = self.warmup_frames.saturating_add(1);
        let warming_up = self.warmup_frames <= IDR_WARMUP_FRAMES;
        self.weighed.frames += 1;
        self.weighed.coarse += (coarse && !climbing && !warming_up) as u32;
        self.weighed.poor += (poor && !climbing && !warming_up) as u32;
        self.weighed.time += took;

        let pol = policy(priority_of(cx.shared));
        let window = EFFORT_FRAMES.min(cx.settings.fps);
        let can_degrade = (pol.prefer_fps_drop
            && cx.settings.fps > pol.min_auto_fps
            && now.duration_since(self.fps_changed_at) >= Duration::from_secs(2))
            || (pol.allow_auto_size
                && cx.settings.height != pol.min_auto_height(cx.settings.kbps)
                && cx.settings.height != HEIGHTS.last().copied()
                && now.duration_since(self.opened_at) >= pol.downscale_dwell);
        if cx.settings.auto_size
            && !climbing
            && can_degrade
            && self.weighed.poor >= window / 2
            && self.weighed.poor * 2 > self.weighed.frames
        {
            let sample = std::mem::take(&mut self.weighed);
            let cost = (sample.time / sample.frames)
                .max(Duration::from_micros(cx.shared.decode_micros.load(Ordering::Relaxed).into()));
            let mut reopen = false;
            self.adapt_size(cx, now, &sample, cost, true, &mut reopen);
            return reopen;
        }
        let reduced = cx.settings.auto_size
            && (cx.settings.height.is_some() || cx.settings.fps < self.requested_fps.min(STEADY_FPS));
        let sustained =
            reduced && self.weighed.span >= Duration::from_secs(1) && self.weighed.cadence(cx.settings.fps).is_some();
        if (self.weighed.frames < window && !sustained) || (reduced && climbing) {
            return false;
        }
        let weighed = std::mem::take(&mut self.weighed);
        let average = weighed.time / weighed.frames;
        let mostly_coarse = weighed.coarse * 2 > weighed.frames;
        if cx.settings.fps > STEADY_FPS && average > interval {
            self.effort_rest.begin(now);
            self.set_fps(cx.settings, STEADY_FPS, now);
            return false;
        }
        if cx.settings.fps < self.requested_fps
            && !pol.prefer_fps_drop
            && self.effort_rest.over(now)
            && average * STEP_COST < Duration::from_secs(1) / self.requested_fps
        {
            self.set_fps(cx.settings, self.requested_fps, now);
            return false;
        }
        self.needs_rate = false;
        if climbing {
            return false;
        }
        let cost = average.max(Duration::from_micros(cx.shared.decode_micros.load(Ordering::Relaxed).into()));
        let mut reopen = false;
        let defer_effort =
            cx.settings.auto_size && self.adapt_size(cx, now, &weighed, cost, mostly_coarse, &mut reopen);
        if is_gpu {
            return reopen;
        }
        self.motion_fps = weighed.motion_fps(cx.settings.fps);
        if defer_effort {
            return reopen;
        }
        let effort = next_effort(self.effort, average, interval / 2, mostly_coarse, self.effort_rest.over(now));
        if effort != self.effort {
            if effort < self.effort {
                self.effort_rest.begin(now);
            }
            self.effort = effort;
            reopen = true;
        }
        reopen
    }

    /// A size/FPS change or a request for more bandwidth takes priority over tuning the encoder.
    pub(super) fn adapt_size(
        &mut self,
        cx: &mut Context<'_>,
        now: Instant,
        sample: &Weighed,
        cost: Duration,
        coarse: bool,
        reopen: &mut bool,
    ) -> bool {
        let pol = policy(priority_of(cx.shared));
        let cadence = sample.cadence(cx.settings.fps);
        let interval = Duration::from_secs(1) / sample.motion_fps(cx.settings.fps);
        let poor = sample.poor * 2 > sample.frames || cost > interval;
        let (height, rate) = (cx.settings.height, cx.settings.kbps);

        if poor {
            if pol.prefer_fps_drop
                && let Some(next_fps) = next_fps_down(cx.settings.fps, pol.min_auto_fps)
            {
                self.fps_failed = Some(self.fps_failed.map_or(rate, |prev| prev.max(rate)));
                self.fps_rest.begin(now);
                self.set_fps(cx.settings, next_fps, now);
                return true;
            }
            if pol.auto_chroma == AutoChroma::PreferFull && cx.stacked && cx.settings.auto_chroma {
                *reopen = self.drop_chroma(cx.settings, now);
                return true;
            }
        } else if !coarse {
            let max_fps = if cost * STEP_COST < Duration::from_secs(1) / self.requested_fps {
                self.requested_fps
            } else {
                self.requested_fps.min(STEADY_FPS)
            };
            if let Some(next_fps) = next_fps_up(cx.settings.fps, max_fps)
                && (self.fps_rest.over(now)
                    || self.fps_failed.is_some_and(|failed| rate as f64 >= failed as f64 * RECOVERY_GAIN))
                && sample.frames > 0
            {
                let bytes_per_frame = sample.bytes as f64 / sample.frames as f64;
                if bytes_per_frame * next_fps as f64 <= rate::bytes_per_second(rate) as f64 * UPSCALE_SHARE {
                    self.set_fps(cx.settings, next_fps, now);
                    return true;
                }
            }
            if height.is_none() {
                self.native_restore_delay = Duration::from_millis(pol.restore_native_ms);
            }
        }

        if !pol.allow_auto_size {
            return false;
        }
        // Only the first window after a still-picture refinement can restore the old size.
        let back = self.settled.take().filter(|_| poor);
        if back.is_some() {
            self.native_restore_delay =
                (self.native_restore_delay * 2).max(Duration::from_secs(4)).min(Duration::from_secs(30));
        }
        let step = |height| HEIGHTS.iter().position(|&h| Some(h) == height);
        let affordable = cost < interval / 2;
        let previous = step(height).map(|i| &self.sizes[i]);
        let rested = affordable
            && previous.is_some_and(|step| step.rest.over(now) || rate as f64 >= step.failed as f64 * RECOVERY_GAIN);
        let min_h = pol.min_auto_height(rate);
        let wanted =
            back.or_else(|| next_height(height, cx.native_height, min_h, poor, !coarse || cadence.is_some(), rested));
        if wanted == height {
            self.needs_rate = height.is_some() && !poor && !rested && affordable && cadence.is_some();
            return false;
        }
        let (from, to) = (height.unwrap_or(cx.native_height), wanted.unwrap_or(cx.native_height));
        if to > from {
            let recovered = cadence.is_some()
                && previous.is_some_and(|step| {
                    step.failed > 0 && rate as f64 >= step.failed as f64 * (to as f64 / from as f64).powi(2)
                });
            if !recovered && (coarse || !sample.fits(from, to, cadence.unwrap_or(cx.settings.fps), rate)) {
                self.needs_rate = true;
                return true;
            }
        } else if back.is_none() {
            if now.duration_since(self.opened_at) < pol.downscale_dwell {
                return false;
            }
            if let Some(i) = step(wanted) {
                let step = &mut self.sizes[i];
                step.rest.begin(now);
                step.failed = if step.measured { step.failed.max(rate) } else { rate };
                step.measured = true;
            }
        }
        cx.settings.height = wanted;
        *reopen = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_differentiate_priority_levels() {
        let levels = [25, 50, 100, 200, 400];
        let priorities: Vec<_> = levels.into_iter().map(Priority::from_patience).collect();
        for pair in priorities.windows(2) {
            assert!(policy(pair[0]).qp_offset > policy(pair[1]).qp_offset);
        }
        assert!(!policy(Priority::QualityFirst).allow_auto_size);
        assert!(policy(Priority::Quality).prefer_fps_drop);
        assert_eq!(policy(Priority::ResponseFirst).auto_chroma, AutoChroma::Off);
        assert_eq!(policy(Priority::QualityFirst).auto_chroma, AutoChroma::AlwaysFull);
        assert_eq!(levels.map(|p| policy(Priority::from_patience(p)).still_quality), [20, 18, 16, 14, 12]);
    }

    #[test]
    fn the_smallest_moving_buffer_holds_a_whole_frame() {
        for fps in MILLIS_PER_SECOND.div_ceil(LONGEST_BUFFER)..=MILLIS_PER_SECOND {
            let buffer = moving_buffer(0, fps);
            assert!(buffer * fps >= MILLIS_PER_SECOND && (buffer - 1) * fps < MILLIS_PER_SECOND);
        }
    }

    #[test]
    fn effort_recovers_after_a_rest_only_when_useful_and_affordable() {
        let (budget, quick, slow) = (Duration::from_millis(8), Duration::from_millis(3), Duration::from_millis(9));
        let next = |effort, time, coarse, rested| next_effort(effort, time, budget, coarse, rested);
        assert_eq!(next(1, slow, true, true), 0);
        assert_eq!(next(0, slow, true, false), 0);
        assert_eq!(next(0, quick, true, false), 0);
        assert_eq!(next(0, quick, false, true), 0);
        assert_eq!(next(0, budget / STEP_COST, true, true), 0);
        assert_eq!(next(0, quick, true, true), 1);
        assert_eq!(next(EFFORTS - 1, quick, true, true), EFFORTS - 1);
    }

    #[test]
    fn size_estimate_uses_video_cadence_but_ignores_idle_gaps() {
        let mut sample = Weighed { frames: 60, bytes: 600_000, span: Duration::from_secs(2), ..Weighed::default() };
        assert_eq!(sample.motion_fps(60), 30);
        assert_eq!(sample.motion_fps(120), 60);
        assert!(sample.fits(720, 1080, 30, 6500));
        assert!(!sample.fits(720, 1080, 60, 6500));
        sample.span += Duration::from_secs(2);
        assert_eq!(sample.cadence(60), None);
        assert_eq!(sample.motion_fps(60), 60);
    }

    #[test]
    fn auto_size_steps_down_on_a_weak_link_and_back_up_after_a_rest() {
        let screen = 1440; // 1080, 720, 540 and 360 are meaningful (<= 85% of 1440)
        let (poor, fine, coarse) = ((true, false), (false, true), (false, false));
        let next = |height, (poor, fine), rested| next_height(height, screen, Some(360), poor, fine, rested);
        assert_eq!(next(None, poor, false), Some(1080), "the screen's own size, then the largest step below it");
        assert_eq!(next(Some(1080), poor, false), Some(720));
        assert_eq!(next(Some(360), poor, false), Some(360), "nothing below the smallest");
        assert_eq!(next(Some(720), fine, false), Some(720), "not before the rest is over");
        assert_eq!(next(Some(720), fine, true), Some(1080));
        assert_eq!(next(Some(1080), fine, true), None, "back to the screen's own size");
        assert_eq!(next(None, fine, true), None);
        assert_eq!(next(None, coarse, true), None, "coarse but not poor: stays");
        assert_eq!(next(Some(720), coarse, true), Some(720), "and does not grow either");
        // A 1200-row screen skips 1080 (only 10% smaller) and starts at 720.
        assert_eq!(next_height(None, 1200, Some(360), true, false, false), Some(720));
        assert_eq!(
            next_height(None, 720, Some(360), true, false, false),
            Some(540),
            "a screen of 720 rows begins below it"
        );
        assert_eq!(next_height(None, 1200, None, true, false, false), None, "QualityFirst never shrinks");
    }
}
