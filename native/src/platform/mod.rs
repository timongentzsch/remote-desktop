//! Everything that differs from one operating system to another, behind the one surface the rest of the host
//! uses. Each system is a module here that provides these same names, chosen when the host is built: Linux,
//! macOS and Windows. The rest of the host (the server and sessions, the bitrate, QUIC, the stream and its
//! encoders, and the client) is the same everywhere. What Linux and macOS do alike is in unix/.

/// Both poll and WSAPoll take whole milliseconds. Round up so the last fraction never spins.
fn poll_millis(limit: std::time::Duration) -> i32 {
    const NANOS_PER_MS: u128 = 1_000_000;
    limit.as_nanos().div_ceil(NANOS_PER_MS).min(i32::MAX as u128) as i32
}

pub mod clip;
pub mod tcp;
#[cfg(unix)]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as os;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[cfg(not(target_os = "linux"))]
mod inbox;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("there is no platform module for this operating system yet: see platform/mod.rs");

// The screen: its picture for a session (`capture(settings, shared, sink)`, see capture.rs), the screens there
// are (`screens()`), waking those that sleep (`wake_displays(&input)`), a screen made to the client's window
// where the desktop supports it (`virtual_screen::VirtualScreen`, for a screen::Window), the desktop's pointer
// shared between viewers where the desktop forces it (`pointer_mode`), and undoing
// what a host that crashed left changed (`restore_leftovers()`).
#[cfg(not(target_os = "linux"))]
pub use display::{capture, pointer_mode, restore_leftovers, shared_pointer, wake_displays};
#[cfg(target_os = "linux")]
pub use linux::{
    capture::run as capture,
    displays::wake_displays,
    pointer::{mode as pointer_mode, shared as shared_pointer},
    restore_leftovers,
};
pub use os::screens;
pub use os::virtual_screen;

#[cfg(unix)]
impl virtual_screen::VirtualScreen {
    pub fn scale_percent(&self) -> Option<u32> {
        None // made at the client's scale
    }
}

#[cfg(not(target_os = "linux"))]
impl virtual_screen::VirtualScreen {
    pub fn kind() -> &'static str {
        if cfg!(windows) { "windows" } else { "mirror" }
    }

    pub fn made_by_capture(&self) -> Option<crate::screen::Window> {
        None // only GNOME creates the screen during capture
    }
}

#[cfg(not(target_os = "linux"))]
mod display {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::capture::{Settings, Shared, Sink};
    use crate::stream::Stream;

    /// Reopen capture when the display changes. A mode switch, virtual display or secure desktop may
    /// temporarily refuse capture while the session is still wanted.
    pub fn capture(settings: Settings, shared: Arc<Shared>, sink: Sink) -> Result<(), String> {
        const REFUSING: Duration = Duration::from_secs(8);
        let mut stream = Stream::new(settings, shared, sink);
        let mut refused = None;
        while stream.wanted() {
            match super::os::capture::run(&mut stream) {
                Ok(()) => refused = None,
                Err(error) if refused.get_or_insert_with(Instant::now).elapsed() > REFUSING => return Err(error),
                Err(_) => std::thread::sleep(stream.frame_interval()),
            }
        }
        stream.ended.take().unwrap_or(Ok(()))
    }

    // Only Linux has displays to wake by a key and a desktop whose pointer has to be hidden.
    pub fn wake_displays(_input: &super::Input) {}
    pub fn shared_pointer() -> bool {
        false
    }
    pub fn pointer_mode(_streamed: &mut bool) -> Option<()> {
        None
    }
    /// A Windows display keeps the mode and scale a client gave it when the host ends without undoing them.
    pub fn restore_leftovers() {
        #[cfg(windows)]
        super::os::virtual_screen::restore_leftover();
    }
}

// What the client does: keys, buttons and the pointer, in the client's codes, which are Linux's (linux/input.rs).
pub use os::input::Input;

// What the session sends along: the desktop's sound, 48 kHz stereo samples that `record_sound(shared, sound)`
// hands to the encoder (audio.rs), and the clipboard both ways (`clipboard::{Inbox, run}`, clip.rs).
pub use os::audio::run as record_sound;
pub use os::clipboard;

// Setting the host up: the `install`, `uninstall`, `password` and `certificate` commands, the host at the
// login screen (`login_screen(address)`), and a user's host finding the desktop to serve (`await_desktop()`).
// Only Linux has a login screen the host can show; elsewhere the host is started in the user's session.
#[cfg(target_os = "linux")]
pub use os::greeter::{await_desktop, run as login_screen};
pub use os::install;
#[cfg(not(target_os = "linux"))]
pub fn login_screen(_address: &str) -> ! {
    crate::fail("the host cannot show this system's login screen")
}
#[cfg(not(target_os = "linux"))]
pub fn await_desktop() {}

// What the host's first thread does for good (`run_main(serve)`): it serves, but on macOS, where it has to be
// the one the system tells of displays that come and go, while another serves.
#[cfg(target_os = "macos")]
pub use os::run_main;
#[cfg(not(target_os = "macos"))]
pub fn run_main(serve: impl FnOnce() + Send + 'static) -> ! {
    serve();
    unreachable!("serving goes on for good")
}

// Where the password and certificate are kept, where uploaded files go (`downloads()`), the machine's name,
// typing the password unseen, and a host that runs without a terminal saying what it says somewhere it is kept
// (`serve_quietly()`).
pub use os::{data_directory, downloads, hostname, serve_quietly, without_echo};

/// Writes a file only its owner can read, creating the directory it lives in. On Windows it inherits the
/// access of the user's own directory it is in.
pub fn write_private(path: &std::path::Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::fs::create_dir_all(path.parent().unwrap())
        .and_then(|()| options.open(path))
        .and_then(|mut file| file.write_all(contents))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// Whether the host may record the screen, which only macOS asks its user for.
pub fn may_record() -> bool {
    #[cfg(target_os = "macos")]
    return os::capture::may_record();
    #[cfg(not(target_os = "macos"))]
    true
}

/// Whether `done` came true within `limit`, asking it every 50 ms.
#[cfg(not(windows))]
fn wait_for(limit: std::time::Duration, mut done: impl FnMut() -> bool) -> bool {
    let began = std::time::Instant::now();
    while !done() {
        if began.elapsed() > limit {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    true
}

pub fn password_path() -> std::path::PathBuf {
    data_directory().join("password")
}

// Waiting on a socket or a wake from another thread (`Waker`).
pub use os::fd::Waker;
