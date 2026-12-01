//! Installing on macOS: the binary in /usr/local/bin and a LaunchAgent that runs it in the user's session from
//! login on (see ../../install.rs for the rest). macOS asks once for the permissions the host needs.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;

use crate::install::{check_tcp_port, run, run_quietly, write};
use crate::status::{self, Mark};
use crate::{NAME, fail};

pub const BINARY: &str = "/usr/local/bin/remote-desktop";
/// Where the host looks for programs, such as Tailscale's command for its certificate. A LaunchAgent gets the
/// system's directories alone; this adds where Tailscale and Homebrew put theirs, and the Tailscale app itself.
const PATH: &str =
    "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin:/Applications/Tailscale.app/Contents/MacOS";
const LABEL: &str = NAME;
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
    <key>EnvironmentVariables</key><dict><key>PATH</key><string>{PATH}</string></dict>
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
    // On every address, or on the tailnet's and this machine's own (see server::listen).
    let port = format!(":{port}");
    output.is_ok_and(|result| {
        result.status.success()
            && String::from_utf8_lossy(&result.stdout)
                .lines()
                .any(|line| line.starts_with('n') && line.ends_with(&port))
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
    // bootout returns while the old host still ends, and bootstrap fails with 5 until it has; launchd kills
    // it after 20 seconds.
    let began = std::time::Instant::now();
    while run_quietly("launchctl", &["print", &service()]) && began.elapsed().as_secs() < 25 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    run("launchctl", &["bootstrap", &domain(), &agent_path().to_string_lossy()]);
    println!("Installed {BINARY} and started it; from now on it starts at login.");
}

/// The two permissions macOS has its user give at the Mac, one after the other, each checked with the running
/// host: a command typed in a terminal has the terminal's permissions, not the host's (see status.rs). The
/// host's start has macOS ask for both in its own prompts; System Settings is opened here only where that
/// was not enough, as macOS shows its prompt for the screen only once.
pub fn guide() {
    if !std::io::stdin().is_terminal() {
        return; // nobody to guide: the status says what is missing
    }
    let ask =
        || status::wait().unwrap_or_else(|| fail("the host does not answer; see ~/Library/Logs/remote-desktop.log"));
    // macOS tells a running host of the screen only when it starts again.
    let steps = [
        ("record the screen", "Privacy_ScreenCapture", "Screen"),
        ("control keyboard and pointer", "Privacy_Accessibility", "Control"),
    ];
    for (step, (what, pane, label)) in steps.into_iter().enumerate() {
        let allowed = |running: &status::Running| if step == 0 { running.records } else { running.problems.is_empty() };
        if allowed(&ask()) {
            continue;
        }
        println!("\nPermission {} of 2: {what}", step + 1);
        println!(
            "  macOS asks in a prompt: click Open System Settings, switch on remote-desktop, then press Enter here."
        );
        loop {
            let _ = std::io::stdin().read_line(&mut String::new());
            if step == 0 {
                restart();
            }
            if allowed(&ask()) {
                break;
            }
            run_quietly("open", &[&format!("x-apple.systempreferences:com.apple.preference.security?{pane}")]);
            println!("  Not yet. System Settings is open there: switch on remote-desktop, then press Enter.");
        }
        status::line(Mark::Fine, label, "allowed");
    }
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
    fn only_the_managed_process_can_replace_a_listener() {
        for address in ["0.0.0.0", "127.0.0.1"] {
            let listener = TcpListener::bind((address, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(check_tcp_port(port, || listens_on(std::process::id(), port)).is_ok());
            assert!(check_tcp_port(port, || listens_on(1, port)).is_err());
            drop(listener);
            assert!(check_tcp_port(port, || panic!("free ports do not need an ownership lookup")).is_ok());
        }
    }
}
