//! Pictures of the screen from a PipeWire screen-cast stream, through the C wrapper in pipewire_stream.c.
//! GNOME and KDE both hand out the screen this way, each after being asked in its own manner.

use std::ffi::{c_int, c_void};
use std::time::{Duration, Instant};
use std::{ptr, slice};

use crate::capture::Shape;
use crate::stream::{GpuBuffer, Stream};

/// How long to wait for pixels on a cast that may send only cursor updates.
const FIRST_PICTURE: Duration = Duration::from_secs(1);
type Recast<'a> = &'a mut dyn FnMut(&Stream) -> Result<u32, String>;

/// Feeds the pictures of PipeWire node `node` to the stream until the stream is no longer wanted or the
/// desktop, named for the error message, ends the cast.
pub fn run(
    mut node: u32,
    mut stream: Stream,
    desktop: &str,
    mut retry: Option<Recast<'_>>,
) -> Result<Option<Stream>, String> {
    let size = stream.settings.virtual_window.map_or((0, 0), |window| window.pixels());
    let mut allow_dmabuf = stream.can_import_gpu();
    let open =
        |node, fps, dmabuf| Screen::open(node, fps, size, dmabuf).ok_or("could not receive the screen from PipeWire");
    let mut screen = open(node, stream.settings.fps, allow_dmabuf)?;
    let mut last: Option<(Vec<u8>, usize, usize, usize)> = None;
    let started = Instant::now();
    let mut due = started;
    // A picture comes a little early or late; one dropped for being early would hold the last for two.
    let early = stream.frame_interval() / 4;
    while stream.wanted() {
        if stream.sync_screen() {
            return Ok(Some(stream));
        }
        match screen.next(stream.patience()) {
            Ok(Some(Frame::Cpu(picture))) => {
                retry = None;
                let now = Instant::now();
                let mut pixels = last.take().map(|(pixels, ..)| pixels).unwrap_or_default();
                pixels.clear();
                pixels.extend_from_slice(picture.pixels);
                last = Some((pixels, picture.stride, picture.width, picture.height));
                if now + early >= due {
                    due = crate::capture::next_frame(due, now, stream.frame_interval());
                    stream.picture(
                        picture.pixels,
                        picture.stride,
                        picture.width,
                        picture.height,
                        stream.shared.movement(),
                    );
                }
            }
            Ok(Some(Frame::DmaBuf(dmabuf, width, height))) => {
                retry = None;
                let now = Instant::now();
                if now + early >= due {
                    due = crate::capture::next_frame(due, now, stream.frame_interval());
                    let handle = (&dmabuf as *const GpuBuffer).cast::<c_void>() as *mut c_void;
                    if stream.gpu_import_picture(handle, width, height, stream.shared.movement()) {
                        last = None;
                    } else {
                        allow_dmabuf = false;
                        screen = open(node, stream.settings.fps, false)?;
                    }
                }
            }
            Ok(None) => {
                if let Some(recast) = retry.take_if(|_| started.elapsed() >= FIRST_PICTURE && stream.wanted()) {
                    node = recast(&stream)?;
                    screen = open(node, stream.settings.fps, allow_dmabuf)?;
                }
            }
            Err(()) => return Err(format!("{desktop} ended the screen cast")),
        }
        if retry.is_none()
            && let Some(shape) = screen.pointer()
        {
            stream.pointer(&shape);
        }
        // Re-present the retained frame immediately on refine() without reconnecting PipeWire.
        if stream.refine() {
            if let Some((pixels, stride, width, height)) = &last {
                stream.picture(pixels, *stride, *width, *height, stream.shared.movement());
            } else if let Ok(again) = open(node, stream.settings.fps, allow_dmabuf) {
                screen = again;
            }
        }
    }
    match stream.ended.take() {
        Some(Err(e)) => Err(e),
        _ => Ok(None),
    }
}

#[repr(C)]
struct Raw {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn screen_open(node: u32, fps: c_int, width: c_int, height: c_int, allow_dmabuf: c_int) -> *mut Raw;
    fn screen_next(
        screen: *mut Raw,
        timeout_ms: c_int,
        pixels: *mut *const u8,
        stride: *mut c_int,
        width: *mut c_int,
        height: *mut c_int,
    ) -> c_int;
    fn screen_dmabuf(
        screen: *mut Raw,
        fd: *mut c_int,
        format: *mut u32,
        offset: *mut u32,
        pitch: *mut u32,
        modifier: *mut u64,
    ) -> c_int;
    fn screen_pointer(
        screen: *mut Raw,
        pixels: *mut *const u32,
        width: *mut c_int,
        height: *mut c_int,
        hot_x: *mut c_int,
        hot_y: *mut c_int,
    ) -> c_int;
    fn screen_close(screen: *mut Raw);
}

/// One picture of the screen: rows of pixels `stride` bytes apart, each blue, green, red and a fourth byte.
struct Picture<'a> {
    pixels: &'a [u8],
    stride: usize,
    width: usize,
    height: usize,
}

enum Frame<'a> {
    Cpu(Picture<'a>),
    DmaBuf(GpuBuffer, usize, usize),
}

struct Screen(*mut Raw);

impl Screen {
    /// Starts receiving the stream of PipeWire node `node`, at no more than `fps` pictures a second.
    /// None if PipeWire is missing or refuses.
    fn open(node: u32, fps: u32, (width, height): (u32, u32), allow_dmabuf: bool) -> Option<Self> {
        let raw =
            unsafe { screen_open(node, fps as c_int, width as c_int, height as c_int, c_int::from(allow_dmabuf)) };
        (!raw.is_null()).then(|| Self(raw))
    }

    /// Waits up to `wait` for the screen to change. None if it did not; an error once the stream has ended.
    fn next(&mut self, wait: Duration) -> Result<Option<Frame<'_>>, ()> {
        let mut pixels = ptr::null();
        let (mut stride, mut width, mut height) = (0, 0, 0);
        match unsafe {
            screen_next(self.0, wait.as_millis() as c_int, &mut pixels, &mut stride, &mut width, &mut height)
        } {
            1 => {
                let (stride, width, height) = (stride as usize, width as usize, height as usize);
                if pixels.is_null() {
                    let mut buf = GpuBuffer::default();
                    let ok = unsafe {
                        screen_dmabuf(
                            self.0,
                            &mut buf.fd,
                            &mut buf.format,
                            &mut buf.offset,
                            &mut buf.pitch,
                            &mut buf.modifier,
                        )
                    };
                    if ok == 1 {
                        return Ok(Some(Frame::DmaBuf(buf, width, height)));
                    }
                    return Ok(None);
                }
                // The picture stays valid until the next call, which needs `&mut self`.
                Ok(Some(Frame::Cpu(Picture {
                    pixels: unsafe { slice::from_raw_parts(pixels, stride * height) },
                    stride,
                    width,
                    height,
                })))
            }
            0 => Ok(None),
            _ => Err(()),
        }
    }

    /// The pointer's shape, if the cast was asked to tell it and it has changed since this was last asked.
    fn pointer(&mut self) -> Option<Shape> {
        let mut pixels = ptr::null();
        let (mut width, mut height, mut hot_x, mut hot_y) = (0, 0, 0, 0);
        if unsafe { screen_pointer(self.0, &mut pixels, &mut width, &mut height, &mut hot_x, &mut hot_y) } == 0 {
            return None;
        }
        // The wrapper keeps the shape's pixels until the next wait for a picture, which needs `&mut self`.
        let pixels = unsafe { slice::from_raw_parts(pixels, (width * height) as usize) };
        let hot = (hot_x.max(0) as u16, hot_y.max(0) as u16);
        Some(Shape::from_premultiplied(width as u16, height as u16, hot, pixels.iter().copied()))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        unsafe { screen_close(self.0) }
    }
}
