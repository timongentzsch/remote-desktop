//! `remote-desktop` in a terminal: how the host is installed, whether it runs, who can reach it, what it may do
//! and whether a newer version is out, a line each, and what to do next. What only the running host knows it
//! is asked for (server.rs, `/status`): a command typed in a terminal has the terminal's permissions, not the
//! host's.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::install::ask_host;
use crate::platform::{self, install::binary, password_path};
use crate::{PORT, certificate, port, server};

/// How long the host may take to answer once started, and how often it is asked meanwhile.
const STARTING: Duration = Duration::from_secs(10);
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
    let said: Value = serde_json::from_slice(&ask_host(port(), server::STATUS_PATH)?).ok()?;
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
/// `remote-desktop`: opens the window at this machine's own address in the browser, where the host runs here,
/// or says the address where no browser can be opened from here, as over ssh.
pub fn open() {
    if ask().is_none() || certificate::tailscale_name().is_none() {
        crate::fail("no host runs here on Tailscale; run: remote-desktop install");
    }
    let address = address();
    if !platform::open_in_browser(&address) {
        println!("Open {address}");
    }
}

pub fn address() -> String {
    // A browser takes HTTPS's own port as said.
    let port = if port() == PORT { String::new() } else { format!(":{}", port()) };
    format!("https://{}{port}", certificate::tailscale_name().unwrap_or_default())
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
        None => (Mark::InTheWay, "Running", "no".into()),
    });
    let open = std::fs::read(password_path()).is_ok_and(|password| password.trim_ascii().is_empty());
    lines.push(match (certificate::tailscale_name().is_some(), open) {
        (true, true) => (Mark::Fine, "Address", format!("{}, your own devices on the tailnet", address())),
        (true, false) => (Mark::Fine, "Address", format!("{}, your own devices, others with the password", address())),
        // An earlier version's host with a certificate of its own, which an update leaves as it was.
        (false, _) => (Mark::InTheWay, "Address", "not on Tailscale yet; run: remote-desktop install".into()),
    });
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
    println!("remote-desktop on {}\n", server::machine_name().split('.').next().unwrap_or_default());
    for (mark, label, text) in &lines {
        line(*mark, label, text);
    }
    println!();
    if lines.iter().any(|(mark, ..)| *mark == Mark::InTheWay) {
        println!("Run: remote-desktop install");
        return;
    }
    println!("Ready. Open {} in Chrome.", address());
    if running.is_some_and(|running| running.newer.is_some_and(|(_, automatic)| !automatic)) {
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
