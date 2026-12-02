//! What the local Tailscale says: this machine's name and address on the tailnet, whose a device on it is, where
//! a page comes from, and which of the owner's machines run a host (the window's list of machines).

use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long the list of machines is kept before the tailnet is asked again.
const FRESH: Duration = Duration::from_secs(30);
/// How long a machine may take to show its page when it is asked whether it runs a host.
const PATIENCE: &str = "2";
/// The systems a host runs on, as Tailscale names them.
const HOSTS: [&str; 3] = ["linux", "macOS", "windows"];

/// This machine's address on the tailnet, once Tailscale is up.
pub fn address() -> Option<Ipv4Addr> {
    let output = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// This machine's name on its tailnet, which Tailscale's certificate is for.
pub fn name() -> Result<String, String> {
    certificate_name(&tailscale(&["status", "--json"])?)
}

/// The name in `tailscale status --json`, if the tailnet gives certificates for it.
fn certificate_name(status: &Value) -> Result<String, String> {
    let name = status["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.');
    let domains = status["CertDomains"].as_array().map(Vec::as_slice).unwrap_or_default();
    if name.is_empty() || !domains.iter().any(|domain| domain.as_str() == Some(name)) {
        return Err(
            "this tailnet has no HTTPS certificates; enable them in the Tailscale admin console under DNS".into()
        );
    }
    Ok(name.to_string())
}

/// Whether the device at `peer` belongs to the user this machine is logged in to Tailscale as. A tagged device
/// belongs to no user, and an address Tailscale does not know to nobody.
pub fn owner(peer: IpAddr) -> bool {
    let me = tailscale(&["status", "--json"]).ok().and_then(|status| status["Self"]["UserID"].as_u64());
    let them = tailscale(&["whois", "--json", &peer.to_canonical().to_string()]);
    them.is_ok_and(|them| same_user(me, &them))
}

/// Where the page that opens a session comes from, by its origin's name: a machine of this machine's owner (this
/// one included), another machine on the tailnet, or anywhere else, which may not open one.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Origin {
    Owners,
    Tailnet,
    Elsewhere,
}

pub fn origin(origin: &str) -> Origin {
    tailscale(&["status", "--json"]).map_or(Origin::Elsewhere, |status| origin_in(&status, origin))
}

fn origin_in(status: &Value, origin: &str) -> Origin {
    let name = origin.strip_prefix("https://").unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase();
    let named = |node: &&Value| node["DNSName"].as_str().is_some_and(|dns| dns.trim_end_matches('.') == name);
    let me = status["Self"]["UserID"].as_u64();
    if name.is_empty() {
        return Origin::Elsewhere;
    }
    if named(&&status["Self"]) {
        return Origin::Owners;
    }
    match status["Peer"].as_object().and_then(|peers| peers.values().find(named)) {
        Some(peer) if !tagged(peer) && me.is_some() && peer["UserID"].as_u64() == me => Origin::Owners,
        Some(_) => Origin::Tailnet,
        None => Origin::Elsewhere,
    }
}

/// The owner's machines that run a host, this one first: name, address, system, version and, for the others, how
/// many are connected to them, as the window lists them. Asked of the tailnet at most every `FRESH`; each machine is asked for its page, all at once.
pub fn machines(port: u16) -> Value {
    static KNOWN: Mutex<Option<(Instant, Value)>> = Mutex::new(None);
    if let Some((at, list)) = &*KNOWN.lock().unwrap()
        && at.elapsed() < FRESH
    {
        return list.clone();
    }
    let list = tailscale(&["status", "--json"]).map_or_else(|_| json!([]), |status| hosts_in(&status, port));
    *KNOWN.lock().unwrap() = Some((Instant::now(), list.clone()));
    list
}

fn hosts_in(status: &Value, port: u16) -> Value {
    let me = status["Self"]["UserID"].as_u64();
    let candidates: Vec<&Value> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .filter(|peer| peer["Online"] == true && !tagged(peer) && me.is_some() && peer["UserID"].as_u64() == me)
        .filter(|peer| peer["OS"].as_str().is_some_and(|os| HOSTS.contains(&os)))
        .collect();
    let found: Vec<Value> = thread::scope(|scope| {
        let asked: Vec<_> = candidates
            .iter()
            .map(|peer| {
                scope.spawn(move || {
                    stamp_of(dns_name(peer), port).map(|(version, viewers)| entry(peer, &version, viewers, port, false))
                })
            })
            .collect();
        asked.into_iter().filter_map(|answer| answer.join().ok().flatten()).collect()
    });
    let mut list = vec![entry(&status["Self"], crate::VERSION, None, port, true)];
    list.extend(found);
    Value::Array(list)
}

fn entry(node: &Value, version: &str, viewers: Option<usize>, port: u16, here: bool) -> Value {
    let name = dns_name(node);
    json!({
        "name": name.split('.').next().unwrap_or(name),
        "address": address_of(name, port),
        "system": node["OS"],
        "version": version,
        "viewers": viewers,
        "here": here,
    })
}

fn dns_name(node: &Value) -> &str {
    node["DNSName"].as_str().unwrap_or("").trim_end_matches('.')
}

fn address_of(name: &str, port: u16) -> String {
    if port == crate::PORT { format!("https://{name}") } else { format!("https://{name}:{port}") }
}

/// What a machine's host stamps on its page (`stamp`), where it serves one on this machine's port or the usual one.
fn stamp_of(name: &str, port: u16) -> Option<(String, Option<usize>)> {
    let mut ports = vec![port];
    if port != crate::PORT {
        ports.push(crate::PORT);
    }
    ports.into_iter().find_map(|port| {
        let page = crate::install::curl()
            .args(["--fail", "--max-time", PATIENCE])
            .arg(address_of(name, port))
            .output()
            .ok()?;
        stamp(&String::from_utf8_lossy(&page.stdout))
    })
}

/// The version a host's page says it runs, and how many are connected to it, which older hosts do not say.
fn stamp(page: &str) -> Option<(String, Option<usize>)> {
    let attribute = |name: &str| page.split(&format!("{name}=\"")).nth(1)?.split('"').next();
    let viewers = attribute("data-viewers").and_then(|viewers| viewers.parse().ok());
    Some((attribute("data-version")?.to_owned(), viewers))
}

fn tagged(node: &Value) -> bool {
    node["Tags"].as_array().is_some_and(|tags| !tags.is_empty())
}

fn same_user(me: Option<u64>, them: &Value) -> bool {
    let tagged = them["Node"]["Tags"].as_array().is_some_and(|tags| !tags.is_empty());
    !tagged && me.is_some() && them["UserProfile"]["ID"].as_u64() == me
}

fn tailscale(arguments: &[&str]) -> Result<Value, String> {
    let output = Command::new("tailscale").args(arguments).output().map_err(|error| {
        format!("the host runs on Tailscale, and its command tailscale cannot be run ({error}): https://tailscale.com/download")
    })?;
    let said = output.status.success().then(|| serde_json::from_slice(&output.stdout).ok()).flatten();
    said.ok_or_else(|| "tailscale is not running or not logged in".into())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn a_page_comes_from_the_owners_machines_the_tailnet_or_elsewhere() {
        use super::{Origin, origin_in};
        let status = json!({
            "Self": {"DNSName": "desk.example.ts.net.", "UserID": 3},
            "Peer": {
                "a": {"DNSName": "laptop.example.ts.net.", "UserID": 3},
                "b": {"DNSName": "friend.example.ts.net.", "UserID": 4},
                "c": {"DNSName": "server.example.ts.net.", "UserID": 3, "Tags": ["tag:server"]}
            }
        });
        assert_eq!(origin_in(&status, "https://desk.example.ts.net"), Origin::Owners);
        assert_eq!(origin_in(&status, "https://laptop.example.ts.net:8765"), Origin::Owners);
        assert_eq!(origin_in(&status, "https://friend.example.ts.net"), Origin::Tailnet);
        assert_eq!(origin_in(&status, "https://server.example.ts.net"), Origin::Tailnet);
        assert_eq!(origin_in(&status, "https://evil.example.com"), Origin::Elsewhere);
        assert_eq!(origin_in(&status, "http://laptop.example.ts.net"), Origin::Elsewhere);
    }

    #[test]
    fn only_the_same_untagged_user_is_the_owner() {
        let device =
            |user: u64, tags: Value| json!({"Node": {"User": user, "Tags": tags}, "UserProfile": {"ID": user}});
        assert!(super::same_user(Some(3), &device(3, Value::Null)));
        assert!(super::same_user(Some(3), &device(3, json!([]))));
        assert!(!super::same_user(Some(3), &device(4, Value::Null)));
        assert!(!super::same_user(Some(3), &device(3, json!(["tag:server"]))));
        assert!(!super::same_user(None, &device(3, Value::Null)));
        assert!(!super::same_user(Some(3), &json!({})));
    }

    #[test]
    fn reads_what_a_page_is_stamped_with() {
        let page = r#"<html data-version="0.17.0" data-viewers="2" lang="en">"#;
        assert_eq!(super::stamp(page), Some(("0.17.0".into(), Some(2))));
        assert_eq!(super::stamp(r#"<html data-version="0.16.0" lang="en">"#), Some(("0.16.0".into(), None)));
        assert_eq!(super::stamp("<html>"), None);
    }

    #[test]
    fn reads_the_tailnet_name() {
        let status = json!({"Self": {"DNSName": "desk.example.ts.net."}, "CertDomains": ["desk.example.ts.net"]});
        assert_eq!(super::certificate_name(&status).as_deref(), Ok("desk.example.ts.net"));
        let without_certificates = json!({"Self": {"DNSName": "desk.example.ts.net."}, "CertDomains": null});
        assert!(super::certificate_name(&without_certificates).unwrap_err().contains("HTTPS certificates"));
    }
}
