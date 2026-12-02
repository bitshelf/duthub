//! Pure state machine and helpers for the Rex / Herdr remote host switcher,
//! credential prompt modal, TOFU host-key verification modal, automatic stale
//! reconnect eligibility, and `DutNode` resource-conflict badges.

use std::path::{Path, PathBuf};

use duthub_core::model::DutsFile;
use duthub_core::node::{ResourceConflict, validate_node_resources};
use duthub_remote::{
    AuthPreference, ConnectionState, HostKeyPolicy, ReconnectBackoff, RemoteConnectOptions,
    RemoteHostEntry, RemoteShell, SecretString, SshAddress, SshCredentials,
};
use zeroize::Zeroizing;

/// Modal dialog owned by the remote connection flow (never stacked with other dialogs).
#[derive(Clone)]
pub enum RemoteModal {
    /// Interactive SSH password or private-key passphrase prompt.
    PasswordPrompt {
        entry: RemoteHostEntry,
        is_passphrase: bool,
        secret: Zeroizing<String>,
        remember: bool,
        error: Option<String>,
    },
    /// First-time unknown host key confirmation (TOFU).
    TofuPrompt {
        entry: RemoteHostEntry,
        credentials: SshCredentials,
        host_id: String,
        algorithm: String,
        fingerprint: String,
    },
    /// Hard-blocked host key mismatch alert (cannot auto-bypass).
    HostKeyMismatch {
        host: String,
        expected: String,
        presented: String,
    },
}

impl std::fmt::Debug for RemoteModal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PasswordPrompt {
                entry,
                is_passphrase,
                secret: _,
                remember,
                error,
            } => f
                .debug_struct("RemoteModal::PasswordPrompt")
                .field("host_id", &entry.id)
                .field("is_passphrase", is_passphrase)
                .field_with("secret", |fmt| fmt.write_str("[REDACTED]"))
                .field("remember", remember)
                .field("error", error)
                .finish(),
            Self::TofuPrompt {
                entry,
                host_id,
                algorithm,
                fingerprint,
                ..
            } => f
                .debug_struct("RemoteModal::TofuPrompt")
                .field("host_id", &entry.id)
                .field("known_hosts_id", host_id)
                .field("algorithm", algorithm)
                .field("fingerprint", fingerprint)
                .finish(),
            Self::HostKeyMismatch {
                host,
                expected,
                presented,
            } => f
                .debug_struct("RemoteModal::HostKeyMismatch")
                .field("host", host)
                .field("expected", expected)
                .field("presented", presented)
                .finish(),
        }
    }
}

/// Editable draft form on the client-local `Remote Hosts` management page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFormDraft {
    pub editing_id: Option<String>,
    pub label: String,
    pub address: String,
    pub auth_kind: AuthKindChoice,
    pub key_path: String,
    pub shell: RemoteShell,
    pub remember_secret: bool,
    pub active_field: HostFormField,
}

/// Auth kind selector for the form UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKindChoice {
    Agent,
    KeyFile,
    Password,
}

/// Focused text field inside the remote-host add/edit form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFormField {
    Label,
    Address,
    KeyPath,
}

impl Default for HostFormDraft {
    fn default() -> Self {
        Self {
            editing_id: None,
            label: String::new(),
            address: String::new(),
            auth_kind: AuthKindChoice::Agent,
            key_path: String::new(),
            shell: RemoteShell::Auto,
            remember_secret: false,
            active_field: HostFormField::Label,
        }
    }
}

impl HostFormDraft {
    /// Populate an editable draft from an existing persisted [`RemoteHostEntry`].
    #[must_use]
    pub fn from_entry(entry: &RemoteHostEntry) -> Self {
        let (auth_kind, key_path) = match &entry.auth {
            AuthPreference::Agent => (AuthKindChoice::Agent, String::new()),
            AuthPreference::KeyFile { path } => (AuthKindChoice::KeyFile, path.clone()),
            AuthPreference::Password => (AuthKindChoice::Password, String::new()),
        };
        Self {
            editing_id: Some(entry.id.clone()),
            label: entry.label.clone(),
            address: entry.address.clone(),
            auth_kind,
            key_path,
            shell: entry.shell,
            remember_secret: entry.remember_secret,
            active_field: HostFormField::Label,
        }
    }

    /// Validate the draft and convert it into a persisted [`RemoteHostEntry`].
    pub fn into_entry(&self) -> Result<RemoteHostEntry, String> {
        let raw = self.address.trim();
        let normalized = if raw.starts_with("ssh://") {
            raw.to_owned()
        } else {
            format!("ssh://{raw}")
        };
        SshAddress::parse(&normalized).map_err(|err| format!("invalid SSH address: {err}"))?;
        let label = if self.label.trim().is_empty() {
            normalized.clone()
        } else {
            self.label.trim().to_owned()
        };
        let auth = match self.auth_kind {
            AuthKindChoice::Agent => AuthPreference::Agent,
            AuthKindChoice::KeyFile => {
                let path = self.key_path.trim();
                if path.is_empty() {
                    return Err("private key path is required for key authentication".to_owned());
                }
                AuthPreference::KeyFile {
                    path: path.to_owned(),
                }
            }
            AuthKindChoice::Password => AuthPreference::Password,
        };
        Ok(RemoteHostEntry {
            id: self.editing_id.clone().unwrap_or_else(|| {
                format!("host-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
            }),
            label,
            address: normalized,
            auth,
            shell: self.shell,
            remote_binary: None,
            remote_workdir: None,
            remember_secret: self.remember_secret,
        })
    }

    /// Cycle through the 4 supported remote shell modes.
    pub fn cycle_shell(&mut self) {
        self.shell = match self.shell {
            RemoteShell::Auto => RemoteShell::Posix,
            RemoteShell::Posix => RemoteShell::Cmd,
            RemoteShell::Cmd => RemoteShell::PowerShell,
            RemoteShell::PowerShell => RemoteShell::Auto,
        };
    }

    /// Cycle through SSH authentication modes (`Agent` -> `KeyFile` -> `Password`).
    pub fn cycle_auth(&mut self) {
        self.auth_kind = match self.auth_kind {
            AuthKindChoice::Agent => AuthKindChoice::KeyFile,
            AuthKindChoice::KeyFile => AuthKindChoice::Password,
            AuthKindChoice::Password => AuthKindChoice::Agent,
        };
    }

    /// Append a typed character or handle backspace on the currently focused form field.
    pub fn apply_key(&mut self, key: &str, key_char: Option<&str>) {
        let target = match self.active_field {
            HostFormField::Label => &mut self.label,
            HostFormField::Address => &mut self.address,
            HostFormField::KeyPath => &mut self.key_path,
        };
        if key == "backspace" {
            target.pop();
        } else if key == "tab" {
            self.active_field = match self.active_field {
                HostFormField::Label => HostFormField::Address,
                HostFormField::Address => HostFormField::KeyPath,
                HostFormField::KeyPath => HostFormField::Label,
            };
        } else if let Some(ch) = key_char
            && !ch.is_empty()
            && !ch.chars().any(char::is_control)
        {
            target.push_str(ch);
        }
    }
}

/// Mask a secret buffer into fixed-width bullet glyphs for UI display.
#[must_use]
pub fn masked_secret(secret: &str) -> String {
    "•".repeat(secret.chars().count())
}

/// Whether automatic background reconnection is permitted for `entry` and `state`.
///
/// Background reconnection MUST NEVER pop up an interactive password modal or
/// retry after a host-key mismatch security block.
#[must_use]
pub fn can_auto_reconnect(
    entry: &RemoteHostEntry,
    state: &ConnectionState,
    has_cached_secret: bool,
) -> bool {
    if !matches!(state, ConnectionState::Stale { .. }) {
        return false;
    }
    match &entry.auth {
        AuthPreference::Agent | AuthPreference::KeyFile { .. } => true,
        AuthPreference::Password => has_cached_secret,
    }
}

/// Build [`RemoteConnectOptions`] for a host entry and resolved [`SshCredentials`].
#[must_use]
pub fn build_connect_options(
    entry: &RemoteHostEntry,
    credentials: SshCredentials,
    known_hosts_dir: &Path,
) -> RemoteConnectOptions {
    let mut opts = RemoteConnectOptions::new(
        entry.address.clone(),
        credentials,
        known_hosts_dir.to_path_buf(),
    );
    opts.shell = entry.shell;
    opts.remote_binary.clone_from(&entry.remote_binary);
    opts.remote_workdir.clone_from(&entry.remote_workdir);
    opts.host_key_policy = HostKeyPolicy::Strict;
    opts.client_name = format!("duthub-desktop/{}", env!("CARGO_PKG_VERSION"));
    opts
}

/// Resolve non-interactive [`SshCredentials`] when possible, or return `None` if
/// an interactive password prompt is required.
#[must_use]
pub fn resolve_non_interactive_credentials(
    entry: &RemoteHostEntry,
    cached_secret: Option<String>,
) -> Option<SshCredentials> {
    match &entry.auth {
        AuthPreference::Agent => Some(SshCredentials::DefaultKeys),
        AuthPreference::KeyFile { path } => Some(SshCredentials::KeyFile {
            path: PathBuf::from(path),
            passphrase: cached_secret.map(SecretString::new),
        }),
        AuthPreference::Password => cached_secret.map(|pw| SshCredentials::Password {
            password: SecretString::new(pw),
        }),
    }
}

/// Compute cross-DUT resource conflicts for the Connection/Console topology banner.
#[must_use]
pub fn compute_node_conflicts(file: &DutsFile) -> Vec<ResourceConflict> {
    validate_node_resources(file)
}

/// Format shell label for badges.
#[must_use]
pub const fn shell_badge(shell: RemoteShell) -> &'static str {
    match shell {
        RemoteShell::Auto => "auto",
        RemoteShell::Posix => "posix",
        RemoteShell::Cmd => "cmd",
        RemoteShell::PowerShell => "pwsh",
    }
}

/// Format auth label for badges.
#[must_use]
pub const fn auth_badge(auth: &AuthPreference) -> &'static str {
    match auth {
        AuthPreference::Agent => "key/agent",
        AuthPreference::KeyFile { .. } => "keyfile",
        AuthPreference::Password => "password",
    }
}

/// Helper for advancing backoff cleanly when scheduling auto-reconnects.
#[must_use]
pub fn next_backoff_ms(backoff: &mut ReconnectBackoff) -> u64 {
    u64::try_from(backoff.next_delay().as_millis()).unwrap_or(30_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_password_host() -> RemoteHostEntry {
        RemoteHostEntry {
            id: "host-1".into(),
            label: "Lab Linux".into(),
            address: "ubuntu@192.168.1.127".into(),
            auth: AuthPreference::Password,
            shell: RemoteShell::Posix,
            remote_binary: None,
            remote_workdir: None,
            remember_secret: false,
        }
    }

    #[test]
    fn password_modal_redacts_debug_and_masks_display() {
        let modal = RemoteModal::PasswordPrompt {
            entry: sample_password_host(),
            is_passphrase: false,
            secret: Zeroizing::new("super-secret-pw".into()),
            remember: false,
            error: None,
        };
        let dbg = format!("{modal:?}");
        assert!(
            !dbg.contains("super-secret-pw"),
            "Debug must never leak SSH password: {dbg}"
        );
        assert_eq!(masked_secret("abc123"), "••••••");
    }

    #[test]
    fn auto_reconnect_never_prompts_without_cached_password_or_on_mismatch() {
        let entry = sample_password_host();
        let stale = ConnectionState::Stale {
            last_error: "broken pipe".into(),
        };
        assert!(!can_auto_reconnect(&entry, &stale, false));
        assert!(can_auto_reconnect(&entry, &stale, true));

        let mismatch = ConnectionState::HostKeyRejected {
            expected: "SHA256:aaa".into(),
            presented: "SHA256:bbb".into(),
        };
        assert!(!can_auto_reconnect(&entry, &mismatch, true));
    }

    #[test]
    fn host_form_draft_validates_ssh_address_and_key_path() {
        let mut draft = HostFormDraft {
            address: "linaro@192.168.1.105:22".into(),
            label: "RK3576 Lab".into(),
            ..Default::default()
        };
        let entry = draft.into_entry().expect("valid agent entry");
        assert_eq!(entry.label, "RK3576 Lab");
        assert_eq!(entry.auth, AuthPreference::Agent);

        draft.auth_kind = AuthKindChoice::KeyFile;
        assert!(draft.into_entry().is_err(), "empty key_path must fail");
        draft.key_path = "/home/user/.ssh/id_ed25519".into();
        assert!(draft.into_entry().is_ok());
    }

    #[test]
    fn computes_dut_node_resource_conflicts() {
        let mut file = duthub_core::store::default_duts();
        let d1: duthub_core::model::DutConfig = serde_json::from_value(serde_json::json!({
            "id": "a", "name": "A",
            "serial": { "host": "local", "port": "/dev/ttyUSB0", "baud": 115_200 }
        }))
        .expect("d1");
        let d2: duthub_core::model::DutConfig = serde_json::from_value(serde_json::json!({
            "id": "b", "name": "B",
            "serial": { "host": "local", "port": "/dev/ttyUSB0", "baud": 115_200 }
        }))
        .expect("d2");
        file.duts = vec![d1, d2];
        let conflicts = compute_node_conflicts(&file);
        assert!(!conflicts.is_empty(), "duplicate serial port must conflict");
    }
}
