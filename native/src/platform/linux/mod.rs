//! Linux: Wayland compositors (GNOME, KDE, Hyprland and those built on wlroots) and X11, PipeWire and
//! PulseAudio, uinput, systemd and logind, ufw and firewalld.

pub mod audio;
pub mod capture;
pub mod clipboard;
mod compositor;
mod display_config;
pub mod displays;
mod elements;
mod firewall;
mod gnome;
pub mod greeter;
mod hyprland;
pub mod input;
pub mod install;
mod kwin;
pub mod pointer;
mod sway;
mod typing;
pub mod virtual_screen;
mod xserver;

pub use super::unix::{fd, hostname, without_echo};
pub use install::{data_directory, downloads};

use std::path::PathBuf;
use std::process::{Command, Output};

use super::wait_for;
use crate::screen::Screen;

/// The login session's runtime directory, where Hyprland and Sway keep their sockets.
fn runtime_directory() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from)
}

/// What the host notes it has changed in the desktop, in a file of this name in the runtime directory, so that a
/// host that ended without undoing it, as one that crashed would, undoes it at its next start.
pub struct Note(pub &'static str);

impl Note {
    pub fn write(&self, contents: &str) -> Result<(), String> {
        std::fs::write(self.path(), contents).map_err(|error| format!("cannot note what was changed: {error}"))
    }

    pub fn read(&self) -> Option<String> {
        std::fs::read_to_string(self.path()).ok()
    }

    pub fn remove(&self) {
        let _ = std::fs::remove_file(self.path());
    }

    fn path(&self) -> PathBuf {
        runtime_directory().join(self.0)
    }
}

/// Runs a desktop's tool, whose output `read` makes sense of: None where the tool did not do what it was told,
/// and the error then says how it was run and what it said.
fn tool<T>(command: &mut Command, read: impl FnOnce(&Output) -> Option<T>) -> Result<T, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command.output().map_err(|error| format!("cannot run {program}: {error}"))?;
    read(&output).ok_or_else(|| {
        let said = if output.stderr.trim_ascii().is_empty() { &output.stdout } else { &output.stderr };
        let arguments: Vec<_> = command.get_args().map(|argument| argument.to_string_lossy()).collect();
        format!("{program} {}: {}", arguments.join(" "), String::from_utf8_lossy(said).trim())
    })
}

pub struct Desktop;

impl super::agent::Agent for Desktop {
    const ELEMENTS: bool = true;

    fn elements(screen: &Screen, window: Option<&str>) -> Result<super::agent::Elements, String> {
        elements::elements(screen, window)
    }

    fn agent_left() {
        elements::agent_left();
    }

    fn focused() -> Option<(String, String)> {
        if hyprland::running() {
            hyprland::focused()
        } else if sway::running() {
            sway::focused()
        } else {
            None
        }
    }
}

/// The desktop's screens, as its compositor or X server tells them.
pub fn screens() -> Result<Vec<Screen>, String> {
    if compositor::available() { compositor::screens() } else { xserver::screens() }
}
