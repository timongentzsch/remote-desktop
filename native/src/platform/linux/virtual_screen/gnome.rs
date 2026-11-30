//! A virtual monitor of GNOME at the size of the client's window. Mutter makes one for a screen cast that asks
//! for it (`RecordVirtual`) and takes its size from the stream, so the capture makes it (capture/mutter.rs) and
//! switches the machine's own monitors off once it is there. What is done here is only what lasts beyond the
//! cast: the machine's arrangement is kept in a file before, and set again when the session ends, as by a host
//! that starts after one that crashed.

use std::path::PathBuf;
use std::time::Duration;

use crate::platform::linux::{display_config, hyprland};
use crate::screen::Window;

/// The name the session shows the screen by, before Mutter has named it.
pub const NAME: &str = crate::NAME;
/// Mutter rearranges its monitors itself as the virtual one goes, and refuses an arrangement set against the one
/// before: it is set again against the newest, a few times, a moment apart.
const TRIES: u32 = 5;
const APART: Duration = Duration::from_millis(200);

pub struct Output {
    window: Window,
}

impl Output {
    /// Notes the machine's arrangement, for the capture to make the monitor for `window`.
    pub fn create(window: Window) -> Result<Self, String> {
        let arrangement = display_config::current()?;
        let kept = display_config::to_json(&arrangement.areas).to_string();
        std::fs::write(marker(), kept).map_err(|error| format!("cannot note the machine's screens: {error}"))?;
        Ok(Self { window })
    }

    /// The window the capture makes the monitor for.
    pub fn window(&self) -> Window {
        self.window
    }

    /// Mutter's monitor has the size its stream was opened at, until the client connects again.
    pub fn resize(&self, _window: Window) -> Result<(), String> {
        Err("GNOME's virtual screen keeps its size until the client connects again".into())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        restore();
    }
}

/// Sets the machine's arrangement again if a host ended with a virtual screen up, as one that crashed would.
pub fn restore_leftover() {
    if marker().exists() {
        restore();
    }
}

fn restore() {
    let kept = std::fs::read_to_string(marker()).ok().and_then(|kept| serde_json::from_str(&kept).ok());
    let areas = kept.as_ref().and_then(display_config::from_json);
    if let Some(areas) = areas {
        let mut done = display_config::current().and_then(|now| now.apply(&areas));
        for _ in 1..TRIES {
            if done.is_ok() {
                break;
            }
            std::thread::sleep(APART);
            done = display_config::current().and_then(|now| now.apply(&areas));
        }
        if let Err(error) = done {
            warn!("could not bring the screens back: {error}");
        }
    }
    let _ = std::fs::remove_file(marker());
}

/// Notes the machine's arrangement of monitors as it was.
fn marker() -> PathBuf {
    hyprland::marker("remote-desktop-gnome-screen")
}
