//! Hyprland, through `hyprctl`. Its newer configuration is Lua, set with `eval`; the older one takes `keyword`.
//! What is set that way lasts until Hyprland reads its configuration anew, which anything on the desktop may
//! have it do at any time: whoever sets something keeps it set (`keep_settings`).

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Command, Output};
use std::sync::Once;
use std::thread;

use serde_json::Value;

const SIGNATURE: &str = "HYPRLAND_INSTANCE_SIGNATURE";
/// How Hyprland announces, on its socket for events, that it has read its configuration anew.
const RELOADED: &str = "configreloaded>>";

pub fn running() -> bool {
    std::env::var_os(SIGNATURE).is_some()
}

/// From the first call on, what the host has set in Hyprland is set again (the virtual screen and the hidden pointer) whenever
/// Hyprland has read its configuration anew and so forgotten it.
pub fn keep_settings() {
    static LISTENING: Once = Once::new();
    LISTENING.call_once(|| {
        thread::spawn(|| {
            if let Err(error) = listen() {
                warn!("what is set in Hyprland is lost when it reads its configuration anew: {error}");
            }
        });
    });
}

/// Reads Hyprland's events, one a line, for as long as it runs.
fn listen() -> std::io::Result<()> {
    let socket = super::runtime_directory()
        .join("hypr")
        .join(std::env::var_os(SIGNATURE).unwrap_or_default())
        .join(".socket2.sock");
    for event in BufReader::new(UnixStream::connect(socket)?).lines() {
        if event?.starts_with(RELOADED) {
            super::virtual_screen::set_again();
            super::pointer::hide_again();
        }
    }
    Ok(())
}

/// A monitor rule: as the Lua table `lua`, or else in the older form `legacy`.
pub fn monitor(lua: &str, legacy: &str) -> Result<(), String> {
    hyprctl(&["eval", &format!("hl.monitor({lua})")]).or_else(|_| hyprctl(&["keyword", "monitor", legacy]))
}

/// A setting: as the Lua table `lua`, or else as the older form's keyword and value, `legacy`.
pub fn setting(lua: &str, legacy: [&str; 2]) -> Result<(), String> {
    hyprctl(&["eval", &format!("hl.config({lua})")]).or_else(|_| hyprctl(&["keyword", legacy[0], legacy[1]]))
}

/// Whether the setting `name` is on, as Hyprland says it now: "bool: true", or "int: 1" in older versions.
pub fn is_on(name: &str) -> Option<bool> {
    let said = |output: &Output| match String::from_utf8_lossy(&output.stdout).lines().next()?.rsplit(' ').next()? {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    };
    super::tool(Command::new("hyprctl").args(["getoption", name]), said).ok()
}

/// The screen and the name of the window that has the keyboard.
pub fn focused() -> Option<(String, String)> {
    let ask = |what| {
        let read = |output: &Output| serde_json::from_slice::<Value>(&output.stdout).ok();
        super::tool(Command::new("hyprctl").args(["-j", what]), read).ok()
    };
    let window = ask("activewindow")?;
    let id = window["monitor"].as_i64()?;
    let monitors = ask("monitors")?;
    let monitor = monitors.as_array()?.iter().find(|monitor| monitor["id"].as_i64() == Some(id))?;
    let name = format!("{} ({})", window["title"].as_str()?, window["class"].as_str()?);
    Some((monitor["name"].as_str()?.to_owned(), name))
}

/// Runs `hyprctl`, which says "ok" when it did what it was told.
pub fn hyprctl(arguments: &[&str]) -> Result<(), String> {
    super::tool(Command::new("hyprctl").args(arguments), |output| {
        (output.status.success() && output.stdout.trim_ascii() == b"ok").then_some(())
    })
}
