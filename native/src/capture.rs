//! What a session asks of a capture and what a capture hands back. Desktops hand out the screen's picture in
//! different ways, each a capture of the platform's (see platform/), which feeds pictures to a `Stream` for as
//! long as the stream wants them.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
#[cfg(any(test, not(target_os = "macos")))]
use std::time::{Duration, Instant};

pub struct Settings {
    pub kbps: u32,
    pub fps: u32,
    /// Paint the pointer into the picture. Off when the client draws its own.
    pub cursor: bool,
    /// Keep full colour resolution (4:4:4) instead of 4:2:0.
    pub full_chroma: bool,
    /// Let the stream restore full colour when motion stops.
    pub auto_chroma: bool,
    /// The most rows the picture may have: a taller screen is shrunk to this height, keeping its shape. None
    /// leaves it at the screen's own size.
    pub height: Option<usize>,
    /// Let the stream choose `height` itself among `HEIGHTS`, as the link allows (see stream/mod.rs).
    pub auto_size: bool,
    /// The most pixels the picture's longer side may have: the client's display, which shows no more. A phone
    /// that is sent more cannot keep up decoding (an iPhone fell behind and failed at 3456x2234, not at 2532
    /// wide). None leaves it at the screen's own size.
    pub longest: Option<usize>,
    /// The screen to capture, by name (see screen.rs). None, or a name no screen has, means the first.
    pub screen: Option<String>,
    /// A window whose size the capture makes a screen of itself, where the desktop makes one only for a screen
    /// cast that asks for it (GNOME, see platform/linux/virtual_screen/gnome.rs).
    pub virtual_window: Option<crate::screen::Window>,
    /// The client decodes HEVC, which the GPU's encoder then uses where it has it.
    pub hevc: bool,
    /// The client decodes native HEVC RExt 4:4:4 (`hvc1.4.*`).
    pub hevc444: bool,
    /// The client decodes 10-bit HEVC (`hvc1.2.4.*`).
    pub hevc10: bool,
    /// The client decodes AV1 (`av01.*`).
    pub av1: bool,
    /// Prefer 10-bit output when both client and hardware encoder support it.
    pub bit10: bool,
}

/// The heights, largest first, that the stream shrinks a picture to a step at a time while the link is weak.
pub const HEIGHTS: [usize; 5] = [1440, 1080, 720, 540, 360];

/// Cover several queued compositor frames even when touch input arrives at 120 Hz.
#[cfg(any(test, not(target_os = "linux")))]
const MOVE_HISTORY: usize = 16;

impl Shared {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_input_wake(&self, waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
        *self.input_wake.lock().unwrap() = waker;
    }

    pub fn wake_capture(&self) {
        if let Some(waker) = self.input_wake.lock().unwrap().as_ref() {
            waker();
        }
    }

    /// On Linux, submit touch input and publish its ID in the same critical
    /// section. X11 can then submit a screen copy between two complete moves.
    pub fn move_touch(&self, count: u32, inject: impl FnOnce()) {
        #[cfg(target_os = "linux")]
        let mut movement = self.touch_move.lock().unwrap();
        inject();
        #[cfg(target_os = "linux")]
        {
            *movement = Some((count, Instant::now()));
        }
        #[cfg(not(target_os = "linux"))]
        self.record_move(count, crate::platform::move_time());
    }

    /// Sample when acquiring the frame. A move injected during a copy belongs to a later picture.
    pub fn movement(&self) -> u32 {
        #[cfg(target_os = "linux")]
        return self.touch_move.lock().unwrap().map_or(0, |(id, _)| id);
        #[cfg(not(target_os = "linux"))]
        self.rendered_move(u64::MAX)
    }

    #[cfg(any(test, not(target_os = "linux")))]
    fn record_move(&self, count: u32, time: u64) {
        let mut history = self.move_times.lock().unwrap();
        history.rotate_right(1);
        history[0] = (time, count);
    }

    /// Compare only timestamps from the same platform clock. Frames older than the
    /// history must not advance the browser's pointer.
    #[cfg(any(test, not(target_os = "linux")))]
    pub fn rendered_move(&self, time: u64) -> u32 {
        self.move_times.lock().unwrap().iter().find(|(at, _)| *at <= time).map_or(0, |&(_, count)| count)
    }
}

/// What a session and its capture exchange while the capture runs.
#[derive(Default)]
pub struct Shared {
    /// The host's screens, where every session's pointer finds them: a capture that looks at them anew says so here.
    pub screens: std::sync::Arc<crate::screen::Layout>,
    /// Latest move injected for a touch client. Its video echoes the count so drags follow the picture.
    #[cfg(any(test, not(target_os = "linux")))]
    pub move_times: std::sync::Mutex<[(u64, u32); MOVE_HISTORY]>,
    /// X11 needs the time and ID of the same move when waiting for a repaint.
    #[cfg(target_os = "linux")]
    pub touch_move: std::sync::Mutex<Option<(u32, Instant)>>,
    pub stop: AtomicBool,
    /// An agent must never follow the fallback to a different screen.
    pub granted_screen: Option<crate::screen::Screen>,
    pub snapshot: Option<crate::stream::snapshot::Request>,
    /// Set by the session when its client needs a frame it can decode without any before it,
    pub fresh: AtomicBool,
    /// and when it lost frames after the one `confirmed` says: it needs one it can decode from that one on.
    pub recover: AtomicBool,
    /// The latest frame the client is known to have, as its id (see `Frame`) plus one; 0 while none is.
    pub confirmed: AtomicU64,
    /// The bitrate in kbit/s the session now allows; 0 until it sets one.
    pub kbps: AtomicU32,
    /// Set while that bitrate is still on its way up to what the link carries or the client wants.
    pub climbing: AtomicBool,
    /// Set when the link is below the client's ceiling and has recently been constrained.
    pub held_back: AtomicBool,
    /// For how long the client would rather have video fall behind than see the picture made coarser, in
    /// milliseconds.
    pub patience: AtomicU32,
    /// How long converting and encoding the latest frame took, in microseconds.
    pub encode_micros: AtomicU32,
    /// How long the client took to decode a frame lately, in microseconds, as it says once a second; 0 until
    /// it has.
    pub decode_micros: AtomicU32,
    /// Frames limited by bitrate, including reduced pictures waiting for enough room to grow.
    pub coarse: AtomicU32,
    /// Dynamic client viewport cap (longer side in device pixels) updated live in Auto mode.
    pub longest: AtomicU32,
    /// Detected client display refresh rate in Hz (0 = unknown/auto default).
    pub display_hz: AtomicU32,
    /// Optional capture-loop wake callback triggered on interactive input.
    pub input_wake: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// Active codec/encoder label shown in the client diagnostics panel (e.g. "HEVC 4:4:4 · nvenc").
    pub encoder_info: std::sync::Mutex<String>,
    /// Live target screen name updated by `["screen", name]` for zero-reconnect monitor switching.
    pub wanted_screen: std::sync::Mutex<Option<String>>,
    /// True while a mouse button is held down on the remote desktop (active drag).
    pub button_held: AtomicBool,
}

/// What the pointer looks like: rows of pixels, each red, green, blue and how opaque it is, and the place in
/// the picture that is at the pointer's position. One of no size leaves the client none to draw: the pointer
/// is hidden, or in the picture already.
#[derive(Clone, Default, PartialEq)]
pub struct Shape {
    pub width: u16,
    pub height: u16,
    pub hot: (u16, u16),
    pub pixels: Vec<u8>,
}

impl Shape {
    /// A shape from pixels as desktops hand them out: 32 bits each, alpha on top and blue at the bottom, the
    /// colours already multiplied by the alpha.
    #[cfg_attr(target_os = "macos", allow(dead_code))] // macOS tells the client no pointer shapes yet
    pub fn from_premultiplied(width: u16, height: u16, hot: (u16, u16), argb: impl Iterator<Item = u32>) -> Self {
        let straight =
            |colour: u8, alpha: u8| (colour as u32 * 255).checked_div(alpha as u32).unwrap_or(0).min(255) as u8;
        let pixels = argb.flat_map(|pixel| {
            let [blue, green, red, alpha] = pixel.to_le_bytes();
            [straight(red, alpha), straight(green, alpha), straight(blue, alpha), alpha]
        });
        Self { width, height, hot, pixels: pixels.collect() }
    }
}

/// A frame of the video stream: its id, which counts up from frame to frame for as long as the stream lasts,
/// and for a frame that a client which lost frames decodes from the one it has, that one's id.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub id: u64,
    pub after: Option<u64>,
}

/// What a capture hands to its session.
pub enum Output<'a> {
    /// The source display's pixel size before any stream downscaling.
    ScreenSize(usize, usize),
    /// The next piece of the video stream, and the frame it carries, if it carries one.
    Video(Vec<u8>, Option<Frame>),
    /// The pointer's shape, where the client draws the pointer and the desktop tells its shape.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Pointer(&'a Shape),
}

/// Receives what the capture puts out; returns false once nobody is listening any more.
pub type Sink = Box<dyn FnMut(Output) -> bool + Send>;

/// Stay on the frame clock. After a missed interval or idle desktop, begin a new interval at capture time so
/// there is no burst of overdue frames.
#[cfg(any(test, not(target_os = "macos")))]
pub fn next_frame(due: Instant, started: Instant, interval: Duration) -> Instant {
    if started >= due + interval { started + interval } else { due + interval }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_frames_echo_only_input_before_composition() {
        let shared = Shared::default();
        for id in 1..=2 * MOVE_HISTORY as u32 {
            shared.record_move(id, u64::from(id) * 100);
            for t in 0..=id * 100 + 1 {
                let last = t / 100;
                let expected = if id - last < MOVE_HISTORY as u32 { last } else { 0 };
                assert_eq!(shared.rendered_move(t.into()), expected);
            }
        }
        shared.record_move(40, 0); // platform clock unavailable
        assert_eq!(shared.rendered_move(1), 40);
    }

    #[test]
    fn frame_deadlines_follow_the_requested_rate_and_restart_after_a_stall() {
        let start = Instant::now();
        let interval = Duration::from_secs(1) / 60;
        let second = next_frame(start, start, interval);
        assert_eq!(second, start + interval);
        let late = Duration::from_micros(800);
        assert_eq!(next_frame(second, second + late, interval), start + 2 * interval);
        let resumed = second + Duration::from_secs(1);
        assert_eq!(next_frame(second, resumed, interval), resumed + interval);
    }

    #[test]
    fn a_shape_gets_its_colours_back_from_under_the_alpha() {
        // Opaque red, half-transparent white, fully transparent.
        let shape = Shape::from_premultiplied(3, 1, (1, 0), [0xFFFF_0000, 0x8080_8080, 0].into_iter());
        assert_eq!(shape.pixels, [255, 0, 0, 255, 255, 255, 255, 128, 0, 0, 0, 0]);
    }
}
