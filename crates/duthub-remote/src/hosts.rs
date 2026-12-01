//! Client-local remote host registry persisted at `<config>/.duthub/hosts.json`.
//!
//! Passwords and private-key passphrases are NEVER written to `hosts.json`.
//! When `remember_secret` is enabled, the client stores them in its local
//! [`duthub_core::SecretStore`] under `remote/<host_id>/{password,passphrase}`.

use std::path::{Path, PathBuf};

use duthub_core::keys::{SecretStore, delete_secret_with, get_secret_with, set_secret_with};
use serde::{Deserialize, Serialize};

/// Schema version for `hosts.json`.
pub const HOSTS_SCHEMA_VERSION: u32 = 1;

/// Shell syntax used when invoking `duthubd bridge` over SSH `exec`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteShell {
    /// Probe the remote shell with `echo %COMSPEC% $PSVersionTable.PSVersion` once.
    #[default]
    Auto,
    /// POSIX `sh` / `bash` / `zsh` (Linux, macOS, BSD).
    Posix,
    /// Windows OpenSSH default `cmd.exe`.
    Cmd,
    /// Windows OpenSSH `pwsh.exe` / `powershell.exe`.
    PowerShell,
}

/// Configured SSH authentication strategy for a saved remote host.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthPreference {
    /// Try SSH agent (`SSH_AUTH_SOCK` / Windows OpenSSH agent) then default `~/.ssh/id_*`.
    #[default]
    Agent,
    /// Authenticate with an explicit private key file (optional passphrase in `SecretStore` or prompt).
    KeyFile { path: String },
    /// Authenticate with SSH password (in `SecretStore` when `remember_secret` is true, or prompt).
    Password,
}

/// One saved remote server entry in the client's `hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostEntry {
    pub id: String,
    pub label: String,
    pub address: String,
    #[serde(default)]
    pub auth: AuthPreference,
    #[serde(default)]
    pub shell: RemoteShell,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_binary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_workdir: Option<String>,
    #[serde(default)]
    pub remember_secret: bool,
}

/// Root document of `<config>/.duthub/hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostsFile {
    pub version: u32,
    #[serde(default)]
    pub hosts: Vec<RemoteHostEntry>,
}

impl Default for HostsFile {
    fn default() -> Self {
        Self {
            version: HOSTS_SCHEMA_VERSION,
            hosts: Vec::new(),
        }
    }
}

/// Path to `<config_dir>/hosts.json`.
#[must_use]
pub fn hosts_path(config_dir: &Path) -> PathBuf {
    config_dir.join("hosts.json")
}

/// Load `<config_dir>/hosts.json`; returns an empty [`HostsFile`] when absent.
pub fn load_hosts(config_dir: &Path) -> Result<HostsFile, String> {
    let path = hosts_path(config_dir);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|err| format!("failed to parse {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(HostsFile::default()),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

/// Atomically persist `<config_dir>/hosts.json`.
pub fn save_hosts(config_dir: &Path, file: &HostsFile) -> Result<(), String> {
    let path = hosts_path(config_dir);
    duthub_core::store::save_json_atomic(&path, file)
        .map_err(|err| format!("failed to save {}: {err}", path.display()))
}

/// Secret namespace key for a saved remote SSH password (`remote/<host_id>/password`).
#[must_use]
pub fn password_secret_id(host_id: &str) -> String {
    format!("{host_id}/password")
}

/// Secret namespace key for a saved private-key passphrase (`remote/<host_id>/passphrase`).
#[must_use]
pub fn passphrase_secret_id(host_id: &str) -> String {
    format!("{host_id}/passphrase")
}

/// Save a remembered remote SSH password into the client-local [`SecretStore`].
pub fn save_host_password(
    store: &dyn SecretStore,
    host_id: &str,
    password: &str,
) -> Result<(), String> {
    set_secret_with(
        store,
        "remote",
        &password_secret_id(host_id),
        "remote ssh password",
        password,
    )
    .map_err(|err| err.to_string())
}

/// Read a remembered remote SSH password from the client-local [`SecretStore`].
pub fn load_host_password(
    store: &dyn SecretStore,
    host_id: &str,
) -> Result<Option<String>, String> {
    get_secret_with(
        store,
        "remote",
        &password_secret_id(host_id),
        "remote ssh password",
    )
    .map_err(|err| err.to_string())
}

/// Delete both remembered SSH password and passphrase entries for `host_id`.
pub fn delete_host_secrets(store: &dyn SecretStore, host_id: &str) {
    let _ = delete_secret_with(
        store,
        "remote",
        &password_secret_id(host_id),
        "remote ssh password",
    );
    let _ = delete_secret_with(
        store,
        "remote",
        &passphrase_secret_id(host_id),
        "remote ssh passphrase",
    );
}
