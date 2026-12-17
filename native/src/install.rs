//! The commands that set the host up and take it away again. The binary does this itself, so nothing else ships.
//! What differs between systems, putting the binary in place and running it as a service, is the platform's
//! (see platform/*/install.rs); the password and the certificate are the same everywhere.

use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};

use crate::platform::install::{self as service, BINARY};
use crate::platform::{password_path, without_echo, write_private};
use crate::{certificate, fail, port, port_path, status, update};

/// How long this machine may take to say whether something listens on a port of its own.
#[cfg(any(target_os = "macos", windows))]
const PORT_PATIENCE: std::time::Duration = std::time::Duration::from_millis(500);
/// Seconds a host on this machine may take to answer, as curl is told them.
const HOST_PATIENCE: &str = "3";

/// `remote-desktop install`: takes Tailscale's certificate, asks for a password for others on the tailnet unless
/// there is one (none, by default), leaves the host running as a service, on `chosen` where a port is given and
/// else on the one it had, guides through what the system has the user allow, and ends with the status. With
/// `auto_update`, newer versions install themselves from then on, where they can (see update.rs). Run again, it
/// repairs, and moves a host of an earlier version with a certificate of its own onto Tailscale.
pub fn install(no_password: bool, chosen: Option<u16>, auto_update: bool) {
    service::check_port(chosen.unwrap_or_else(port));
    use_tailscale();
    if let Some(chosen) = chosen {
        write_private(&port_path(), chosen.to_string().as_bytes()).unwrap_or_else(|error| fail(&error));
    }
    if auto_update && !update::wanted_path().exists() {
        match service::updates_itself() {
            Ok(()) if !run_quietly("curl", &["--version"]) => fail("--auto-update needs curl, which is not found"),
            Ok(()) => write(&update::wanted_path(), ""),
            Err(why_not) => println!("Newer versions are not installed by themselves: {why_not}"),
        }
    }
    if no_password {
        write_password("");
    } else if !password_path().exists() {
        write_password(&ask_password());
    }
    service::start();
    let running = status::wait();
    #[cfg(target_os = "macos")]
    let running = running.and_then(|_| {
        service::guide();
        status::ask() // The permission prompts may have restarted the host.
    });
    println!();
    status::show(running);
}

/// `remote-desktop uninstall`: undoes `install`. The password and certificate stay, for installing again.
pub fn uninstall() {
    service::stop();
    println!(
        "Removed the service and {BINARY}. The password and certificate remain in {}.",
        password_path().parent().unwrap().display()
    );
}

/// `remote-desktop certificate`: takes Tailscale's certificate again, for when the machine's or the tailnet's
/// name changed.
pub fn renew_certificate() {
    use_tailscale();
    println!("The certificate changed.");
    restart();
    println!("Clients open {}", status::address());
}

fn use_tailscale() {
    #[cfg(target_os = "linux")]
    service::allow_tailscale();
    certificate::use_tailscale().unwrap_or_else(|error| fail(&error));
}

/// `remote-desktop password [--none]`: sets the password others on the tailnet log in with, none where Enter
/// alone is typed or `none`, and has the host take it up. The owner's own devices need none (see session::run).
pub fn set_password(none: bool) {
    let password = if none { String::new() } else { ask_password() };
    write_password(&password);
    println!(
        "{}",
        if password.is_empty() {
            "Only your own devices get in now."
        } else {
            "The password is set: others on your tailnet log in with it."
        }
    );
    restart();
}

/// A password from the terminal (not echoed), typed twice, or from standard input: empty for none.
fn ask_password() -> String {
    let ask = |prompt: &str| {
        eprint!("{prompt}");
        let _ = io::stderr().flush();
        let mut line = String::new();
        let _ = without_echo(|| io::stdin().read_line(&mut line));
        eprintln!();
        line.trim_end_matches(['\r', '\n']).to_owned()
    };
    let password = ask("Password for others on your tailnet (Enter for none: your own devices only): ");
    if !password.is_empty() && io::stdin().is_terminal() && ask("Once more: ") != password {
        fail("the two passwords differ");
    }
    password
}

fn write_password(password: &str) {
    write_private(&password_path(), password.as_bytes()).unwrap_or_else(|error| fail(&error));
}

/// Has the running host take up a changed password or certificate: at once while nobody is connected, else
/// when the user says so, as it ends their sessions.
fn restart() {
    let Some(running) = status::ask() else { return };
    if running.viewers > 0 {
        eprint!("{} connected. Restart the host now, which ends their session? [Y/n] ", running.viewers);
        let mut answer = String::new();
        let _ = io::stdin().read_line(&mut answer);
        if answer.trim().eq_ignore_ascii_case("n") {
            println!("It takes it up at its next start, or now with: remote-desktop install");
            return;
        }
    }
    service::restart();
    println!("The host started again with it.");
}

/// Whether the host can have TCP port `port`: nobody answers there, or the installed host that this install
/// replaces does. Asked by connecting, as a program that listens to find out is one that Windows' firewall and
/// the Mac's ask the user about.
#[cfg(any(target_os = "macos", windows))]
pub fn check_tcp_port(port: u16, installed_owns_it: impl FnOnce() -> bool) -> Result<(), String> {
    let here = (std::net::Ipv4Addr::LOCALHOST, port).into();
    if std::net::TcpStream::connect_timeout(&here, PORT_PATIENCE).is_ok() && !installed_owns_it() {
        return Err(format!(
            "cannot install on TCP port {port}: another program has it. Free the port or install on another with \
             --port=PORT."
        ));
    }
    Ok(())
}

/// Locates the running executable or exits with an error message.
pub fn current_exe() -> std::path::PathBuf {
    std::env::current_exe().unwrap_or_else(|error| fail(&format!("cannot locate this program: {error}")))
}

/// curl, which each of the systems has. A host without a console must not have one opened for it.
pub fn curl() -> Command {
    let mut curl = Command::new("curl");
    curl.args(["--disable", "--silent"]);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut curl, service::CREATE_NO_WINDOW);
    curl
}

/// `path` as what listens on `port` of this machine serves it, whatever the certificate. None if nothing
/// answers there or it has no such file.
pub fn ask_host(port: u16, path: &str) -> Option<Vec<u8>> {
    let url = format!("https://127.0.0.1:{port}{path}");
    let patience = ["--max-time", HOST_PATIENCE];
    let reply = curl().args(["--noproxy", "*", "--insecure", "--fail"]).args(patience).arg(url).output().ok()?;
    reply.status.success().then_some(reply.stdout)
}

/// Runs a command that has to succeed, or else ends with what went wrong.
pub fn run(program: &str, arguments: &[&str]) {
    match Command::new(program).args(arguments).status() {
        Ok(status) if status.success() => {}
        Ok(status) => fail(&format!("`{program} {}` failed ({status})", arguments.join(" "))),
        Err(error) => fail(&format!("cannot run {program}: {error}")),
    }
}

/// Runs a command whose failure is fine, such as removing what may not be there, without its output.
pub fn run_quietly(program: &str, arguments: &[&str]) -> bool {
    let silent = Stdio::null;
    Command::new(program)
        .args(arguments)
        .stdin(silent())
        .stdout(silent())
        .stderr(silent())
        .status()
        .is_ok_and(|status| status.success())
}

/// Writes a file, making its directory, or else ends with what went wrong.
pub fn write(path: &std::path::Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap())
        .and_then(|()| std::fs::write(path, contents))
        .unwrap_or_else(|error| fail(&format!("cannot write {}: {error}", path.display())));
}
