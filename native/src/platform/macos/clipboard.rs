//! The clipboard in both directions, through pasteboard.m: files, text or an image. macOS counts every change of
//! its clipboard, which is looked at a few times a second.

use std::ffi::{c_char, c_int, c_long};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, TEXT_LIMIT};
use crate::platform::inbox::LOOK;
pub use crate::platform::inbox::{Clip, Copied, Inbox};

unsafe extern "C" {
    fn pasteboard_changes() -> c_long;
    fn pasteboard_read(out: *mut c_char, capacity: c_long, image: *mut c_int) -> c_long;
    fn pasteboard_write(bytes: *const c_char, length: c_long, image: c_int);
    fn pasteboard_read_files(out: *mut c_char, capacity: c_long) -> c_long;
    fn pasteboard_write_files(paths: *const c_char, length: c_long);
}

/// Shares the clipboard until `shared.stop` is set.
pub fn run(inbox: &Inbox, shared: &Shared, mut copied: Copied) -> Result<(), String> {
    let mut seen = unsafe { pasteboard_changes() };
    let mut read = vec![0u8; IMAGE_LIMIT];
    while !shared.stop.load(Ordering::Relaxed) {
        if let Some(put) = inbox.take() {
            match &put {
                Clip::Text(text) => unsafe { pasteboard_write(text.as_ptr().cast(), text.len() as c_long, 0) },
                Clip::Image(png) => unsafe { pasteboard_write(png.as_ptr().cast(), png.len() as c_long, 1) },
                Clip::Files(paths) => {
                    let lines = paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join("\n");
                    unsafe { pasteboard_write_files(lines.as_ptr().cast(), lines.len() as c_long) }
                }
            }
            seen = unsafe { pasteboard_changes() }; // not told back to the client it came from
        }
        let now = unsafe { pasteboard_changes() };
        if now != seen {
            seen = now;
            let length = unsafe { pasteboard_read_files(read.as_mut_ptr().cast(), TEXT_LIMIT as c_long) };
            if let Ok(length) = usize::try_from(length) {
                let lines = String::from_utf8_lossy(&read[..length]).into_owned();
                copied(Clip::Files(lines.lines().map(PathBuf::from).collect()));
                std::thread::sleep(LOOK);
                continue;
            }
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
