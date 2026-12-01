//! Credential storage abstraction and secret-export safety helpers.
//!
//! `duthub-core` stays free of OS credential store dependencies. Platform
//! backends (`KeyringStore` on Windows, permission-checked `FileStore` on
//! Linux) implement [`SecretStore`] in `duthub-platform` and are injected by
//! composition roots (`duthubd`, `desktop`, `duthub-tui`).
//!
//! Key layout under service `duthub`:
//! - Model API keys: `model/<model_id>`
//! - Per-DUT A2A tokens: `a2a/<dut_id>`
//! - MCP Bearer tokens: `mcp/<cred_id>`
//! - Client-owned remote SSH secrets: `remote/<host_id>/{password,passphrase}`
//! - Exports, logs, and Agent Cards must never contain raw secrets
//!   ([`export_contains_secret`]).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, LazyLock, RwLock};

use crate::util::{read_unpoisoned, write_unpoisoned};
use crate::{DeviceError, DeviceResult};

/// Service name used by OS credential stores.
pub const SERVICE_NAME: &str = "duthub";

/// Platform-agnostic secret storage port implemented in `duthub-platform`.
pub trait SecretStore: Send + Sync + fmt::Debug {
    /// Read a raw secret entry under [`SERVICE_NAME`]; returns `Ok(None)` when absent.
    fn get_raw_entry(&self, entry: &str) -> Result<Option<String>, String>;

    /// Store or overwrite a raw secret entry under [`SERVICE_NAME`].
    fn set_raw_entry(&self, entry: &str, secret: &str) -> Result<(), String>;

    /// Delete a raw secret entry under [`SERVICE_NAME`] (idempotent).
    fn delete_raw_entry(&self, entry: &str) -> Result<(), String>;
}

/// Fail-closed default store used before a composition root installs a real backend.
#[derive(Debug, Default)]
pub struct NullSecretStore;

impl SecretStore for NullSecretStore {
    fn get_raw_entry(&self, entry: &str) -> Result<Option<String>, String> {
        Err(format!(
            "secret store is not initialized (attempted to read '{entry}')"
        ))
    }

    fn set_raw_entry(&self, entry: &str, _secret: &str) -> Result<(), String> {
        Err(format!(
            "secret store is not initialized (attempted to write '{entry}')"
        ))
    }

    fn delete_raw_entry(&self, entry: &str) -> Result<(), String> {
        Err(format!(
            "secret store is not initialized (attempted to delete '{entry}')"
        ))
    }
}

/// Thread-safe in-memory [`SecretStore`] for unit and integration tests.
///
/// The `Debug` implementation intentionally omits stored values.
#[derive(Default)]
pub struct MemorySecretStore {
    entries: RwLock<BTreeMap<String, String>>,
}

impl fmt::Debug for MemorySecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = read_unpoisoned(&self.entries).len();
        f.debug_struct("MemorySecretStore")
            .field("entry_count", &count)
            .finish()
    }
}

impl MemorySecretStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn get_raw_entry(&self, entry: &str) -> Result<Option<String>, String> {
        Ok(read_unpoisoned(&self.entries).get(entry).cloned())
    }

    fn set_raw_entry(&self, entry: &str, secret: &str) -> Result<(), String> {
        write_unpoisoned(&self.entries).insert(entry.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete_raw_entry(&self, entry: &str) -> Result<(), String> {
        write_unpoisoned(&self.entries).remove(entry);
        Ok(())
    }
}

static DEFAULT_STORE: LazyLock<RwLock<Arc<dyn SecretStore>>> =
    LazyLock::new(|| RwLock::new(Arc::new(NullSecretStore)));

/// Install the process-wide default [`SecretStore`] backend.
///
/// Composition roots (`duthubd`, `desktop`, `duthub-tui`) call this once during
/// startup. Prefer passing `&dyn SecretStore` directly via the `*_with` APIs in
/// new code and tests.
pub fn install_default_secret_store(store: Arc<dyn SecretStore>) {
    *write_unpoisoned(&DEFAULT_STORE) = store;
}

/// Return a handle to the currently installed process-wide [`SecretStore`].
#[must_use]
pub fn default_secret_store() -> Arc<dyn SecretStore> {
    Arc::clone(&read_unpoisoned(&DEFAULT_STORE))
}

pub(crate) fn get_raw_entry(entry: &str) -> Result<Option<String>, String> {
    default_secret_store().get_raw_entry(entry)
}

pub(crate) fn set_raw_entry(entry: &str, secret: &str) -> Result<(), String> {
    default_secret_store().set_raw_entry(entry, secret)
}

pub(crate) fn delete_raw_entry(entry: &str) -> Result<(), String> {
    default_secret_store().delete_raw_entry(entry)
}

fn scoped_key(namespace: &str, id: &str, label: &str) -> DeviceResult<String> {
    if id.trim().is_empty() {
        return Err(DeviceError::Invalid(format!("{label} ID is empty")));
    }
    Ok(format!("{namespace}/{id}"))
}

/// Store or overwrite a secret under `<namespace>/<id>` using `store`.
pub fn set_secret_with(
    store: &dyn SecretStore,
    namespace: &str,
    id: &str,
    label: &str,
    secret: &str,
) -> DeviceResult<()> {
    let key = scoped_key(namespace, id, label)?;
    store
        .set_raw_entry(&key, secret)
        .map_err(|e| DeviceError::Invalid(format!("failed to store {label} secret: {e}")))
}

/// Read a secret under `<namespace>/<id>` using `store`; missing entry yields `Ok(None)`.
pub fn get_secret_with(
    store: &dyn SecretStore,
    namespace: &str,
    id: &str,
    label: &str,
) -> DeviceResult<Option<String>> {
    let key = scoped_key(namespace, id, label)?;
    store
        .get_raw_entry(&key)
        .map_err(|e| DeviceError::Invalid(format!("failed to read {label} secret: {e}")))
}

/// Delete a secret under `<namespace>/<id>` using `store` (idempotent).
pub fn delete_secret_with(
    store: &dyn SecretStore,
    namespace: &str,
    id: &str,
    label: &str,
) -> DeviceResult<()> {
    let key = scoped_key(namespace, id, label)?;
    store
        .delete_raw_entry(&key)
        .map_err(|e| DeviceError::Invalid(format!("failed to delete {label} secret: {e}")))
}

/// Store or overwrite a secret under `duthub/<namespace>/<id>`.
pub fn set_secret(namespace: &str, id: &str, label: &str, secret: &str) -> DeviceResult<()> {
    let store = default_secret_store();
    set_secret_with(store.as_ref(), namespace, id, label, secret)
}

/// Read a secret under `duthub/<namespace>/<id>`; missing entry yields `Ok(None)`.
pub fn get_secret(namespace: &str, id: &str, label: &str) -> DeviceResult<Option<String>> {
    let store = default_secret_store();
    get_secret_with(store.as_ref(), namespace, id, label)
}

/// Delete a secret under `duthub/<namespace>/<id>` (idempotent).
pub fn delete_secret(namespace: &str, id: &str, label: &str) -> DeviceResult<()> {
    let store = default_secret_store();
    delete_secret_with(store.as_ref(), namespace, id, label)
}

/// Store or overwrite a model API key (`model/<model_id>`).
pub fn set_key(model_id: &str, api_key: &str) -> DeviceResult<()> {
    set_secret("model", model_id, "model", api_key)
}

/// Read a model API key (`model/<model_id>`); missing -> `Ok(None)`.
pub fn get_key(model_id: &str) -> DeviceResult<Option<String>> {
    get_secret("model", model_id, "model")
}

/// Delete a model API key (idempotent).
pub fn delete_key(model_id: &str) -> DeviceResult<()> {
    delete_secret("model", model_id, "model")
}

/// Store or overwrite a per-DUT A2A token (`a2a/<dut_id>`) using `store`.
pub fn set_a2a_token_with(store: &dyn SecretStore, dut_id: &str, token: &str) -> DeviceResult<()> {
    set_secret_with(store, "a2a", dut_id, "A2A", token)
}

/// Read a per-DUT A2A token (`a2a/<dut_id>`) using `store`.
pub fn get_a2a_token_with(store: &dyn SecretStore, dut_id: &str) -> DeviceResult<Option<String>> {
    get_secret_with(store, "a2a", dut_id, "A2A")
}

/// Delete a per-DUT A2A token (`a2a/<dut_id>`) using `store`.
pub fn delete_a2a_token_with(store: &dyn SecretStore, dut_id: &str) -> DeviceResult<()> {
    delete_secret_with(store, "a2a", dut_id, "A2A")
}

/// Store or overwrite a per-DUT A2A token (`a2a/<dut_id>`).
pub fn set_a2a_token(dut_id: &str, token: &str) -> DeviceResult<()> {
    set_secret("a2a", dut_id, "A2A", token)
}

/// Read a per-DUT A2A token (`a2a/<dut_id>`); missing -> `Ok(None)`.
pub fn get_a2a_token(dut_id: &str) -> DeviceResult<Option<String>> {
    get_secret("a2a", dut_id, "A2A")
}

/// Delete a per-DUT A2A token (idempotent).
pub fn delete_a2a_token(dut_id: &str) -> DeviceResult<()> {
    delete_secret("a2a", dut_id, "A2A")
}

/// Store or overwrite an MCP Bearer token (`mcp/<credential_id>`) using `store`.
pub fn set_mcp_token_with(
    store: &dyn SecretStore,
    credential_id: &str,
    token: &str,
) -> DeviceResult<()> {
    set_secret_with(store, "mcp", credential_id, "MCP", token)
}

/// Read an MCP Bearer token (`mcp/<credential_id>`) using `store`.
pub fn get_mcp_token_with(
    store: &dyn SecretStore,
    credential_id: &str,
) -> DeviceResult<Option<String>> {
    get_secret_with(store, "mcp", credential_id, "MCP")
}

/// Delete an MCP Bearer token (`mcp/<credential_id>`) using `store`.
pub fn delete_mcp_token_with(store: &dyn SecretStore, credential_id: &str) -> DeviceResult<()> {
    delete_secret_with(store, "mcp", credential_id, "MCP")
}

/// Store or overwrite an MCP Bearer token (`mcp/<credential_id>`).
pub fn set_mcp_token(credential_id: &str, token: &str) -> DeviceResult<()> {
    set_secret("mcp", credential_id, "MCP", token)
}

/// Read an MCP Bearer token (`mcp/<credential_id>`); missing -> `Ok(None)`.
pub fn get_mcp_token(credential_id: &str) -> DeviceResult<Option<String>> {
    get_secret("mcp", credential_id, "MCP")
}

/// Delete an MCP Bearer token (idempotent).
pub fn delete_mcp_token(credential_id: &str) -> DeviceResult<()> {
    delete_secret("mcp", credential_id, "MCP")
}

/// Fail-closed export scanner: returns true if any JSON key or long string value
/// looks like a secret/token.
#[must_use]
pub fn export_contains_secret(json: &serde_json::Value) -> bool {
    const SUSPICIOUS: &[&str] = &["apikey", "api_key", "secret", "password", "token"];
    match json {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let k_lower = k.to_ascii_lowercase();
                if SUSPICIOUS.iter().any(|s| k_lower.contains(s)) {
                    return true;
                }
                if let serde_json::Value::String(vs) = v
                    && vs.len() > 8
                {
                    let v_lower = vs.to_ascii_lowercase();
                    if SUSPICIOUS.iter().any(|s| v_lower.contains(s)) {
                        return true;
                    }
                }
                if export_contains_secret(v) {
                    return true;
                }
            }
            false
        }
        serde_json::Value::Array(items) => items.iter().any(export_contains_secret),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_scanner_flags_keys() {
        let clean = serde_json::json!({
            "provider": "openai",
            "model": "gpt-4o-mini",
            "baseUrl": "https://api.openai.com/v1"
        });
        assert!(!export_contains_secret(&clean));

        let with_key = serde_json::json!({ "apiKey": "sk-1234567890" });
        assert!(export_contains_secret(&with_key));

        let with_token = serde_json::json!({ "models": [ { "token": "abcdefgh1234" } ] });
        assert!(export_contains_secret(&with_token));
    }

    #[test]
    fn empty_model_id_rejected() {
        let store = MemorySecretStore::new();
        assert!(set_secret_with(&store, "model", "", "model", "x").is_err());
        assert!(get_secret_with(&store, "model", "  ", "model").is_err());
    }

    #[test]
    fn memory_secret_store_roundtrip_and_sanitized_debug() {
        let store = MemorySecretStore::new();
        set_mcp_token_with(&store, "cred-1", "dth-super-secret").unwrap();
        assert_eq!(
            get_mcp_token_with(&store, "cred-1").unwrap().as_deref(),
            Some("dth-super-secret")
        );
        let debug_text = format!("{store:?}");
        assert!(
            !debug_text.contains("dth-super-secret"),
            "Debug output must not leak stored secrets: {debug_text}"
        );
        delete_mcp_token_with(&store, "cred-1").unwrap();
        assert_eq!(get_mcp_token_with(&store, "cred-1").unwrap(), None);
    }

    #[test]
    fn null_secret_store_fails_closed() {
        let store = NullSecretStore;
        assert!(store.get_raw_entry("mcp/a").is_err());
        assert!(store.set_raw_entry("mcp/a", "x").is_err());
        assert!(store.delete_raw_entry("mcp/a").is_err());
    }
}
