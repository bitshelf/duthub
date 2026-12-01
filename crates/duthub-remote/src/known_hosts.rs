//! TOFU (`Trust On First Use`) SSH host-key store persisted at
//! `<config>/.duthub/known_hosts`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use sha2::{Digest, Sha256};

/// Result of checking a presented server host key against [`KnownHostsStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyCheck {
    /// Host key matches the recorded fingerprint.
    Matched,
    /// First time connecting to `host_id`.
    Unknown {
        host_id: String,
        algorithm: String,
        fingerprint: String,
    },
    /// Server presented a DIFFERENT key than recorded — potential MITM; fail closed.
    Mismatch {
        host_id: String,
        expected: String,
        presented: String,
    },
}

/// Callback deciding whether to trust an unknown `(host_id, algorithm, fingerprint)`.
pub type HostKeyPromptFn = std::sync::Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>;

/// Policy controlling how [`HostKeyCheck::Unknown`] is handled.
///
/// [`HostKeyCheck::Mismatch`] is ALWAYS rejected regardless of policy.
#[derive(Clone)]
pub enum HostKeyPolicy {
    /// Reject any host not already recorded in `known_hosts`.
    Strict,
    /// Automatically record first-seen host keys (standard TOFU for CLI/tests).
    TrustOnFirstUse,
    /// Ask the caller/UI whether to trust an unknown host key.
    Prompt(HostKeyPromptFn),
}

impl std::fmt::Debug for HostKeyPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Strict => f.write_str("HostKeyPolicy::Strict"),
            Self::TrustOnFirstUse => f.write_str("HostKeyPolicy::TrustOnFirstUse"),
            Self::Prompt(_) => f.write_str("HostKeyPolicy::Prompt(<callback>)"),
        }
    }
}

/// Compute an OpenSSH-style `SHA256:<base64-no-pad>` fingerprint from raw key bytes.
#[must_use]
pub fn sha256_fingerprint(public_key_bytes: &[u8]) -> String {
    let digest = Sha256::digest(public_key_bytes);
    let encoded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest);
    format!("SHA256:{encoded}")
}

/// File-backed `known_hosts` registry scoped to a client config directory.
#[derive(Debug, Clone)]
pub struct KnownHostsStore {
    path: PathBuf,
    entries: BTreeMap<String, (String, String)>,
}

impl KnownHostsStore {
    /// Load `<config_dir>/known_hosts` (missing file starts empty).
    pub fn load(config_dir: &Path) -> Result<Self, String> {
        let path = config_dir.join("known_hosts");
        let mut entries = BTreeMap::new();
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    let mut parts = trimmed.split_whitespace();
                    if let (Some(host), Some(algo), Some(fp)) =
                        (parts.next(), parts.next(), parts.next())
                    {
                        entries.insert(host.to_ascii_lowercase(), (algo.to_owned(), fp.to_owned()));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
        }
        Ok(Self { path, entries })
    }

    /// Check a presented key fingerprint without mutating the store.
    #[must_use]
    pub fn check(&self, host_id: &str, algorithm: &str, fingerprint: &str) -> HostKeyCheck {
        let key = host_id.to_ascii_lowercase();
        match self.entries.get(&key) {
            Some((_, expected)) if expected == fingerprint => HostKeyCheck::Matched,
            Some((_, expected)) => HostKeyCheck::Mismatch {
                host_id: key,
                expected: expected.clone(),
                presented: fingerprint.to_owned(),
            },
            None => HostKeyCheck::Unknown {
                host_id: key,
                algorithm: algorithm.to_owned(),
                fingerprint: fingerprint.to_owned(),
            },
        }
    }

    /// Record and persist a newly trusted host key.
    pub fn trust(
        &mut self,
        host_id: &str,
        algorithm: &str,
        fingerprint: &str,
    ) -> Result<(), String> {
        self.entries.insert(
            host_id.to_ascii_lowercase(),
            (algorithm.to_owned(), fingerprint.to_owned()),
        );
        self.save()
    }

    /// Remove a recorded host key (e.g. after intentional server reinstall).
    pub fn remove(&mut self, host_id: &str) -> Result<bool, String> {
        let existed = self.entries.remove(&host_id.to_ascii_lowercase()).is_some();
        if existed {
            self.save()?;
        }
        Ok(existed)
    }

    fn save(&self) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
        }
        let mut out = String::from("# duthub known_hosts (TOFU SHA256 fingerprints)\n");
        for (host, (algo, fp)) in &self.entries {
            use std::fmt::Write as _;
            let _ = writeln!(&mut out, "{host} {algo} {fp}");
        }
        std::fs::write(&self.path, out)
            .map_err(|err| format!("failed to write {}: {err}", self.path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}
