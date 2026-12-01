//! MCP stdio entry point for a subprocess launched by an Agent.
//!
//! Read the desktop's persisted state snapshot from the runtime directory
//! inside the configuration directory (`<config>/.duthub/data`).
//! Use the explicit work directory, then the configuration directory beside
//! the executable or the current directory.
//! Without a configured directory, also look for legacy snapshots written
//! beside the workspace or in the old flat layout.
//! This supports clients that launch the executable from another directory.
//! Reserve standard output for MCP messages and send diagnostics to standard error.

use std::path::{Path, PathBuf};

/// Read the saved workspace directory if the bootstrap settings exist and are valid.
fn load_workspace_setting(candidates: &[PathBuf]) -> Option<String> {
    candidates.iter().find_map(|dir| {
        let raw = std::fs::read_to_string(dir.join("settings.json")).ok()?;
        let settings: duthub_core::SettingsFile = serde_json::from_str(&raw).ok()?;
        settings.workspace_dir.filter(|s| !s.trim().is_empty())
    })
}

fn snapshot_path(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime").join("mcp-state.json")
}

/// Locate the read-only snapshot using the desktop's work directory precedence.
/// Resolve an explicit override or the saved setting first.
/// Relative paths use the executable directory as their base.
/// Without an override, prefer the current snapshot location and recognize legacy files.
fn discover_data_dir() -> PathBuf {
    use duthub_core::store::{
        config_dir_in, default_work_dir_in, explicit_workspace, legacy_work_dir_in,
        resolve_portable_work_dir_in, runtime_dir_in,
    };

    let anchor = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    match explicit_workspace(&anchor, std::env::args_os().skip(1)) {
        Ok(Some(root)) => return configured_data_dir(root),
        Ok(None) => {}
        Err(error) => {
            eprintln!("[duthub-mcp] {error}");
            std::process::exit(2);
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| anchor.clone());
    // Current layout: runtime data lives under the configuration directory.
    if let Some(dir) = [config_dir_in(&anchor), config_dir_in(&cwd)]
        .into_iter()
        .map(|config| runtime_dir_in(&config))
        .find(|dir| snapshot_path(dir).is_file())
    {
        return dir;
    }
    // Legacy layout: `duthub-data/` under the saved workspace directory.
    if let Some(configured) = load_workspace_setting(&[config_dir_in(&anchor), config_dir_in(&cwd)])
    {
        let root = resolve_portable_work_dir_in(&anchor, None, Some(configured.as_str()));
        let legacy = legacy_work_dir_in(&root);
        if snapshot_path(&legacy).is_file() {
            return legacy;
        }
    }
    // Legacy layout: `duthub-data/` beside the executable or current directory.
    if let Some(dir) = [legacy_work_dir_in(&anchor), legacy_work_dir_in(&cwd)]
        .into_iter()
        .find(|dir| snapshot_path(dir).is_file())
    {
        return dir;
    }
    // Oldest layout: a flat `runtime/` directory beside the workspace.
    if let Some(dir) = [anchor.clone(), cwd]
        .into_iter()
        .find(|root| snapshot_path(root).is_file())
    {
        return dir;
    }
    default_work_dir_in(&anchor)
}

fn configured_data_dir(root: PathBuf) -> PathBuf {
    let current = duthub_core::store::runtime_dir_in(&duthub_core::store::config_dir_in(&root));
    let legacy = duthub_core::store::legacy_work_dir_in(&root);
    let current_snapshot = snapshot_path(&current).is_file();
    let legacy_snapshot = snapshot_path(&legacy).is_file();
    let flat_snapshot = snapshot_path(&root).is_file();
    if current_snapshot || (current.is_dir() && !legacy_snapshot && !flat_snapshot) {
        current
    } else if legacy_snapshot || (legacy.is_dir() && !flat_snapshot) {
        legacy
    } else {
        root
    }
}

use anyhow::Context;

fn run() -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;

    let args: Vec<_> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--bridge") {
        let Some(endpoint) = args.get(index + 1) else {
            eprintln!("[duthub-mcp] --bridge requires an MCP endpoint");
            std::process::exit(2);
        };
        let Ok(token) = std::env::var("DUTHUB_MCP_TOKEN") else {
            eprintln!("[duthub-mcp] DUTHUB_MCP_TOKEN is required in bridge mode");
            std::process::exit(2);
        };
        let result = rt.block_on(duthub_mcp::transport::bridge_stdio(endpoint, token));
        // On Windows a pending blocking stdin operation cannot be cancelled by Tokio.
        rt.shutdown_background();
        result.map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    rt.block_on(async move {
        let snapshot_path = discover_data_dir().join("runtime").join("mcp-state.json");
        if !snapshot_path.exists() {
            eprintln!(
                "[duthub-mcp] snapshot missing ({}): tools will return empty data until duthub desktop is started.",
                snapshot_path.display()
            );
        }
        // Long-lived stdio process: reload the snapshot before each tool call
        // (the desktop writes every 2s) so data never goes stale.
        let state = duthub_mcp::snapshot::reloading_snapshot_state(&snapshot_path);
        duthub_mcp::transport::serve_stdio(state)
            .await
            .map_err(anyhow::Error::msg)
            .context("stdio server error")
    })
}

fn main() {
    if let Err(err) = run() {
        eprintln!("[duthub-mcp] {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_data_dir_prefers_the_desktop_snapshot_over_a_legacy_snapshot() {
        use duthub_core::store::{config_dir_in, legacy_work_dir_in, runtime_dir_in};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let current = runtime_dir_in(&config_dir_in(root));
        let legacy = legacy_work_dir_in(root);
        std::fs::create_dir(root.join("runtime")).unwrap();
        std::fs::write(root.join("runtime/mcp-state.json"), "{}").unwrap();
        assert_eq!(
            configured_data_dir(root.to_path_buf()),
            root,
            "the oldest flat snapshot stays reachable"
        );

        std::fs::create_dir_all(legacy.join("runtime")).unwrap();
        std::fs::write(legacy.join("runtime/mcp-state.json"), "{}").unwrap();
        assert_eq!(
            configured_data_dir(root.to_path_buf()),
            legacy,
            "a legacy duthub-data snapshot wins over the flat layout"
        );

        std::fs::create_dir_all(current.join("runtime")).unwrap();
        std::fs::write(current.join("runtime/mcp-state.json"), "{}").unwrap();
        assert_eq!(
            configured_data_dir(root.to_path_buf()),
            current,
            "the .duthub/data snapshot wins over every legacy location"
        );
    }
}
