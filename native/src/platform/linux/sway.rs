//! Sway, through `swaymsg`. Its socket is in `SWAYSOCK` where the host was started from the desktop, and else
//! in the login session's runtime directory, as a host started by systemd finds it.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// Sway's socket for its commands, if Sway runs in this login session.
fn socket() -> Option<PathBuf> {
    if let Some(socket) = std::env::var_os("SWAYSOCK") {
        return Some(PathBuf::from(socket));
    }
    let directory = std::env::var_os("XDG_RUNTIME_DIR")?;
    let newest = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("sway-ipc."))
        .max_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok())?;
    Some(newest.path())
}

/// Whether Sway answers on its socket: one left behind by a Sway that ended, or named in an environment taken
/// over from another desktop, does not.
pub fn running() -> bool {
    socket().is_some_and(|socket| UnixStream::connect(socket).is_ok())
}

/// Runs a command, which Sway answers with a list of results that each say whether it succeeded.
pub fn command(command: &str) -> Result<(), String> {
    let reply = swaymsg(&["--", command])?;
    let succeeded = reply.as_array().is_some_and(|results| results.iter().all(|result| result["success"] == true));
    if succeeded { Ok(()) } else { Err(format!("swaymsg {command}: {reply}")) }
}

/// The outputs Sway has, by name, and whether each is on.
pub fn outputs() -> Result<Vec<(String, bool)>, String> {
    let reply = swaymsg(&["-t", "get_outputs"])?;
    let listed = reply.as_array().ok_or_else(|| format!("swaymsg -t get_outputs: {reply}"))?;
    Ok(listed
        .iter()
        .filter_map(|output| Some((output["name"].as_str()?.to_string(), output["active"] == true)))
        .collect())
}

/// The screen and the name of the window that has the keyboard.
pub fn focused() -> Option<(String, String)> {
    window_in(&swaymsg(&["-t", "get_tree"]).ok()?, None)
}

/// The focused window at or below `node` of Sway's tree. `output` is the one it is on.
fn window_in(node: &Value, output: Option<&str>) -> Option<(String, String)> {
    let output = if node["type"] == "output" { node["name"].as_str() } else { output };
    if node["focused"] == true && node["pid"].is_i64() {
        let program = node["app_id"].as_str().or_else(|| node["window_properties"]["class"].as_str());
        return Some((output?.to_owned(), format!("{} ({})", node["name"].as_str()?, program.unwrap_or("unknown"))));
    }
    let below = ["nodes", "floating_nodes"].into_iter().filter_map(|kind| node[kind].as_array()).flatten();
    below.into_iter().find_map(|child| window_in(child, output))
}

fn swaymsg(arguments: &[&str]) -> Result<Value, String> {
    let socket = socket().ok_or("Sway does not run here")?;
    let read = |output: &Output| serde_json::from_slice(&output.stdout).ok();
    super::tool(Command::new("swaymsg").arg("-r").arg("-s").arg(socket).args(arguments), read)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn finds_the_focused_window_and_its_screen() {
        let window =
            |focused: bool| json!({"type": "con", "pid": 7, "focused": focused, "name": "notes", "app_id": "foot"});
        let tree = |there: bool| {
            json!({"type": "root", "nodes": [
                {"type": "output", "name": "A", "nodes": [{"type": "workspace", "nodes": [window(false)]}]},
                {"type": "output", "name": "B", "nodes": [{"type": "workspace", "focused": !there, "floating_nodes": [window(there)]}]},
            ]})
        };
        assert_eq!(super::window_in(&tree(true), None), Some(("B".into(), "notes (foot)".into())));
        assert_eq!(super::window_in(&tree(false), None), None, "an empty workspace has the keyboard");
    }
}
