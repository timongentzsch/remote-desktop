//! The screen's picture through ScreenCaptureKit, which capture.m drives: it hands over each new frame of the
//! chosen display, and none while the screen is still. A display that changes size is captured anew.

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::Ordering;

use super::virtual_screen::{self, DISPLAY};
use crate::stream::Stream;

/// Why there is no picture where macOS does not let the host record the screen, as the client's page says it.
/// macOS tells a running host that it was allowed only once it starts again, which the install sees to.
const NOT_RECORDING: &str = "macOS does not let it record the screen. At the Mac, run: remote-desktop install";

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    /// Whether the host may record the screen. macOS answers a running host as it did when it first asked: one
    /// that was allowed meanwhile learns it when it starts again.
    pub safe fn may_record() -> bool;
    fn display_pixels(display: u32, width: *mut usize, height: *mut usize);
    fn capture_start(
        display: u32,
        width: usize,
        height: usize,
        fps: c_int,
        cursor: c_int,
        agent: c_int,
        error: *mut c_char,
        size: c_int,
    ) -> *mut c_void;
    fn capture_next(
        capture: *mut c_void,
        millis: c_int,
        frame: *mut *mut c_void,
        pixels: *mut *const u8,
        stride: *mut usize,
        width: *mut usize,
        height: *mut usize,
        display_time: *mut u64,
    ) -> c_int;
    fn capture_last(
        capture: *mut c_void,
        frame: *mut *mut c_void,
        pixels: *mut *const u8,
        stride: *mut usize,
        width: *mut usize,
        height: *mut usize,
        display_time: *mut u64,
    ) -> c_int;
    fn capture_next_gpu(
        capture: *mut c_void,
        millis: c_int,
        frame: *mut *mut c_void,
        width: *mut usize,
        height: *mut usize,
        display_time: *mut u64,
    ) -> c_int;
    fn capture_last_gpu(
        capture: *mut c_void,
        frame: *mut *mut c_void,
        width: *mut usize,
        height: *mut usize,
        display_time: *mut u64,
    ) -> c_int;
    fn capture_release_gpu(frame: *mut c_void);
    fn capture_cursor(
        last_seed: *mut c_int,
        rgba: *mut u8,
        cap: usize,
        w: *mut u16,
        h: *mut u16,
        hx: *mut u16,
        hy: *mut u16,
    ) -> c_int;
    fn capture_update_fps(capture: *mut c_void, fps: c_int);
    fn capture_release(frame: *mut c_void);
    fn capture_stop(capture: *mut c_void);
}

// SCStreamFrameInfoDisplayTime uses the Mach absolute clock.
pub(crate) fn move_time() -> u64 {
    unsafe { mach_absolute_time() }
}

/// The display's size in pixels: the virtual display's as it was made (see virtual_screen.rs).
fn pixels(display: u32) -> (usize, usize) {
    if display != 0 && display == DISPLAY.load(Ordering::SeqCst) {
        let [width, height, scale] = *virtual_screen::SIZE.lock().unwrap();
        return ((width * scale) as usize, (height * scale) as usize);
    }
    let (mut width, mut height) = (0, 0);
    unsafe { display_pixels(display, &mut width, &mut height) };
    (width, height)
}

// Virtual display handover can precede a notification. Snapshots always validate their selection.
fn reuse_display(previous: (u32, u32), current: (u32, u32), snapshot: bool) -> bool {
    !snapshot && current.0 != 0 && previous == current
}

/// Captures the chosen display at its size, until another is chosen, its size changes, or the stream is no longer
/// wanted.
pub fn run(stream: &mut Stream) -> Result<(), String> {
    if !may_record() {
        return Err(NOT_RECORDING.into());
    }
    let display = super::display(stream)?;
    let size = pixels(display);
    // A display being made has no number or no size yet.
    if display == 0 || size == (0, 0) {
        std::thread::sleep(stream.frame_interval());
        return Ok(());
    }
    let (mut fps, cursor) = (stream.settings.fps as c_int, stream.settings.cursor as c_int);
    let agent = stream.shared.granted_screen.is_some() as c_int;
    let capture = super::started(|error, error_size| unsafe {
        capture_start(display, size.0, size.1, fps, cursor, agent, error, error_size)
    })
    .map_err(|reason| format!("display {display} cannot be captured: {reason}"))?;
    let mut ended = Ok(());
    let mut checked = (0, 0);
    let mut cursor_seed: c_int = -1;
    let mut cursor_buf = vec![0u8; 128 * 128 * 4];
    while stream.wanted() {
        if stream.sync_screen() {
            break;
        }
        let layout = (super::DISPLAY_REVISION.load(Ordering::Relaxed), DISPLAY.load(Ordering::SeqCst));
        if !reuse_display(checked, layout, stream.shared.granted_screen.is_some()) {
            if super::display(stream) != Ok(display) || pixels(display) != size {
                break;
            }
            checked = layout;
        }
        if !stream.settings.cursor {
            let (mut cw, mut ch, mut hx, mut hy) = (0u16, 0u16, 0u16, 0u16);
            if unsafe {
                capture_cursor(
                    &mut cursor_seed,
                    cursor_buf.as_mut_ptr(),
                    cursor_buf.len(),
                    &mut cw,
                    &mut ch,
                    &mut hx,
                    &mut hy,
                )
            } == 1
            {
                let len = cw as usize * ch as usize * 4;
                let shape =
                    crate::capture::Shape { width: cw, height: ch, hot: (hx, hy), pixels: cursor_buf[..len].to_vec() };
                stream.pointer(&shape);
            }
        }
        let wait = if stream.settings.cursor {
            stream.patience()
        } else {
            stream.patience().min(std::time::Duration::from_millis(16))
        };
        let millis = crate::platform::poll_millis(wait);
        let (mut frame, mut width, mut height, mut display_time) = (std::ptr::null_mut(), 0, 0, 0);
        if stream.shared.snapshot.is_none() {
            match unsafe { capture_next_gpu(capture, millis, &mut frame, &mut width, &mut height, &mut display_time) } {
                1 => {
                    let movement = if display_time == 0 {
                        stream.shared.movement()
                    } else {
                        stream.shared.rendered_move(display_time)
                    };
                    if !stream.gpu_import_picture(frame, width, height, movement) {
                        // Fall back to CPU lock if encoder is x264 or GPU import failed.
                        unsafe { capture_release_gpu(frame) };
                        let (mut pframe, mut ptr, mut stride) = (std::ptr::null_mut(), std::ptr::null(), 0);
                        if unsafe {
                            capture_last(
                                capture,
                                &mut pframe,
                                &mut ptr,
                                &mut stride,
                                &mut width,
                                &mut height,
                                &mut display_time,
                            )
                        } == 1
                        {
                            let bytes = unsafe { std::slice::from_raw_parts(ptr, stride * height) };
                            stream.picture(bytes, stride, width, height, movement);
                            unsafe { capture_release(pframe) };
                        }
                    } else {
                        unsafe { capture_release_gpu(frame) };
                    }
                }
                0 => {}
                _ => {
                    ended = Err("the screen's capture stopped".into());
                    break;
                }
            }
        } else {
            let (mut ptr, mut stride) = (std::ptr::null(), 0);
            match unsafe {
                capture_next(
                    capture,
                    millis,
                    &mut frame,
                    &mut ptr,
                    &mut stride,
                    &mut width,
                    &mut height,
                    &mut display_time,
                )
            } {
                1 => {
                    let bytes = unsafe { std::slice::from_raw_parts(ptr, stride * height) };
                    let movement = if display_time == 0 {
                        stream.shared.movement()
                    } else {
                        stream.shared.rendered_move(display_time)
                    };
                    stream.picture(bytes, stride, width, height, movement);
                    unsafe { capture_release(frame) };
                }
                0 => {}
                _ => {
                    ended = Err("the screen's capture stopped".into());
                    break;
                }
            }
        }
        if stream.refine() {
            let mut gframe = std::ptr::null_mut();
            let mut ok = false;
            if stream.shared.snapshot.is_none()
                && unsafe { capture_last_gpu(capture, &mut gframe, &mut width, &mut height, &mut display_time) } == 1
            {
                let movement = if display_time == 0 {
                    stream.shared.movement()
                } else {
                    stream.shared.rendered_move(display_time)
                };
                ok = stream.gpu_import_picture(gframe, width, height, movement);
                unsafe { capture_release_gpu(gframe) };
            }
            if !ok {
                let (mut pframe, mut ptr, mut stride) = (std::ptr::null_mut(), std::ptr::null(), 0);
                if unsafe {
                    capture_last(
                        capture,
                        &mut pframe,
                        &mut ptr,
                        &mut stride,
                        &mut width,
                        &mut height,
                        &mut display_time,
                    )
                } == 1
                {
                    let movement = if display_time == 0 {
                        stream.shared.movement()
                    } else {
                        stream.shared.rendered_move(display_time)
                    };
                    let bytes = unsafe { std::slice::from_raw_parts(ptr, stride * height) };
                    stream.picture(bytes, stride, width, height, movement);
                    unsafe { capture_release(pframe) };
                } else {
                    break;
                }
            }
        }
        if stream.settings.fps as c_int != fps {
            fps = stream.settings.fps as c_int;
            unsafe { capture_update_fps(capture, fps) };
        }
    }
    unsafe { capture_stop(capture) };
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unchanged_interactive_display_with_notifications_can_skip_a_check() {
        let seen = (1, 7);
        assert!(reuse_display(seen, seen, false));
        assert!(!reuse_display(seen, seen, true));
        assert!(!reuse_display(seen, (2, 7), false));
        assert!(!reuse_display(seen, (1, 0), false));
        assert!(!reuse_display((0, 0), (0, 0), false));
    }
}
