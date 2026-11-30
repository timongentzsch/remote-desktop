//! The clipboard in both directions. One thread per session watches the desktop's clipboard and tells the
//! client when it changes, and puts what the client copied onto the desktop's clipboard. How that is
//! done on a kind of desktop is a module here with one function, `run`.

mod mutter;
mod wayland;
mod x11;

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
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
/// The names text goes by on a clipboard, Wayland's or X11's, most precise first.
const TEXT_TYPES: [&str; 4] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING"];
/// Files as file managers copy them: a list of their URIs, and GNOME's own form of it, which says "copy" first
/// and is what GTK's file manager pastes from.
const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
/// What a list of files is offered as: those two, and the paths as text for programs that take nothing else.
const FILE_TYPES: [&str; 6] = [GNOME_FILES, URI_LIST, TEXT_TYPES[0], TEXT_TYPES[1], TEXT_TYPES[2], TEXT_TYPES[3]];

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

/// The types to ask for, in turn, of those an application offers: its files, else its text, else its image. A
/// list of URIs that are not all local files, such as a copied link, is passed over for the text.
fn candidates(offered: &[String]) -> Vec<&'static str> {
    let has = |kind: &str| offered.iter().any(|offered| offered == kind);
    let text = TEXT_TYPES.into_iter().find(|kind| has(kind));
    [Some(URI_LIST).filter(|kind| has(kind)), text, Some(PNG).filter(|kind| has(kind))].into_iter().flatten().collect()
}

/// The types to offer for `clip`.
fn kinds(clip: &Clip) -> &'static [&'static str] {
    match clip {
        Clip::Text(_) => &TEXT_TYPES,
        Clip::Image(_) => &[PNG],
        Clip::Files(_) => &FILE_TYPES,
    }
}

/// Reads what an application writes into a pipe, as `kind`. One that stalls, or writes too much, is given up on,
/// as is a list of URIs that are not all local files.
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
    clip_from(bytes, kind)
}

fn clip_from(bytes: Vec<u8>, kind: &str) -> Option<Clip> {
    match kind {
        PNG => Some(Clip::Image(bytes)),
        URI_LIST => local_files(&bytes).map(Clip::Files),
        _ => Some(Clip::Text(String::from_utf8_lossy(&bytes).into_owned())),
    }
}

/// What `clip` is handed over as, when asked for as `kind`.
fn content<'a>(clip: &'a Clip, kind: &str) -> Cow<'a, [u8]> {
    match clip {
        Clip::Text(text) => Cow::Borrowed(text.as_bytes()),
        Clip::Image(png) => Cow::Borrowed(png),
        Clip::Files(paths) => {
            let uris = paths.iter().map(|path| file_uri(path));
            Cow::Owned(match kind {
                URI_LIST => uris.map(|uri| uri + "\r\n").collect::<String>().into_bytes(),
                GNOME_FILES => ["copy".to_string()].into_iter().chain(uris).collect::<Vec<_>>().join("\n").into_bytes(),
                _ => paths.iter().map(|path| path.as_os_str().as_bytes()).collect::<Vec<_>>().join(&b'\n'),
            })
        }
    }
}

/// The paths a list of URIs names (RFC 2483: one a line, # for comments), if they are all local files.
fn local_files(list: &[u8]) -> Option<Vec<PathBuf>> {
    let lines = list.split(|&byte| byte == b'\n').map(|line| line.trim_ascii()).filter(|line| !line.is_empty());
    let paths: Option<Vec<PathBuf>> = lines
        .filter(|line| !line.starts_with(b"#"))
        .map(|line| {
            let path = line.strip_prefix(b"file://localhost").or_else(|| line.strip_prefix(b"file://"))?;
            Some(PathBuf::from(std::ffi::OsString::from_vec(unescape(path.starts_with(b"/").then_some(path)?)?)))
        })
        .collect();
    paths.filter(|paths| !paths.is_empty())
}

/// A path as a file URI: every byte but letters, digits and `/-._~` is escaped.
fn file_uri(path: &std::path::Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => uri.push(byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

/// A URI's path with its %XX escapes undone; none where one is broken.
fn unescape(path: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path;
    while let Some((&byte, after)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(after.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &after[2..];
        } else {
            bytes.push(byte);
            rest = after;
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_go_as_uris_and_come_back() {
        let paths = vec![PathBuf::from("/home/a/Größe 1%.txt"), PathBuf::from("/tmp/x")];
        let files = Clip::Files(paths.clone());
        let listed = content(&files, URI_LIST);
        assert_eq!(&*listed, b"file:///home/a/Gr%C3%B6%C3%9Fe%201%25.txt\r\nfile:///tmp/x\r\n");
        assert_eq!(local_files(&listed), Some(paths.clone()));
        let gnome = content(&files, GNOME_FILES);
        assert!(gnome.starts_with(b"copy\nfile:///home/"));
    }

    #[test]
    fn a_list_that_is_not_all_local_files_is_none() {
        assert_eq!(local_files(b"# a comment\nfile://localhost/etc/hosts\n"), Some(vec![PathBuf::from("/etc/hosts")]));
        assert_eq!(local_files(b"https://example.com/\n"), None);
        assert_eq!(local_files(b"file:///a\nhttps://example.com/\n"), None);
        assert_eq!(local_files(b"file://otherhost/a\n"), None);
        assert_eq!(local_files(b"file:///broken%2"), None);
        assert_eq!(local_files(b""), None);
    }

    #[test]
    fn files_come_before_text_and_text_before_an_image() {
        let offered = |kinds: &[&str]| kinds.iter().map(|kind| kind.to_string()).collect::<Vec<_>>();
        assert_eq!(candidates(&offered(&[PNG, "text/plain", URI_LIST])), [URI_LIST, "text/plain", PNG]);
        assert_eq!(candidates(&offered(&[PNG, "STRING", "UTF8_STRING"])), ["UTF8_STRING", PNG]);
        assert!(candidates(&offered(&["application/x-other"])).is_empty());
    }
}
