//! A headless output of Sway at the size of the client's window, as headless.rs makes on Hyprland: the session
//! shows it instead of the machine's own screens, which are switched off meanwhile and come back on when it goes.
//! Sway names a new output itself (HEADLESS-1, -2, ...), so the made one is found among those that are new.

use std::path::PathBuf;
use std::time::Duration;

use super::wait_for;
use crate::platform::linux::{hyprland, sway};
use crate::screen::{self, Window};

/// How long Sway may take to announce the new output to the capture.
const APPEARING: Duration = Duration::from_secs(2);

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
        let name = sway::outputs()?
            .into_iter()
            .map(|(name, _)| name)
            .find(|name| before.iter().all(|(old, _)| old != name))
            .ok_or("Sway made no new output")?;
        let off: Vec<String> = before.into_iter().filter(|(_, on)| *on).map(|(name, _)| name).collect();
        // From here on, dropping it undoes what was done, also after a failure halfway.
        std::fs::write(marker(), [name.clone()].iter().chain(&off).cloned().collect::<Vec<_>>().join("\n"))
            .map_err(|error| format!("cannot note the virtual screen: {error}"))?;
        let made = Self { name, fps };
        made.resize(window)?;
        for own in &off {
            sway::command(&format!("output {own} disable"))?;
        }
        // The session places the pointer by the screens the desktop lists once this returns: this one alone, at
        // the window's size, where the capture finds it.
        let alone = wait_for(APPEARING, || {
            let screens = screen::list();
            screens.len() == 1
                && screens[0].name == made.name
                && (screens[0].x, screens[0].y) == (0, 0)
                && (screens[0].width, screens[0].height) == window.size()
        });
        if !alone {
            return Err("the virtual screen did not appear alone".into());
        }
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
        restore();
    }
}

/// Brings the machine's screens back if a host ended with a virtual screen up, as one that crashed would.
pub fn restore_leftover() {
    if marker().exists() && sway::running() {
        restore();
    }
}

/// Switches the screens noted as switched off back on, then unplugs the made one.
fn restore() {
    let noted = std::fs::read_to_string(marker()).unwrap_or_default();
    let mut names = noted.lines();
    let made = names.next();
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
    let _ = std::fs::remove_file(marker());
}

/// Notes the made output and the screens switched off for it, one a line.
fn marker() -> PathBuf {
    hyprland::marker("remote-desktop-sway-screen")
}
