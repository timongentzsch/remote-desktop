//! Everything that differs from one operating system to another, behind the one surface the rest of the host
//! uses. Each system is a module here that provides these same names, chosen when the host is built: Linux,
//! macOS and Windows. The rest of the host (the server and sessions, the bitrate, QUIC, the stream and its
//! encoders, and the client) is the same everywhere. What Linux and macOS do alike is in unix/.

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
// hidden while a client draws its own where the picture would show it too (`hide_pointer()`), and undoing
// what a host that crashed left changed (`restore_leftovers()`).
#[cfg(not(target_os = "linux"))]
pub use display::{capture, hide_pointer, restore_leftovers, wake_displays};
#[cfg(target_os = "linux")]
pub use linux::{capture::run as capture, displays::wake_displays, pointer::hide as hide_pointer, restore_leftovers};
pub use os::screens;
pub use os::virtual_screen;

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
    pub fn hide_pointer() -> Option<()> {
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

/// Opens `address` in the user's browser, the system's way; false where there is no desktop to open it on.
pub fn open_in_browser(address: &str) -> bool {
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return false;
    }
    #[cfg(target_os = "macos")]
    let command = ("open", vec![address]);
    #[cfg(target_os = "linux")]
    let command = ("xdg-open", vec![address]);
    #[cfg(windows)]
    let command = ("cmd", vec!["/c", "start", "", address]);
    crate::install::run_quietly(command.0, &command.1)
}

/// Tailscale's addresses (see `server::on_tailnet`), as firewalls take them.
#[cfg(any(target_os = "linux", windows))]
fn tailnet_ranges() -> [String; 2] {
    use crate::server::{TAILNET_V4 as V4, TAILNET_V6 as V6};
    [format!("{}/{}", V4.0, V4.1), format!("{}/{}", V6.0, V6.1)]
}

pub fn password_path() -> std::path::PathBuf {
    data_directory().join("password")
}

// Waiting on a socket or a wake from another thread (`Waker`).
pub use os::fd::Waker;
