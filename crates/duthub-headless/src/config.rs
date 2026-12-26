//! Single-writer configuration store with optimistic concurrency (`base_revision`).
//!
//! `duthubd` loads `settings.json`, `duts.json`, `agents.json`, and
//! `agent-bindings.json` once on startup. Every mutation goes through
//! [`ConfigStore`] so concurrent clients (local GPUI, remote GPUI, TUI, or
//! internal hooks like Heartbeat) serialize cleanly without silent clobbering.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use duthub_core::agent_config::{
    AgentBindingsFile, AgentsFile, load_agent_bindings, load_agents, save_agent_bindings_atomic,
    save_agents_atomic,
};
use duthub_core::keys::SecretStore;
use duthub_core::model::{AlertSettings, DutConfig, DutsFile, SettingsFile};
use duthub_core::node::{ResourceConflict, validate_node_resources};
use duthub_core::store::{
    McpTokenHydrateWarning, hydrate_mcp_tokens_with, load_duts, load_settings, save_duts_atomic,
    save_settings_secured_with,
};
use duthub_core::util::{read_unpoisoned, write_unpoisoned};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Category of persisted configuration managed by [`ConfigStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigKind {
    Settings,
    Duts,
    Agents,
    Bindings,
}

/// Monotonic revision numbers for optimistic concurrency checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigRevisions {
    pub overall: u64,
    pub settings: u64,
    pub duts: u64,
    pub agents: u64,
    pub bindings: u64,
}

/// Immutable snapshot of all daemon-managed configuration files plus revisions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSnapshot {
    pub revisions: ConfigRevisions,
    pub settings: SettingsFile,
    pub duts: DutsFile,
    pub agents: AgentsFile,
    pub bindings: AgentBindingsFile,
    pub conflicts: Vec<ResourceConflict>,
}

/// Errors returned by [`ConfigStore`] mutations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConfigError {
    #[error("configuration conflict on {kind:?}: expected revision {expected}, got {actual}")]
    Conflict {
        kind: ConfigKind,
        expected: u64,
        actual: u64,
    },
    #[error("DUT not found: {0}")]
    NotFound(String),
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("configuration persistence failed: {0}")]
    Io(String),
}

struct Inner {
    revisions: ConfigRevisions,
    settings: SettingsFile,
    duts: DutsFile,
    agents: AgentsFile,
    bindings: AgentBindingsFile,
}

/// Single-writer configuration store owned by [`crate::DaemonCore`].
pub struct ConfigStore {
    config_dir: PathBuf,
    work_dir: PathBuf,
    secrets: Arc<dyn SecretStore>,
    inner: RwLock<Inner>,
    hydrate_warnings: Vec<McpTokenHydrateWarning>,
}

impl std::fmt::Debug for ConfigStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rev = self.revisions();
        f.debug_struct("ConfigStore")
            .field("config_dir", &self.config_dir)
            .field("work_dir", &self.work_dir)
            .field("revisions", &rev)
            .finish_non_exhaustive()
    }
}

impl ConfigStore {
    /// Load all configuration files once at daemon startup.
    pub fn load(
        config_dir: PathBuf,
        work_dir: PathBuf,
        secrets: Arc<dyn SecretStore>,
    ) -> Result<Self, ConfigError> {
        let mut settings =
            load_settings(&config_dir).map_err(|e| ConfigError::Io(e.to_string()))?;
        let hydrate_warnings =
            hydrate_mcp_tokens_with(&config_dir, &mut settings, secrets.as_ref());
        let mut duts = load_duts(&config_dir)
            .map_err(|e| ConfigError::Io(e.to_string()))?
            .unwrap_or_else(duthub_core::store::default_duts);
        // Normalize legacy per-DUT `usb_serial` relay bindings into shared
        // `relayBoards` entries. The migration stays in memory; every later
        // full-file save (upsert/remove/commit) persists the boards.
        duts.migrate_usb_relays();
        let agents = load_agents(&work_dir).map_err(|e| ConfigError::Io(e.to_string()))?;
        let bindings =
            load_agent_bindings(&work_dir).map_err(|e| ConfigError::Io(e.to_string()))?;

        Ok(Self {
            config_dir,
            work_dir,
            secrets,
            inner: RwLock::new(Inner {
                revisions: ConfigRevisions {
                    overall: 1,
                    settings: 1,
                    duts: 1,
                    agents: 1,
                    bindings: 1,
                },
                settings,
                duts,
                agents,
                bindings,
            }),
            hydrate_warnings,
        })
    }

    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    #[must_use]
    pub fn hydrate_warnings(&self) -> &[McpTokenHydrateWarning] {
        &self.hydrate_warnings
    }

    #[must_use]
    pub fn revisions(&self) -> ConfigRevisions {
        read_unpoisoned(&self.inner).revisions
    }

    #[must_use]
    pub fn snapshot(&self) -> ConfigSnapshot {
        let guard = read_unpoisoned(&self.inner);
        let conflicts = validate_node_resources(&guard.duts);
        let mut settings = guard.settings.clone();
        // Never transmit plaintext MCP Bearer tokens in general config snapshots.
        for cred in &mut settings.agent_access.agents {
            cred.token.clear();
        }
        ConfigSnapshot {
            revisions: guard.revisions,
            settings,
            duts: guard.duts.clone(),
            agents: guard.agents.clone(),
            bindings: guard.bindings.clone(),
            conflicts,
        }
    }

    #[must_use]
    pub fn settings(&self) -> SettingsFile {
        read_unpoisoned(&self.inner).settings.clone()
    }

    #[must_use]
    pub fn duts(&self) -> DutsFile {
        read_unpoisoned(&self.inner).duts.clone()
    }

    #[must_use]
    pub fn agents(&self) -> AgentsFile {
        read_unpoisoned(&self.inner).agents.clone()
    }

    #[must_use]
    pub fn bindings(&self) -> AgentBindingsFile {
        read_unpoisoned(&self.inner).bindings.clone()
    }

    /// Commit a full `SettingsFile` after verifying `base_revision` (when provided).
    ///
    /// Credentials submitted with an empty `token` preserve their existing
    /// in-memory / `SecretStore` token so clients reading redacted `config.get`
    /// snapshots do not accidentally wipe live MCP credentials on unrelated saves.
    pub fn commit_settings(
        &self,
        mut settings: SettingsFile,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.settings != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Settings,
                expected,
                actual: guard.revisions.settings,
            });
        }
        for cred in &mut settings.agent_access.agents {
            if cred.token.is_empty()
                && let Some(existing) = guard
                    .settings
                    .agent_access
                    .agents
                    .iter()
                    .find(|item| item.id == cred.id)
                && !existing.token.is_empty()
            {
                cred.token.clone_from(&existing.token);
            }
        }
        save_settings_secured_with(&self.config_dir, &settings, self.secrets.as_ref())
            .map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.settings = settings;
        guard.revisions.settings += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Internal mutation hook for daemon subsystems (e.g., DUT removal MCP cleanup).
    pub fn update_settings_internal<F>(&self, mutate: F) -> Result<ConfigRevisions, ConfigError>
    where
        F: FnOnce(&mut SettingsFile) -> bool,
    {
        let mut guard = write_unpoisoned(&self.inner);
        let mut next = guard.settings.clone();
        if !mutate(&mut next) {
            return Ok(guard.revisions);
        }
        save_settings_secured_with(&self.config_dir, &next, self.secrets.as_ref())
            .map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.settings = next;
        guard.revisions.settings += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Commit a full `DutsFile` after verifying `base_revision` (when provided).
    pub fn commit_duts(
        &self,
        mut duts: DutsFile,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, Vec<ResourceConflict>), ConfigError> {
        duts.migrate_usb_relays();
        duthub_core::domain::validate_domains(&duts)
            .map_err(|err| ConfigError::Invalid(err.to_string()))?;
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: guard.revisions.duts,
            });
        }
        let conflicts = validate_node_resources(&duts);
        save_duts_atomic(&self.config_dir, &duts).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = duts;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok((guard.revisions, conflicts))
    }

    /// Update or insert a single DUT record without clobbering sibling DUTs.
    pub fn upsert_dut(
        &self,
        dut: DutConfig,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, Vec<ResourceConflict>), ConfigError> {
        if dut.id.trim().is_empty() {
            return Err(ConfigError::Invalid("dut.id must not be empty".into()));
        }
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: guard.revisions.duts,
            });
        }
        let mut next = guard.duts.clone();
        if let Some(existing) = next.duts.iter_mut().find(|d| d.id == dut.id) {
            *existing = dut;
        } else {
            next.duts.push(dut);
        }
        duthub_core::domain::validate_domains(&next)
            .map_err(|err| ConfigError::Invalid(err.to_string()))?;
        let conflicts = validate_node_resources(&next);
        save_duts_atomic(&self.config_dir, &next).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = next;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok((guard.revisions, conflicts))
    }

    /// Remove a single DUT record by stable `dut_id`. Saving an empty DUT list is valid.
    pub fn remove_dut(
        &self,
        dut_id: &str,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: guard.revisions.duts,
            });
        }
        let mut next = guard.duts.clone();
        let before = next.duts.len();
        next.duts.retain(|d| d.id != dut_id);
        if next.duts.len() == before {
            return Err(ConfigError::NotFound(dut_id.to_owned()));
        }
        save_duts_atomic(&self.config_dir, &next).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = next;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Update only the `alerts` field of one DUT record.
    pub fn set_dut_alerts(
        &self,
        dut_id: &str,
        alerts: AlertSettings,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: guard.revisions.duts,
            });
        }
        let mut next = guard.duts.clone();
        if !next.duts.iter().any(|d| d.id == dut_id) {
            return Err(ConfigError::NotFound(dut_id.to_owned()));
        }
        next.alerts_by_dut.insert(dut_id.to_owned(), alerts);
        save_duts_atomic(&self.config_dir, &next).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = next;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Return the configured shell-comment marker when MCP command tagging is enabled for `dut_id`.
    #[must_use]
    pub fn agent_command_marker_for_dut(&self, dut_id: &str) -> Option<String> {
        let guard = read_unpoisoned(&self.inner);
        guard
            .duts
            .duts
            .iter()
            .find(|dut| dut.id == dut_id && dut.serial.highlight_agent_commands)
            .map(|_| {
                guard
                    .settings
                    .serial
                    .effective_agent_command_marker()
                    .to_owned()
            })
    }

    /// Internal mutation hook for daemon subsystems (e.g., Heartbeat config save).
    pub fn update_duts_internal<F>(&self, mutate: F) -> Result<ConfigRevisions, ConfigError>
    where
        F: FnOnce(&mut DutsFile) -> bool,
    {
        let mut guard = write_unpoisoned(&self.inner);
        let mut next = guard.duts.clone();
        if !mutate(&mut next) {
            return Ok(guard.revisions);
        }
        save_duts_atomic(&self.config_dir, &next).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = next;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Optimistic-concurrency mutation hook for domain and topology operations.
    pub fn update_duts_with_revision<F>(
        &self,
        base_revision: Option<u64>,
        mutate: F,
    ) -> Result<ConfigRevisions, ConfigError>
    where
        F: FnOnce(&mut DutsFile) -> Result<(), ConfigError>,
    {
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: guard.revisions.duts,
            });
        }
        let mut next = guard.duts.clone();
        mutate(&mut next)?;
        duthub_core::domain::validate_domains(&next)
            .map_err(|err| ConfigError::Invalid(err.to_string()))?;
        save_duts_atomic(&self.config_dir, &next).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.duts = next;
        guard.revisions.duts += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Commit `agents.json` after verifying `base_revision`.
    pub fn commit_agents(
        &self,
        agents: AgentsFile,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.agents != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Agents,
                expected,
                actual: guard.revisions.agents,
            });
        }
        save_agents_atomic(&self.work_dir, &agents).map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.agents = agents;
        guard.revisions.agents += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Commit `agent-bindings.json` after verifying `base_revision`.
    pub fn commit_bindings(
        &self,
        bindings: AgentBindingsFile,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let isolated = duthub_core::domain::ISOLATED_DOMAIN_ID;
        if bindings.bindings.keys().any(|k| k.trim() == isolated)
            || bindings.is_domain_enabled(isolated)
        {
            return Err(ConfigError::Invalid(
                "built-in isolated domain does not support hosted Agent bindings".to_owned(),
            ));
        }
        let mut guard = write_unpoisoned(&self.inner);
        if let Some(expected) = base_revision
            && guard.revisions.bindings != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Bindings,
                expected,
                actual: guard.revisions.bindings,
            });
        }
        save_agent_bindings_atomic(&self.work_dir, &bindings)
            .map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.bindings = bindings;
        guard.revisions.bindings += 1;
        guard.revisions.overall += 1;
        Ok(guard.revisions)
    }

    /// Remove any per-domain agent binding entry (best-effort cleanup on domain deletion).
    pub fn remove_domain_binding(&self, domain_id: &str) -> Result<(), ConfigError> {
        let mut guard = write_unpoisoned(&self.inner);
        let mut next = guard.bindings.clone();
        if !next.remove_domain(domain_id) {
            return Ok(());
        }
        save_agent_bindings_atomic(&self.work_dir, &next)
            .map_err(|e| ConfigError::Io(e.to_string()))?;
        guard.bindings = next;
        guard.revisions.bindings += 1;
        guard.revisions.overall += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_core::keys::MemorySecretStore;

    #[test]
    fn optimistic_concurrency_rejects_stale_revision() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("data");
        std::fs::create_dir_all(&work).expect("mkdir");
        let secrets = Arc::new(MemorySecretStore::default());
        let store = ConfigStore::load(dir.path().to_path_buf(), work, secrets).expect("load");

        let rev1 = store.revisions();
        let next_settings = store.settings();
        let rev2 = store
            .commit_settings(next_settings.clone(), Some(rev1.settings))
            .expect("first commit succeeds");
        assert_eq!(rev2.settings, rev1.settings + 1);

        let err = store
            .commit_settings(next_settings, Some(rev1.settings))
            .expect_err("stale revision must conflict");
        assert!(matches!(err, ConfigError::Conflict { .. }));
    }

    #[test]
    fn remove_last_dut_persists_empty_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("data");
        std::fs::create_dir_all(&work).expect("mkdir");
        let secrets = Arc::new(MemorySecretStore::default());
        let store = ConfigStore::load(dir.path().to_path_buf(), work, secrets).expect("load");

        let mut duts = store.duts();
        duts.duts.truncate(1);
        if duts.duts.is_empty() {
            return;
        }
        let only_id = duts.duts[0].id.clone();
        store.commit_duts(duts, None).expect("save single dut");
        store.remove_dut(&only_id, None).expect("remove last dut");
        assert_eq!(store.duts().duts.len(), 0);
    }

    #[test]
    fn load_migrates_legacy_usb_serial_relays_and_persists_them_on_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("data");
        std::fs::create_dir_all(&work).expect("mkdir");
        std::fs::write(
            dir.path().join("duts.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-a",
                    "name": "Legacy",
                    "serial": {"host": "local", "port": "COM8"},
                    "relay": {
                        "mode": "usb_serial",
                        "host": "local",
                        "node": "COM25",
                        "driver": "ch340",
                        "channels": {"reset": 1}
                    }
                }]
            }))
            .expect("serialize"),
        )
        .expect("write duts");

        let secrets = Arc::new(MemorySecretStore::default());
        let store = ConfigStore::load(dir.path().to_path_buf(), work, secrets).expect("load");
        let duts = store.duts();
        let [board] = duts.relay_boards.as_slice() else {
            panic!("legacy relay was not migrated: {:?}", duts.relay_boards);
        };
        let duthub_core::model::RelayConfig::UsbBoard { board_id, channels } = &duts.duts[0].relay
        else {
            panic!("legacy DUT was not migrated");
        };
        assert_eq!(board_id, &board.id);
        assert_eq!(channels.reset, Some(1));
        let board_id = board.id.clone();

        // Any single-DUT save writes the whole file, so the generated shared
        // board must survive a daemon restart.
        let mut saved = duts.duts[0].clone();
        saved.name = "Renamed".to_owned();
        store.upsert_dut(saved, None).expect("upsert");

        let reloaded = duthub_core::store::load_duts(dir.path())
            .expect("reload")
            .expect("duts.json");
        assert_eq!(reloaded.relay_boards.len(), 1);
        assert_eq!(reloaded.relay_boards[0].id, board_id);
        assert!(matches!(
            reloaded.duts[0].relay,
            duthub_core::model::RelayConfig::UsbBoard { .. }
        ));
    }

    /// UT for `ConfigStore::agent_command_marker_for_dut` defaults, custom markers, and toggle persistence.
    /// # Brief
    /// 1. Load a legacy DUT without `highlightAgentCommands` and expect `Some("# [agent]")`.
    /// 2. Customize `settings.serial.agent_command_marker` to `# [bot]` and verify the lookup follows it.
    /// 3. Set `dut.serial.highlight_agent_commands = false` via `update_duts_internal` and expect `None`.
    #[test]
    fn ut_agent_command_marker_follows_settings_and_per_dut_toggle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work = dir.path().join("data");
        std::fs::create_dir_all(&work).expect("mkdir");
        std::fs::write(
            dir.path().join("duts.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-tag",
                    "name": "Tag DUT",
                    "serial": {"host": "local", "port": "COM8"}
                }]
            }))
            .expect("serialize"),
        )
        .expect("write duts");

        let secrets = Arc::new(MemorySecretStore::default());
        let store = ConfigStore::load(dir.path().to_path_buf(), work, secrets).expect("load");
        assert_eq!(
            store.agent_command_marker_for_dut("dut-tag").as_deref(),
            Some("# [agent]")
        );
        assert_eq!(store.agent_command_marker_for_dut("missing"), None);

        store
            .update_settings_internal(|settings| {
                settings.serial.agent_command_marker = Some("# [bot]".into());
                true
            })
            .expect("update marker");
        assert_eq!(
            store.agent_command_marker_for_dut("dut-tag").as_deref(),
            Some("# [bot]")
        );

        store
            .update_duts_internal(|file| {
                file.duts[0].serial.highlight_agent_commands = false;
                true
            })
            .expect("disable dut tag");
        assert_eq!(store.agent_command_marker_for_dut("dut-tag"), None);
    }
}
