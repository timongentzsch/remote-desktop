//! Remote desktop host in one binary: serves the web client, streams the screen as H.264 or HEVC and injects the
//! client's keyboard and pointer input. The commands are in `HELP`; besides them the services run
//! `serve [ADDRESS]` (the host, on 0.0.0.0 and the installed port unless told otherwise) and, as root,
//! `login-screen [ADDRESS]` (the host at the login screen whenever there is one).

// macOS tells the client no pointer shapes yet, and only Linux asks the kernel about a connection's path, which
// leaves what serves them unused elsewhere.
#![cfg_attr(any(target_os = "macos", windows), allow(dead_code))]

/// Tells what happened on standard error, which the service's log keeps, under the program's name.
macro_rules! warn {
    ($($message:tt)*) => {
        eprintln!("{}: {}", $crate::NAME, format_args!($($message)*))
    };
}

mod audio;
mod capture;
mod certificate;
mod fec;
mod install;
mod outbox;
mod platform;
mod quic;
mod rate;
mod screen;
mod server;
mod session;
mod status;
mod stream;
mod tls;
mod typing;
mod update;
mod ws;

/// The program's name: that of its binary, its services and the directory its settings are kept in.
const NAME: &str = "remote-desktop";
/// This build's version.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The host's port, for TCP and for UDP, unless `install --port=` chose another.
const PORT: u16 = 443;
const HELP: &str = "\
remote-desktop                 how the host is: installed, running, address, permissions, updates
remote-desktop install         set it up, or repair it, guided through what the system asks to allow
    --tailscale                    a certificate from Tailscale; only the tailnet is answered
    --no-password                  no password, without asking
    --port=PORT                    another port than 443
    --auto-update                  newer versions install themselves
remote-desktop update          install the newest release, if it is newer
remote-desktop password        set the password for the web page (Enter for none; --none without asking)
remote-desktop certificate     make a new certificate (--tailscale: take Tailscale's)
remote-desktop uninstall       remove what install set up";

/// Ends the program with what went wrong.
fn fail(message: &str) -> ! {
    warn!("{message}");
    std::process::exit(1)
}

/// Where `install --port=` keeps its choice: with the password, so that installing again keeps it too.
fn port_path() -> std::path::PathBuf {
    platform::data_directory().join("port")
}

/// The port the installed host has.
fn port() -> u16 {
    std::fs::read_to_string(port_path()).ok().and_then(|port| port.trim().parse().ok()).unwrap_or(PORT)
}

/// Where the host listens unless told otherwise: on every interface.
fn listen_everywhere() -> String {
    format!("0.0.0.0:{}", port())
}

fn main() {
    use std::io::IsTerminal;
    let mut arguments = std::env::args().skip(1);
    match (arguments.next().as_deref(), arguments.next()) {
        // In a terminal, the status. Without one, as earlier versions' services run it, the host.
        (None, _) if std::io::stdout().is_terminal() => status::show(),
        (None, _) => server::run(&listen_everywhere()),
        (Some("serve"), address) => server::run(&address.unwrap_or_else(listen_everywhere)),
        // What the system service that `install` sets up runs.
        (Some("login-screen"), address) => platform::login_screen(&address.unwrap_or_else(listen_everywhere)),
        (Some("install"), first) => {
            let options: Vec<String> = first.into_iter().chain(arguments).collect();
            let given = |option: &str| options.iter().any(|given| given == option);
            let port = options.iter().find_map(|option| option.strip_prefix("--port="));
            let port = port.map(|port| port.parse().ok().filter(|&port| port != 0).unwrap_or_else(|| fail(HELP)));
            let known = |option: &String| ["--tailscale", "--no-password", "--auto-update"].contains(&option.as_str());
            if options.iter().any(|option| !known(option) && !option.starts_with("--port=")) {
                fail(HELP);
            }
            install::install(given("--tailscale"), given("--no-password"), port, given("--auto-update"))
        }
        (Some("uninstall"), None) => install::uninstall(),
        (Some("update"), None) => update::update(),
        (Some("password"), None) => install::set_password(false),
        (Some("password"), Some(option)) if option == "--none" => install::set_password(true),
        (Some("certificate"), None) => install::renew_certificate(false),
        (Some("certificate"), Some(option)) if option == "--tailscale" => install::renew_certificate(true),
        // Not for users: what makes the virtual display on macOS (see platform/macos/virtual_screen.rs).
        #[cfg(target_os = "macos")]
        (Some(platform::virtual_screen::HELPER), Some(width)) => {
            platform::virtual_screen::helper(std::iter::once(width).chain(arguments))
        }
        // Not for users: the service runs this once to learn whether the GPU can encode (see stream/encode.rs).
        (Some(stream::PROBE), None) => std::process::exit(if stream::probe() { 0 } else { 1 }),
        (Some("help" | "--help" | "-h"), None) => println!("{HELP}"),
        _ => fail(&format!("unknown command\n\n{HELP}")),
    }
}
