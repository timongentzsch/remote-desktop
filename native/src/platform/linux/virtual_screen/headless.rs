//! A headless output of Hyprland at the size of the client's window, which the session shows instead of the
//! machine's own screens. Those are switched off meanwhile, so that windows move over to it and nobody at the
//! machine watches, and come back on when it goes. Sway's is sway.rs.

use std::sync::Mutex;

use super::{APPEARING, shown_alone};
use crate::platform::linux::{Note, hyprland, wait_for};
use crate::screen::{self, Window};

/// The output's name, which the capture finds it by.
pub const NAME: &str = crate::NAME;
/// Notes that the output is up.
const NOTE: Note = Note("remote-desktop-screen");

/// What the compositor is told while the output is there, and told again when it has read its configuration
/// anew and so forgotten it (`set_again`).
static SET: Mutex<Option<Set>> = Mutex::new(None);

struct Set {
    /// The client's window, whose size the output has.
    window: Window,
    fps: u32,
    /// The machine's own screens, which are switched off.
    off: Vec<String>,
}

impl Set {
    fn apply(&self) -> Result<(), String> {
        let ((width, height), fps, scale) = (self.window.pixels(), self.fps, self.window.scale());
        let mode = format!("{width}x{height}@{fps}");
        hyprland::monitor(
            &format!(r#"{{ output = "{NAME}", mode = "{mode}", position = "auto", scale = {scale} }}"#),
            &format!("{NAME},{mode},auto,{scale}"),
        )?;
        self.off.iter().try_for_each(|own| {
            hyprland::monitor(&format!(r#"{{ output = "{own}", disabled = true }}"#), &format!("{own},disable"))
        })
    }
}

/// The output while it is there. Dropping it brings the machine's own screens back.
pub struct Output(());

impl Output {
    /// Makes the output for `window` at `fps` frames a second and switches the machine's own screens off.
    pub fn create(window: Window, fps: u32) -> Result<Self, String> {
        // From here on, dropping it undoes what was done, also after a failure halfway.
        let made = Self(());
        NOTE.write(NAME)?;
        hyprland::keep_settings();
        hyprland::hyprctl(&["output", "create", "headless", NAME])?;
        let set = |off| {
            let set = Set { window, fps, off };
            let done = set.apply();
            *SET.lock().unwrap() = Some(set);
            done
        };
        set(Vec::new())?;
        // The compositor makes the output at a size of its own and gives it the one asked for a moment later;
        // a capture that began before would start over at the new size.
        let size = window.size();
        let appeared = wait_for(APPEARING, || {
            screen::list().iter().any(|screen| screen.name == NAME && (screen.width, screen.height) == size)
        });
        if !appeared {
            return Err("the virtual screen did not appear".into());
        }
        set(screen::list().into_iter().map(|screen| screen.name).filter(|name| name != NAME).collect())?;
        shown_alone(NAME, None)?;
        Ok(made)
    }

    /// Gives the screen the size of the client's window as it is now.
    pub fn resize(&self, window: Window) -> Result<(), String> {
        let mut set = SET.lock().unwrap();
        let Some(set) = &mut *set else { return Ok(()) };
        set.window = window;
        set.apply()
    }
}

/// Makes the output as it was made, in a compositor that has forgotten how.
pub fn set_again() {
    if let Some(set) = &*SET.lock().unwrap()
        && let Err(error) = set.apply()
    {
        warn!("the screen made for the client is not as it was: {error}");
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        restore();
    }
}

/// Brings the machine's screens back if a host ended with a virtual screen up, as one that crashed would.
pub fn restore_leftover() {
    if NOTE.read().is_some() && hyprland::running() {
        restore();
    }
}

fn restore() {
    *SET.lock().unwrap() = None;
    // Reading the configuration again brings its screens back as they were set up; then the headless one goes.
    // It also undoes what other sessions have set, which is set again as after any such reading.
    let reloaded = hyprland::hyprctl(&["reload"]);
    if let Err(error) = hyprland::hyprctl(&["output", "remove", NAME]).and(reloaded) {
        warn!("could not bring the screens back: {error}");
    }
    NOTE.remove();
}
