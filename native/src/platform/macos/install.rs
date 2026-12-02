//! Installing on macOS: the binary in /usr/local/bin and a LaunchAgent that runs it in the user's session from
//! login on (see ../../install.rs for the rest). macOS asks once for the permissions the host needs.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::home;
use crate::install::{check_tcp_port, run, run_quietly, write};
use crate::platform::wait_for;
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

/// Copies this binary into place (through sudo), signed with this Mac's own identity, unless the one there is it
/// and signed so, and starts the host as the user's LaunchAgent.
pub fn start() {
    let this = std::env::current_exe().unwrap_or_else(|error| fail(&format!("cannot locate this program: {error}")));
    let identity =
        identity().or_else(|| make_identity().map_err(|error| warn!("{error}")).ok().and_then(|()| identity()));
    let signed = identity.as_deref().is_some_and(|identity| signed_by(std::path::Path::new(BINARY), identity));
    if this != std::path::Path::new(BINARY) || (identity.is_some() && !signed) {
        let copy = std::env::temp_dir().join(format!("{NAME}-{}", std::process::id()));
        std::fs::copy(&this, &copy).unwrap_or_else(|error| fail(&format!("cannot copy this program: {error}")));
        if let Some(identity) = &identity {
            println!(
                "Signing it as this Mac's own, which keeps its permissions from version to version: the keychain asks to allow that."
            );
            if !run_quietly("codesign", &["--force", "--sign", identity, "--identifier", NAME, &copy.to_string_lossy()])
            {
                warn!(
                    "not signed (the keychain was not allowed): macOS asks for the permissions again with this version"
                );
            }
        }
        run("sudo", &["mkdir", "-p", "/usr/local/bin"]);
        run("sudo", &["install", "-m755", &copy.to_string_lossy(), BINARY]);
        let _ = std::fs::remove_file(&copy);
    }
    write(&agent_path(), &agent());
    run_quietly("launchctl", &["bootout", &service()]);
    // bootout returns while the old host still ends, and bootstrap fails with 5 until it has; launchd kills
    // it after 20 seconds.
    wait_for(Duration::from_secs(25), || !run_quietly("launchctl", &["print", &service()]));
    run("launchctl", &["bootstrap", &domain(), &agent_path().to_string_lossy()]);
    println!("Installed {BINARY} and started it; from now on it starts at login.");
}

/// The name of the code-signing identity each Mac makes for itself (see `make_identity`).
const IDENTITY: &str = "remote-desktop on this Mac";

/// macOS keeps a permission for the signature it was given to. An ad-hoc signature names one build only, so
/// each new version had to be allowed again; one identity of this Mac's names every version signed with it.
/// Its key stays in the login keychain, which asks before each use, so that no other program can sign itself
/// with it and take the host's permissions. Returns the identity's SHA-1, as `codesign` takes it.
fn identity() -> Option<String> {
    let listed = Command::new("security").args(["find-identity", "-p", "codesigning"]).output().ok()?;
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .find(|line| line.contains(&format!("\"{IDENTITY}\"")))
        .and_then(|line| line.split_whitespace().nth(1))
        .filter(|hash| hash.len() == 40)
        .map(str::to_owned)
}

/// Makes the identity: a key and a certificate for code signing, made with the system's own openssl (LibreSSL,
/// whose PKCS#12 the keychain reads), put into the login keychain without letting any program use the key
/// unasked.
fn make_identity() -> Result<(), String> {
    let folder = std::env::temp_dir().join(format!("{NAME}-identity-{}", std::process::id()));
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let file = |name: &str| folder.join(name).to_string_lossy().into_owned();
    let subject = format!("/CN={IDENTITY}");
    let made = run_quietly(
        "/usr/bin/openssl",
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "3650",
            "-subj",
            &subject,
            "-addext",
            "keyUsage=critical,digitalSignature",
            "-addext",
            "extendedKeyUsage=critical,codeSigning",
            "-keyout",
            &file("key.pem"),
            "-out",
            &file("cert.pem"),
        ],
    ) && run_quietly(
        "/usr/bin/openssl",
        &[
            "pkcs12",
            "-export",
            "-inkey",
            &file("key.pem"),
            "-in",
            &file("cert.pem"),
            "-out",
            &file("id.p12"),
            "-passout",
            "pass:remote-desktop",
        ],
    ) && run_quietly(
        "security",
        &[
            "import",
            &file("id.p12"),
            "-k",
            &home().join("Library/Keychains/login.keychain-db").to_string_lossy(),
            "-P",
            "remote-desktop",
        ],
    );
    let _ = std::fs::remove_dir_all(&folder);
    if made {
        Ok(())
    } else {
        Err("could not make this Mac's signing identity: macOS asks for the permissions again with each version".into())
    }
}

/// Whether `binary` is signed with the identity whose SHA-1 is `identity`.
fn signed_by(binary: &std::path::Path, identity: &str) -> bool {
    let Ok(said) = Command::new("codesign").args(["-d", "-r-"]).arg(binary).output() else { return false };
    let leaf = format!("certificate leaf = H\"{}\"", identity.to_ascii_lowercase());
    String::from_utf8_lossy(&said.stdout).contains(&leaf) || String::from_utf8_lossy(&said.stderr).contains(&leaf)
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
            // An entry an earlier version left is tied to that version's signature: macOS refuses this one by it
            // without asking, until the entry is gone (tccutil cannot name a program that is not an app).
            println!("  Not yet. System Settings is open there: switch on remote-desktop, then press Enter.");
            println!(
                "  Already on? An entry from an earlier version no longer fits: remove it with -, then add or switch on remote-desktop again."
            );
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
