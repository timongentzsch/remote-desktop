//! The clipboard in both directions. One thread per session watches the desktop's clipboard and tells the
//! client when it changes, and puts what the client copied onto the desktop's clipboard. How that is
//! done on a kind of desktop is a module here with one function, `run`.

mod mutter;
mod wayland;
mod x11;

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::capture::Shared;
use crate::platform::clip::{IMAGE_LIMIT, PNG, TEXT_LIMIT};
use crate::platform::linux::compositor;
use crate::platform::unix::fd::{self, Waker};

/// How long an application may leave the pipe without a word before it is given up on, and how much is read
/// from it at a time.
const STALL: Duration = Duration::from_secs(1);
const CHUNK: usize = 1 << 16;
/// How often the clipboard thread looks whether the session has ended, between the desktop's events.
pub const LOOK: Duration = Duration::from_millis(250);
/// The names text goes by on a Wayland clipboard, most precise first.
const TEXT_TYPES: [&str; 4] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING"];

pub use crate::platform::clip::{Clip, Copied};

/// Where the session leaves what the client copied, for the clipboard thread to pick up.
pub struct Inbox {
    clip: Mutex<Option<Clip>>,
    waker: Waker,
}

impl Inbox {
    pub fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self { clip: Mutex::new(None), waker: Waker::new()? }))
    }

    pub fn put(&self, clip: Clip) {
        *self.clip.lock().unwrap() = Some(clip);
        self.waker.wake();
    }

    /// Becomes readable when `put` was called, for the clipboard thread to wait on.
    fn waker(&self) -> RawFd {
        self.waker.fd()
    }

    /// What was left since the last call, if anything.
    fn take(&self) -> Option<Clip> {
        self.waker.settle();
        self.clip.lock().unwrap().take()
    }
}

/// Shares the clipboard until `shared.stop` is set.
pub fn run(inbox: &Inbox, shared: &Shared, copied: Copied) -> Result<(), String> {
    if !compositor::available() {
        return x11::run(inbox, shared, copied);
    }
    let offered = compositor::protocols()?;
    if wayland::offered(&offered) {
        wayland::run(&offered, inbox, shared, copied)
    } else {
        mutter::run(inbox, shared, copied)
    }
}

/// The type to ask for of those an application offers: text if it has any, else an image.
fn choose(offered: &[String]) -> Option<&'static str> {
    let has = |kind: &str| offered.iter().any(|offered| offered == kind);
    TEXT_TYPES.into_iter().chain([PNG]).find(|kind| has(kind))
}

/// The types to offer for `clip`.
fn kinds(clip: &Clip) -> &'static [&'static str] {
    match clip {
        Clip::Text(_) => &TEXT_TYPES,
        Clip::Image(_) => &[PNG],
    }
}

/// Reads what an application writes into a pipe, as `kind`. One that stalls, or writes too much, is given up on.
fn read_clip(mut pipe: File, kind: &str) -> Option<Clip> {
    let limit = if kind == PNG { IMAGE_LIMIT } else { TEXT_LIMIT };
    let mut bytes = Vec::new();
    let mut chunk = [0; CHUNK];
    loop {
        if fd::wait_readable([pipe.as_raw_fd()], Some(STALL)) == [false] {
            return None;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) if bytes.len() + count <= limit => bytes.extend(&chunk[..count]),
            _ => return None,
        }
    }
    Some(clip_from(bytes, kind))
}

fn clip_from(bytes: Vec<u8>, kind: &str) -> Clip {
    if kind == PNG { Clip::Image(bytes) } else { Clip::Text(String::from_utf8_lossy(&bytes).into_owned()) }
}

/// The bytes `clip` is handed over as.
fn bytes(clip: &Clip) -> &[u8] {
    match clip {
        Clip::Text(text) => text.as_bytes(),
        Clip::Image(png) => png,
    }
}
