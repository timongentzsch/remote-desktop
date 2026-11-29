//! Installing on macOS: the binary in /usr/local/bin and a LaunchAgent that runs it in the user's session from
//! login on (see ../../install.rs for the rest). macOS asks once for the permissions the host needs.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::install::{check_tcp_port, run, run_quietly, write};
use crate::status::{self, Mark};
use crate::{NAME, fail};

pub const BINARY: &str = "/usr/local/bin/remote-desktop";
const LABEL: &str = NAME;
/// How often the guide asks the host whether it may control the Mac now.
const CHECK: Duration = Duration::from_secs(1);

/// Runs the host at login and again whenever it ends; what it says goes to ~/Library/Logs.
fn agent() -> String {
    let log = home().join("Library/Logs").join(format!("{NAME}.log"));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key><array><string>{BINARY}</string><string>serve</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ProcessType</key><string>Interactive</string>
    <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        log.display()
    )
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| fail("HOME is not set"))
}

fn agent_path() -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// The user's session, which launchd runs agents in, and the agent in it.
fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn service() -> String {
    format!("{}/{LABEL}", domain())
}

pub fn binary() -> PathBuf {
    BINARY.into()
}

/// Whether newer versions can install themselves, or else why not.
pub fn updates_itself() -> Result<(), &'static str> {
    Err("a Mac asks at the Mac for a new version's permissions. The page says when there is \
         one, and `remote-desktop update` installs it.")
}

/// Only the active LaunchAgent that this installer replaces may already hold the listening port.
pub fn check_port(port: u16) {
    check_tcp_port(port, || {
        let Ok(agent) = Command::new("/bin/launchctl").args(["print", &service()]).output() else { return false };
        let pid = String::from_utf8_lossy(&agent.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("\tpid = ")?.parse::<u32>().ok());
        agent.status.success() && pid.is_some_and(|pid| listens_on(pid, port))
    })
    .unwrap_or_else(|error| fail(&error));
}

fn listens_on(pid: u32, port: u16) -> bool {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), &format!("-i4TCP:{port}"), "-sTCP:LISTEN", "-Fn"])
        .output();
    let wildcard = format!("n*:{port}");
    output.is_ok_and(|result| {
        result.status.success() && String::from_utf8_lossy(&result.stdout).lines().any(|line| line == wildcard)
    })
}

/// Copies this binary into place (through sudo), unless it is the one there, and starts the host as the user's
/// LaunchAgent.
pub fn start(_tailnet_only: bool) {
    let this = std::env::current_exe().unwrap_or_else(|error| fail(&format!("cannot locate this program: {error}")));
    if this != std::path::Path::new(BINARY) {
        run("sudo", &["mkdir", "-p", "/usr/local/bin"]);
        run("sudo", &["install", "-m755", &this.to_string_lossy(), BINARY]);
    }
    write(&agent_path(), &agent());
    run_quietly("launchctl", &["bootout", &service()]);
    run("launchctl", &["bootstrap", &domain(), &agent_path().to_string_lossy()]);
    println!("Installed {BINARY} and started it; from now on it starts at login.");
}

/// The two permissions macOS has its user give at the Mac, one after the other, each checked with the running
/// host: a command typed in a terminal has the terminal's permissions, not the host's (see status.rs).
pub fn guide() {
    if !std::io::stdin().is_terminal() {
        return; // nobody to guide: the status says what is missing
    }
    let ask =
        || status::ask().unwrap_or_else(|| fail("the host stopped answering; see ~/Library/Logs/remote-desktop.log"));
    if !ask().records {
        settings("Privacy_ScreenCapture", "Screen & System Audio Recording", "record the screen", 1);
        // macOS tells a running host only when it starts again.
        println!("  Then press Enter here.");
        loop {
            let _ = std::io::stdin().read_line(&mut String::new());
            restart();
            if status::wait().is_some_and(|running| running.records) {
                break;
            }
            println!("  Not yet. Switch on remote-desktop there, then press Enter.");
        }
        status::line(Mark::Fine, "Screen", "allowed");
    }
    if !ask().problems.is_empty() {
        settings("Privacy_Accessibility", "Accessibility", "control keyboard and pointer", 2);
        println!("  Waiting for it… (Ctrl-C to leave it for later)");
        while !ask().problems.is_empty() {
            std::thread::sleep(CHECK);
        }
        status::line(Mark::Fine, "Control", "allowed");
    }
}

/// Opens System Settings at `pane` and says what to switch on there.
fn settings(pane: &str, name: &str, what: &str, step: u8) {
    println!("\nPermission {step} of 2: {what}");
    println!("  System Settings opens at Privacy & Security, {name}.");
    println!("  Switch on remote-desktop there.");
    run_quietly("open", &[&format!("x-apple.systempreferences:com.apple.preference.security?{pane}")]);
}

/// Starts the host again, which takes up a changed password, certificate or permission.
pub fn restart() {
    run_quietly("launchctl", &["kickstart", "-k", &service()]);
}

/// Undoes `start`.
pub fn stop() {
    run_quietly("launchctl", &["bootout", &service()]);
    let _ = std::fs::remove_file(agent_path());
    run("sudo", &["rm", "-f", BINARY]);
    println!("macOS keeps its permissions for remote-desktop: remove them under System Settings, Privacy & Security.");
}

/// The host itself answers only the tailnet where the certificate is Tailscale's: there is no firewall to follow.
pub fn follow_certificate(_tailnet_only: bool) {}

/// Tailscale on a Mac lets its user have certificates.
pub fn allow_tailscale() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn only_the_managed_process_can_replace_a_wildcard_listener() {
        let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(check_tcp_port(port, || listens_on(std::process::id(), port)).is_ok());
        assert!(check_tcp_port(port, || listens_on(1, port)).is_err());
        drop(listener);
        assert!(check_tcp_port(port, || panic!("free ports do not need an ownership lookup")).is_ok());
    }
}
