//! The network side: serves the client page over HTTPS and hands each WebSocket connection to a session.

use std::fs;
use std::io::{self, ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use rustls::ServerConfig;

use crate::outbox::Outbox;
use crate::platform::{self, Input};
use crate::screen::Layout;
use crate::tls::Connection;
use crate::{certificate, fail, quic, session, tailnet, update, ws};

/// The client's manifest, which is also what tells this host from another program on its port (update.rs).
pub const MANIFEST_PATH: &str = "/manifest.json";
/// Where the host says how it is (`status`).
pub const STATUS_PATH: &str = "/status";
const MANIFEST: &[u8] = include_bytes!("../../manifest.json");
/// What the page and the manifest call the app. The host writes the machine's name in its place, so that a
/// tab and an installed app say which machine they are.
const APP: &str = "Remote Desktop";
/// The client, compiled into the binary: path, content type, body.
const PAGES: [(&str, &str, &[u8]); 7] = [
    ("/", "text/html", include_bytes!("../../index.html")),
    ("/live-mcp.mjs", "application/octet-stream", include_bytes!("../../tools/live-mcp.mjs")),
    (MANIFEST_PATH, "application/manifest+json", MANIFEST),
    ("/icon.svg", "image/svg+xml", include_bytes!("../../icon.svg")),
    // What a phone's home screen shows, which takes no SVG.
    ("/icon.png", "image/png", include_bytes!("../../icon.png")),
    ("/JetBrainsMono-Regular.woff2", FONT, include_bytes!("../../fonts/JetBrainsMono-Regular.woff2")),
    ("/JetBrainsMono-Medium.woff2", FONT, include_bytes!("../../fonts/JetBrainsMono-Medium.woff2")),
];
/// The page's styles and scripts, which are files of their own for reading only: they are written into the page
/// where it names them. So it comes in one answer, and an open page never meets another version's part.
const PARTS: [(&str, &str); 8] = [
    ("style.css", include_str!("../../client/style.css")),
    ("shared.js", include_str!("../../client/shared.js")),
    ("worker.js", include_str!("../../client/worker.js")),
    ("settings.js", include_str!("../../client/settings.js")),
    ("video.js", include_str!("../../client/video.js")),
    ("session.js", include_str!("../../client/session.js")),
    ("input.js", include_str!("../../client/input.js")),
    ("start.js", include_str!("../../client/start.js")),
];
/// The typeface does not change from one build to the next as the page does, so a browser may keep it a week.
const FONT: &str = "font/woff2";
const FONT_KEEPING: &str = "max-age=604800";
/// A file of the client as this machine serves it, with its content type: under the machine's name.
pub fn served(path: &str) -> Option<(&'static str, Vec<u8>)> {
    let (_, content_type, body) = PAGES.iter().find(|page| page.0 == path)?;
    let mut body = body.to_vec();
    if path == "/" || path == MANIFEST_PATH {
        let mut text = String::from_utf8_lossy(&body).into_owned();
        for (name, part) in PARTS {
            let (style, script) = (
                format!("<link rel=\"stylesheet\" href=\"client/{name}\">"),
                format!(" src=\"client/{name}\"></script>"),
            );
            text = text
                .replace(&style, &format!("<style>\n{part}</style>"))
                .replace(&script, &format!(">\n{part}</script>"));
        }
        body = text.replace(APP, &app_name(&platform::hostname())).into_bytes();
    }
    Some((content_type, body))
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
    pub agent: Mutex<Option<Arc<session::mcp::Access>>>,
    /// The clients that are told what an agent says it is doing, where the host cannot show it itself.
    pub audience: Mutex<Vec<Weak<Outbox>>>,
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
            agent: Mutex::default(),
            audience: Mutex::default(),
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
    platform::prepare_desktop();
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

fn read_head(mut connection: &Connection) -> io::Result<String> {
    let (mut head, began) = (Vec::new(), Instant::now());
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        connection.read_exact(&mut byte)?;
        head.push(byte[0]);
        if head.len() > LONGEST_HEAD || began.elapsed() > LOGIN_PATIENCE {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    String::from_utf8(head).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn headers<'a>(request: &'a str, wanted: &str) -> impl Iterator<Item = &'a str> {
    request.lines().skip(1).filter_map(move |line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case(wanted).then(|| value.trim())
    })
}

fn header<'a>(request: &'a str, wanted: &str) -> Option<&'a str> {
    headers(request, wanted).next()
}

fn handle_mcp(
    connection: &Arc<Connection>,
    host: &Arc<Host>,
    request: &str,
    path: &str,
    owner: Option<String>,
) -> io::Result<Option<String>> {
    let header = |name| header(request, name);
    // Agents are native HTTP clients. Reject requests from browser pages, including cross-site POSTs.
    if header("origin").is_some() {
        connection.write(&empty_response("403 Forbidden"))?;
        return Ok(None);
    }
    let access = host.agent.lock().unwrap().clone();
    let Some(access) = access.filter(|a| a.allows(owner.as_deref())) else {
        connection.write(&empty_response("403 Forbidden"))?;
        return Ok(None);
    };
    if !request.starts_with("POST ") {
        connection.write(&empty_response("405 Method Not Allowed"))?;
        return Ok(None);
    }
    if !header("content-type")
        .is_some_and(|t| t.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json"))
    {
        connection.write(&empty_response("415 Unsupported Media Type"))?;
        return Ok(None);
    }
    // A persistent connection must have one unambiguous body boundary.
    let mut lengths = headers(request, "content-length");
    let Some(length) = lengths.next().and_then(|s| s.parse::<usize>().ok()).filter(|n| {
        *n <= session::mcp::MAX_REQUEST && lengths.next().is_none() && header("transfer-encoding").is_none()
    }) else {
        connection.write(&empty_response("400 Bad Request"))?;
        return Ok(None);
    };
    let mut body = vec![0; length];
    (&**connection).read_exact(&mut body)?;
    if path == session::mcp::LIVE {
        if !serde_json::from_slice::<serde_json::Value>(&body).is_ok_and(|value| value == serde_json::json!({})) {
            connection.write(&empty_response("400 Bad Request"))?;
            return Ok(None);
        }
        access.stream(host, connection)?;
        return Ok(None);
    }
    let keep = request.lines().next().is_some_and(|s| s.ends_with(" HTTP/1.1"))
        && header("connection").is_none_or(|s| s.eq_ignore_ascii_case("keep-alive"));
    let message = session::mcp::reply(host, &access, &body);
    let status = if message.is_some() { "200 OK" } else { "202 Accepted" };
    connection.write(&response(status, "application/json", "no-store", &message.unwrap_or_default(), keep))?;
    if keep { Ok(Some(read_head(connection)?)) } else { Ok(None) }
}

fn serve_page(host: &Host, path: &str, device: Option<String>) -> Vec<u8> {
    match served(path) {
        Some((content_type, mut body)) => {
            if path == "/" {
                // The page hides its password field when none is needed, and says before the login which version
                // runs and whether a newer one is out.
                let agent = if device.is_some() && host.files.load(std::sync::atomic::Ordering::Relaxed) {
                    format!("data-mcp=\"{}\" ", session::mcp::PATH)
                } else {
                    String::new()
                };
                let needless = device.is_some() || (host.password.is_empty() && !host.tailnet_only);
                let open = if needless { "class=\"open\" " } else { "" };
                let newer = host.newer.lock().unwrap().clone().map_or(String::new(), |(version, automatic)| {
                    format!("data-newer=\"{version}\" data-automatic=\"{automatic}\" ")
                });
                let version = format!("data-version=\"{}\" ", crate::VERSION);
                body = String::from_utf8_lossy(&body)
                    .replacen("<html ", &format!("<html {open}{agent}{version}{newer}"), 1)
                    .into_bytes();
            }
            ok(content_type, if content_type == FONT { FONT_KEEPING } else { "no-cache" }, &body)
        }
        None => empty_response("404 Not Found"),
    }
}

fn answer(socket: TcpStream, host: &Arc<Host>) -> io::Result<()> {
    let peer = socket.peer_addr().ok().map(|peer| peer.ip().to_canonical());
    let from_here = peer.is_some_and(|peer| peer.is_loopback());
    let same_machine = socket.local_addr().is_ok_and(|local| Some(local.ip().to_canonical()) == peer);
    // On a host that answers the tailnet only, its owner's own devices need no password (see session::run).
    let owner = || {
        peer.filter(|ip| host.tailnet_only && !ip.is_loopback()).and_then(|ip| tailnet::owner_device(ip, same_machine))
    };
    let configuration = host.tls.lock().unwrap().clone();
    let connection = Arc::new(Connection::accept(&configuration, socket, LOGIN_PATIENCE)?);
    // Keep the TLS socket between agent calls, never the authorization.
    let mut request = read_head(&connection)?;
    let path = loop {
        let path = request.split(' ').nth(1).unwrap_or("");
        if !matches!(path, session::mcp::PATH | session::mcp::LIVE) {
            break path;
        }
        let Some(next) = handle_mcp(&connection, host, &request, path, owner())? else { return Ok(()) };
        request = next;
    };
    let header = |name| header(&request, name);
    if let (true, Some(key)) = (path == "/ws", header("sec-websocket-key")) {
        // Browsers let any page open a WebSocket to any server and say in Origin which page is asking. Only
        // this server's own page may: another site must not reach the desktop through a visitor's browser.
        let own = format!("https://{}", header("host").unwrap_or(""));
        if header("origin").is_some_and(|origin| origin != own) {
            return connection.write(&empty_response("403 Forbidden"));
        }
        let accept = ws::accept_key(key);
        connection.write(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes())?;
        let _viewer = host.viewers.clone();
        session::run(&connection, host, owner());
        return Ok(());
    }
    // How the host is, for `remote-desktop` on this machine (see status.rs), and for nobody else.
    if path == STATUS_PATH && from_here {
        return connection.write(&ok("application/json", "no-cache", status(host).to_string().as_bytes()));
    }
    connection.write(&serve_page(host, path, owner()))
}

/// What `remote-desktop` asks the running host: its version, for how long it has run, how many are connected,
/// whether it may record the screen, what keeps it from controlling the desktop, and a newer version.
fn status(host: &Host) -> serde_json::Value {
    serde_json::json!({
        "version": crate::VERSION,
        "seconds": host.started.elapsed().as_secs(),
        "viewers": Arc::strong_count(&host.viewers) - 1,
        "records": platform::may_record(),
        "problems": host.input.problems(),
        "newer": *host.newer.lock().unwrap(),
    })
}

fn ok(content_type: &str, keeping: &str, body: &[u8]) -> Vec<u8> {
    response("200 OK", content_type, keeping, body, false)
}

fn response(status: &str, content_type: &str, keeping: &str, body: &[u8], keep_alive: bool) -> Vec<u8> {
    let connection = if keep_alive { "keep-alive" } else { "close" };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: {keeping}\r\nX-Frame-Options: DENY\r\nConnection: {connection}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body].concat()
}

/// A response with nothing in it but its status, such as "404 Not Found".
pub(crate) fn empty_response(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{APP, PARTS, app_name, on_tailnet, served};

    #[test]
    fn the_app_has_the_machine_s_name() {
        assert_eq!(app_name("timon-desktop"), "timon-desktop");
        assert_eq!(app_name("Timons-MacBook.local"), "Timons-MacBook");
        assert_eq!(app_name("a\"<b>&c"), "abc");
        assert_eq!(app_name(""), "Remote Desktop");
        // Both files name the app, which is where the machine's name goes.
        let name = app_name(&crate::platform::hostname());
        let manifest: serde_json::Value = serde_json::from_slice(&served("/manifest.json").unwrap().1).unwrap();
        assert_eq!(manifest["name"], name);
        let page = String::from_utf8(served("/").unwrap().1).unwrap();
        assert!(page.contains(&format!("<title>{name}</title>")));
        // Every part is in the page, whole.
        assert!(!page.contains("client/"));
        assert!(PARTS.iter().all(|(_, part)| page.contains(&part.replace(APP, &name)) && !part.contains("</script")));
    }

    #[test]
    fn udp_follows_the_bound_tcp_address() {
        // An ephemeral port available to TCP may already belong to another UDP socket.
        const PORT_ATTEMPTS: usize = 8;
        for _ in 0..PORT_ATTEMPTS {
            let (tcp, udp) = super::listen("127.0.0.1:0");
            if matches!(&udp, Err(e) if e.kind() == std::io::ErrorKind::AddrInUse) {
                continue;
            }
            assert_eq!(tcp[0].local_addr().unwrap(), udp.unwrap().local_addr().unwrap());
            return;
        }
        panic!("could not find a free TCP and UDP port");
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
