//! A screen of the size of the client's window, for a client that asked to match its device, while the machine's
//! own screens are switched off: a headless output on Hyprland and Sway (headless.rs, sway.rs), a virtual output
//! on KDE (kwin.rs), a virtual monitor that GNOME makes for the capture that asks for it (gnome.rs), and on an X
//! server a mode of that size for its screen (mode.rs). The machine's screens are as they were when the client
//! goes. Elsewhere the session shows one of the machine's screens as usual.

mod gnome;
mod headless;
mod kwin;
mod mode;
mod sway;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{compositor, display_config, hyprland, kwin as kde, sway as sway_ipc, wait_for};
use crate::screen::{self, Window};

/// How long a session that ends may take to give the screen back to the next, as when the client reconnects
/// with other settings.
const HANDOVER: Duration = Duration::from_secs(5);
/// How long the desktop may take to show the made screen alone.
const APPEARING: Duration = Duration::from_secs(3);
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
        let turn = Turn::take()?;
        let made = if hyprland::running() {
            Made::Headless(headless::Output::create(window, fps)?)
        } else if sway_ipc::running() {
            Made::Sway(sway::Output::create(window, fps)?)
        } else if kde::offered() {
            Made::Kwin(kwin::Output::create(window, fps)?)
        } else if !compositor::available() {
            Made::Mode(Box::new(mode::Fitted::create(window, fps)?))
        } else if display_config::current().is_ok() {
            Made::Gnome(gnome::Output::create(window)?)
        } else {
            return Err("this desktop cannot make a screen of the client's size".into());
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
    kwin::restore();
    gnome::restore();
    if !compositor::available() {
        mode::restore_leftover();
    }
}

/// Waits until the desktop lists the screen `name` as its only one, at the top left, and of `size` where given:
/// the session places the pointer by the screens listed once the screen is made.
fn shown_alone(name: &str, size: Option<(i32, i32)>) -> Result<(), String> {
    let alone = wait_for(APPEARING, || {
        let screens = screen::list();
        screens.len() == 1
            && screens[0].name == name
            && (screens[0].x, screens[0].y) == (0, 0)
            && size.is_none_or(|size| (screens[0].width, screens[0].height) == size)
    });
    if alone { Ok(()) } else { Err("the machine's own screens did not go off".into()) }
}
