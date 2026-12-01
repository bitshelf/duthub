//! Ordered DUT removal and persistent pending-cleanup retry journal.
//!
//! Removal runs in a strict fail-safe order:
//! strip MCP listener -> persist DUT removal -> stop & join runtime actors ->
//! delete A2A secret -> delete per-DUT agent directory.
//! Failures in the final best-effort steps are recorded in
//! `<work_dir>/agent/pending-cleanup.json` and retried on subsequent daemon startups.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use duthub_core::keys::SecretStore;

/// One executed cleanup step, recorded in execution order inside [`RemoveOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupStep {
    StripMcp,
    PersistRemoval,
    StopAndJoin,
    DeleteA2aToken,
    DeleteAgentDir,
    /// Agent registry deletion: secret env entries under `acp/<id>/env/<KEY>`
    /// that failed to delete.
    DeleteAgentEnvKeys,
}

impl CleanupStep {
    /// Stable persisted key inside `pending-cleanup.json`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::StripMcp => "strip_mcp",
            Self::PersistRemoval => "persist_removal",
            Self::StopAndJoin => "stop_and_join",
            Self::DeleteA2aToken => "delete_a2a_token",
            Self::DeleteAgentDir => "delete_agent_dir",
            Self::DeleteAgentEnvKeys => "delete_agent_env_keys",
        }
    }
}

/// Result of [`run_remove_dut`]: steps executed and any best-effort warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    pub dut_id: String,
    pub steps: Vec<CleanupStep>,
    pub warnings: Vec<String>,
    pub complete: bool,
}

/// Executor seams for [`run_remove_dut`].
pub trait DutCleanupOps {
    fn strip_mcp(&mut self, dut_id: &str) -> bool;
    fn persist_removal(&mut self, dut_id: &str) -> Result<(), String>;
    fn stop_and_join(&mut self, dut_id: &str);
    fn delete_a2a_token(&mut self, dut_id: &str) -> Result<(), String>;
    fn delete_agent_dir(&mut self, dut_id: &str) -> Result<(), String>;
    fn record_pending_cleanup(&mut self, dut_id: &str, step: CleanupStep, reason: &str);
}

/// Run DUT removal in the strict order:
/// strip MCP -> persist removal -> stop & join -> delete A2A token -> delete agent dir.
pub fn run_remove_dut(ops: &mut dyn DutCleanupOps, dut_id: &str) -> Result<RemoveOutcome, String> {
    let mut outcome = RemoveOutcome {
        dut_id: dut_id.to_owned(),
        steps: Vec::new(),
        warnings: Vec::new(),
        complete: true,
    };
    if !ops.strip_mcp(dut_id) {
        return Err("failed to strip DUT MCP endpoint; removal aborted".into());
    }
    outcome.steps.push(CleanupStep::StripMcp);
    ops.persist_removal(dut_id).map_err(|error| {
        format!("failed to persist DUT removal; aborted before stopping actors: {error}")
    })?;
    outcome.steps.push(CleanupStep::PersistRemoval);
    ops.stop_and_join(dut_id);
    outcome.steps.push(CleanupStep::StopAndJoin);
    if let Err(error) = ops.delete_a2a_token(dut_id) {
        outcome.complete = false;
        outcome
            .warnings
            .push(format!("failed to delete A2A token: {error}"));
        ops.record_pending_cleanup(dut_id, CleanupStep::DeleteA2aToken, &error);
    }
    outcome.steps.push(CleanupStep::DeleteA2aToken);
    if let Err(error) = ops.delete_agent_dir(dut_id) {
        outcome.complete = false;
        outcome
            .warnings
            .push(format!("failed to delete agent directory: {error}"));
        ops.record_pending_cleanup(dut_id, CleanupStep::DeleteAgentDir, &error);
    }
    outcome.steps.push(CleanupStep::DeleteAgentDir);
    Ok(outcome)
}

/// One recorded cleanup failure retried on subsequent daemon startups.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingCleanupEntry {
    pub dut_id: String,
    pub step: String,
    pub reason: String,
    pub recorded_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_keys: Vec<String>,
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[must_use]
pub fn pending_cleanup_path(work_dir: &Path) -> PathBuf {
    work_dir.join("agent").join("pending-cleanup.json")
}

#[must_use]
pub fn load_pending_cleanup(work_dir: &Path) -> Vec<PendingCleanupEntry> {
    let Ok(raw) = std::fs::read_to_string(pending_cleanup_path(work_dir)) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_pending_cleanup(
    work_dir: &Path,
    entries: &[PendingCleanupEntry],
) -> Result<(), String> {
    let path = pending_cleanup_path(work_dir);
    duthub_core::store::save_json_atomic(&path, &entries)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

pub fn append_pending_cleanup(
    work_dir: &Path,
    dut_id: &str,
    step: CleanupStep,
    reason: &str,
) -> Result<(), String> {
    let mut entries = load_pending_cleanup(work_dir);
    if entries
        .iter()
        .any(|entry| entry.dut_id == dut_id && entry.step == step.key())
    {
        return Ok(());
    }
    entries.push(PendingCleanupEntry {
        dut_id: dut_id.to_owned(),
        step: step.key().to_owned(),
        reason: reason.to_owned(),
        recorded_at_unix_ms: unix_ms_now(),
        env_keys: Vec::new(),
    });
    save_pending_cleanup(work_dir, &entries)
}

pub fn append_agent_env_pending_cleanup(
    work_dir: &Path,
    agent_id: &str,
    keys: &[String],
    reason: &str,
) -> Result<(), String> {
    let mut entries = load_pending_cleanup(work_dir);
    if let Some(entry) = entries.iter_mut().find(|entry| {
        entry.dut_id == agent_id && entry.step == CleanupStep::DeleteAgentEnvKeys.key()
    }) {
        for key in keys {
            if !entry.env_keys.contains(key) {
                entry.env_keys.push(key.clone());
            }
        }
        return save_pending_cleanup(work_dir, &entries);
    }
    entries.push(PendingCleanupEntry {
        dut_id: agent_id.to_owned(),
        step: CleanupStep::DeleteAgentEnvKeys.key().to_owned(),
        reason: reason.to_owned(),
        recorded_at_unix_ms: unix_ms_now(),
        env_keys: keys.to_vec(),
    });
    save_pending_cleanup(work_dir, &entries)
}

#[must_use]
pub fn agent_dut_probe_path(work_dir: &Path, dut_id: &str) -> Option<PathBuf> {
    let key = duthub_core::store::agent_dut_key(dut_id)?;
    Some(work_dir.join("agent").join("dut").join(key))
}

pub fn delete_agent_dir_idempotent(work_dir: &Path, dut_id: &str) -> Result<(), String> {
    let Some(path) = agent_dut_probe_path(work_dir, dut_id) else {
        return Err(format!(
            "DUT ID {dut_id:?} cannot map to an agent directory"
        ));
    };
    match std::fs::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("failed to remove {}: {error}", path.display())),
    }
}

/// Retry all persisted cleanup failures on daemon startup.
#[must_use]
pub fn retry_pending_cleanup(work_dir: &Path, secrets: &dyn SecretStore) -> (usize, Vec<String>) {
    let entries = load_pending_cleanup(work_dir);
    if entries.is_empty() {
        return (0, Vec::new());
    }
    let mut completed = 0;
    let mut failures = Vec::new();
    let mut remaining = Vec::new();
    for entry in entries {
        if entry.step == CleanupStep::DeleteAgentEnvKeys.key() {
            if entry.env_keys.is_empty() {
                completed += 1;
                continue;
            }
            let mut failed_keys = Vec::new();
            for key in &entry.env_keys {
                if duthub_core::agent_config::delete_agent_env_with_store(
                    &entry.dut_id,
                    key,
                    secrets,
                )
                .is_err()
                {
                    failed_keys.push(key.clone());
                }
            }
            if failed_keys.is_empty() {
                completed += 1;
            } else {
                failures.push(format!(
                    "agent {} env cleanup still failing (will retry on next startup): {}",
                    entry.dut_id,
                    failed_keys.join(", ")
                ));
                remaining.push(PendingCleanupEntry {
                    env_keys: failed_keys,
                    ..entry
                });
            }
            continue;
        }
        let token_result =
            duthub_core::keys::delete_secret_with(secrets, "a2a", &entry.dut_id, "a2a");
        let dir_result = delete_agent_dir_idempotent(work_dir, &entry.dut_id);
        match (token_result, dir_result) {
            (Ok(()), Ok(())) => completed += 1,
            (token_result, dir_result) => {
                let reason = match (token_result, dir_result) {
                    (Err(token), Ok(())) => format!("A2A token delete failed: {token}"),
                    (Ok(()), Err(dir)) => dir,
                    (Err(token), Err(dir)) => format!("{dir}; A2A token delete failed: {token}"),
                    (Ok(()), Ok(())) => unreachable!("matched above"),
                };
                failures.push(format!(
                    "DUT {} pending cleanup retry failed: {reason}",
                    entry.dut_id
                ));
                remaining.push(PendingCleanupEntry { reason, ..entry });
            }
        }
    }
    if remaining.is_empty() {
        let _ = std::fs::remove_file(pending_cleanup_path(work_dir));
    } else {
        let _ = save_pending_cleanup(work_dir, &remaining);
    }
    (completed, failures)
}
