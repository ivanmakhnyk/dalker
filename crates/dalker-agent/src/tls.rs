//! Where the agent's TLS certificate comes from: `DALKER_TLS_CERT`/`DALKER_TLS_KEY`, or a
//! self-signed one in a `tls` folder beside the config file (made on first start). An agent that
//! can't write there (GNOME on Wayland runs it as the desktop user) keeps its own in its data
//! folder instead.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::Result;
use dalker_web::tls::{self, CertSource, Identity};

/// Where the certificate is read from, best first.
#[derive(Debug, Clone)]
pub struct Certs {
    /// The host's own files.
    own: Option<(PathBuf, PathBuf)>,
    /// Folders for the self-signed certificate.
    dirs: Vec<PathBuf>,
    names: Vec<String>,
}

impl Certs {
    pub fn new(cert: Option<PathBuf>, key: Option<PathBuf>, config: &Path) -> Self {
        let mut dirs = Vec::new();
        if let Some(parent) = config.parent().filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(parent.join("tls"));
        }
        dirs.extend(user_dir());
        Self::with_dirs(cert.zip(key), dirs)
    }

    /// Reads the certificate from the host's own files or these folders only.
    fn with_dirs(own: Option<(PathBuf, PathBuf)>, dirs: Vec<PathBuf>) -> Self {
        Self {
            own,
            dirs,
            names: names(),
        }
    }

    /// The certificate to serve: the host's own, an existing self-signed one, or a new one in
    /// the first folder it can be written to.
    pub fn load(&self) -> Result<Identity> {
        if let Some((cert, key)) = &self.own {
            return Identity::from_files(cert, key);
        }
        // Every folder that has one, not only the first: an agent running as the desktop user
        // can't read the administrators' key, and must find the one it made before rather
        // than make a new one (and a new browser warning) on every start.
        let existing = self
            .dirs
            .iter()
            .filter(|d| d.join(tls::CERT_FILE).exists() && d.join(tls::KEY_FILE).exists());
        for dir in existing {
            match Identity::from_files(&dir.join(tls::CERT_FILE), &dir.join(tls::KEY_FILE)) {
                Ok(id) => return Ok(id),
                // Not readable by this user: try the next folder.
                Err(e) => tracing::debug!("TLS certificate in {}: {e:#}", dir.display()),
            }
        }
        self.renew()
    }

    /// Makes a new self-signed certificate in the first folder it can be written to.
    pub fn renew(&self) -> Result<Identity> {
        let mut last = None;
        for dir in &self.dirs {
            let source = CertSource::SelfSigned {
                dir: dir.clone(),
                names: self.names.clone(),
            };
            match tls::write_self_signed(dir, &self.names).and_then(|()| Identity::load(&source)) {
                Ok(id) => {
                    tracing::info!(
                        fingerprint = %id.fingerprint,
                        "made a self-signed TLS certificate in {}",
                        dir.display()
                    );
                    return Ok(id);
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no folder for the TLS certificate")))
    }

    pub fn is_own(&self) -> bool {
        self.own.is_some()
    }
}

/// Where a client on this computer reaches a server listening on `addr`: loopback for an
/// unspecified address (`0.0.0.0`, `::`).
pub fn loopback(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// The names the self-signed certificate is made for: this computer's name and loopback.
fn names() -> Vec<String> {
    let host = crate::hostname();
    let mut names = Vec::new();
    let host = host.to_ascii_lowercase();
    let dns = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
    if host != "unknown" && !host.is_empty() && host.chars().all(dns) {
        names.push(host);
    }
    names.extend(["localhost", "127.0.0.1", "::1"].map(str::to_owned));
    names
}

/// The agent's own data folder, for a certificate when the config folder isn't writable.
fn user_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::local_data_dir() {
        return Some(dir.join("tls"));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("dalker").join("tls"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "dalker-agent-tls-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ))
    }

    // The tests leave out the user's data folder: a certificate an agent on this computer
    // already keeps there would be found first.
    #[test]
    fn makes_then_keeps_the_self_signed_certificate() {
        let dir = temp_dir();
        let certs = Certs::with_dirs(None, vec![dir.join("tls")]);
        let first = certs.load().unwrap();
        assert_eq!(first.cert_path, dir.join("tls").join(tls::CERT_FILE));
        assert_eq!(certs.load().unwrap().fingerprint, first.fingerprint);
        let renewed = certs.renew().unwrap();
        assert_ne!(renewed.fingerprint, first.fingerprint);
        // The host's own files win.
        let own = Certs::new(
            Some(dir.join("tls").join(tls::CERT_FILE)),
            Some(dir.join("tls").join(tls::KEY_FILE)),
            Path::new("/nonexistent/dalker.conf"),
        );
        assert!(own.is_own());
        assert_eq!(own.load().unwrap().fingerprint, renewed.fingerprint);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_a_certificate_in_a_later_folder_when_the_first_is_unreadable() {
        let dir = temp_dir();
        let first = dir.join("first");
        let second = dir.join("second");
        Certs::with_dirs(None, vec![second.clone()]).load().unwrap();
        let kept = Certs::with_dirs(None, vec![second.clone()]).load().unwrap();
        // A certificate whose key this user can't use sits in the first folder.
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join(tls::CERT_FILE), b"not a certificate").unwrap();
        std::fs::write(first.join(tls::KEY_FILE), b"not a key").unwrap();
        let certs = Certs::with_dirs(None, vec![first, second]);
        assert_eq!(certs.load().unwrap().fingerprint, kept.fingerprint);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_for_unspecified_addresses() {
        let local = |s: &str| loopback(s.parse().unwrap()).to_string();
        assert_eq!(local("0.0.0.0:8742"), "127.0.0.1:8742");
        assert_eq!(local("[::]:8742"), "[::1]:8742");
        assert_eq!(local("192.168.1.5:8742"), "192.168.1.5:8742");
    }

    #[test]
    fn uses_the_next_folder_when_the_first_cant_be_written() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // A file where the first folder would go.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, b"").unwrap();
        let fallback = dir.join("fallback").join("tls");
        let certs = Certs::with_dirs(None, vec![blocked.join("tls"), fallback.clone()]);
        let first = certs.load().unwrap();
        assert_eq!(first.cert_path, fallback.join(tls::CERT_FILE));
        assert_eq!(certs.load().unwrap().fingerprint, first.fingerprint);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
