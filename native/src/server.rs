//! The network side: serves the client page over HTTPS and hands each WebSocket connection to a session.

use std::fs;
use std::io::{self, ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rustls::ServerConfig;

use crate::platform::{self, Input};
use crate::screen::Layout;
use crate::tailnet::{self, Origin};
use crate::tls::Connection;
use crate::{certificate, fail, quic, session, update, ws};

/// The client's manifest, which is also what tells this host from another program on its port (update.rs).
pub const MANIFEST_PATH: &str = "/manifest.json";
/// Where the host lists the owner's machines that run a host.
const MACHINES_PATH: &str = "/machines";
/// Where the host says how it is (`status`).
pub const STATUS_PATH: &str = "/status";
const MANIFEST: &[u8] = include_bytes!("../../manifest.json");
/// What the page and the manifest call the app. The host writes the machine's name in its place, so that a
/// tab and an installed app say which machine they are.
const APP: &str = "Remote Desktop";
/// The client, compiled into the binary: path, content type, body.
const PAGES: [(&str, &str, &[u8]); 15] = [
    ("/", "text/html", include_bytes!("../../index.html")),
    ("/client/style.css", "text/css", include_bytes!("../../client/style.css")),
    // Its scripts, in the order the page runs them.
    ("/client/session.js", SCRIPT, include_bytes!("../../client/session.js")),
    ("/client/media.js", SCRIPT, include_bytes!("../../client/media.js")),
    ("/client/datagrams.js", SCRIPT, include_bytes!("../../client/datagrams.js")),
    ("/client/panel.js", SCRIPT, include_bytes!("../../client/panel.js")),
    ("/client/transfers.js", SCRIPT, include_bytes!("../../client/transfers.js")),
    ("/client/input.js", SCRIPT, include_bytes!("../../client/input.js")),
    ("/client/machines.js", SCRIPT, include_bytes!("../../client/machines.js")),
    ("/client/start.js", SCRIPT, include_bytes!("../../client/start.js")),
    (MANIFEST_PATH, "application/manifest+json", MANIFEST),
    ("/icon.svg", "image/svg+xml", include_bytes!("../../icon.svg")),
    // What a phone's home screen shows, which takes no SVG.
    ("/icon.png", "image/png", include_bytes!("../../icon.png")),
    ("/JetBrainsMono-Regular.woff2", FONT, include_bytes!("../../fonts/JetBrainsMono-Regular.woff2")),
    ("/JetBrainsMono-Medium.woff2", FONT, include_bytes!("../../fonts/JetBrainsMono-Medium.woff2")),
];
const SCRIPT: &str = "text/javascript";
/// The typeface does not change from one build to the next as the page does, so a browser may keep it a week.
const FONT: &str = "font/woff2";
const FONT_KEEPING: &str = "max-age=604800";
/// A file of the client as this machine serves it, with its content type: under the machine's name.
pub fn served(path: &str) -> Option<(&'static str, Vec<u8>)> {
    let (_, content_type, body) = PAGES.iter().find(|page| page.0 == path)?;
    let mut body = body.to_vec();
    if path == "/" || path == MANIFEST_PATH {
        body = String::from_utf8_lossy(&body).replace(APP, &app_name(&machine_name())).into_bytes();
    }
    Some((content_type, body))
}

/// The machine's name as its tailnet knows it, which the window's list of machines uses too, or else its own.
pub fn machine_name() -> String {
    certificate::tailscale_name().unwrap_or_else(platform::hostname)
}

/// The app's name on a machine called `hostname`: the name's first part, without what would have to be
/// escaped where it is written, or the app's own where that leaves nothing.
fn app_name(hostname: &str) -> String {
    let kept = |letter: &char| letter.is_alphanumeric() || "-_ ".contains(*letter);
    let name: String = hostname.split('.').next().unwrap_or("").chars().filter(kept).collect();
    if name.is_empty() { APP.to_owned() } else { name }
}

/// The most a request's head may take before it is turned away.
const LONGEST_HEAD: usize = 8192;

/// How long a client may take over each step before it has logged in. Without a limit, connections that say
/// nothing would each keep a thread waiting for good.
const LOGIN_PATIENCE: Duration = Duration::from_secs(10);
/// How long the port may stay taken at the start. The host of a desktop session and the one at the login
/// screen follow each other on it, and the one that leaves needs a moment.
const PORT_PATIENCE: Duration = Duration::from_secs(20);
const PORT_RETRY: Duration = Duration::from_millis(250);
/// How often a host that answers the tailnet only looks for its address there while Tailscale is not up.
const TAILNET_RETRY: Duration = Duration::from_secs(1);

/// Tailscale's addresses (see `on_tailnet`): 100.64.0.0/10, and fd7a:115c:a1e0::/48.
pub const TAILNET_V4: (Ipv4Addr, u32) = (Ipv4Addr::new(100, 64, 0, 0), 10);
pub const TAILNET_V6: (Ipv6Addr, u32) = (Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0), 48);

/// What all connections share.
pub struct Host {
    pub input: Input,
    /// Current screen layout shared by all viewers for absolute pointer input.
    pub screens: Arc<Layout>,
    /// Empty when the owner chose to allow access without a password.
    pub password: Vec<u8>,
    /// With a certificate from Tailscale, only devices on the tailnet are answered (see `on_tailnet`).
    pub tailnet_only: bool,
    /// Replaced once a day, so that a renewed certificate is picked up without a restart.
    tls: Mutex<Arc<ServerConfig>>,
    /// The UDP side, once the host serves and if the UDP port could be had.
    pub udp: OnceLock<quic::Endpoint>,
    /// Held once more by each connection that asks for a session: nobody is connected while it is held once.
    pub viewers: Arc<()>,
    /// A newer version than this one, once the host knows of it, and whether it installs itself (see update.rs).
    pub newer: Mutex<Option<(String, bool)>>,
    /// Whether files go up and down; not at the login screen, whose user is the display manager's.
    pub files: AtomicBool,
    started: Instant,
}

impl Host {
    /// Reads the password and the certificate and creates the input devices.
    pub fn open() -> Arc<Self> {
        let password = fs::read(platform::password_path())
            .unwrap_or_else(|_| fail("no password is set; run `remote-desktop password`"))
            .trim_ascii()
            .to_vec();
        let input = Input::open();
        let tls = certificate::configuration().unwrap_or_else(|error| fail(&error));
        let tailnet_only = certificate::tailscale_name().is_some();
        Arc::new(Self {
            input,
            screens: Arc::default(),
            password,
            tailnet_only,
            tls: Mutex::new(tls),
            udp: OnceLock::new(),
            viewers: Arc::default(),
            newer: Mutex::default(),
            files: AtomicBool::new(true),
            started: Instant::now(),
        })
    }
}

/// The host of a desktop session: serves it for as long as the session lasts.
pub fn run(address: &str) -> ! {
    platform::serve_quietly();
    platform::await_desktop();
    platform::restore_leftovers();
    let host = Host::open();
    thread::spawn({
        let host = host.clone();
        move || loop {
            thread::sleep(certificate::RENEWAL);
            match certificate::configuration() {
                Ok(fresh) => *host.tls.lock().unwrap() = fresh,
                Err(error) => warn!("could not reload the certificate: {error}"),
            }
        }
    });
    // Only the installed host looks for newer versions of itself, not one run by hand beside it.
    if std::env::current_exe().is_ok_and(|this| this == platform::install::binary()) {
        thread::spawn({
            let host = host.clone();
            move || update::watch(host)
        });
    }
    let listening = listen(address);
    platform::run_main(move || serve(listening, host))
}

/// Whether a connection comes from this machine or from a device on the tailnet: Tailscale's addresses, which
/// it drops itself when they arrive on any other interface than its own, so that nobody on the local network
/// can pose as a device on the tailnet. A subnet router's forwarding arrives from the local network and is
/// not on the tailnet in this sense.
pub fn on_tailnet(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback()
        || match address {
            IpAddr::V4(address) => (address.to_bits() ^ TAILNET_V4.0.to_bits()) >> (32 - TAILNET_V4.1) == 0,
            IpAddr::V6(address) => (address.to_bits() ^ TAILNET_V6.0.to_bits()) >> (128 - TAILNET_V6.1) == 0,
        }
}

/// Bind both transports before the login-screen service drops privileges. UDP is optional, and follows the first
/// TCP listener. A host that answers the tailnet only and is to listen everywhere listens on its tailnet address
/// instead, where no other network sees the port, and on this machine's own for `remote-desktop` and updates.
pub fn listen(address: &str) -> (Vec<TcpListener>, io::Result<UdpSocket>) {
    let everywhere = address.parse::<SocketAddr>().ok().filter(|address| address.ip().is_unspecified());
    let listeners = if let Some(everywhere) = everywhere
        && certificate::tailscale_name().is_some()
    {
        let port = everywhere.port();
        let tailnet = SocketAddr::from((tailnet_address(), port)).to_string();
        match bind(&tailnet) {
            Ok(tailnet) => {
                let port = tailnet.local_addr().map_or(port, |address| address.port());
                vec![tailnet, listening(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)).to_string())]
            }
            // macOS gives a program a port below 1024 on every address only: there the check in `accept`
            // turns away what the tailnet's address alone would have kept out.
            Err(error) if error.kind() == ErrorKind::PermissionDenied => vec![listening(&everywhere.to_string())],
            Err(error) => cannot_listen(&tailnet, error),
        }
    } else {
        vec![listening(address)]
    };
    let udp = listeners[0].local_addr().and_then(UdpSocket::bind);
    (listeners, udp)
}

/// Waits for Tailscale to be up, as at a start before it.
fn tailnet_address() -> Ipv4Addr {
    for waited in 0.. {
        if let Some(address) = tailnet::address() {
            return address;
        }
        if waited == 0 {
            warn!("waiting for Tailscale's address on the tailnet");
        }
        thread::sleep(TAILNET_RETRY);
    }
    unreachable!()
}

fn listening(address: &str) -> TcpListener {
    bind(address).unwrap_or_else(|error| cannot_listen(address, error))
}

/// Binds, waiting `PORT_PATIENCE` for a port that the host before this one still has.
fn bind(address: &str) -> io::Result<TcpListener> {
    let began = Instant::now();
    loop {
        match TcpListener::bind(address) {
            Err(error) if error.kind() == ErrorKind::AddrInUse && began.elapsed() < PORT_PATIENCE => {
                thread::sleep(PORT_RETRY)
            }
            bound => return bound,
        }
    }
}

fn cannot_listen(address: &str, error: io::Error) -> ! {
    fail(&format!("cannot listen on {address}: {error}. Another port: remote-desktop install --port=PORT"))
}

/// Answers TCP connections and starts the UDP endpoint when its port was available.
pub fn serve((mut listeners, udp): (Vec<TcpListener>, io::Result<UdpSocket>), host: Arc<Host>) -> ! {
    match udp.and_then(|socket| quic::Endpoint::open(socket, host.tailnet_only)) {
        Ok(udp) => drop(host.udp.set(udp)),
        Err(error) => warn!("no UDP side, video stays on TCP: {error}"),
    }
    if host.tailnet_only {
        warn!("answering devices on the tailnet only");
    }
    let last = listeners.pop().expect("listen gives at least one listener");
    for listener in listeners {
        let host = host.clone();
        thread::spawn(move || accept(&listener, &host));
    }
    accept(&last, &host)
}

fn accept(listener: &TcpListener, host: &Arc<Host>) -> ! {
    for socket in listener.incoming().flatten() {
        if host.tailnet_only && !socket.peer_addr().is_ok_and(|peer| on_tailnet(peer.ip())) {
            continue; // closed unanswered
        }
        let host = host.clone();
        thread::spawn(move || {
            let _ = answer(socket, &host); // an error here is the client going away
        });
    }
    unreachable!("the listener never stops accepting")
}

fn answer(socket: TcpStream, host: &Arc<Host>) -> io::Result<()> {
    let peer = socket.peer_addr().ok().map(|peer| peer.ip().to_canonical());
    let from_here = peer.is_some_and(|peer| peer.is_loopback());
    // On a host that answers the tailnet only, its owner's own devices need no password (see session::run).
    let owner = || host.tailnet_only && peer.is_some_and(|peer| !peer.is_loopback() && tailnet::owner(peer));
    let configuration = host.tls.lock().unwrap().clone();
    let connection = Arc::new(Connection::accept(&configuration, socket, LOGIN_PATIENCE)?);
    let (mut head, began) = (Vec::new(), Instant::now());
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        (&*connection).read_exact(&mut byte)?;
        head.push(byte[0]);
        if head.len() > LONGEST_HEAD || began.elapsed() > LOGIN_PATIENCE {
            return Ok(());
        }
    }
    let request = String::from_utf8_lossy(&head);
    let path = request.split(' ').nth(1).unwrap_or("");
    let header = |wanted: &str| {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim())
        })
    };
    if let (true, Some(key)) = (path == "/ws", header("sec-websocket-key")) {
        // Browsers let any page open a WebSocket to any server and say in Origin which page is asking. This
        // server's own page may, and on the tailnet so may the page of another machine on it, whose window opens
        // sessions to several; another site must not reach the desktop through a visitor's browser. Only a page
        // from one of the owner's machines lets the owner in without the password.
        let own = format!("https://{}", header("host").unwrap_or(""));
        let from = match header("origin") {
            None => Origin::Owners, // not a browser
            Some(origin) if origin == own => Origin::Owners,
            Some(_) if !host.tailnet_only => Origin::Elsewhere,
            Some(origin) => tailnet::origin(origin),
        };
        if from == Origin::Elsewhere {
            return connection.write(&empty_response("403 Forbidden"));
        }
        let accept = ws::accept_key(key);
        connection.write(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes())?;
        let _viewer = host.viewers.clone();
        session::run(&connection, host, from == Origin::Owners && owner());
        return Ok(());
    }
    // The owner's machines that run a host, for the owner's window (see tailnet::machines), and for nobody else.
    if path == MACHINES_PATH {
        let list = if owner() { tailnet::machines(crate::port()) } else { serde_json::json!([]) };
        return connection.write(&ok("application/json", "no-cache", list.to_string().as_bytes()));
    }
    // How the host is, for `remote-desktop` on this machine (see status.rs), and for nobody else.
    if path == STATUS_PATH && from_here {
        return connection.write(&ok("application/json", "no-cache", status(host).to_string().as_bytes()));
    }
    let response = match served(path) {
        Some((content_type, mut body)) => {
            if path == "/" {
                // The page hides its password field when none is needed, and says before the login which version
                // runs, whether a newer one is out, and how many are connected (which the window's list says too,
                // see tailnet::stamp).
                let needless = owner() || (host.password.is_empty() && !host.tailnet_only);
                let open = if needless { "class=\"open\" " } else { "" };
                let newer = host.newer.lock().unwrap().clone().map_or(String::new(), |(version, automatic)| {
                    format!("data-newer=\"{version}\" data-automatic=\"{automatic}\" ")
                });
                let version = format!("data-version=\"{}\" data-viewers=\"{}\" ", crate::VERSION, viewers(host));
                // and the machine's system, as Tailscale names it, beside its name from the first frame on.
                let system = match std::env::consts::OS {
                    "macos" => "macOS",
                    system => system,
                };
                body = String::from_utf8_lossy(&body)
                    .replacen("<html ", &format!("<html {open}{version}{newer}"), 1)
                    .replacen("<small id=\"system\"></small>", &format!("<small id=\"system\">{system}</small>"), 1)
                    .into_bytes();
            }
            ok(content_type, if content_type == FONT { FONT_KEEPING } else { "no-cache" }, &body)
        }
        None => empty_response("404 Not Found"),
    };
    connection.write(&response)
}

/// What `remote-desktop` asks the running host: its version, for how long it has run, how many are connected,
/// whether it may record the screen, what keeps it from controlling the desktop, and a newer version.
fn status(host: &Host) -> serde_json::Value {
    serde_json::json!({
        "version": crate::VERSION,
        "seconds": host.started.elapsed().as_secs(),
        "viewers": viewers(host),
        "records": platform::may_record(),
        "problems": host.input.problems(),
        "newer": *host.newer.lock().unwrap(),
    })
}

/// How many are connected, or are logging in.
fn viewers(host: &Host) -> usize {
    Arc::strong_count(&host.viewers) - 1
}

fn ok(content_type: &str, keeping: &str, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: {keeping}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body].concat()
}

/// A response with nothing in it but its status, such as "404 Not Found".
fn empty_response(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{app_name, on_tailnet, served};

    #[test]
    fn the_app_has_the_machine_s_name() {
        assert_eq!(app_name("timon-desktop"), "timon-desktop");
        assert_eq!(app_name("Timons-MacBook.local"), "Timons-MacBook");
        assert_eq!(app_name("a\"<b>&c"), "abc");
        assert_eq!(app_name(""), "Remote Desktop");
        // Both files name the app, which is where the machine's name goes.
        let name = app_name(&super::machine_name());
        let manifest: serde_json::Value = serde_json::from_slice(&served("/manifest.json").unwrap().1).unwrap();
        assert_eq!(manifest["name"], name);
        let page = String::from_utf8(served("/").unwrap().1).unwrap();
        assert!(page.contains(&format!("<title>{name}</title>")));
    }

    #[test]
    fn what_the_page_loads_is_served() {
        let page = String::from_utf8(served("/").unwrap().1).unwrap();
        let loaded: Vec<_> = page.split('"').filter(|part| part.starts_with("client/")).collect();
        assert_eq!(loaded.len(), super::PAGES.iter().filter(|page| page.0.starts_with("/client/")).count());
        for path in loaded {
            assert!(served(&format!("/{path}")).is_some(), "{path}");
        }
    }

    #[test]
    fn udp_follows_the_bound_tcp_address() {
        let (tcp, udp) = super::listen("127.0.0.1:0");
        assert_eq!(tcp[0].local_addr().unwrap(), udp.unwrap().local_addr().unwrap());
    }

    #[test]
    fn tailnet_addresses() {
        for address in ["100.64.0.15", "100.127.255.1", "127.0.0.1", "::1", "fd7a:115c:a1e0::f", "::ffff:100.64.0.9"] {
            assert!(on_tailnet(address.parse().unwrap()), "{address}");
        }
        for address in ["192.168.1.20", "100.63.255.255", "100.128.0.1", "10.0.0.1", "fd7a:115c:a1e1::1", "2001:db8::1"]
        {
            assert!(!on_tailnet(address.parse().unwrap()), "{address}");
        }
    }
}
