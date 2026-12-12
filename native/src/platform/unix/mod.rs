//! What Linux and macOS do alike, as Unix systems: waiting on file descriptors, the machine's name, and typing
//! without echo.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub mod fd;

/// Allow a reconnect while the previous session restores the displays. On macOS a new
/// display made immediately afterwards can take 4.5 s to appear.
pub const HANDOVER: Duration = Duration::from_secs(5);
static IN_USE: AtomicBool = AtomicBool::new(false);

/// Held until the session has restored the original screens, including on setup failure.
pub struct DisplayGuard(());

impl DisplayGuard {
    pub fn take(busy: &str) -> Result<Self, String> {
        let acquired = || IN_USE.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok();
        if super::wait_for(HANDOVER, acquired) { Ok(Self(())) } else { Err(busy.into()) }
    }

    #[cfg(target_os = "macos")]
    pub fn in_use() -> bool {
        IN_USE.load(Ordering::SeqCst)
    }
}

impl Drop for DisplayGuard {
    fn drop(&mut self) {
        IN_USE.store(false, Ordering::SeqCst);
    }
}

/// The service manager, systemd or launchd, keeps what the host says.
pub fn serve_quietly() {}

/// Runs `action` with terminal echo off, if standard input is a terminal.
pub fn without_echo<T>(action: impl FnOnce() -> T) -> T {
    let mut terminal = unsafe { std::mem::zeroed::<libc::termios>() };
    let is_terminal = unsafe { libc::tcgetattr(0, &mut terminal) } == 0;
    if is_terminal {
        let mut silent = terminal;
        silent.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &silent) };
    }
    let result = action();
    if is_terminal {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &terminal) };
    }
    result
}

/// The machine's name, or nothing where it has none.
pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    match unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) } {
        0 => String::from_utf8_lossy(&buffer[..buffer.iter().position(|&byte| byte == 0).unwrap_or(0)]).into_owned(),
        _ => String::new(),
    }
}
