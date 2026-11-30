//! A headless output of Sway at the size of the client's window, as headless.rs makes on Hyprland: the session
//! shows it instead of the machine's own screens, which are switched off meanwhile and come back on when it goes.
//! Sway names a new output itself (HEADLESS-1, -2, ...), so the made one is found among those that are new.

use super::shown_alone;
use crate::platform::linux::{Note, sway};
use crate::screen::Window;

/// Notes the made output and the screens switched off for it, one a line.
const NOTE: Note = Note("remote-desktop-sway-screen");

/// The output while it is there. Dropping it brings the machine's own screens back.
pub struct Output {
    name: String,
    fps: u32,
}

impl Output {
    /// Makes the output for `window` at `fps` frames a second and switches the machine's own screens off.
    pub fn create(window: Window, fps: u32) -> Result<Self, String> {
        let before = sway::outputs()?;
        sway::command("create_output")?;
        let name = sway::outputs()
            .ok()
            .and_then(|now| {
                now.into_iter().map(|(name, _)| name).find(|name| !before.iter().any(|(old, _)| old == name))
            })
            .ok_or("Sway made no new output")?;
        let off: Vec<String> = before.into_iter().filter(|(_, on)| *on).map(|(name, _)| name).collect();
        // From here on, dropping it undoes what was done, also after a failure halfway.
        let made = Self { name, fps };
        NOTE.write(&format!("{}\n{}", made.name, off.join("\n")))?;
        made.resize(window)?;
        for own in &off {
            sway::command(&format!("output {own} disable"))?;
        }
        shown_alone(&made.name, Some(window.size()))?;
        Ok(made)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gives the screen the size of the client's window as it is now.
    pub fn resize(&self, window: Window) -> Result<(), String> {
        let (width, height) = window.pixels();
        let (name, fps, scale) = (&self.name, self.fps, window.scale());
        sway::command(&format!("output {name} mode --custom {width}x{height}@{fps}Hz scale {scale} position 0 0"))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        restore(Some(&self.name));
    }
}

/// Brings the machine's screens back if a host ended with a virtual screen up, as one that crashed would.
pub fn restore_leftover() {
    if NOTE.read().is_some() && sway::running() {
        restore(None);
    }
}

/// Switches the screens noted as switched off back on, then unplugs the made one: `made`, or the one noted.
fn restore(made: Option<&str>) {
    let noted = NOTE.read().unwrap_or_default();
    let mut names = noted.lines();
    let noted_made = names.next();
    let made = made.or(noted_made);
    for own in names {
        if let Err(error) = sway::command(&format!("output {own} enable")) {
            warn!("could not bring the screens back: {error}");
        }
    }
    if let Some(made) = made
        && let Err(error) = sway::command(&format!("output {made} unplug"))
    {
        warn!("could not remove the virtual screen: {error}");
    }
    NOTE.remove();
}
