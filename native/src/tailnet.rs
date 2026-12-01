//! What the local Tailscale says: this machine's address on the tailnet, and whose a device on it is.

use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;

use serde_json::Value;

/// This machine's address on the tailnet, once Tailscale is up.
pub fn address() -> Option<Ipv4Addr> {
    let output = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// Whether the device at `peer` belongs to the user this machine is logged in to Tailscale as. A tagged device
/// belongs to no user, and an address Tailscale does not know to nobody.
pub fn owner(peer: IpAddr) -> bool {
    let me = tailscale(&["status", "--json"]).and_then(|status| status["Self"]["UserID"].as_u64());
    let them = tailscale(&["whois", "--json", &peer.to_canonical().to_string()]);
    them.is_some_and(|them| same_user(me, &them))
}

fn same_user(me: Option<u64>, them: &Value) -> bool {
    let tagged = them["Node"]["Tags"].as_array().is_some_and(|tags| !tags.is_empty());
    !tagged && me.is_some() && them["UserProfile"]["ID"].as_u64() == me
}

fn tailscale(arguments: &[&str]) -> Option<Value> {
    let output = Command::new("tailscale").args(arguments).output().ok()?;
    output.status.success().then(|| serde_json::from_slice(&output.stdout).ok()).flatten()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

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
}
