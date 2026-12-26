//! Turns pictures of the screen into the video stream: each one is encoded, a still one is refined, and the
//! result is wrapped in FLV video tags for the sink. Where the pictures come from is the capture's business.

use std::ffi::c_int;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

mod adapt;
mod convert;
mod encode;
mod flv;
#[cfg(target_os = "windows")]
mod mft;
mod record;
pub mod snapshot;

#[cfg(target_os = "linux")]
pub use encode::GpuBuffer;
pub use encode::{PROBE, probe};
pub use flv::resume;

use crate::capture::{self, Output, Settings, Shape, Shared, Sink};
use adapt::{Adapter, MILLIS_PER_SECOND, moving_buffer, moving_patience, policy, priority_of, target_quality};
use convert::Shrinker;
use encode::{EFFORTS, Encoded, Encoder, LONGEST_BUFFER, Setup, Want};
use flv::Packet;

/// How many times a second a still picture is encoded again to bring it up to the quality target. Far fewer
/// than the frame rate, so that each of these frames may take a correspondingly larger share of the bitrate cap:
/// with a frame's ordinary share an encoder soon finds nothing it can add.
pub const REFINE_FPS: u32 = 10;
/// At most twenty seconds of still-picture refinements.
const REFINEMENTS: u32 = 20 * REFINE_FPS;
/// The longest the capture waits for the screen to change before it looks whether it is still wanted.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
const REFINE_INTERVAL: Duration = Duration::from_millis((MILLIS_PER_SECOND / REFINE_FPS) as u64);

/// Ignore small fluctuations in repair overhead, which otherwise reconfigure the encoder every frame.
const RATE_GRANULARITY: u32 = 32;
/// Cap still-picture refinement bursts below the full 200 ms ceiling to prevent QP breathing/queue spikes.
const REFINE_BUFFER: u32 = 80;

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
    encoder: Option<Encoder>,
    adapt: Adapter,
    /// Whether the open encoder's pictures carry full colour detail stacked in twice the height, or natively
    /// as 4:4:4 (e.g. HEVC RExt on Turing+ NVENC), or 10-bit depth, and the scratch buffer for stacking.
    stacked: bool,
    native_444: bool,
    bit10: bool,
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
    /// How many encoders were opened, which tells a buffer on the GPU of an encoder gone (see `take_gpu_picture`).
    opened: u64,
    started: Instant,
    /// The pointer's shape as the session last heard of it.
    pointer: Option<Shape>,
    /// Set once the stream is over: Ok when the sink went away, Err with the reason otherwise.
    pub ended: Option<Result<(), String>>,
}

impl Stream {
    pub fn new(settings: Settings, shared: Arc<Shared>, sink: Sink) -> Self {
        let now = Instant::now();
        let adapt = Adapter::new(settings.fps, &shared, now);
        Self {
            settings,
            shared,
            red_first: false,
            sink,
            screen: (0, 0),
            shrinker: None,
            reopen: false,
            asked: false,
            encoder: None,
            adapt,
            stacked: false,
            native_444: false,
            bit10: false,
            colour: Vec::new(),
            tuning: (0, 0, 0),
            refinements_left: 0,
            still: Still::default(),
            encoded: now,
            next_id: 0,
            touch_move: 0,
            opened: 0,
            started: now,
            pointer: None,
            ended: None,
        }
    }

    fn sync_priority(&mut self, now: Instant) {
        let (w, h) = self.fit_display(self.screen);
        if self.adapt.sync_priority(&mut self.settings, &self.shared, h, (w & !1, h & !1), now) {
            self.reopen = true;
        }
    }

    /// Picks up live monitor changes sent via `["screen", name]` without reconnecting.
    pub fn sync_screen(&mut self) -> bool {
        let Ok(wanted) = self.shared.wanted_screen.lock() else { return false };
        if let Some(ref name) = *wanted {
            let next = (!name.is_empty()).then(|| name.clone());
            if next != self.settings.screen {
                self.settings.screen = next;
                self.reopen = true;
                return true;
            }
        }
        false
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
            && self.shared.snapshot.as_ref().is_none_or(|shot| !shot.remaining().is_zero())
    }

    /// The time between two frames at the wanted frame rate.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs(1) / self.settings.fps
    }

    /// Wait one extra interval before spending bits on a still image. A click or keystroke
    /// during a short pause would otherwise queue behind a large refinement.
    /// Also pace steady refinements at 5 Hz when the link is held back in Response/Balanced modes.
    fn refinement_interval(&self) -> Duration {
        let held_back =
            self.shared.held_back.load(Ordering::Relaxed) && !policy(priority_of(&self.shared)).prefer_fps_drop;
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
        if let Some(shot) = &self.shared.snapshot {
            return shot.remaining().min(LONGEST_WAIT);
        }
        // `refine` makes none while the link is held back, and one that is overdue must not keep it awake.
        let refinement = if self.refinements_left > 0 && !self.shared.held_back.load(Ordering::Relaxed) {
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
            }
            return;
        }
        let started = Instant::now();
        let (gap, reopen) = self.adapt.note_motion(&mut self.settings, &self.shared, self.stacked, started);
        self.reopen |= reopen;
        if !self.ready(width, height) {
            return;
        }
        let Some(encoder) = &mut self.encoder else { return };
        let size = (encoder.width, if self.stacked { encoder.height / 2 } else { encoder.height });
        let (source, stride) = if (width, height) == size {
            self.shrinker = None;
            (pixels, stride)
        } else {
            if !self.shrinker.as_ref().is_some_and(|s| s.matches((width, height), size)) {
                match Shrinker::new((width, height), size) {
                    Ok(plan) => self.shrinker = Some(plan),
                    Err(reason) => {
                        self.ended = Some(Err(reason));
                        return;
                    }
                }
            }
            self.shrinker.as_mut().unwrap().shrink(pixels, stride)
        };
        if self.native_444 {
            convert::bgrx_to_yuv444(source, stride, size, encoder.planes(), self.red_first);
        } else {
            let stacked = self.stacked.then_some(&mut self.colour);
            convert::bgrx_to_yuv(source, stride, size, encoder.planes(), stacked, self.red_first);
        }
        self.encode_picture(started, gap, movement);
    }

    fn repair_requested(&self) -> bool {
        self.shared.fresh.load(Ordering::Acquire) || self.shared.recover.load(Ordering::Acquire)
    }

    /// Open the encoder on the first frame or after a change of size or settings.
    fn ready(&mut self, width: usize, height: usize) -> bool {
        let now = Instant::now();
        self.sync_priority(now);
        // Apply live viewport updates in Auto mode without reconnecting.
        if self.settings.auto_size {
            let live_longest = self.shared.longest.load(Ordering::Relaxed) as usize;
            if live_longest >= crate::capture::HEIGHTS[crate::capture::HEIGHTS.len() - 1]
                && self.settings.longest != Some(live_longest)
            {
                let prev = self.settings.longest.unwrap_or(width.max(height));
                self.settings.longest = Some(live_longest);
                if prev.abs_diff(live_longest) * 100 >= prev.max(1) * 8 {
                    self.reopen = true;
                }
            }
        }
        if self.encoder.is_some() {
            self.fit_cut(self.shared.kbps.load(Ordering::Relaxed), now);
        }
        if (self.encoder.is_none() || self.screen != (width, height) || self.reopen)
            && let Err(reason) = self.open(width, height)
        {
            self.ended = Some(Err(reason));
            return false;
        }
        true
    }

    fn fit_cut(&mut self, rate: u32, now: Instant) {
        let h264_vaapi =
            self.encoder.as_ref().is_some_and(|e| e.name == encode::VAAPI && e.codec == encode::Codec::H264);
        let native = self.native_height();
        let mut cx = adapt::Context {
            settings: &mut self.settings,
            shared: &self.shared,
            native_height: native,
            stacked: self.stacked,
        };
        self.reopen |= self.adapt.fit_cut(&mut cx, h264_vaapi, rate, now);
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

    /// Whether the current encoder accepts external GPU frames without stacked colour.
    #[cfg(not(target_os = "macos"))]
    pub fn can_import_gpu(&self) -> bool {
        self.shared.snapshot.is_none() && !self.stacked && self.encoder.as_ref().is_some_and(Encoder::can_import_gpu)
    }

    /// Zero-copy import path for capture-owned GPU frames (macOS CVPixelBufferRef, Linux gpu_buffer*, Windows ID3D11Texture2D*).
    pub fn gpu_import_picture(
        &mut self,
        handle: *mut std::ffi::c_void,
        width: usize,
        height: usize,
        movement: u32,
    ) -> bool {
        if self.shared.snapshot.is_some() || !self.ready(width, height) {
            return false;
        }
        // The same picture then comes again as pixels, and its motion must not count twice.
        if !self.encoder.as_ref().is_some_and(Encoder::can_import_gpu) {
            return false;
        }
        let started = Instant::now();
        let (gap, reopen) = self.adapt.note_motion(&mut self.settings, &self.shared, self.stacked, started);
        self.reopen |= reopen;
        if self.reopen && !self.ready(width, height) {
            return false;
        }
        let stacked = self.stacked;
        let imported = self.encoder.as_mut().is_some_and(|e| e.import_gpu_picture(handle, width, height, stacked));
        if !imported {
            return false;
        }
        self.encode_picture(started, gap, movement);
        true
    }

    /// Take the picture out of the GPU buffer, which the next can then be copied into, and tell when that began.
    /// None if capture must request a fresh buffer after a resize or encoder change.
    #[cfg(target_os = "linux")]
    pub fn take_gpu_picture(&mut self, opened: u64) -> Option<Instant> {
        let started = Instant::now();
        let current = opened == self.opened && !self.reopen;
        (current && self.encoder.as_mut().is_some_and(Encoder::take_gpu_picture)).then_some(started)
    }

    #[cfg(target_os = "linux")]
    pub fn encode_gpu_picture(&mut self, started: Instant, movement: u32) {
        let (gap, reopen) = self.adapt.note_motion(&mut self.settings, &self.shared, self.stacked, started);
        self.reopen |= reopen;
        self.encode_picture(started, gap, movement);
    }

    fn encode_picture(&mut self, started: Instant, gap: Option<Duration>, movement: u32) {
        self.touch_move = movement;
        self.refine_anew();
        if let Some((took, coarse, poor, bytes)) = self.encode(started, Frame::New) {
            self.adapt.weighed.bytes += bytes as u64;
            if !self.reopen {
                let native = self.native_height();
                let is_gpu = self.encoder.as_ref().is_none_or(|encoder| encoder.gpu);
                let mut cx = adapt::Context {
                    settings: &mut self.settings,
                    shared: &self.shared,
                    native_height: native,
                    stacked: self.stacked,
                };
                self.reopen |= self.adapt.weigh_effort(&mut cx, is_gpu, gap, (took, coarse, poor), Instant::now());
            }
        }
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
        let Some(encoder) = &self.encoder else { return false };
        let idle = self.encoded.elapsed() >= self.refinement_interval();
        let (w, h) = self.fit_display(self.screen);
        let (native_height, full_size, current_size) = (h, (w & !1, h & !1), (encoder.width, encoder.height));
        let mut cx =
            adapt::Context { settings: &mut self.settings, shared: &self.shared, native_height, stacked: self.stacked };
        self.reopen |= self.adapt.maybe_restore_idle(
            &mut cx,
            full_size,
            current_size,
            self.still.level_frames >= Still::LEVEL_FRAMES,
            idle,
            now,
        );
        if self.reopen && idle && !self.asked {
            self.asked = true;
            return true;
        }
        if self.repair_requested() {
            self.refine_anew();
            self.encode(Instant::now(), Frame::New);
        } else if self.refinements_left > 0 && idle && !self.shared.held_back.load(Ordering::Relaxed) {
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

    /// Open the encoder and send its decoder configuration.
    fn open(&mut self, width: usize, height: usize) -> Result<(), String> {
        // Release the old hardware session before asking for a new one; some encoders admit just one.
        self.encoder = None;
        // A slow stacked picture says nothing about decoding the new format.
        self.shared.decode_micros.store(0, Ordering::Relaxed);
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
        // 4:2:0 needs even dimensions; an odd last row or column is dropped.
        let (width, height) = (width & !1, height & !1);
        self.shrinker = None; // allocated lazily on CPU path only
        let (fps, kbps) = (self.settings.fps, self.settings.kbps);
        let priority = priority_of(&self.shared);
        let want_444 = self.adapt.apply_open_chroma(&mut self.settings, &self.shared, width, height);
        let buffer = moving_buffer(moving_patience(&self.shared), fps);
        let mut encoder = None;
        self.native_444 = false;
        self.stacked = false;
        self.bit10 = false;
        let want_10 = self.settings.hevc && self.settings.hevc10 && self.settings.bit10;
        if !want_444 && self.settings.av1 {
            let setup = Setup {
                av1: 1,
                hevc: self.settings.hevc as c_int,
                buffer: buffer as c_int,
                ..Setup::new(width, height, fps, kbps, self.adapt.effort)
            };
            if let Some(opened) = Encoder::open_on_gpu(setup)
                && opened.codec == encode::Codec::Av1
            {
                encoder = Some(opened);
            }
        }
        if encoder.is_none() && want_444 && self.settings.hevc && self.settings.hevc444 {
            let setup = Setup {
                hevc: 1,
                chroma444: 1,
                bit10: want_10 as c_int,
                buffer: buffer as c_int,
                ..Setup::new(width, height, fps, kbps, self.adapt.effort)
            };
            if let Some(opened) = Encoder::open_on_gpu(setup)
                && opened.chroma444
            {
                self.native_444 = true;
                self.bit10 = opened.bit10;
                encoder = Some(opened);
            }
        }
        let mut encoder = match encoder {
            Some(opened) => opened,
            None => {
                self.stacked = want_444;
                let encoded_height = if self.stacked { 2 * height } else { height };
                let setup = Setup {
                    hevc: self.settings.hevc as c_int,
                    bit10: (!self.stacked && want_10) as c_int,
                    buffer: buffer as c_int,
                    ..Setup::new(width, encoded_height, fps, kbps, self.adapt.effort)
                };
                let opened = Encoder::open(setup).ok_or("could not open the encoder")?;
                self.bit10 = opened.bit10;
                opened
            }
        };
        let now = Instant::now();
        self.opened += 1;
        self.adapt.reset_on_open(fps, self.stacked || self.native_444, now);
        let quality = target_quality(encoder.moving_quality, priority);
        if quality != encoder.moving_quality {
            let _ = encoder.set_rate(kbps, fps, quality, buffer);
        }
        self.tuning = (fps, quality, buffer);
        let how = match (encoder.gpu, self.adapt.effort) {
            (true, _) => format!("as {} on the GPU with {}", encoder.codec.name(), encoder.name),
            (false, effort) => format!("with x264, effort {effort} of {}", EFFORTS - 1),
        };
        let colour = match (self.native_444, self.stacked, self.bit10) {
            (true, _, true) => "4:4:4 10-bit (native)",
            (true, _, false) => "4:4:4 (native)",
            (false, true, _) => "4:4:4, stacked in 4:2:0,",
            (false, false, true) => "4:2:0 10-bit",
            (false, false, false) => "4:2:0",
        };
        let label = format!(
            "{}{}{} · {}",
            encoder.codec.name(),
            if self.native_444 { " 4:4:4" } else { "" },
            if self.bit10 { " 10-bit" } else { "" },
            encoder.name
        );
        if let Ok(mut info) = self.shared.encoder_info.lock() {
            *info = label;
        }
        warn!("encoding {width}x{height} {colour} {how}");
        if self.opened == 1 {
            self.put_out(Output::Video(flv::HEADER.to_vec(), None));
        }
        let chroma_mode = self.chroma_mode();
        let configuration = flv::configuration(&mut encoder, chroma_mode, self.started);
        self.put_out(Output::Video(configuration, None));
        self.encoder = Some(encoder);
        Ok(())
    }

    fn chroma_mode(&self) -> u8 {
        match (self.native_444, self.stacked, self.bit10) {
            (true, _, true) => 4,
            (false, false, true) => 3,
            (true, _, false) => 2,
            (false, true, _) => 1,
            (false, false, false) => 0,
        }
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
        let priority = priority_of(&self.shared);
        let patience_ms = moving_patience(&self.shared);
        let encoder = self.encoder.as_mut()?;
        // The session may allow another bitrate by now, and refining goes at another pace and quality.
        let wanted = match self.shared.kbps.load(Ordering::Relaxed) {
            0 => self.settings.kbps,
            kbps => kbps,
        };
        let (fps, quality, buffer) = match frame {
            Frame::New => {
                let fps = self.adapt.motion_fps;
                (fps, target_quality(encoder.moving_quality, priority), moving_buffer(patience_ms, fps))
            }
            Frame::Refined => (REFINE_FPS, policy(priority).still_quality, REFINE_BUFFER.min(LONGEST_BUFFER)),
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
        let time = started.saturating_duration_since(self.started).as_millis() as u32;
        let tag = flv::tag(Packet::Frame { keyframe, movement: self.touch_move }, codec, time, unit);
        // A client that lost its place in the stream is told again how to decode, and begins anew with this frame,
        // unless the frame goes on from one it has.
        if want != Want::Next && !recovered {
            let chroma_mode = self.chroma_mode();
            let encoder = self.encoder.as_mut()?;
            let configuration = flv::configuration(encoder, chroma_mode, self.started);
            self.put_out(Output::Video(configuration, None));
        }
        let took = started.elapsed();
        self.shared.encode_micros.store(took.as_micros() as u32, Ordering::Relaxed);
        // Only a new picture says whether the bitrate holds the video back: a refined one aims higher than that.
        if frame == Frame::New && (coarse || poor || self.adapt.needs_rate) {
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
    use super::adapt::{EFFORT_FRAMES, IDR_WARMUP_FRAMES, Weighed, can_stack};
    use super::*;

    const RESTORE_COLOUR_AFTER: Duration = Duration::from_millis(5000);
    const RESTORE_NATIVE_AFTER: Duration = Duration::from_millis(5000);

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
            hevc444: false,
            hevc10: false,
            av1: false,
            bit10: false,
        }
    }

    fn test_stream(settings: Settings, patience: u32) -> (Stream, Arc<Shared>) {
        let shared = Arc::new(Shared { patience: patience.into(), ..Shared::default() });
        let stream = Stream::new(settings, shared.clone(), Box::new(|_| true));
        (stream, shared)
    }

    fn feed_picture(stream: &mut Stream, width: usize, height: usize) {
        stream.picture(&vec![90; width * height * 4], width * 4, width, height, 0);
    }

    macro_rules! adapt_cx {
        ($stream:expr) => {{
            let native_height = $stream.native_height();
            adapt::Context {
                settings: &mut $stream.settings,
                shared: &$stream.shared,
                native_height,
                stacked: $stream.stacked,
            }
        }};
    }

    fn step_effort(stream: &mut Stream, gap: Duration, time: Duration, coarse: bool, poor: bool) {
        if stream.reopen {
            return;
        }
        let is_gpu = stream.encoder.as_ref().is_none_or(|e| e.gpu);
        let mut cx = adapt_cx!(stream);
        stream.reopen |= stream.adapt.weigh_effort(&mut cx, is_gpu, Some(gap), (time, coarse, poor), Instant::now());
    }

    fn run_adapt(stream: &mut Stream, now: Instant, sample: &Weighed, cost: Duration, coarse: bool) -> bool {
        let mut reopen = false;
        let mut cx = adapt_cx!(stream);
        let defer = stream.adapt.adapt_size(&mut cx, now, sample, cost, coarse, &mut reopen);
        stream.reopen |= reopen;
        defer
    }

    fn cut_rate(stream: &mut Stream, rate: u32) {
        stream.adapt.judged = stream.settings.kbps;
        stream.fit_cut(rate, Instant::now());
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
        let (mut stream, _) = test_stream(Settings { fps: 120, auto_size: false, ..auto_size_settings() }, 0);
        for (cost, expected) in [(6, 120), (11, 60), (3, 60), (2, 120)] {
            if cost == 2 {
                stream.adapt.effort_rest.until = Instant::now();
            }
            for _ in 0..EFFORT_FRAMES {
                step_effort(&mut stream, Duration::from_secs(1) / 60, Duration::from_millis(cost), false, false);
            }
            assert_eq!(stream.settings.fps, expected);
        }
    }

    #[test]
    fn auto_colour_starts_light_sharpens_idle_text_and_steps_back_on_motion() {
        let (mut stream, _) = test_stream(Settings { auto_chroma: true, kbps: 3000, ..auto_size_settings() }, 0);
        assert!(!can_stack(stream.settings.hevc, 3840, 2160));
        feed_picture(&mut stream, 128, 128);
        assert!(!stream.stacked);
        stream.adapt.last_motion = Instant::now() - RESTORE_COLOUR_AFTER;
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.adapt.last_picture = Some(stream.encoded);
        assert!(stream.refine());
        assert!(!stream.refine());
        feed_picture(&mut stream, 128, 128);
        assert!(stream.stacked);
        for _ in 0..adapt::CHROMA_EXIT_STREAK {
            stream.adapt.last_picture = Some(Instant::now() - Duration::from_millis(16));
            feed_picture(&mut stream, 128, 128);
        }
        assert!(!stream.reopen);
        assert!(!stream.stacked);
    }

    #[test]
    fn display_capped_idle_does_not_reopen_and_native_plus_chroma_coalesce() {
        let (mut stream, _) = test_stream(Settings { longest: Some(1280), ..auto_size_settings() }, 0);
        stream.screen = (3840, 2160);
        stream.encoder = Encoder::open(Setup::new(1280, 720, 60, 2000, 0));
        stream.adapt.last_picture = Some(Instant::now() - RESTORE_NATIVE_AFTER);
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.still.level_frames = Still::LEVEL_FRAMES;
        assert!(!stream.refine(), "display-capped native height is already 720");

        let (mut stream, _) =
            test_stream(Settings { auto_chroma: true, height: Some(540), kbps: 3000, ..auto_size_settings() }, 0);
        stream.screen = (1280, 720);
        stream.encoder = Encoder::open(Setup::new(960, 540, 60, 3000, 0));
        stream.adapt.opened_at = Instant::now() - RESTORE_NATIVE_AFTER;
        stream.adapt.last_motion = Instant::now() - RESTORE_COLOUR_AFTER;
        stream.adapt.last_picture = Some(Instant::now() - RESTORE_NATIVE_AFTER);
        stream.encoded = Instant::now() - stream.refinement_interval();
        stream.still.level_frames = Still::LEVEL_FRAMES;
        assert!(stream.refine(), "restores native size and full colour in one reopen");
        assert!(stream.settings.height.is_none() && stream.settings.full_chroma);
    }

    #[test]
    fn scrolling_at_ten_fps_exits_stacked_colour() {
        let (mut stream, _) = test_stream(Settings { auto_chroma: true, full_chroma: true, ..auto_size_settings() }, 0);
        feed_picture(&mut stream, 128, 128);
        assert!(stream.stacked);
        // One isolated frame does not flap 4:4:4.
        stream.adapt.last_picture = Some(Instant::now() - Duration::from_millis(90));
        feed_picture(&mut stream, 128, 128);
        assert!(stream.stacked);
        for _ in 1..adapt::CHROMA_EXIT_STREAK {
            stream.adapt.last_picture = Some(Instant::now() - Duration::from_millis(90));
            feed_picture(&mut stream, 128, 128);
        }
        assert!(!stream.stacked);
    }

    #[test]
    fn only_large_cuts_shrink_auto_size_one_step_at_a_time() {
        let (mut stream, shared) = test_stream(auto_size_settings(), 50);
        stream.screen = (1920, 1080);
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(3);
        stream.adapt.settled = Some(720);
        cut_rate(&mut stream, 0);
        cut_rate(&mut stream, 1500);
        stream.settings.auto_size = false;
        cut_rate(&mut stream, 500);
        assert!(!stream.reopen);
        stream.settings.auto_size = true;
        stream.adapt.weighed.span = Duration::from_secs(1);
        stream.adapt.weighed.bytes = crate::rate::bytes_per_second(500);
        cut_rate(&mut stream, 500);
        assert!(!stream.reopen, "the new budget still fits");
        stream.adapt.weighed.bytes *= 2;
        cut_rate(&mut stream, 500);
        assert!(stream.reopen);
        assert_eq!(stream.adapt.settled, None);
        assert_eq!(stream.settings.height, Some(720), "steps one meaningful rung at a time");
        assert_eq!(stream.settings.kbps, 500);

        stream.reopen = false;
        shared.recover.store(true, Ordering::Relaxed);
        stream.adapt.weighed = Weighed::default();
        cut_rate(&mut stream, 200);
        assert_eq!(stream.settings.height, Some(540));
    }

    #[test]
    fn a_marginal_cut_can_use_spare_frame_time_until_motion_accelerates() {
        let (mut stream, shared) = test_stream(Settings { kbps: 4000, ..auto_size_settings() }, 0);
        stream.open(640, 720).unwrap();
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(3);
        shared.confirmed.store(1, Ordering::Relaxed);
        stream.adapt.weighed = Weighed {
            span: Duration::from_secs(1),
            frames: 30,
            bytes: crate::rate::bytes_per_second(1400),
            ..Weighed::default()
        };
        cut_rate(&mut stream, 1200);
        if stream.encoder.as_ref().unwrap().name == encode::VAAPI {
            assert!(!stream.reopen);
            assert_eq!(stream.adapt.motion_fps, 30);
            stream.adapt.last_picture = Some(Instant::now());
            feed_picture(&mut stream, 640, 720);
            assert_eq!(stream.adapt.motion_fps, 60);
        }
        cut_rate(&mut stream, 500);
        assert!(stream.reopen);
    }

    #[test]
    fn a_second_cut_at_the_floor_does_not_lock_out_intermediate_sizes() {
        let (mut stream, shared) = test_stream(Settings { kbps: 27_000, ..auto_size_settings() }, 50);
        stream.screen = (1920, 1080);
        shared.recover.store(true, Ordering::Relaxed);
        for (rate, expected) in [(6_000, 720), (2_500, 540), (1_200, 360)] {
            stream.adapt.opened_at = Instant::now() - Duration::from_secs(3);
            cut_rate(&mut stream, rate);
            assert_eq!(stream.settings.height, Some(expected));
        }
        stream.reopen = false;
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(3);
        cut_rate(&mut stream, 500);
        assert!(!stream.reopen);

        shared.climbing.store(true, Ordering::Relaxed);
        let interval = stream.frame_interval();
        for _ in 0..EFFORT_FRAMES {
            step_effort(&mut stream, interval, Duration::ZERO, false, false);
        }
        assert!(!stream.reopen);
        shared.climbing.store(false, Ordering::Relaxed);
        stream.settings.kbps = 3_000;
        step_effort(&mut stream, interval, Duration::ZERO, false, false);
        assert_eq!(stream.settings.height, Some(540));
    }

    #[test]
    fn a_cut_that_comes_while_a_picture_waits_shrinks_the_next() {
        let (mut stream, shared) = test_stream(Settings { kbps: 27_000, ..auto_size_settings() }, 50);
        feed_picture(&mut stream, 1920, 1080);
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
        stream.adapt.weighed =
            Weighed { frames: 30, bytes: 2 << 20, span: Duration::from_secs(1), ..Weighed::default() };
        stream.adapt.judged = 27_000;
        shared.kbps.store(500, Ordering::Relaxed);
        stream.encode_picture(Instant::now(), None, 0);
        assert_eq!(stream.settings.kbps, 500, "the encoder has the cut before the picture's size was judged");
        stream.fit_cut(500, Instant::now());
        assert!(stream.reopen);
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn a_few_poor_frames_a_second_are_enough_to_shrink_the_picture() {
        let (mut stream, _) = test_stream(Settings { kbps: 500, ..auto_size_settings() }, 50);
        stream.screen = (1920, 1080);
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
        stream.adapt.warmup_frames = IDR_WARMUP_FRAMES;
        for _ in 0..6 {
            step_effort(&mut stream, Duration::from_millis(500), Duration::from_millis(1), true, true);
        }
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn floor_cut_preserves_measured_failure_of_larger_size() {
        let (mut stream, _) = test_stream(Settings { kbps: 2_000, height: Some(540), ..auto_size_settings() }, 50);
        stream.screen = (1920, 1080);
        let now = Instant::now();
        stream.adapt.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(run_adapt(&mut stream, now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(360));
        assert_eq!(stream.adapt.sizes.last().unwrap().failed, 2_000);
        stream.reopen = false;
        cut_rate(&mut stream, 500);
        assert_eq!(stream.adapt.sizes.last().unwrap().failed, 2_000);

        stream.settings.kbps = 1_000;
        let ok = Weighed { frames: EFFORT_FRAMES, span: Duration::from_secs(1), ..Weighed::default() };
        assert!(!run_adapt(&mut stream, now, &ok, Duration::from_millis(1), false));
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
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        feed_picture(&mut stream, 256, 256);
        let target = stream.encoder.as_ref().unwrap().moving_quality;
        assert_eq!(stream.tuning.1, target);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine());
        assert_eq!(stream.tuning.1, policy(crate::rate::Priority::Balanced).still_quality);
        feed_picture(&mut stream, 256, 256);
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
        let (mut stream, shared) = test_stream(auto_size_settings(), 0);
        let start = stream.settings.kbps;
        let tolerance = start / RATE_GRANULARITY;
        for (change, expected) in [(0, start), (1, start), (tolerance + 1, start - tolerance - 1)] {
            shared.kbps.store(start - change, Ordering::Relaxed);
            feed_picture(&mut stream, 64, 64);
            assert_eq!(stream.settings.kbps, expected);
        }
    }

    #[test]
    fn only_sustained_motion_requests_capacity_during_a_size_cooldown() {
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1080);
        let now = Instant::now();
        stream.adapt.opened_at = now - Duration::from_secs(10);
        let cost = Duration::from_millis(1);
        let mut sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(run_adapt(&mut stream, now, &sample, cost, true));
        sample.poor = 0;
        for seconds in [10, 2, 10] {
            sample.span = Duration::from_secs(seconds);
            assert!(!run_adapt(&mut stream, now, &sample, cost, false));
            assert_eq!(stream.settings.height, Some(720));
            assert_eq!(stream.adapt.needs_rate, seconds == 2);
        }
    }

    #[test]
    fn recovery_respects_each_failed_size_and_the_cost_of_more_pixels() {
        let (mut stream, _) = test_stream(auto_size_settings(), 50);
        stream.screen = (1920, 1080);
        let mut motion = |rate, poor, bytes| {
            stream.settings.kbps = rate;
            stream.reopen = false;
            stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
            stream.adapt.warmup_frames = IDR_WARMUP_FRAMES;
            for _ in 0..EFFORT_FRAMES {
                stream.adapt.weighed.bytes += bytes;
                step_effort(&mut stream, Duration::from_secs(1), Duration::from_millis(1), poor, poor);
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
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1080);
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
        stream.adapt.settled = Some(360);
        let interval = stream.frame_interval();
        for poor in [false, true] {
            stream.adapt.warmup_frames = IDR_WARMUP_FRAMES;
            for _ in 0..EFFORT_FRAMES {
                step_effort(&mut stream, interval, Duration::ZERO, poor, poor);
            }
        }
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn waiting_for_a_larger_picture_still_tracks_source_cadence() {
        let (mut stream, _) = test_stream(Settings { height: Some(540), ..auto_size_settings() }, 0);
        stream.open(128, 720).unwrap();
        for _ in 0..EFFORT_FRAMES {
            step_effort(&mut stream, Duration::from_millis(34), Duration::ZERO, true, false);
        }
        assert!(stream.adapt.needs_rate && !stream.reopen);
        assert_eq!(stream.adapt.motion_fps, if stream.encoder.unwrap().gpu { 60 } else { 30 });
    }

    #[test]
    fn reduced_motion_recovers_after_one_active_second_and_a_completed_probe() {
        for (gap, probing, restored) in [(34, false, true), (34, true, false), (100, false, false)] {
            let (mut stream, shared) = test_stream(Settings { height: Some(540), ..auto_size_settings() }, 0);
            stream.screen = (1920, 1080);
            shared.climbing.store(probing, Ordering::Relaxed);
            for _ in 0..30 {
                assert!(!stream.reopen);
                step_effort(&mut stream, Duration::from_millis(gap), Duration::from_millis(1), false, false);
            }
            assert_eq!(stream.reopen, restored);
            if probing {
                shared.climbing.store(false, Ordering::Relaxed);
                step_effort(&mut stream, Duration::from_millis(gap), Duration::ZERO, false, false);
                assert_eq!(stream.settings.height, Some(720));
            }
        }
    }

    #[test]
    fn poor_motion_steps_down_early_but_a_keyframe_alone_does_not() {
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1080);
        stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
        stream.adapt.warmup_frames = IDR_WARMUP_FRAMES;
        let interval = stream.frame_interval();
        for i in 1..=EFFORT_FRAMES / 2 {
            step_effort(&mut stream, interval, Duration::ZERO, true, true);
            assert_eq!(stream.reopen, i == EFFORT_FRAMES / 2);
        }
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn sustained_motion_can_outgrow_a_saturated_low_resolution() {
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1080);
        let mut sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        let (now, cost) = (Instant::now(), Duration::from_millis(1));
        stream.adapt.opened_at = now - Duration::from_secs(10);
        run_adapt(&mut stream, now, &sample, cost, true);
        assert_eq!(stream.settings.height, Some(720));
        stream.settings.kbps *= 3;
        sample.poor = 0;
        sample.span = Duration::from_secs(10);
        sample.bytes = crate::rate::bytes_per_second(stream.settings.kbps);
        run_adapt(&mut stream, now, &sample, cost, false);
        assert_eq!(stream.settings.height, Some(720));
        sample.span = Duration::from_secs(2);
        run_adapt(&mut stream, now, &sample, cost, true);
        assert_eq!(stream.settings.height, None);
    }

    #[test]
    fn fixed_cap_shrinks_poor_motion_and_restores_native_idle_detail_once() {
        let shared = Arc::new(Shared { patience: 50.into(), ..Shared::default() });
        let (sizes, observed) = std::sync::mpsc::channel();
        let mut stream = Stream::new(
            auto_size_settings(),
            shared,
            Box::new(move |output| {
                if let Output::ScreenSize(width, height) = output {
                    sizes.send((width, height)).unwrap();
                }
                true
            }),
        );
        let (width, height) = (128, 720);
        let poor_motion = |stream: &mut Stream| {
            stream.adapt.weighed = Weighed::default();
            stream.adapt.opened_at = Instant::now() - Duration::from_secs(10);
            stream.adapt.warmup_frames = IDR_WARMUP_FRAMES;
            let interval = stream.frame_interval();
            for _ in 0..EFFORT_FRAMES {
                step_effort(stream, interval, Duration::from_millis(1), true, true);
            }
        };
        feed_picture(&mut stream, width, height);
        poor_motion(&mut stream);
        assert_eq!(stream.settings.height, Some(540), "poor frames at the user's cap");
        feed_picture(&mut stream, width, height);
        poor_motion(&mut stream);
        feed_picture(&mut stream, width, height);
        assert_eq!(stream.encoder.as_ref().unwrap().height, 360, "a step at a time");

        let restore_wait = stream.adapt.native_restore_delay;
        stream.adapt.opened_at = Instant::now() - restore_wait;
        stream.adapt.last_picture = Some(Instant::now() - restore_wait);
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL * 2);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine());
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL);
        feed_picture(&mut stream, width, height);
        while stream.refinements_left > 0 {
            stream.encoded = Instant::now() - stream.refinement_interval();
            assert!(!stream.refine());
        }
        assert!(stream.still.level_frames >= Still::LEVEL_FRAMES);
        stream.encoded = Instant::now() - REFINE_INTERVAL;
        assert!(!stream.refine(), "a short pause keeps the current size");
        stream.adapt.opened_at = Instant::now() - restore_wait;
        stream.adapt.last_picture = Some(Instant::now() - restore_wait);
        assert!(!stream.adapt.sizes.last().unwrap().rest.over(Instant::now()));
        assert!(stream.refine(), "ask capture for native pixels without any desktop changes");
        assert!(!stream.refine(), "only one request until capture supplies those pixels");
        feed_picture(&mut stream, width, height);
        assert_eq!(stream.encoder.as_ref().unwrap().height, height);
        assert_eq!(stream.opened, 4, "one encoder per resolution");
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [(width, height)], "the pointer keeps its native scale");

        let rest = stream.adapt.sizes.last().unwrap().rest.until;
        poor_motion(&mut stream);
        assert_eq!(stream.settings.height, Some(360), "poor motion again: straight back to the size it had");
        assert_eq!(stream.adapt.sizes.last().unwrap().rest.until, rest, "which is no reason for a longer rest");
    }

    #[test]
    fn a_picture_is_no_larger_than_the_clients_display() {
        let (mut stream, _) = test_stream(Settings { longest: Some(633), ..auto_size_settings() }, 0);
        let (width, height) = (864, 558);
        feed_picture(&mut stream, width, height);
        let encoder = stream.encoder.as_ref().unwrap();
        assert_eq!((encoder.width, encoder.height), (632, 408), "the longer side fits the display, the shape kept");
        stream.settings.longest = Some(1000);
        stream.reopen = true;
        feed_picture(&mut stream, width, height);
        let encoder = stream.encoder.as_ref().unwrap();
        assert_eq!((encoder.width, encoder.height), (width, height), "a larger display takes the screen as it is");
        assert!(stream.shrinker.is_none());
    }

    #[test]
    fn warmup_and_dwell_prevent_cascading_downscales() {
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1200);
        let interval = stream.frame_interval();
        for _ in 0..IDR_WARMUP_FRAMES {
            step_effort(&mut stream, interval, Duration::ZERO, true, true);
        }
        assert_eq!(stream.adapt.weighed.poor, 0);
        assert!(!stream.reopen);
        for _ in 0..30 {
            step_effort(&mut stream, interval, Duration::ZERO, true, true);
        }
        assert!(!stream.reopen);
        assert_eq!(stream.settings.height, None);
    }

    #[test]
    fn idle_native_restore_backs_off_on_repeated_motion() {
        let (mut stream, _) = test_stream(auto_size_settings(), 0);
        stream.screen = (1920, 1200);
        stream.settings.height = None;
        stream.adapt.settled = Some(720);
        let initial_delay = stream.adapt.native_restore_delay;
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(run_adapt(&mut stream, Instant::now(), &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(720));
        assert_eq!(stream.adapt.native_restore_delay, initial_delay * 2);
    }

    #[test]
    fn auto_chroma_ignores_brief_glitches_and_backs_off_after_motion() {
        let (mut stream, _) =
            test_stream(Settings { auto_chroma: true, full_chroma: true, kbps: 4000, ..auto_size_settings() }, 0);
        feed_picture(&mut stream, 128, 128);
        assert!(stream.stacked);
        for _ in 1..adapt::CHROMA_EXIT_STREAK {
            stream.adapt.last_picture = Some(Instant::now() - Duration::from_millis(20));
            feed_picture(&mut stream, 128, 128);
        }
        assert!(stream.stacked);
        stream.adapt.last_picture = Some(Instant::now() - Duration::from_millis(20));
        feed_picture(&mut stream, 128, 128);
        assert!(!stream.stacked);
        stream.reopen = false;
        stream.adapt.last_motion = Instant::now() - Duration::from_secs(6);
        stream.encoded = Instant::now() - stream.refinement_interval();
        assert!(!stream.refine(), "chroma cooldown prevents immediate re-entry");
    }

    #[test]
    fn all_five_priority_levels_differentiate_quality_fps_size_and_chroma() {
        let (mut s_rf, _) = test_stream(Settings { auto_chroma: true, ..auto_size_settings() }, 25);
        feed_picture(&mut s_rf, 128, 128);
        let base_q = s_rf.encoder.as_ref().unwrap().moving_quality;
        assert_eq!(s_rf.tuning.1, base_q + 4);
        assert_eq!(s_rf.tuning.2, moving_buffer(25, 60));
        assert!(!s_rf.stacked);

        let (mut s_q, shared_q) = test_stream(Settings { auto_chroma: true, kbps: 4000, ..auto_size_settings() }, 200);
        s_q.screen = (1920, 1200);
        feed_picture(&mut s_q, 128, 128);
        assert_eq!(s_q.tuning.1, base_q - 2);
        let now = Instant::now();
        s_q.adapt.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(run_adapt(&mut s_q, now, &sample, Duration::from_millis(1), true));
        assert_eq!(s_q.settings.fps, 30, "Quality drops FPS before shrinking resolution");
        assert_eq!(s_q.settings.height, None);

        let (mut s_qf, _) = test_stream(Settings { auto_chroma: true, ..auto_size_settings() }, 400);
        feed_picture(&mut s_qf, 128, 128);
        assert!(s_qf.stacked);
        assert_eq!(s_qf.tuning.1, base_q - 4);
        s_qf.screen = (1920, 1200);
        let now = Instant::now();
        for expected_fps in [30, 20, 15, 15] {
            run_adapt(&mut s_qf, now, &sample, Duration::from_millis(1), true);
            assert_eq!(s_qf.settings.fps, expected_fps);
            assert_eq!(s_qf.settings.height, None);
        }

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
        let (mut stream, _) =
            test_stream(Settings { auto_chroma: true, full_chroma: true, kbps: 3000, ..auto_size_settings() }, 200);
        feed_picture(&mut stream, 128, 128);
        stream.screen = (1920, 1200);
        assert!(stream.stacked);

        let now = Instant::now();
        stream.adapt.opened_at = now - Duration::from_secs(10);
        let sample = Weighed { frames: EFFORT_FRAMES, poor: EFFORT_FRAMES, ..Weighed::default() };
        assert!(run_adapt(&mut stream, now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.fps, 30);
        assert!(stream.settings.full_chroma);
        assert_eq!(stream.settings.height, None);

        assert!(run_adapt(&mut stream, now, &sample, Duration::from_millis(1), true));
        assert!(!stream.settings.full_chroma);
        assert_eq!(stream.settings.height, None);
        assert!(stream.reopen);

        stream.stacked = false;
        assert!(run_adapt(&mut stream, now, &sample, Duration::from_millis(1), true));
        assert_eq!(stream.settings.height, Some(720));
    }

    #[test]
    fn refinement_quality_and_pacing_follow_priority_and_backpressure() {
        for (patience, expected_qp) in [(25, 20), (100, 16), (400, 12)] {
            let (mut stream, _) = test_stream(auto_size_settings(), patience);
            feed_picture(&mut stream, 256, 256);
            stream.encoded = Instant::now() - stream.refinement_interval();
            assert!(!stream.refine());
            assert_eq!(stream.tuning.1, expected_qp);
        }

        let (mut stream, shared) = test_stream(auto_size_settings(), 100);
        feed_picture(&mut stream, 256, 256);
        stream.refinements_left -= 1;
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL);
        shared.held_back.store(true, Ordering::Relaxed);
        assert_eq!(stream.refinement_interval(), REFINE_INTERVAL * 2);
    }

    #[test]
    fn a_link_that_is_held_back_lets_the_idle_capture_sleep() {
        let (mut stream, shared) = test_stream(Settings { kbps: 27_000, ..auto_size_settings() }, 50);
        feed_picture(&mut stream, 1280, 720);
        stream.refine_anew();
        stream.encoded = Instant::now() - Duration::from_secs(5);
        assert!(stream.patience().is_zero(), "a refinement is due");
        shared.held_back.store(true, Ordering::Relaxed);
        stream.refine();
        assert_eq!(stream.patience(), LONGEST_WAIT);
    }
}
