//! Where a session leaves what the client copied, on the systems whose clipboard is looked at a few times a
//! second, macOS and Windows: the clipboard's thread picks it up at its next look.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use crate::platform::clip::{Clip, Copied};

/// How often the clipboard is looked at.
pub const LOOK: Duration = Duration::from_millis(100);

pub struct Inbox {
    clip: Mutex<Option<Clip>>,
}

impl Inbox {
    pub fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self { clip: Mutex::new(None) }))
    }

    pub fn put(&self, clip: Clip) {
        *self.clip.lock().unwrap() = Some(clip);
    }

    pub fn take(&self) -> Option<Clip> {
        self.clip.lock().unwrap().take()
    }
}
