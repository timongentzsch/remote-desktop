//! The clipboard in both directions, through pasteboard.m: files, text or an image. macOS counts every change of
//! its clipboard, which is looked at a few times a second.

use std::ffi::{c_char, c_int, c_long};
use std::path::PathBuf;

use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, TEXT_LIMIT};
use crate::platform::inbox;
pub use crate::platform::inbox::{Clip, Copied, Inbox};

unsafe extern "C" {
    fn pasteboard_changes() -> c_long;
    fn pasteboard_read(out: *mut c_char, capacity: c_long, image: *mut c_int) -> c_long;
    fn pasteboard_write(bytes: *const c_char, length: c_long, image: c_int);
    fn pasteboard_read_files(out: *mut c_char, capacity: c_long) -> c_long;
    fn pasteboard_write_files(paths: *const c_char, length: c_long);
}

/// Shares the clipboard until `shared.stop` is set.
pub fn run(inbox: &Inbox, shared: &Shared, copied: Copied) -> Result<(), String> {
    let mut buffer = vec![0u8; IMAGE_LIMIT];
    let changes = || unsafe { pasteboard_changes() } as i64;
    inbox::share(inbox, shared, copied, changes, put, || read(&mut buffer));
    Ok(())
}

fn put(clip: &Clip) {
    match clip {
        Clip::Text(text) => unsafe { pasteboard_write(text.as_ptr().cast(), text.len() as c_long, 0) },
        Clip::Image(png) => unsafe { pasteboard_write(png.as_ptr().cast(), png.len() as c_long, 1) },
        Clip::Files(paths) => {
            let lines = paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join("\n");
            unsafe { pasteboard_write_files(lines.as_ptr().cast(), lines.len() as c_long) }
        }
    }
}

/// The clipboard's files, else its text or image, if it is not too large; `buffer` holds what is read.
fn read(buffer: &mut [u8]) -> Option<Clip> {
    let length = unsafe { pasteboard_read_files(buffer.as_mut_ptr().cast(), TEXT_LIMIT as c_long) };
    if let Ok(length) = usize::try_from(length) {
        return Some(Clip::Files(String::from_utf8_lossy(&buffer[..length]).lines().map(PathBuf::from).collect()));
    }
    let mut image = 0;
    let length = unsafe { pasteboard_read(buffer.as_mut_ptr().cast(), IMAGE_LIMIT as c_long, &mut image) };
    let bytes = &buffer[..usize::try_from(length).ok()?];
    match image {
        0 => (bytes.len() <= TEXT_LIMIT).then(|| Clip::Text(String::from_utf8_lossy(bytes).into_owned())),
        _ => Some(Clip::Image(bytes.to_vec())),
    }
}
