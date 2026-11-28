//! `remote-desktop` in a terminal: how the host is installed, whether it runs, who can reach it, what it may do
//! and whether a newer version is out, a line each, and what to do next. What only the running host knows it
//! is asked for (server.rs, `/status`): a command typed in a terminal has the terminal's permissions, not the
//! host's.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::install::{curl, run_quietly, served_manifest};
use crate::platform::{self, install::binary, password_path};
use crate::{PORT, certificate, port, server};

/// How long the host may take to answer once started, and how often it is asked meanwhile.
const STARTING: Duration = Duration::from_secs(30);
const LOOK: Duration = Duration::from_secs(1);

/// What the running host says of itself.
pub struct Running {
    pub viewers: u64,
    pub records: bool,
    pub problems: Vec<String>,
    version: String,
    seconds: u64,
    newer: Option<(String, bool)>,
}

/// The running host's answer, if one runs on this machine's port.
pub fn ask() -> Option<Running> {
    let url = format!("https://127.0.0.1:{}{}", port(), server::STATUS_PATH);
    let reply = curl().args(["--noproxy", "*", "--insecure", "--fail", "--max-time", "3"]).arg(url).output().ok()?;
    let said: Value = serde_json::from_slice(&reply.stdout).ok()?;
    Some(Running {
        viewers: said["viewers"].as_u64()?,
        records: said["records"].as_bool()?,
        problems: serde_json::from_value(said["problems"].clone()).ok()?,
        version: said["version"].as_str()?.to_owned(),
        seconds: said["seconds"].as_u64()?,
        newer: serde_json::from_value(said["newer"].clone()).ok()?,
    })
}

/// The running host's answer, waiting for one that is starting.
pub fn wait() -> Option<Running> {
    let since = Instant::now();
    loop {
        if let Some(running) = ask() {
            return Some(running);
        }
        if since.elapsed() > STARTING {
            return None;
        }
        std::thread::sleep(LOOK);
    }
}

/// Where clients open the page.
pub fn address() -> String {
    // A browser takes HTTPS's own port as said.
    let port = if port() == PORT { String::new() } else { format!(":{}", port()) };
    let name = certificate::tailscale_name().unwrap_or_else(|| certificate::names().remove(0));
    format!("https://{name}{port}")
}

/// A line of the status: ✓ fine, ! works with a limit, ✗ in the way.
#[derive(Clone, Copy, PartialEq)]
pub enum Mark {
    Fine,
    Limited,
    InTheWay,
}

pub fn line(mark: Mark, label: &str, text: &str) {
    let (sign, colour) = match mark {
        Mark::Fine => ("✓", 32),
        Mark::Limited => ("!", 33),
        Mark::InTheWay => ("✗", 31),
    };
    let sign = if std::io::stdout().is_terminal() { format!("\x1b[{colour}m{sign}\x1b[0m") } else { sign.into() };
    println!("  {sign} {label:<12} {text}");
}

/// `remote-desktop`: the status, and what to do next.
pub fn show() {
    let installed = binary().exists();
    let running = ask();
    let mut lines = vec![if installed {
        (Mark::Fine, "Installed", binary().display().to_string())
    } else {
        (Mark::InTheWay, "Installed", "no".into())
    }];
    lines.push(match &running {
        Some(running) => (
            Mark::Fine,
            "Running",
            format!("version {}, for {}, {} connected", running.version, duration(running.seconds), running.viewers),
        ),
        // An earlier version serves its page but says nothing of itself.
        None if served_manifest(port()).is_some() => {
            (Mark::Limited, "Running", "an earlier version, which says no more of itself".into())
        }
        None if !run_quietly("curl", &["--version"]) => {
            (Mark::Limited, "Running", "cannot tell: it is asked with curl, which is not installed".into())
        }
        None => (Mark::InTheWay, "Running", "no".into()),
    });
    let tailnet_only = certificate::tailscale_name().is_some();
    let open = std::fs::read(password_path()).is_ok_and(|password| password.trim_ascii().is_empty());
    let who = if tailnet_only { "tailnet only" } else { "anyone who reaches the port" };
    let password = if open { "no password" } else { "password set" };
    let mark = if open && !tailnet_only { Mark::Limited } else { Mark::Fine };
    lines.push((mark, "Address", format!("{}, {who}, {password}", address())));
    if let Some(running) = &running {
        lines.push(if running.records {
            (Mark::Fine, "Screen", "may record the screen".into())
        } else {
            (Mark::InTheWay, "Screen", "may not record the screen".into())
        });
        lines.push(match running.problems.first() {
            None => (Mark::Fine, "Control", "may use keyboard and pointer".into()),
            Some(problem) => (Mark::Limited, "Control", problem.clone()),
        });
        lines.push(match &running.newer {
            None => (Mark::Fine, "Updates", "no newer version known".into()),
            Some((version, true)) => (Mark::Limited, "Updates", format!("{version} is out; it installs itself")),
            Some((version, false)) => (Mark::Limited, "Updates", format!("{version} is out")),
        });
    }
    println!("remote-desktop on {}\n", platform::hostname().split('.').next().unwrap_or_default());
    for (mark, label, text) in &lines {
        line(*mark, label, text);
    }
    println!();
    if lines.iter().any(|(mark, ..)| *mark == Mark::InTheWay) {
        println!("Run: remote-desktop install");
        return;
    }
    println!("Ready. Open {} in Chrome.", address());
    // An earlier version that serves is one this program is newer than.
    if running.is_none_or(|running| running.newer.is_some_and(|(_, automatic)| !automatic)) {
        println!("For the newer version, run: remote-desktop update");
    }
}

/// A time the host has run, as people say it: "3 min", "2 h 5 min", "4 days".
fn duration(seconds: u64) -> String {
    let (minutes, hours, days) = (seconds / 60 % 60, seconds / 3600 % 24, seconds / 86400);
    match (days, hours) {
        (0, 0) => format!("{minutes} min"),
        (0, _) => format!("{hours} h {minutes} min"),
        (1, _) => "1 day".into(),
        _ => format!("{days} days"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_time_reads_as_people_say_it() {
        assert_eq!(super::duration(59), "0 min");
        assert_eq!(super::duration(7500), "2 h 5 min");
        assert_eq!(super::duration(90000), "1 day");
        assert_eq!(super::duration(400000), "4 days");
    }
}
