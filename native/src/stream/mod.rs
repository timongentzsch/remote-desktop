//! Turns pictures of the screen into the video stream: each one is encoded, a still one is refined, and the
//! result is wrapped in FLV video tags for the sink. Where the pictures come from is the capture's business.

use std::ffi::c_int;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

mod convert;
mod encode;
mod flv;
mod record;
pub mod snapshot;

pub use encode::{PROBE, probe};
pub use flv::resume;

use crate::capture::{self, HEIGHTS, Output, Settings, Shape, Shared, Sink};
use crate::rate::{AutoChroma, Priority};
use convert::Shrinker;
use encode::{EFFORTS, Encoded, Encoder, LONGEST_BUFFER, STILL_QUALITY, Setup, Want};
use flv::Packet;

/// How many times a second a still picture is encoded again to bring it up to the quality target. Far fewer
/// than the frame rate, so that each of these frames may take a correspondingly larger share of the bitrate cap:
/// with a frame's ordinary share an encoder soon finds nothing it can add.
pub const REFINE_FPS: u32 = 10;
/// At most twenty seconds of still-picture refinements.
const REFINEMENTS: u32 = 20 * REFINE_FPS;
/// The longest the capture waits for the screen to change before it looks whether it is still wanted.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
const MILLIS_PER_SECOND: u32 = 1000;
const REFINE_INTERVAL: Duration = Duration::from_millis((MILLIS_PER_SECOND / REFINE_FPS) as u64);
/// Bound moving frames to 40% of the user's latency budget or at least one frame.
/// Still pictures can use the entire encoder buffer while refining.
fn moving_buffer(patience: u32, fps: u32) -> u32 {
    (patience * 2 / 5).clamp(MILLIS_PER_SECOND.div_ceil(fps), LONGEST_BUFFER)
}

/// Shift the encoder's moving quantiser target according to the user's Response/Quality preference.
fn target_quality(base: u32, priority: Priority) -> u32 {
    ((base as i32) + priority.qp_offset()).clamp((STILL_QUALITY + 2) as i32, 28) as u32
}

/// Ignore small fluctuations in repair overhead, which otherwise reconfigure the encoder every frame.
const RATE_GRANULARITY: u32 = 64;

/// Tells when refining a still picture has stopped paying. An encoder goes on spending a little on a picture
/// that does not change, and how much depends on its settings, the picture's size and the machine's cores, so
/// no size as such says "nothing changed". What does is that the frames have stopped getting smaller, at a
/// size far below what the bitrate lets a frame be: near that, they are still filling in detail.
#[derive(Default)]
pub struct Still {
    smallest: Option<usize>,
    level_frames: u32,
}

impl Still {
    /// How many frames in a row have to be level before the picture counts as finished,
    const LEVEL_FRAMES: u32 = 3;
    /// a frame being level when it has at least this many tenths of the smallest frame's size,
    const LEVEL_TENTHS: usize = 9;
    /// and far below what the bitrate allows when under this fraction of it.
    const FAR_BELOW: usize = 4;

    /// The share of a bitrate in kbit/s that one refinement may take, in bytes.
    pub fn share(kbps: u32) -> usize {
        crate::rate::bytes_per_second(kbps) as usize / REFINE_FPS as usize
    }

    /// Takes the size of the picture's latest frame, the share it could have taken and whether the cap's budget
    /// held it back; says whether the picture is finished. A frame held back says nothing of that: at a coarser
    /// quantiser than the picture already has an encoder adds nothing, and so sends small frames long before the
    /// picture is as good as it should be.
    pub fn finished(&mut self, size: usize, share: usize, held_back: bool) -> bool {
        if held_back {
            self.level_frames = 0;
            return false;
        }
        let level = self.smallest.is_some_and(|smallest| size * 10 >= smallest * Self::LEVEL_TENTHS);
        self.smallest = Some(self.smallest.map_or(size, |smallest| smallest.min(size)));
        self.level_frames = if level && size * Self::FAR_BELOW < share { self.level_frames + 1 } else { 0 };
        self.level_frames >= Self::LEVEL_FRAMES
    }
}

/// Raise software effort only if the estimated cost still fits half a frame interval.
/// Exclude startup and probes when judging quality. After a missed budget let the load settle before retrying.
const EFFORT_FRAMES: u32 = 60;
const STEP_COST: u32 = 2;

/// Fallback for high refresh rates the encoder cannot sustain, and quality-first FPS ladder.
const STEADY_FPS: u32 = 60;
const AUTO_FPS_STEPS: [u32; 5] = [120, 60, 30, 20, 15];
/// The effort a stream begins at: superfast, whose fewer bits are worth its little more time where that fits.
const FIRST_EFFORT: u32 = 1;
/// Ignore initial post-IDR VBV debt frames before judging sustained motion quality.
const IDR_WARMUP_FRAMES: u32 = 10;

/// Stacked colour doubles the pixel count. Save that work for still text in Auto.
const MIN_MOTION_FPS: u32 = 20;
/// Exit stacked 4:4:4 after sustained motion (several frames), while ignoring isolated pointer/caret ticks.
const EXIT_COLOUR_FPS: u32 = 10;
const CHROMA_EXIT_STREAK: u32 = 5;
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

/// A rest before trying again what had to be given up (see `REST`).
struct Rest {
    until: Instant,
    next: Duration,
}

impl Rest {
    fn new(now: Instant) -> Self {
        Self::with_initial(now, REST)
    }

    fn with_initial(now: Instant, initial: Duration) -> Self {
        Self { until: now, next: initial }
    }

    fn over(&self, now: Instant) -> bool {
        now >= self.until
    }

    /// Something was given up: the next try waits, longer than the last time.
    fn begin(&mut self, now: Instant) {
        self.begin_capped(now, REST_LIMIT);
    }

    fn begin_capped(&mut self, now: Instant, limit: Duration) {
        self.until = now + self.next;
        self.next = (self.next * 2).min(limit);
    }
}

/// Cooldown and bitrate at which the next larger picture failed.
struct SizeStep {
    rest: Rest,
    failed: u32,
    /// True once the next larger size actually produced poor motion at `failed`,
    /// rather than being estimated while skipping steps in `fit_cut`.
    measured: bool,
}

impl SizeStep {
    fn new(now: Instant) -> Self {
        Self { rest: Rest::new(now), failed: u32::MAX, measured: false }
    }
}

/// Leave room for motion and a keyframe when growing. Tolerate the same
/// margin before forcing a resize on a slower source.
const RESIZE_SHARE: f64 = 0.8;
/// Require slightly more headroom before upscaling resolution or frame rate.
const UPSCALE_SHARE: f64 = 0.7;
/// A larger budget can shorten the cooldown for a size that proved too expensive.
const RECOVERY_GAIN: f64 = 1.5;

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

/// Frame costs and quality since the last adaptation.
#[derive(Default)]
struct Weighed {
    frames: u32,
    coarse: u32,
    poor: u32,
    time: Duration,
    bytes: u64,
    span: Duration,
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
        per_second * growth <= crate::rate::bytes_per_second(kbps) as f64 * UPSCALE_SHARE
    }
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

/// What a frame is: a new picture of the screen, or the latest one encoded again to refine it. A client that
/// needs a frame to begin with is given the latest picture as a new one: at a moving picture's quality it is
/// smaller, and so there sooner, and refining makes it sharp from there.
#[derive(Clone, Copy, PartialEq)]
enum Frame {
    New,
    Refined,
}

pub struct Stream {
    pub settings: Settings,
    requested_fps: u32,
    pub shared: Arc<Shared>,
    /// Set by a capture whose pixels come red, green, blue, as some renderers read them, not blue, green, red.
    pub red_first: bool,
    sink: Sink,
    /// The size of the screen the encoder is open for.
    screen: (usize, usize),
    /// What shrinks the screen to the picture, and the shrunk copy, when the picture is smaller than the
    /// screen (see `Settings::height`).
    shrinker: Option<Shrinker>,
    /// A change of size, colour or effort takes effect on the next source picture, which a still screen's
    /// capture is `asked` for once.
    reopen: bool,
    asked: bool,
    /// The height that poor motion had come down to before a still picture went back to the screen's own.
    settled: Option<usize>,
    encoder: Option<Encoder>,
    /// Software preset and when a more expensive one can be retried.
    effort: u32,
    effort_rest: Rest,
    weighed: Weighed,
    /// Software rate control charges each picture for this many frames per second.
    motion_fps: u32,
    /// When capture supplied the last source picture. Refinement and recovery frames do not reset this clock.
    last_picture: Option<Instant>,
    /// Ignore isolated updates like a blinking caret when restoring full colour.
    last_motion: Instant,
    /// Each step remembers the rate at which the next larger picture failed.
    sizes: [SizeStep; HEIGHTS.len()],
    needs_rate: bool,
    /// Whether the open encoder's pictures carry full colour detail stacked in twice the height, and the
    /// full-size colour planes they are packed from (see convert.rs).
    stacked: bool,
    colour: Vec<u8>,
    /// Applied frame rate, quality and buffer. The active bitrate lives in settings.
    tuning: (u32, u32, u32),
    /// A bitrate cap can force a frame out coarser than wanted. The screen may then stay still, and no further
    /// frame would ever improve it, so the same picture is encoded again until that stops paying.
    refinements_left: u32,
    still: Still,
    /// When the latest frame, new or refined, was encoded, and the id the next one gets (see `capture::Frame`).
    encoded: Instant,
    next_id: u64,
    /// Sample before conversion and encoding, keeping the same move on refinements of this picture.
    touch_move: u32,
    /// How many encoders were opened, which tells a buffer on the GPU of an encoder gone (see `gpu_picture`).
    opened: u64,
    started: Instant,
    /// When the active encoder was opened and how many source pictures it has seen since then.
    opened_at: Instant,
    warmup_frames: u32,
    /// Quality-preference FPS adaptation state and cooldowns.
    fps_rest: Rest,
    fps_failed: u32,
    fps_changed_at: Instant,
    /// Sustained motion streak and cooldown before restoring stacked 4:4:4 colour.
    motion_streak: u32,
    chroma_rest: Rest,
    chroma_entered_at: Option<Instant>,
    /// Backoff for idle native-resolution restore if motion repeatedly triggers a downscale.
    native_restore_delay: Duration,
    last_priority: Priority,
    /// The pointer's shape as the session last heard of it.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pointer: Option<Shape>,
    /// Set once the stream is over: Ok when the sink went away, Err with the reason otherwise.
    pub ended: Option<Result<(), String>>,
}

impl Stream {
    pub fn new(settings: Settings, shared: Arc<Shared>, sink: Sink) -> Self {
        let now = Instant::now();
        let priority = Priority::from_patience(shared.patience.load(Ordering::Relaxed));
        Self {
            requested_fps: settings.fps,
            settings,
            shared,
            red_first: false,
            sink,
            screen: (0, 0),
            shrinker: None,
            reopen: false,
            asked: false,
            settled: None,
            encoder: None,
            effort: FIRST_EFFORT,
            effort_rest: Rest::new(now),
            weighed: Weighed::default(),
            motion_fps: 0,
            last_picture: None,
            last_motion: now,
            sizes: std::array::from_fn(|_| SizeStep::new(now)),
            needs_rate: false,
            stacked: false,
            colour: Vec::new(),
            tuning: (0, 0, 0),
            refinements_left: 0,
            still: Still::default(),
            encoded: now,
            next_id: 0,
            touch_move: 0,
            opened: 0,
            started: now,
            opened_at: now,
            warmup_frames: 0,
            fps_rest: Rest::with_initial(now, FPS_REST),
            fps_failed: u32::MAX,
            fps_changed_at: now,
            motion_streak: 0,
            chroma_rest: Rest::with_initial(now, CHROMA_REST),
            chroma_entered_at: None,
            native_restore_delay: priority.restore_native_after(),
            last_priority: priority,
            pointer: None,
            ended: None,
        }
    }

    fn priority(&self) -> Priority {
        Priority::from_patience(self.shared.patience.load(Ordering::Relaxed))
    }

    fn moving_patience(&self) -> u32 {
        match self.shared.patience.load(Ordering::Relaxed) {
            0 => 100,
            ms => ms,
        }
    }

    fn set_fps(&mut self, fps: u32, now: Instant) {
        self.settings.fps = fps;
        self.motion_fps = fps;
        self.fps_changed_at = now;
    }

    fn drop_chroma(&mut self, now: Instant) {
        self.settings.full_chroma = false;
        self.reopen = true;
        if self.chroma_entered_at.is_some_and(|at| now.duration_since(at) >= CHROMA_SETTLE_DURATION) {
            self.chroma_rest = Rest::with_initial(now, CHROMA_REST);
        }
        self.chroma_rest.begin_capped(now, CHROMA_REST_LIMIT);
        self.chroma_entered_at = None;
    }

    /// Apply changes to the Response/Quality preference immediately, both on login and mid-stream.
    fn sync_priority(&mut self, now: Instant) {
        let priority = self.priority();
        if priority == self.last_priority {
            return;
        }
        self.last_priority = priority;
        self.native_restore_delay = priority.restore_native_after();
        self.chroma_rest = Rest::with_initial(now, CHROMA_REST);
        if self.settings.auto_size {
            if !priority.allow_auto_size() && self.settings.height.is_some() {
                self.settings.height = None;
                self.settled = None;
                self.reopen = true;
            } else if let Some(min_h) = priority.min_auto_height(self.settings.kbps)
                && self.settings.height.is_some_and(|h| h < min_h)
            {
                let native = self.native_height();
                self.settings.height = (min_h < native && min_h * 100 <= native * 85).then_some(min_h);
                self.settled = None;
                self.reopen = true;
            }
        }
        if !priority.prefer_fps_drop() && self.settings.fps < self.requested_fps.min(STEADY_FPS) {
            self.set_fps(self.requested_fps.min(STEADY_FPS), now);
        }
        if self.settings.auto_chroma {
            match priority.auto_chroma_mode() {
                AutoChroma::Off if self.settings.full_chroma => {
                    self.settings.full_chroma = false;
                    self.reopen = true;
                }
                AutoChroma::AlwaysFull if !self.settings.full_chroma && self.settings.height.is_none() => {
                    let (w, h) = self.fit_display(self.screen);
                    if self.can_stack(w & !1, h & !1) {
                        self.settings.full_chroma = true;
                        self.reopen = true;
                    }
                }
                _ => {}
            }
        }
    }

    /// An agent may only see the display the user selected. Interactive viewers can fall back.
    pub fn choose<'a>(
        &self,
        screens: &'a [crate::screen::Screen],
    ) -> Result<Option<&'a crate::screen::Screen>, String> {
        let wanted = self.settings.screen.as_deref();
        let selected = crate::screen::choose(screens, wanted);
        if self.shared.granted_screen.as_ref().is_some_and(|screen| selected != Some(screen)) {
            return Err(snapshot::CHANGED.into());
        }
        Ok(selected)
    }

    /// Whether the capture should go on: nobody asked it to stop and the stream has not ended.
    pub fn wanted(&self) -> bool {
        !self.shared.stop.load(Ordering::Relaxed)
            && self.ended.is_none()
            && self.shared.snapshot.as_ref().is_none_or(|shot| !shot.expired())
    }

    /// The time between two frames at the wanted frame rate.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs(1) / self.settings.fps
    }

    /// Wait one extra interval before spending bits on a still image. A click or keystroke
    /// during a short pause would otherwise queue behind a large refinement.
    /// Also pace steady refinements at 5 Hz when the link is held back in Response/Balanced modes.
    fn refinement_interval(&self) -> Duration {
        let held_back = self.shared.held_back.load(Ordering::Relaxed) && !self.priority().prefer_fps_drop();
        if self.refinements_left == REFINEMENTS || held_back { REFINE_INTERVAL * 2 } else { REFINE_INTERVAL }
    }

    /// How long the capture may wait for the screen to change before it calls `refine` and looks at `wanted`
    /// again: a still screen sends nothing, so not long, and no longer than until the next refinement is due.
    pub fn patience(&self) -> Duration {
        // X11 and Windows poll again after delivering a frame. A completed
        // snapshot has no next frame to wait for.
        if self.ended.is_some() {
            return Duration::ZERO;
        }
        let refinement = if self.refinements_left > 0 {
            self.refinement_interval().saturating_sub(self.encoded.elapsed())
        } else {
            Duration::MAX
        };
        refinement.min(LONGEST_WAIT)
    }

    /// Encodes a new picture of the screen. `pixels` holds its rows, `stride` bytes apart, each pixel as blue,
    /// green, red and a fourth byte that is ignored.
    pub fn picture(&mut self, pixels: &[u8], stride: usize, width: usize, height: usize, movement: u32) {
        if let Some(shot) = &self.shared.snapshot {
            if let Err(error) = shot.save(pixels, stride, width, height, self.red_first) {
                self.ended = Some(Err(error));
            } else if shot.picture.get().is_some() {
                self.ended = Some(Ok(()));
            }
            return;
        }
        let started = Instant::now();
        let gap = self.note_motion(started);
        if !self.ready(width, height) {
            return;
        }
        let Some(encoder) = &mut self.encoder else { return };
        let (source, stride) = self.shrinker.as_mut().map_or((pixels, stride), |plan| plan.shrink(pixels, stride));
        let size = (encoder.width, if self.stacked { encoder.height / 2 } else { encoder.height });
        let stacked = self.stacked.then_some(&mut self.colour);
        convert::bgrx_to_yuv(source, stride, size, encoder.planes(), stacked, self.red_first);
        self.encode_picture(started, gap, movement);
    }

    fn repair_requested(&self) -> bool {
        self.shared.fresh.load(Ordering::Acquire) || self.shared.recover.load(Ordering::Acquire)
    }

    /// A large rate cut can leave even a single full-size keyframe
    /// too big for the new link. Step down gracefully according to the user's preference,
    /// never skipping multiple resolution steps or cascading right after a reopen.
    fn fit_cut(&mut self, rate: u32) {
        if !self.settings.auto_size || rate == 0 || rate >= self.settings.kbps || rate >= self.settings.kbps / 2 {
            return;
        }
        let now = Instant::now();
        let priority = self.priority();
        let sample = &self.weighed;
        let demand = if sample.span.is_zero() { 0.0 } else { crate::rate::kbps(sample.bytes, sample.span) };
        if priority.prefer_fps_drop() {
            if let Some(next_fps) = next_fps_down(self.settings.fps, priority.min_auto_fps()) {
                if now.duration_since(self.fps_changed_at) >= Duration::from_secs(2)
                    && (self.repair_requested() || demand > rate as f64 * 1.25)
                {
                    self.fps_failed = self.fps_failed.min(rate);
                    self.set_fps(next_fps, now);
                    self.fps_rest.begin_capped(now, FPS_REST_LIMIT);
                }
                return;
            }
            if priority.auto_chroma_mode() == AutoChroma::PreferFull && self.stacked && self.settings.auto_chroma {
                self.drop_chroma(now);
                self.settings.kbps = rate;
                return;
            }
            if !priority.allow_auto_size() {
                return;
            }
        }
        // At the floor a further cut has no smaller step to record its cost.
        if self.settings.height == HEIGHTS.last().copied() {
            let step = self.sizes.last_mut().unwrap();
            if !step.measured {
                step.failed = step.failed.min(rate);
            }
            return;
        }
        if now.duration_since(self.opened_at) < Duration::from_secs(2) {
            return;
        }
        // VA-API budgets each frame at the viewer's cap. For slower motion
        // near the new budget, try the measured cadence before paying for a
        // resize and a keyframe. A fast source restores the cap immediately.
        let fps = sample.motion_fps(self.settings.fps);
        if fps < self.settings.fps
            && demand * RESIZE_SHARE <= rate as f64
            && self.encoder.as_ref().is_some_and(|e| e.name == encode::VAAPI && e.codec == encode::Codec::H264)
            && !self.shared.fresh.load(Ordering::Acquire)
            && self.shared.confirmed.load(Ordering::Relaxed) != 0
        {
            self.motion_fps = fps;
            return;
        }
        // A repair can cost a full keyframe even when preceding motion was cheap.
        if !self.repair_requested() && demand <= rate as f64 * 1.25 {
            return;
        }
        let native = self.native_height();
        let min_h = priority.min_auto_height(rate);
        if let Some(wanted) = next_height(self.settings.height, native, min_h, true, false, false)
            && Some(wanted) != self.settings.height
        {
            self.settled = None;
            self.settings.height = Some(wanted);
            if let Some(i) = HEIGHTS.iter().position(|&h| h == wanted) {
                let step = &mut self.sizes[i];
                step.rest.begin(now);
                if !step.measured {
                    step.failed = rate;
                }
            }
            self.reopen = true;
            self.settings.kbps = rate;
        }
    }

    /// Open the encoder on the first frame or after a change of size or settings.
    fn ready(&mut self, width: usize, height: usize) -> bool {
        self.sync_priority(Instant::now());
        if self.encoder.is_some() {
            self.fit_cut(self.shared.kbps.load(Ordering::Relaxed));
        }
        if (self.encoder.is_none() || self.screen != (width, height) || self.reopen)
            && let Err(reason) = self.open(width, height)
        {
            self.ended = Some(Err(reason));
            return false;
        }
        true
    }

    /// Offer a GPU buffer and its encoder generation. Snapshots and stacked colour require CPU pixels.
    #[cfg(target_os = "linux")]
    pub fn prefers_gpu(&self) -> bool {
        self.shared.snapshot.is_none() && !self.stacked && self.encoder.as_ref().is_some_and(Encoder::has_gpu_buffer)
    }

    #[cfg(target_os = "linux")]
    pub fn gpu_buffer(&mut self, width: usize, height: usize) -> Option<(encode::GpuBuffer, u64)> {
        if self.shared.snapshot.is_some() || !self.ready(width, height) || self.stacked {
            return None;
        }
        let buffer = self.encoder.as_mut()?.gpu_buffer(width, height)?;
        Some((buffer, self.opened))
    }

    /// Return false if capture must request a fresh buffer after a resize or encoder change.
    #[cfg(target_os = "linux")]
    pub fn gpu_picture(&mut self, opened: u64, movement: u32) -> bool {
        let started = Instant::now();
        if opened != self.opened || self.reopen || !self.encoder.as_mut().is_some_and(Encoder::take_gpu_picture) {
            return false;
        }
        let gap = self.note_motion(started);
        self.encode_picture(started, gap, movement);
        true
    }

    /// Track picture cadence and drop out of stacked 4:4:4 only after sustained motion.
    fn note_motion(&mut self, started: Instant) -> Option<Duration> {
        let gap = self.last_picture.replace(started).map(|previous| started - previous);
        let exit_threshold = Duration::from_secs(1) / EXIT_COLOUR_FPS.min(self.settings.fps);
        if gap.is_some_and(|gap| gap <= exit_threshold) {
            self.last_motion = started;
            self.motion_streak = self.motion_streak.saturating_add(1);
            if self.stacked
                && self.settings.auto_chroma
                && self.priority().auto_chroma_mode() == AutoChroma::IdleOnly
                && self.motion_streak >= CHROMA_EXIT_STREAK
            {
                self.drop_chroma(started);
            }
        } else if gap.is_some_and(|gap| gap > Duration::from_millis(250)) {
            self.motion_streak = 0;
        }
        if gap.is_some_and(|gap| gap < self.frame_interval() * 5 / 4) {
            self.motion_fps = self.settings.fps;
        }
        gap
    }

    fn encode_picture(&mut self, started: Instant, gap: Option<Duration>, movement: u32) {
        self.touch_move = movement;
        self.refine_anew();
        if let Some((took, coarse, poor, bytes)) = self.encode(started, Frame::New) {
            self.weighed.bytes += bytes as u64;
            self.weigh_effort(gap, took, coarse, poor);
        }
    }

    fn frame_cost(&self, average: Duration) -> Duration {
        average.max(Duration::from_micros(self.shared.decode_micros.load(Ordering::Relaxed).into()))
    }

    /// Reconsider the frame rate, resolution and software preset over a window of new pictures.
    fn weigh_effort(&mut self, gap: Option<Duration>, took: Duration, coarse: bool, poor: bool) {
        if self.reopen {
            return;
        }
        let now = Instant::now();
        let interval = self.frame_interval();
        self.weighed.span += gap.unwrap_or(interval);
        let climbing = self.shared.climbing.load(Ordering::Relaxed);
        if climbing {
            self.needs_rate = false;
        }
        self.warmup_frames = self.warmup_frames.saturating_add(1);
        let warming_up = self.warmup_frames <= IDR_WARMUP_FRAMES;
        self.weighed.frames += 1;
        self.weighed.coarse += (coarse && !climbing && !warming_up) as u32;
        self.weighed.poor += (poor && !climbing && !warming_up) as u32;
        self.weighed.time += took;
        // A collapsed link cannot wait a full window at the old resolution.
        // Require sustained poor motion past the dwell period, never just post-IDR VBV debt.
        let priority = self.priority();
        let window = EFFORT_FRAMES.min(self.settings.fps);
        let can_degrade = (priority.prefer_fps_drop()
            && self.settings.fps > priority.min_auto_fps()
            && now.duration_since(self.fps_changed_at) >= Duration::from_secs(2))
            || (priority.allow_auto_size()
                && self.settings.height != priority.min_auto_height(self.settings.kbps)
                && self.settings.height != HEIGHTS.last().copied()
                && now.duration_since(self.opened_at) >= priority.downscale_dwell());
        if self.settings.auto_size
            && !climbing
            && can_degrade
            && self.weighed.poor >= window / 2
            && self.weighed.poor * 2 > self.weighed.frames
        {
            let sample = std::mem::take(&mut self.weighed);
            let cost = self.frame_cost(sample.time / sample.frames);
            self.adapt_size(now, &sample, cost, true);
            return;
        }
        // At a reduced size or reduced FPS, one second of sustained motion is enough to
        // reassess detail even when the source runs below the viewer's cap.
        // Keep the sample through a probe so we use its resulting budget.
        let reduced = self.settings.auto_size
            && (self.settings.height.is_some() || self.settings.fps < self.requested_fps.min(STEADY_FPS));
        let sustained =
            reduced && self.weighed.span >= Duration::from_secs(1) && self.weighed.cadence(self.settings.fps).is_some();
        if (self.weighed.frames < window && !sustained) || (reduced && climbing) {
            return;
        }
        let weighed = std::mem::take(&mut self.weighed);
        let average = weighed.time / weighed.frames;
        let mostly_coarse = weighed.coarse * 2 > weighed.frames;
        // Share the software preset cooldown. A slower source alone says
        // nothing about how quickly the next gesture can be encoded.
        if self.settings.fps > STEADY_FPS && average > interval {
            self.effort_rest.begin(now);
            self.set_fps(STEADY_FPS, now);
            return;
        }
        if self.settings.fps < self.requested_fps
            && !priority.prefer_fps_drop()
            && self.effort_rest.over(now)
            && average * STEP_COST < Duration::from_secs(1) / self.requested_fps
        {
            self.set_fps(self.requested_fps, now);
            return;
        }
        self.needs_rate = false;
        if climbing {
            return;
        }
        let cost = self.frame_cost(average);
        let defer_effort = self.settings.auto_size && self.adapt_size(now, &weighed, cost, mostly_coarse);
        if self.encoder.as_ref().is_none_or(|encoder| encoder.gpu) {
            return;
        }
        // Keep tracking slower sources while waiting for a larger picture.
        // Rapid updates restore the configured cap in encode_picture.
        self.motion_fps = weighed.motion_fps(self.settings.fps);
        if defer_effort {
            return;
        }
        let effort = next_effort(self.effort, average, interval / 2, mostly_coarse, self.effort_rest.over(now));
        if effort != self.effort {
            if effort < self.effort {
                self.effort_rest.begin(now);
            }
            self.effort = effort;
            self.reopen = true;
        }
    }

    /// A size/FPS change or a request for more bandwidth takes priority over tuning the encoder.
    fn adapt_size(&mut self, now: Instant, sample: &Weighed, cost: Duration, coarse: bool) -> bool {
        let priority = self.priority();
        let cadence = sample.cadence(self.settings.fps);
        let interval = Duration::from_secs(1) / sample.motion_fps(self.settings.fps);
        let poor = sample.poor * 2 > sample.frames || cost > interval;
        let (height, rate) = (self.settings.height, self.settings.kbps);

        if poor {
            if priority.prefer_fps_drop()
                && let Some(next_fps) = next_fps_down(self.settings.fps, priority.min_auto_fps())
            {
                self.fps_failed = if self.fps_failed == u32::MAX { rate } else { self.fps_failed.max(rate) };
                self.fps_rest.begin_capped(now, FPS_REST_LIMIT);
                self.set_fps(next_fps, now);
                return true;
            }
            if priority.auto_chroma_mode() == AutoChroma::PreferFull && self.stacked && self.settings.auto_chroma {
                self.drop_chroma(now);
                return true;
            }
        } else if !coarse {
            let max_fps = if cost * STEP_COST < Duration::from_secs(1) / self.requested_fps {
                self.requested_fps
            } else {
                self.requested_fps.min(STEADY_FPS)
            };
            if let Some(next_fps) = next_fps_up(self.settings.fps, max_fps)
                && (self.fps_rest.over(now) || rate as f64 >= self.fps_failed as f64 * RECOVERY_GAIN)
                && sample.frames > 0
            {
                let bytes_per_frame = sample.bytes as f64 / sample.frames as f64;
                if bytes_per_frame * next_fps as f64 <= crate::rate::bytes_per_second(rate) as f64 * UPSCALE_SHARE {
                    self.set_fps(next_fps, now);
                    return true;
                }
            }
            if height.is_none() {
                self.native_restore_delay = priority.restore_native_after();
            }
        }

        if !priority.allow_auto_size() {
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
        let native = self.native_height();
        let min_h = priority.min_auto_height(rate);
        let wanted = back.or_else(|| next_height(height, native, min_h, poor, !coarse || cadence.is_some(), rested));
        if wanted == height {
            // Sustained motion at a reduced size can look fine while using very few bits.
            // Keep testing capacity during cooldown, without reopening the encoder early.
            self.needs_rate = height.is_some() && !poor && !rested && affordable && cadence.is_some();
            return false;
        }
        let (from, to) = (height.unwrap_or(native), wanted.unwrap_or(native));
        if to > from {
            // A quality-targeted encoder can spend the entire recovered budget at the low
            // resolution. Retry once the rate per pixel beats the last failed attempt.
            let recovered = cadence.is_some()
                && previous.is_some_and(|step| {
                    step.failed > 0 && rate as f64 >= step.failed as f64 * (to as f64 / from as f64).powi(2)
                });
            if !recovered && (coarse || !sample.fits(from, to, cadence.unwrap_or(self.settings.fps), rate)) {
                self.needs_rate = true;
                return true;
            }
        } else if back.is_none() {
            if now.duration_since(self.opened_at) < priority.downscale_dwell() {
                return false;
            }
            if let Some(i) = step(wanted) {
                let step = &mut self.sizes[i];
                step.rest.begin(now);
                step.failed = if step.measured { step.failed.max(rate) } else { rate };
                step.measured = true;
            }
        }
        self.settings.height = wanted;
        self.reopen = true;
        true
    }

    /// Starts refining the latest picture from the beginning: it is new, or a client begins with it.
    fn refine_anew(&mut self) {
        (self.refinements_left, self.still) = (REFINEMENTS, Still::default());
    }

    /// Refines the current picture while idle. Returns true once if capture must supply native pixels
    /// to apply new encoder settings and the desktop has stopped producing frames on its own. Until it
    /// does, the encoder that is open goes on serving a client that needs a frame.
    pub fn refine(&mut self) -> bool {
        let now = Instant::now();
        self.sync_priority(now);
        let priority = self.priority();
        let Some(encoder) = &self.encoder else { return false };
        let idle = self.encoded.elapsed() >= self.refinement_interval();
        let still = self.last_picture.map_or(Duration::ZERO, |source| source.elapsed());
        let native_height = self.native_height();
        let climbing = self.shared.climbing.load(Ordering::Relaxed);
        if idle
            && self.settings.auto_size
            && priority.allow_auto_size()
            && self.settings.height.is_some_and(|height| height < native_height)
            && !climbing
            && self.still.level_frames >= Still::LEVEL_FRAMES
            && still >= self.native_restore_delay
            && self.opened_at.elapsed() >= self.native_restore_delay
        {
            // A stationary desktop can spend the whole refinement budget on a single native image.
            self.settled = self.settings.height.take();
            self.reopen = true;
        }
        // Start Auto at low latency. Spend extra bits on fine colour once motion stops (or always in QualityFirst).
        // Check target dimensions after any native-size restore so both changes coalesce into one reopen.
        let (target_w, target_h) = if self.settings.height.is_none() {
            let (w, h) = self.fit_display(self.screen);
            (w & !1, h & !1)
        } else {
            (encoder.width, encoder.height)
        };
        let restore_colour = match priority.auto_chroma_mode() {
            AutoChroma::Off => false,
            AutoChroma::AlwaysFull => self.settings.height.is_none() && self.can_stack(target_w, target_h),
            mode @ (AutoChroma::IdleOnly | AutoChroma::PreferFull) => {
                idle && self.settings.height.is_none()
                    && !climbing
                    && (mode == AutoChroma::PreferFull || !self.shared.held_back.load(Ordering::Relaxed))
                    && self.settings.kbps >= priority.chroma_min_kbps()
                    && self.last_motion.elapsed() >= priority.restore_colour_after()
                    && self.chroma_rest.over(now)
                    && self.can_stack(target_w, target_h)
            }
        };
        if self.settings.auto_chroma && !self.settings.full_chroma && restore_colour {
            self.settings.full_chroma = true;
            self.reopen = true;
        }
        if self.reopen && idle && !self.asked {
            self.asked = true;
            return true;
        }
        if self.repair_requested() {
            self.refine_anew();
            self.encode(Instant::now(), Frame::New);
        } else if self.refinements_left > 0 && idle {
            self.refinements_left -= 1;
            self.encode(Instant::now(), Frame::Refined);
        }
        false
    }

    /// Apply the same browser display cap to actual frames and candidate sizes.
    fn fit_display(&self, (width, height): (usize, usize)) -> (usize, usize) {
        let longer = width.max(height);
        match self.settings.longest {
            Some(limit) if limit < longer => (width * limit / longer, height * limit / longer),
            _ => (width, height),
        }
    }

    fn native_height(&self) -> usize {
        self.fit_display(self.screen).1
    }

    /// Full colour doubles the encoded height and must still fit the decoder.
    fn can_stack(&self, width: usize, height: usize) -> bool {
        let most = if self.settings.hevc { STACKED_MOST_HEVC } else { STACKED_MOST };
        2 * width * height <= most
    }

    /// Open the encoder and send its decoder configuration.
    fn open(&mut self, width: usize, height: usize) -> Result<(), String> {
        // Release the old hardware session before asking for a new one; some encoders admit just one.
        self.encoder = None;
        // A slow stacked picture says nothing about decoding the new format.
        self.shared.decode_micros.store(0, Ordering::Relaxed);
        self.needs_rate = false;
        self.weighed = Weighed::default();
        if self.screen != (width, height) {
            self.screen = (width, height);
            self.put_out(Output::ScreenSize(width, height));
        }
        (self.reopen, self.asked) = (false, false);
        let (width, height) = match self.settings.height {
            Some(most) if height > most => (width * most / height, most),
            _ => (width, height),
        };
        let (width, height) = self.fit_display((width, height));
        let shrinking = (width, height) != self.screen;
        // 4:2:0 needs even dimensions; an odd last row or column is dropped.
        let (width, height) = (width & !1, height & !1);
        self.shrinker = if shrinking { Some(Shrinker::new(self.screen, (width, height))?) } else { None };
        let (fps, kbps) = (self.settings.fps, self.settings.kbps);
        let priority = self.priority();
        if self.settings.auto_chroma {
            match priority.auto_chroma_mode() {
                AutoChroma::Off => self.settings.full_chroma = false,
                AutoChroma::AlwaysFull if self.can_stack(width, height) => self.settings.full_chroma = true,
                _ => {}
            }
        }
        self.stacked = self.settings.full_chroma && self.can_stack(width, height);
        let buffer = moving_buffer(self.moving_patience(), fps);
        let encoded_height = if self.stacked { 2 * height } else { height };
        let setup = Setup {
            hevc: self.settings.hevc as c_int,
            buffer: buffer as c_int,
            ..Setup::new(width, encoded_height, fps, kbps, self.effort)
        };
        let mut encoder = Encoder::open(setup).ok_or("could not open the encoder")?;
        let now = Instant::now();
        self.opened += 1;
        self.opened_at = now;
        self.warmup_frames = 0;
        self.chroma_entered_at = self.stacked.then_some(now);
        self.motion_fps = fps;
        let quality = target_quality(encoder.moving_quality, priority);
        if quality != encoder.moving_quality {
            let _ = encoder.set_rate(kbps, fps, quality, buffer);
        }
        self.tuning = (fps, quality, buffer);
        let how = match (encoder.gpu, self.effort) {
            (true, _) => format!("as {} on the GPU with {}", encoder.codec.name(), encoder.name),
            (false, effort) => format!("with x264, effort {effort} of {}", EFFORTS - 1),
        };
        let colour = if self.stacked { "4:4:4, stacked in 4:2:0," } else { "4:2:0" };
        warn!("encoding {width}x{height} {colour} {how}");
        if self.opened == 1 {
            self.put_out(Output::Video(flv::HEADER.to_vec(), None));
        }
        let configuration = flv::configuration(&mut encoder, self.stacked, self.started);
        self.put_out(Output::Video(configuration, None));
        self.encoder = Some(encoder);
        Ok(())
    }

    /// Encodes the picture currently in the encoder's planes, as `frame` says to, and sends it.
    /// Says how long that took since `started`, sending apart, and whether the frame came out coarse, and poor.
    fn encode(&mut self, started: Instant, frame: Frame) -> Option<(Duration, bool, bool, usize)> {
        let recover = self.shared.recover.swap(false, Ordering::Acquire);
        let confirmed = self.shared.confirmed.load(Ordering::Relaxed).checked_sub(1);
        let want = if self.shared.fresh.swap(false, Ordering::Relaxed) {
            Want::Keyframe
        } else if recover {
            if confirmed.is_some() { Want::Recover } else { Want::Keyframe }
        } else {
            Want::Next
        };
        self.sync_priority(started);
        let priority = self.priority();
        let patience_ms = self.moving_patience();
        let encoder = self.encoder.as_mut()?;
        // The session may allow another bitrate by now, and refining goes at another pace and quality.
        let wanted = match self.shared.kbps.load(Ordering::Relaxed) {
            0 => self.settings.kbps,
            kbps => kbps,
        };
        let (fps, quality, buffer) = match frame {
            Frame::New => {
                let fps = self.motion_fps;
                (fps, target_quality(encoder.moving_quality, priority), moving_buffer(patience_ms, fps))
            }
            Frame::Refined => (REFINE_FPS, priority.still_quality(), LONGEST_BUFFER),
        };
        let retune =
            self.tuning != (fps, quality, buffer) || self.settings.kbps.abs_diff(wanted) > wanted / RATE_GRANULARITY;
        if retune && encoder.set_rate(wanted, fps, quality, buffer) {
            self.tuning = (fps, quality, buffer);
            self.settings.kbps = wanted;
        }
        let id = self.next_id;
        self.next_id += 1;
        let codec = encoder.codec;
        let Encoded { unit, keyframe, coarse, held_back, poor, recovered } = encoder.encode(id, want, confirmed)?;
        let size = unit.len();
        let time = self.started.elapsed().as_millis() as u32;
        let tag = flv::tag(Packet::Frame { keyframe, movement: self.touch_move }, codec, time, unit);
        // A client that lost its place in the stream is told again how to decode, and begins anew with this frame,
        // unless the frame goes on from one it has.
        if want != Want::Next && !recovered {
            let configuration = flv::configuration(encoder, self.stacked, self.started);
            self.put_out(Output::Video(configuration, None));
        }
        let took = started.elapsed();
        self.shared.encode_micros.store(took.as_micros() as u32, Ordering::Relaxed);
        // Only a new picture says whether the bitrate holds the video back: a refined one aims higher than that.
        if frame == Frame::New && (coarse || poor || self.needs_rate) {
            self.shared.coarse.fetch_add(1, Ordering::Relaxed);
        }
        if self.still.finished(size, Still::share(self.settings.kbps), held_back) {
            self.refinements_left = 0;
        }
        self.encoded = Instant::now();
        let after = if recovered { confirmed } else { None };
        self.put_out(Output::Video(tag, Some(capture::Frame { id, after })));
        Some((took, coarse, poor, size))
    }

    /// Passes the pointer's shape on, unless it is the one passed on last.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // macOS tells the client no pointer shapes yet
    pub fn pointer(&mut self, shape: &Shape) {
        if !self.settings.cursor && self.pointer.as_ref() != Some(shape) {
            self.put_out(Output::Pointer(shape));
            self.pointer = Some(shape.clone());
        }
    }

    fn put_out(&mut self, output: Output) {
        if !(self.sink)(output) {
            self.ended.get_or_insert(Ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESTORE_COLOUR_AFTER: Duration = Duration::from_secs(5);
    const RESTORE_NATIVE_AFTER: Duration = Duration::from_secs(5);

    #[test]
    fn the_smallest_moving_buffer_holds_a_whole_frame() {
        for fps in MILLIS_PER_SECOND.div_ceil(LONGEST_BUFFER)..=MILLIS_PER_SECOND {
            let buffer = moving_buffer(0, fps);
            assert!(buffer * fps >= MILLIS_PER_SECOND && (buffer - 1) * fps < MILLIS_PER_SECOND);
        }
    }

    #[test]
    fn a_still_picture_is_finished_when_its_frames_stop_shrinking() {
        let share = Still::share(3000);
        let finished_after = |sizes: &[usize]| {
            let mut still = Still::default();
            sizes.iter().position(|&size| still.finished(size, share, false)).map(|index| index + 1)
        };
        assert_eq!(finished_after(&[60000, 30000, 9000, 900, 200, 150, 150, 150, 150]), Some(9), "at its floor");
        // x264 at its highest effort goes on spending some kilobytes a frame, in a cycle.
        assert_eq!(finished_after(&[60000, 20000, 4000, 2962, 2925, 3091, 2962]), Some(7));
        assert_eq!(finished_after(&[30000; 50]), None, "frames at the limit are still filling in detail");
        assert_eq!(finished_after(&[9000, 5000, 3000, 1800, 1000, 600]), None, "frames getting smaller are too");
        let mut still = Still::default();
        let held_back = (0..5).any(|_| still.finished(20, share, true));
        assert!(!held_back, "tiny frames the cap held back do not finish the picture");
    }

    #[test]
    fn slow_content_does_not_cap_future_motion_but_a_slow_encoder_does() {
        let settings = Settings { fps: 120, auto_size: false, ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        for (cost, expected) in [(6, 120), (11, 60), (3, 60), (2, 120)] {
            if cost == 2 {
                stream.effort_rest.until = Instant::now();
            }
            for _ in 0..EFFORT_FRAMES {
                stream.weigh_effort(Some(Duration::from_secs(1) / 60), Duration::from_millis(cost), false, false);
            }
            assert_eq!(stream.settings.fps, expected);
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
    fn auto_colour_starts_light_sharpens_idle_text_and_steps_back_on_motion() {
        let settings = Settings { auto_chroma: true, kbps: 3000, ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        assert!(!stream.can_stack(3840, 2160));
        let pixels = vec![90; 128 * 128 * 4];
        let picture = |stream: &mut Stream| stream.picture(&pixels, 128 * 4, 128, 128, 0);
        picture(&mut stream);
        assert!(!stream.stacked);
        stream.last_motion = Instant::now() - RESTORE_COLOUR_AFTER;
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.last_picture = Some(stream.encoded);
        assert!(stream.refine());
        assert!(!stream.refine());
        picture(&mut stream);
        assert!(stream.stacked);
        for _ in 0..CHROMA_EXIT_STREAK {
            stream.last_picture = Some(Instant::now() - Duration::from_millis(16));
            picture(&mut stream);
        }
        assert!(!stream.reopen);
        assert!(!stream.stacked);
    }

    #[test]
    fn display_capped_idle_does_not_reopen_and_native_plus_chroma_coalesce() {
        let settings = Settings { longest: Some(1280), ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (3840, 2160);
        stream.encoder = Encoder::open(Setup::new(1280, 720, 60, 2000, 0));
        stream.last_picture = Some(Instant::now() - RESTORE_NATIVE_AFTER);
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.still.level_frames = Still::LEVEL_FRAMES;
        assert!(!stream.refine(), "display-capped native height is already 720");

        let settings = Settings { auto_chroma: true, height: Some(540), kbps: 3000, ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1280, 720);
        stream.encoder = Encoder::open(Setup::new(960, 540, 60, 3000, 0));
        stream.opened_at = Instant::now() - RESTORE_NATIVE_AFTER;
        stream.last_motion = Instant::now() - RESTORE_COLOUR_AFTER;
        stream.last_picture = Some(Instant::now() - RESTORE_NATIVE_AFTER);
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.still.level_frames = Still::LEVEL_FRAMES;
        assert!(stream.refine(), "restores native size and full colour in one reopen");
        assert!(stream.settings.height.is_none() && stream.settings.full_chroma);
    }

    #[test]
    fn scrolling_at_ten_fps_exits_stacked_colour() {
        let settings = Settings { auto_chroma: true, full_chroma: true, ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        let pixels = vec![90; 128 * 128 * 4];
        stream.picture(&pixels, 128 * 4, 128, 128, 0);
        assert!(stream.stacked);
        // One isolated frame does not flap 4:4:4.
        stream.last_picture = Some(Instant::now() - Duration::from_millis(90));
        stream.picture(&pixels, 128 * 4, 128, 128, 0);
        assert!(stream.stacked);
        for _ in 1..CHROMA_EXIT_STREAK {
            stream.last_picture = Some(Instant::now() - Duration::from_millis(90));
            stream.picture(&pixels, 128 * 4, 128, 128, 0);
        }
        assert!(!stream.stacked);
    }

    /// A stream's settings with Size on Auto and nothing else asked for.
    fn auto_size_settings() -> Settings {
        Settings {
            kbps: 2000,
            fps: 60,
            cursor: false,
            full_chroma: false,
            auto_chroma: false,
            height: None,
            auto_size: true,
            longest: None,
            screen: None,
            virtual_window: None,
            hevc: false,
        }
    }

    #[test]
    fn only_large_cuts_shrink_auto_size_one_step_at_a_time() {
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let mut stream = Stream::new(auto_size_settings(), shared, Box::new(|_| true));
        stream.screen = (1920, 1080);
        stream.opened_at = Instant::now() - Duration::from_secs(3);
        stream.settled = Some(720);
        stream.fit_cut(0);
        stream.fit_cut(1500);
        stream.settings.auto_size = false;
        stream.fit_cut(500);
        assert!(!stream.reopen);
        stream.settings.auto_size = true;
        stream.weighed.span = Duration::from_secs(1);
        stream.weighed.bytes = crate::rate::bytes_per_second(500);
        stream.fit_cut(500);
        assert!(!stream.reopen, "the new budget still fits");
        stream.weighed.bytes *= 2;
        stream.fit_cut(500);
        assert!(stream.reopen);
        assert_eq!(stream.settled, None);
        assert_eq!(stream.settings.height, Some(720), "steps one meaningful rung at a time");
        assert_eq!(stream.settings.kbps, 500);

        stream.reopen = false;
        stream.shared.recover.store(true, Ordering::Relaxed);
        stream.weighed = Weighed::default();
        stream.fit_cut(200);
        assert_eq!(stream.settings.height, Some(540));
    }

    #[test]
    fn a_marginal_cut_can_use_spare_frame_time_until_motion_accelerates() {
        let settings = Settings { kbps: 4000, ..auto_size_settings() };
        let shared = Arc::new(Shared::default());
        let mut stream = Stream::new(settings, shared.clone(), Box::new(|_| true));
        stream.open(640, 720).unwrap();
        stream.opened_at = Instant::now() - Duration::from_secs(3);
        shared.confirmed.store(1, Ordering::Relaxed);
        stream.weighed = Weighed {
            span: Duration::from_secs(1),
            frames: 30,
            bytes: crate::rate::bytes_per_second(1400),
            ..Weighed::default()
        };
        stream.fit_cut(1200);
        if stream.encoder.as_ref().unwrap().name == encode::VAAPI {
            assert!(!stream.reopen);
            assert_eq!(stream.motion_fps, 30);
            stream.last_picture = Some(Instant::now());
            stream.picture(&vec![90; 640 * 720 * 4], 640 * 4, 640, 720, 0);
            assert_eq!(stream.motion_fps, 60);
            stream.fit_cut(500);
        } else {
            stream.fit_cut(500);
        }
        assert!(stream.reopen);
    }

    #[test]
    fn a_second_cut_at_the_floor_does_not_lock_out_intermediate_sizes() {
        let settings = Settings { kbps: 27_000, ..auto_size_settings() };
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let mut stream = Stream::new(settings, shared, Box::new(|_| true));
        stream.screen = (1920, 1080);
        stream.shared.recover.store(true, Ordering::Relaxed);
        for (rate, expected) in [(6_000, 720), (2_500, 540), (1_200, 360)] {
            stream.opened_at = Instant::now() - Duration::from_secs(3);
            stream.fit_cut(rate);
            assert_eq!(stream.settings.height, Some(expected));
        }
        stream.reopen = false;
        stream.opened_at = Instant::now() - Duration::from_secs(3);
        stream.fit_cut(500);
        assert!(!stream.reopen);

        stream.shared.climbing.store(true, Ordering::Relaxed);
        for _ in 0..EFFORT_FRAMES {
            stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, false, false);
        }
        assert!(!stream.reopen);
        stream.shared.climbing.store(false, Ordering::Relaxed);
        stream.settings.kbps = 3_000;
        stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, false, false);
        assert_eq!(stream.settings.height, Some(540));
    }

    #[test]
    fn floor_cut_preserves_measured_failure_of_larger_size() {
        let settings = Settings { kbps: 2_000, height: Some(540), ..auto_size_settings() };
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let mut stream = Stream::new(settings, shared, Box::new(|_| true));
        stream.screen = (1920, 1080);
        let now = Instant::now();
        stream.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(stream.adapt_size(now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(360));
        assert_eq!(stream.sizes.last().unwrap().failed, 2_000);
        stream.reopen = false;
        stream.fit_cut(500);
        assert_eq!(stream.sizes.last().unwrap().failed, 2_000);

        stream.settings.kbps = 1_000;
        let ok = Weighed { frames: EFFORT_FRAMES, span: Duration::from_secs(1), ..Weighed::default() };
        assert!(!stream.adapt_size(now, &ok, Duration::from_millis(1), false));
        assert_eq!(stream.settings.height, Some(360));
    }

    /// Retain only movement tags. A hosted capture stops after the first video frame.
    fn movement_tags(keep_going: bool) -> (Sink, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (send, receive) = std::sync::mpsc::channel();
        let sink: Sink = Box::new(move |output| {
            if let Output::Video(tag, Some(_)) = output {
                send.send(tag[8..11].to_vec()).unwrap();
                return keep_going;
            }
            true
        });
        (sink, receive)
    }

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn desktop_frame_echoes_input() {
        // Only capture automatically on a disposable hosted Windows runner.
        let hosted = cfg!(windows) && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted");
        if !hosted && std::env::var_os("RD_TEST_CAPTURE").is_none() {
            return;
        }
        let shared = Arc::new(Shared::default());
        shared.move_touch(42, || {});
        let (sink, receive) = movement_tags(false);
        crate::platform::capture(auto_size_settings(), shared, sink).unwrap();
        assert_eq!(receive.try_recv().unwrap(), [0, 0, 42]);
    }

    #[test]
    fn motion_resumes_at_the_encoders_target_after_refinement() {
        let shared = Arc::new(Shared::default());
        let mut stream = Stream::new(auto_size_settings(), shared, Box::new(|_| true));
        let picture = |stream: &mut Stream| stream.picture(&[90; 256 * 256 * 4], 256 * 4, 256, 256, 0);
        picture(&mut stream);
        let target = stream.encoder.as_ref().unwrap().moving_quality;
        assert_eq!(stream.tuning.1, target);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine());
        assert_eq!(stream.tuning.1, Priority::Balanced.still_quality());
        picture(&mut stream);
        assert_eq!(stream.tuning.1, target);
    }

    #[test]
    fn recovery_echoes_the_captured_move_even_if_input_has_advanced() {
        let shared = Arc::new(Shared::default());
        let (sink, frames) = movement_tags(true);
        let mut stream = Stream::new(auto_size_settings(), shared.clone(), sink);
        shared.move_touch(1, || {});
        let captured = shared.movement();
        shared.move_touch(2, || {});
        stream.picture(&[90; 64 * 64 * 4], 64 * 4, 64, 64, captured);
        shared.fresh.store(true, Ordering::Relaxed);
        stream.refine();
        assert_eq!(frames.try_iter().collect::<Vec<_>>(), [[0, 0, 1]; 2]);
    }

    #[test]
    fn rate_changes_accumulate_until_they_warrant_reconfiguration() {
        let shared = Arc::new(Shared::default());
        let mut stream = Stream::new(auto_size_settings(), shared.clone(), Box::new(|_| true));
        let start = stream.settings.kbps;
        let tolerance = start / RATE_GRANULARITY;
        for (change, expected) in [(0, start), (1, start), (tolerance + 1, start - tolerance - 1)] {
            shared.kbps.store(start - change, Ordering::Relaxed);
            stream.picture(&[90; 64 * 64 * 4], 64 * 4, 64, 64, 0);
            assert_eq!(stream.settings.kbps, expected);
        }
    }

    #[test]
    fn only_sustained_motion_requests_capacity_during_a_size_cooldown() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1080);
        let now = Instant::now();
        stream.opened_at = now - Duration::from_secs(10);
        let cost = Duration::from_millis(1);
        let mut sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(stream.adapt_size(now, &sample, cost, true));
        sample.poor = 0;
        for seconds in [10, 2, 10] {
            sample.span = Duration::from_secs(seconds);
            assert!(!stream.adapt_size(now, &sample, cost, false));
            assert_eq!(stream.settings.height, Some(720));
            assert_eq!(stream.needs_rate, seconds == 2);
        }
    }

    #[test]
    fn recovery_respects_each_failed_size_and_the_cost_of_more_pixels() {
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let mut stream = Stream::new(auto_size_settings(), shared, Box::new(|_| true));
        stream.screen = (1920, 1080);
        let mut motion = |rate, poor, bytes| {
            stream.settings.kbps = rate;
            stream.reopen = false; // stand in for opening the new size
            stream.opened_at = Instant::now() - Duration::from_secs(10);
            stream.warmup_frames = IDR_WARMUP_FRAMES;
            for _ in 0..EFFORT_FRAMES {
                stream.weighed.bytes += bytes;
                stream.weigh_effort(Some(Duration::from_secs(1)), Duration::from_millis(1), poor, poor);
            }
            stream.settings.height
        };
        assert_eq!(motion(15_000, true, 0), Some(720));
        assert_eq!(motion(1_500, true, 0), Some(540));
        assert_eq!(motion(500, true, 0), Some(360));
        assert_eq!(motion(2_000, false, 3_000), Some(360), "not enough room for 540p");
        assert_eq!(motion(4_000, false, 3_000), Some(540));
        assert_eq!(motion(12_000, false, 6_000), Some(720));
        assert_eq!(motion(16_000, false, 8_000), Some(720), "1080p failed at a similar rate");
        assert_eq!(motion(23_000, false, 8_000), None);
    }

    #[test]
    fn healthy_motion_retires_the_size_from_before_idle() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1080);
        stream.opened_at = Instant::now() - Duration::from_secs(10);
        stream.settled = Some(360);
        for poor in [false, true] {
            stream.warmup_frames = IDR_WARMUP_FRAMES;
            for _ in 0..EFFORT_FRAMES {
                stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, poor, poor);
            }
        }
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn waiting_for_a_larger_picture_still_tracks_source_cadence() {
        let settings = Settings { height: Some(540), ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        stream.open(128, 720).unwrap();
        for _ in 0..EFFORT_FRAMES {
            stream.weigh_effort(Some(Duration::from_millis(34)), Duration::ZERO, true, false);
        }
        assert!(stream.needs_rate && !stream.reopen);
        assert_eq!(stream.motion_fps, if stream.encoder.unwrap().gpu { 60 } else { 30 });
    }

    #[test]
    fn reduced_motion_recovers_after_one_active_second_and_a_completed_probe() {
        for (gap, probing, restored) in [(34, false, true), (34, true, false), (100, false, false)] {
            let settings = Settings { height: Some(540), ..auto_size_settings() };
            let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
            stream.screen = (1920, 1080);
            stream.shared.climbing.store(probing, Ordering::Relaxed);
            for _ in 0..30 {
                assert!(!stream.reopen);
                stream.weigh_effort(Some(Duration::from_millis(gap)), Duration::from_millis(1), false, false);
            }
            assert_eq!(stream.reopen, restored);
            if probing {
                stream.shared.climbing.store(false, Ordering::Relaxed);
                stream.weigh_effort(Some(Duration::from_millis(gap)), Duration::ZERO, false, false);
                assert_eq!(stream.settings.height, Some(720));
            }
        }
    }

    #[test]
    fn poor_motion_steps_down_early_but_a_keyframe_alone_does_not() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1080);
        stream.opened_at = Instant::now() - Duration::from_secs(10);
        stream.warmup_frames = IDR_WARMUP_FRAMES;
        for i in 1..=EFFORT_FRAMES / 2 {
            stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, true, true);
            assert_eq!(stream.reopen, i == EFFORT_FRAMES / 2);
        }
        assert_eq!(stream.settings.height, Some(720));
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
    fn sustained_motion_can_outgrow_a_saturated_low_resolution() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1080);
        let mut sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        let (now, cost) = (Instant::now(), Duration::from_millis(1));
        stream.opened_at = now - Duration::from_secs(10);
        stream.adapt_size(now, &sample, cost, true);
        assert_eq!(stream.settings.height, Some(720));
        stream.settings.kbps *= 3;
        sample.poor = 0;
        sample.span = Duration::from_secs(10);
        sample.bytes = crate::rate::bytes_per_second(stream.settings.kbps);
        stream.adapt_size(now, &sample, cost, false);
        assert_eq!(stream.settings.height, Some(720));
        sample.span = Duration::from_secs(2);
        stream.adapt_size(now, &sample, cost, true);
        assert_eq!(stream.settings.height, None);
    }

    #[test]
    fn fixed_cap_shrinks_poor_motion_and_restores_native_idle_detail_once() {
        let settings = auto_size_settings();
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let (sizes, observed) = std::sync::mpsc::channel();
        let mut stream = Stream::new(
            settings,
            shared,
            Box::new(move |output| {
                if let Output::ScreenSize(width, height) = output {
                    sizes.send((width, height)).unwrap();
                }
                true
            }),
        );
        let (width, height) = (128, 720);
        let pixels = vec![90; width * height * 4];
        let picture = |stream: &mut Stream| stream.picture(&pixels, width * 4, width, height, 0);
        let poor_motion = |stream: &mut Stream| {
            stream.weighed = Weighed::default();
            stream.opened_at = Instant::now() - Duration::from_secs(10);
            stream.warmup_frames = IDR_WARMUP_FRAMES;
            for _ in 0..EFFORT_FRAMES {
                stream.weigh_effort(Some(stream.frame_interval()), Duration::from_millis(1), true, true);
            }
        };
        picture(&mut stream);
        poor_motion(&mut stream);
        assert_eq!(stream.settings.height, Some(540), "poor frames at the user's cap");
        picture(&mut stream);
        poor_motion(&mut stream);
        picture(&mut stream);
        assert_eq!(stream.encoder.as_ref().unwrap().height, 360, "a step at a time");

        // Quiet alone is not enough while the encoder is still adding detail.
        let restore_wait = stream.native_restore_delay;
        stream.opened_at = Instant::now() - restore_wait;
        stream.last_picture = Some(Instant::now() - restore_wait);
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL * 2);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine());
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL);
        picture(&mut stream);
        // Let the ordinary still-picture encoder settle without waiting for the motion cooldown.
        while stream.refinements_left > 0 {
            stream.encoded = Instant::now() - stream.refinement_interval();
            assert!(!stream.refine());
        }
        assert!(stream.still.level_frames >= Still::LEVEL_FRAMES);
        stream.encoded = Instant::now() - REFINE_INTERVAL;
        assert!(!stream.refine(), "a short pause keeps the current size");
        stream.opened_at = Instant::now() - restore_wait;
        stream.last_picture = Some(Instant::now() - restore_wait);
        assert!(!stream.sizes.last().unwrap().rest.over(Instant::now()));
        assert!(stream.refine(), "ask capture for native pixels without any desktop changes");
        assert!(!stream.refine(), "only one request until capture supplies those pixels");
        picture(&mut stream);
        assert_eq!(stream.encoder.as_ref().unwrap().height, height);
        assert_eq!(stream.opened, 4, "one encoder per resolution");
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [(width, height)], "the pointer keeps its native scale");

        let rest = stream.sizes.last().unwrap().rest.until;
        poor_motion(&mut stream);
        assert_eq!(stream.settings.height, Some(360), "poor motion again: straight back to the size it had");
        assert_eq!(stream.sizes.last().unwrap().rest.until, rest, "which is no reason for a longer rest");
    }

    #[test]
    fn a_picture_is_no_larger_than_the_clients_display() {
        let settings = Settings { longest: Some(633), ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        let (width, height) = (864, 558); // the shape of a 3456x2234 screen, a quarter of it
        stream.picture(&vec![90; width * height * 4], width * 4, width, height, 0);
        let encoder = stream.encoder.as_ref().unwrap();
        assert_eq!((encoder.width, encoder.height), (632, 408), "the longer side fits the display, the shape kept");
        stream.settings.longest = Some(1000);
        stream.reopen = true;
        stream.picture(&vec![90; width * height * 4], width * 4, width, height, 0);
        let encoder = stream.encoder.as_ref().unwrap();
        assert_eq!((encoder.width, encoder.height), (width, height), "a larger display takes the screen as it is");
        assert!(stream.shrinker.is_none());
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

    #[test]
    fn warmup_and_dwell_prevent_cascading_downscales() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1200);
        // First 10 frames after open (IDR warmup) do not accumulate poor counts.
        for _ in 0..IDR_WARMUP_FRAMES {
            stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, true, true);
        }
        assert_eq!(stream.weighed.poor, 0);
        assert!(!stream.reopen);
        // Even with 30 poor frames right after warmup, downscale dwell blocks an immediate resize.
        for _ in 0..30 {
            stream.weigh_effort(Some(stream.frame_interval()), Duration::ZERO, true, true);
        }
        assert!(!stream.reopen);
        assert_eq!(stream.settings.height, None);
    }

    #[test]
    fn idle_native_restore_backs_off_on_repeated_motion() {
        let mut stream = Stream::new(auto_size_settings(), Arc::new(Shared::default()), Box::new(|_| true));
        stream.screen = (1920, 1200);
        // After an idle native restore, height is None (native) and settled remembers 720.
        stream.settings.height = None;
        stream.settled = Some(720);
        let initial_delay = stream.native_restore_delay;
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(stream.adapt_size(Instant::now(), &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(720));
        assert_eq!(stream.native_restore_delay, initial_delay * 2);
    }

    #[test]
    fn auto_chroma_ignores_brief_glitches_and_backs_off_after_motion() {
        let settings = Settings { auto_chroma: true, full_chroma: true, kbps: 4000, ..auto_size_settings() };
        let mut stream = Stream::new(settings, Arc::new(Shared::default()), Box::new(|_| true));
        let pixels = vec![90; 128 * 128 * 4];
        stream.picture(&pixels, 128 * 4, 128, 128, 0);
        assert!(stream.stacked);
        // 3 frames (< CHROMA_EXIT_STREAK) do not drop 4:4:4.
        for _ in 0..3 {
            stream.last_picture = Some(Instant::now() - Duration::from_millis(20));
            stream.picture(&pixels, 128 * 4, 128, 128, 0);
        }
        assert!(stream.stacked);
        // Sustained motion exits 4:4:4 and sets chroma_rest cooldown.
        for _ in 0..CHROMA_EXIT_STREAK {
            stream.last_picture = Some(Instant::now() - Duration::from_millis(20));
            stream.picture(&pixels, 128 * 4, 128, 128, 0);
        }
        assert!(!stream.stacked);
        stream.reopen = false;
        stream.last_motion = Instant::now() - Duration::from_secs(6);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine(), "chroma cooldown prevents immediate re-entry");
    }

    #[test]
    fn all_five_priority_levels_differentiate_quality_fps_size_and_chroma() {
        let pixels = vec![90; 128 * 128 * 4];
        // 1. ResponseFirst: lighter QP, 1-frame buffer, stays 4:2:0.
        let shared_rf = Arc::new(Shared { patience: 25.into(), ..Shared::default() });
        let mut s_rf =
            Stream::new(Settings { auto_chroma: true, ..auto_size_settings() }, shared_rf, Box::new(|_| true));
        s_rf.picture(&pixels, 128 * 4, 128, 128, 0);
        let base_q = s_rf.encoder.as_ref().unwrap().moving_quality;
        assert_eq!(s_rf.tuning.1, base_q + 4);
        assert_eq!(s_rf.tuning.2, moving_buffer(25, 60));
        assert!(!s_rf.stacked);

        // 2. Quality (200 ms): sharper QP (-2), drops FPS 60 -> 30 before shrinking, keeps >= 720p.
        let shared_q = Arc::new(Shared { patience: 200.into(), ..Shared::default() });
        let mut s_q = Stream::new(
            Settings { auto_chroma: true, kbps: 4000, ..auto_size_settings() },
            shared_q.clone(),
            Box::new(|_| true),
        );
        s_q.screen = (1920, 1200);
        s_q.picture(&pixels, 128 * 4, 128, 128, 0);
        assert_eq!(s_q.tuning.1, base_q - 2);
        let now = Instant::now();
        s_q.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(s_q.adapt_size(now, &sample, Duration::from_millis(1), true));
        assert_eq!(s_q.settings.fps, 30, "Quality drops FPS before shrinking resolution");
        assert_eq!(s_q.settings.height, None);

        // 3. QualityFirst (400 ms): sharpest QP (-4), 4:4:4 immediately, never shrinks height, drops FPS to 15.
        let shared_qf = Arc::new(Shared { patience: 400.into(), ..Shared::default() });
        let mut s_qf =
            Stream::new(Settings { auto_chroma: true, ..auto_size_settings() }, shared_qf, Box::new(|_| true));
        s_qf.picture(&pixels, 128 * 4, 128, 128, 0);
        assert!(s_qf.stacked);
        assert_eq!(s_qf.tuning.1, base_q - 4);
        s_qf.screen = (1920, 1200);
        let now = Instant::now();
        for expected_fps in [30, 20, 15, 15] {
            s_qf.adapt_size(now, &sample, Duration::from_millis(1), true);
            assert_eq!(s_qf.settings.fps, expected_fps);
            assert_eq!(s_qf.settings.height, None);
        }

        // 4. Live preference switch mid-stream (Response -> QualityFirst) restores native + 4:4:4.
        s_q.settings.height = Some(540);
        s_q.reopen = false;
        shared_q.patience.store(400, Ordering::Relaxed);
        s_q.sync_priority(Instant::now());
        assert_eq!(s_q.settings.height, None);
        assert!(s_q.settings.full_chroma);
        assert!(s_q.reopen);
    }

    #[test]
    fn quality_drops_stacked_colour_before_shrinking_resolution() {
        let shared = Arc::new(Shared { patience: 200.into(), ..Shared::default() });
        let settings = Settings { auto_chroma: true, full_chroma: true, kbps: 3000, ..auto_size_settings() };
        let mut stream = Stream::new(settings, shared, Box::new(|_| true));
        let pixels = vec![90; 128 * 128 * 4];
        stream.picture(&pixels, 128 * 4, 128, 128, 0);
        stream.screen = (1920, 1200);
        assert!(stream.stacked);

        let now = Instant::now();
        stream.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        // Step 1: drop FPS 60 -> 30 while keeping native size & 4:4:4.
        assert!(stream.adapt_size(now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.fps, 30);
        assert!(stream.settings.full_chroma);
        assert_eq!(stream.settings.height, None);

        // Step 2: drop stacked 4:4:4 -> 4:2:0 while still keeping native size.
        assert!(stream.adapt_size(now, &sample, Duration::from_millis(1), true));
        assert!(!stream.settings.full_chroma);
        assert_eq!(stream.settings.height, None);
        assert!(stream.reopen);

        // Step 3: now shrink resolution one meaningful step (1200 -> 720).
        stream.stacked = false;
        assert!(stream.adapt_size(now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn refinement_quality_and_pacing_follow_priority_and_backpressure() {
        let pixels = vec![90; 256 * 256 * 4];
        for (patience, expected_qp) in [(25, 20), (100, 16), (400, 12)] {
            let shared = Arc::new(Shared { patience: patience.into(), ..Shared::default() });
            let mut stream = Stream::new(auto_size_settings(), shared.clone(), Box::new(|_| true));
            stream.picture(&pixels, 256 * 4, 256, 256, 0);
            stream.encoded = Instant::now() - stream.refinement_interval();
            assert!(!stream.refine());
            assert_eq!(stream.tuning.1, expected_qp);
        }

        let shared = Arc::new(Shared { patience: 100.into(), ..Shared::default() });
        let mut stream = Stream::new(auto_size_settings(), shared.clone(), Box::new(|_| true));
        stream.picture(&pixels, 256 * 4, 256, 256, 0);
        stream.refinements_left -= 1;
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL);
        shared.held_back.store(true, Ordering::Relaxed);
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL * 2);
    }
}
