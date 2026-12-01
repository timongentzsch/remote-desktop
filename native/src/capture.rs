//! What a session asks of a capture and what a capture hands back. Desktops hand out the screen's picture in
//! different ways, each a capture of the platform's (see platform/), which feeds pictures to a `Stream` for as
//! long as the stream wants them.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

pub struct Settings {
    pub kbps: u32,
    pub fps: u32,
    /// Paint the pointer into the picture. Off when the client draws its own.
    pub cursor: bool,
    /// Keep full colour resolution (4:4:4) instead of 4:2:0.
    pub full_chroma: bool,
    /// Let the stream choose `full_chroma` itself, as encoding time and the bitrate allow (see stream/mod.rs).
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
}

/// The heights, largest first, that the stream shrinks a picture to a step at a time while the link is weak.
pub const HEIGHTS: [usize; 4] = [1080, 720, 540, 360];

/// What a session and its capture exchange while the capture runs.
#[derive(Default)]
pub struct Shared {
    /// The host's screens, where every session's pointer finds them: a capture that looks at them anew says so here.
    pub screens: std::sync::Arc<crate::screen::Layout>,
    pub stop: AtomicBool,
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
    /// For how long the client would rather have video fall behind than see the picture made coarser, in
    /// milliseconds.
    pub patience: AtomicU32,
    /// How long converting and encoding the latest frame took, in microseconds.
    pub encode_micros: AtomicU32,
    /// How long the client took to decode a frame lately, in microseconds, as it says once a second; 0 until
    /// it has.
    pub decode_micros: AtomicU32,
    /// How many frames the bitrate left coarser than they should be, since the session last asked.
    pub coarse: AtomicU32,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shape_gets_its_colours_back_from_under_the_alpha() {
        // Opaque red, half-transparent white, fully transparent.
        let shape = Shape::from_premultiplied(3, 1, (1, 0), [0xFFFF_0000, 0x8080_8080, 0].into_iter());
        assert_eq!(shape.pixels, [255, 0, 0, 255, 255, 255, 255, 128, 0, 0, 0, 0]);
    }
}
