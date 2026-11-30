//! A screen of the size of the client's window, for a client that asked to match its device. Hyprland and Sway
//! make a headless output for it and switch the machine's own screens off meanwhile (headless.rs, sway.rs), and
//! so does KDE with a virtual output (kwin.rs); GNOME makes a virtual monitor for the capture that asks for it
//! (gnome.rs); an X server gives its screen a mode of that size (mode.rs). The machine's screens are as they were when the
//! client goes. Elsewhere the session shows one of the machine's screens as usual.

mod gnome;
mod headless;
mod kwin;
mod mode;
mod sway;

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{compositor, display_config, hyprland, sway as sway_ipc};
use crate::screen::Window;

/// How long a session that ends may take to give the screen back to the next, as when the client reconnects
/// with other settings.
const HANDOVER: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// The protocol by which KDE announces it can cast, and so make, an output (see capture/kwin.rs).
const KDE: &str = "zkde_screencast_unstable_v1";
/// One client at a time has the machine's screens changed for it.
static IN_USE: AtomicBool = AtomicBool::new(false);

/// The screen while it is the client's. Dropping it gives the machine its own back.
pub struct VirtualScreen {
    made: Made,
    /// Let go once `made` has put things back: fields go in this order.
    _turn: Turn,
}

enum Made {
    Headless(headless::Output),
    Sway(sway::Output),
    Kwin(kwin::Output),
    Gnome(gnome::Output),
    Mode(Box<mode::Fitted>),
}

/// This host's one client with a screen of its own.
struct Turn;

impl Turn {
    fn take() -> Result<Self, String> {
        let taken = || IN_USE.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok();
        if wait_for(HANDOVER, taken) { Ok(Self) } else { Err("another client has the screen made for it".into()) }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        IN_USE.store(false, Ordering::SeqCst);
    }
}

impl VirtualScreen {
    pub fn name(&self) -> &str {
        match &self.made {
            Made::Headless(_) => headless::NAME,
            Made::Sway(output) => output.name(),
            Made::Kwin(output) => output.name(),
            Made::Gnome(_) => gnome::NAME,
            Made::Mode(fitted) => fitted.name(),
        }
    }

    /// The screen is made at the client's own scale: there is none the desktop chose to tell.
    pub fn scale_percent(&self) -> Option<u32> {
        None
    }

    /// The window whose size the capture makes a screen of, where the desktop makes one only for a screen cast.
    pub fn made_by_capture(&self) -> Option<Window> {
        match &self.made {
            Made::Gnome(output) => Some(output.window()),
            _ => None,
        }
    }

    /// Makes the screen for `window` at `fps` frames a second.
    pub fn create(window: Window, fps: u32, _screen: Option<&str>) -> Result<Self, String> {
        let (hyprland, sway) = (hyprland::running(), sway_ipc::running());
        let kde =
            !hyprland && !sway && compositor::protocols().is_ok_and(|offered| offered.iter().any(|name| name == KDE));
        let gnome = !hyprland && !sway && !kde && compositor::available() && display_config::current().is_ok();
        if !hyprland && !sway && !kde && !gnome && compositor::available() {
            return Err("this desktop cannot make a screen of the client's size".into());
        }
        let turn = Turn::take()?;
        let made = if hyprland {
            Made::Headless(headless::Output::create(window, fps)?)
        } else if sway {
            Made::Sway(sway::Output::create(window, fps)?)
        } else if kde {
            Made::Kwin(kwin::Output::create(window, fps)?)
        } else if gnome {
            Made::Gnome(gnome::Output::create(window)?)
        } else {
            Made::Mode(Box::new(mode::Fitted::create(window, fps)?))
        };
        Ok(Self { made, _turn: turn })
    }

    /// Gives the screen the size of the client's window as it is now.
    pub fn resize(&mut self, window: Window) -> Result<(), String> {
        match &mut self.made {
            Made::Headless(output) => output.resize(window),
            Made::Sway(output) => output.resize(window),
            Made::Kwin(output) => output.resize(window),
            Made::Gnome(output) => output.resize(window),
            Made::Mode(fitted) => fitted.resize(window),
        }
    }
}

/// Makes the screen that is up as it was made, in a desktop that has forgotten how (see hyprland.rs).
pub fn set_again() {
    headless::set_again();
}

/// Gives the machine its screens back if a host ended while a client had one made, as one that crashed would.
pub fn restore_leftover() {
    headless::restore_leftover();
    sway::restore_leftover();
    kwin::restore_leftover();
    gnome::restore_leftover();
    if !compositor::available() {
        mode::restore_leftover();
    }
}

/// Whether `done` came true within `limit`, asking it every `POLL`.
fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
    let began = Instant::now();
    while !done() {
        if began.elapsed() > limit {
            return false;
        }
        thread::sleep(POLL);
    }
    true
}
