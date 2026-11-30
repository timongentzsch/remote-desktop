//! The clipboard in both directions, through pasteboard.m. macOS counts every change of its clipboard, which is
//! looked at a few times a second.

use std::ffi::{c_char, c_int, c_long};
use std::sync::atomic::Ordering;

use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, TEXT_LIMIT};
use crate::platform::inbox::LOOK;
pub use crate::platform::inbox::{Clip, Copied, Inbox};

unsafe extern "C" {
    fn pasteboard_changes() -> c_long;
    fn pasteboard_read(out: *mut c_char, capacity: c_long, image: *mut c_int) -> c_long;
    fn pasteboard_write(bytes: *const c_char, length: c_long, image: c_int);
}

/// Shares the clipboard until `shared.stop` is set.
pub fn run(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), String> {
    let mut seen = unsafe { pasteboard_changes() };
    let mut read = vec![0u8; IMAGE_LIMIT];
    while !shared.stop.load(Ordering::Relaxed) {
        if let Some(put) = inbox.take() {
            let (bytes, image) = match &put {
                Clip::Text(text) => (text.as_bytes(), 0),
                Clip::Image(png) => (png.as_slice(), 1),
            };
            unsafe { pasteboard_write(bytes.as_ptr().cast(), bytes.len() as c_long, image) };
            seen = unsafe { pasteboard_changes() }; // not told back to the client it came from
        }
        let now = unsafe { pasteboard_changes() };
        if now != seen {
            seen = now;
            let mut image = 0;
            let length = unsafe { pasteboard_read(read.as_mut_ptr().cast(), IMAGE_LIMIT as c_long, &mut image) };
            if let Ok(length) = usize::try_from(length) {
                let bytes = &read[..length];
                match image {
                    0 if length <= TEXT_LIMIT => copied(Clip::Text(String::from_utf8_lossy(bytes).into_owned())),
                    0 => {}
                    _ => copied(Clip::Image(bytes.to_vec())),
                }
            }
        }
        std::thread::sleep(LOOK);
    }
    Ok(())
}
