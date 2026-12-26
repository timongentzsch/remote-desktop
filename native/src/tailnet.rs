//! What the local Tailscale says: this machine's name and address on the tailnet, and whose a device on it is.

use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;

use serde_json::Value;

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

/// The owner's untagged device. Both Tailscale addresses identify the same node. A peer that is this machine
/// itself (`here`) has its user, which saves a local agent's every call one of the two questions. They are not
/// asked at once: the macOS command then often stalls for a quarter of a second.
pub fn owner_device(peer: IpAddr, here: bool) -> Option<String> {
    let them = tailscale(&["whois", "--json", &peer.to_canonical().to_string()]).ok()?;
    let me = if here {
        them["UserProfile"]["ID"].as_u64()
    } else {
        tailscale(&["status", "--json"]).ok().and_then(|status| status["Self"]["UserID"].as_u64())
    };
    same_user(me, &them).then(|| {
        them["Node"]["StableID"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| peer.to_string())
    })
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
    fn reads_the_tailnet_name() {
        let status = json!({"Self": {"DNSName": "desk.example.ts.net."}, "CertDomains": ["desk.example.ts.net"]});
        assert_eq!(super::certificate_name(&status).as_deref(), Ok("desk.example.ts.net"));
        let without_certificates = json!({"Self": {"DNSName": "desk.example.ts.net."}, "CertDomains": null});
        assert!(super::certificate_name(&without_certificates).unwrap_err().contains("HTTPS certificates"));
    }
}
