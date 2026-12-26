//! The server's certificate, issued through Tailscale.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::platform::data_directory;
use crate::tailnet;

/// How often the certificates are looked at again: Tailscale's renewed when it is due, and the UDP side's own
/// made anew (see quic.rs).
pub const RENEWAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

pub fn path() -> PathBuf {
    data_directory().join("certificate.pem")
}

fn key_path() -> PathBuf {
    data_directory().join("key.pem")
}

/// Holds this machine's Tailscale name once the certificate comes from Tailscale.
fn tailscale_marker() -> PathBuf {
    data_directory().join("tailscale")
}

/// The name the Tailscale certificate is for, if that is the certificate in use.
pub fn tailscale_name() -> Option<String> {
    std::fs::read_to_string(tailscale_marker()).ok().map(|name| name.trim().to_string())
}

/// Switches to a certificate issued through Tailscale, which browsers trust without any setup.
pub fn use_tailscale() -> Result<(), String> {
    let name = tailnet::name()?;
    // A first install asks before it has written anything else into the folder.
    std::fs::create_dir_all(data_directory()).map_err(|error| error.to_string())?;
    fetch_tailscale_certificate(&name)?;
    std::fs::write(tailscale_marker(), &name).map_err(|error| error.to_string())
}

/// Asks Tailscale for the certificate. It hands back the one it has unless that is due for renewal, so this is
/// also how the certificate stays current.
fn fetch_tailscale_certificate(name: &str) -> Result<(), String> {
    let output = Command::new("tailscale")
        .args(["cert", "--cert-file"])
        .arg(path())
        .arg("--key-file")
        .arg(key_path())
        .arg(name)
        .output()
        .map_err(|error| format!("cannot run tailscale: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "tailscale could not issue a certificate for {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    keep_owner();
    Ok(())
}

/// What Tailscale writes is its caller's. The host at the login screen is root while it reads the user's
/// certificate, and a renewed one has to stay the user's, whose own host could not read a key that is root's.
fn keep_owner() {
    #[cfg(unix)]
    if let Ok(owner) = data_directory().metadata() {
        use std::os::unix::fs::{MetadataExt, lchown};
        for file in [path(), key_path()] {
            // Never what a link leads to: the folder is the user's, and root's files are not to be had this way.
            let _ = lchown(file, Some(owner.uid()), Some(owner.gid()));
        }
    }
}

/// The TLS library set up with the cryptography used throughout.
pub fn tls_builder() -> rustls::ConfigBuilder<ServerConfig, rustls::WantsVersions> {
    ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
}

/// The server's TLS setup from the certificate's files, renewing Tailscale's when it is due.
pub fn configuration() -> Result<Arc<ServerConfig>, String> {
    if let Some(name) = tailscale_name()
        && let Err(error) = fetch_tailscale_certificate(&name)
    {
        warn!("keeping the current certificate: {error}");
    }
    let unreadable = |error| {
        format!("cannot read the certificate {} or its key ({error}); run: remote-desktop install", path().display())
    };
    let chain = CertificateDer::pem_file_iter(path())
        .map_err(unreadable)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(unreadable)?;
    let key = PrivateKeyDer::from_pem_file(key_path()).map_err(unreadable)?;
    let configuration = tls_builder()
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|error| error.to_string())?;
    Ok(Arc::new(configuration))
}
