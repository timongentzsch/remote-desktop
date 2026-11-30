//! What goes over the clipboard, on every system: files, text, or an image as PNG, in that order where what was
//! copied comes as several: a file manager offers its files' paths as text too, and a spreadsheet's cells a
//! picture of themselves.

use std::io;
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use super::Waker;

/// Longer texts and larger images are not passed on.
pub const TEXT_LIMIT: usize = 1 << 20;
pub const IMAGE_LIMIT: usize = 16 << 20;
/// The type an image goes by on the clipboards that name types, and to the client.
pub const PNG: &str = "image/png";

#[derive(Clone, Debug, PartialEq)]
pub enum Clip {
    Text(String),
    Image(Vec<u8>),
    /// Files on the host: offered to the client, which may download them, and what it uploaded, to be pasted.
    Files(Vec<std::path::PathBuf>),
}

/// Receives what is newly on the desktop's clipboard.
pub type Copied = Box<dyn FnMut(Clip) + Send>;

/// Where the session leaves what the client copied, for the clipboard's thread to pick up. Linux's waits on the
/// desktop's events and on `waker`; macOS's and Windows's look a few times a second (inbox.rs).
pub struct Inbox {
    clip: Mutex<Option<Clip>>,
    #[cfg(target_os = "linux")]
    waker: Waker,
}

impl Inbox {
    pub fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            clip: Mutex::new(None),
            #[cfg(target_os = "linux")]
            waker: Waker::new()?,
        }))
    }

    pub fn put(&self, clip: Clip) {
        *self.clip.lock().unwrap() = Some(clip);
        #[cfg(target_os = "linux")]
        self.waker.wake();
    }

    /// What was left since the last call, if anything.
    pub fn take(&self) -> Option<Clip> {
        #[cfg(target_os = "linux")]
        self.waker.settle();
        self.clip.lock().unwrap().take()
    }

    /// Becomes readable when `put` was called.
    #[cfg(target_os = "linux")]
    pub fn waker(&self) -> std::os::fd::RawFd {
        self.waker.fd()
    }
}
