//! Headless A2A runtime packaging owned by [`crate::DaemonCore`].

use std::sync::{Arc, Mutex};

use duthub_a2a::listener::{A2aDutConfig, A2aStatus};
use duthub_core::model::{DutsFile, SettingsFile};
use duthub_core::util::lock_unpoisoned;
use duthub_mcp::state::McpState;

/// Build listener configurations for A2A-enabled DUTs in `duts.json` order.
fn start_configs(duts: &DutsFile) -> Vec<A2aDutConfig> {
    duts.duts
        .iter()
        .filter(|dut| dut.a2a.enabled)
        .map(|dut| A2aDutConfig {
            dut_id: dut.id.clone(),
            port: dut.a2a.port,
            bind_addr: dut.a2a.bind_addr.clone(),
            agent_name: dut.a2a.agent_name.clone(),
        })
        .collect()
}

/// MCP side ports reserved as external so A2A never collides with active MCP listeners.
fn reserved_mcp_ports(settings: &SettingsFile) -> Vec<u16> {
    let mut reserved = vec![settings.agent_access.http_port];
    reserved.extend(settings.agent_access.listeners.iter().map(|l| l.port));
    reserved
}

/// Collect the MCP HTTP port, all `listeners[].port` values, and enabled DUT `a2a.port` values.
#[must_use]
pub fn combined_reserved_ports(settings: &SettingsFile, duts: &DutsFile) -> Vec<u16> {
    let mut ports = reserved_mcp_ports(settings);
    for dut in &duts.duts {
        if dut.a2a.enabled && !ports.contains(&dut.a2a.port) {
            ports.push(dut.a2a.port);
        }
    }
    ports
}

/// Headless A2A runtime driven on the shared [`crate::DaemonCore`] Tokio runtime.
pub struct A2aRuntime {
    inner: Arc<duthub_a2a::listener::A2aRuntime>,
    handle: Option<tokio::runtime::Handle>,
    started: Mutex<Vec<String>>,
    reserved_mcp: Vec<u16>,
}

impl std::fmt::Debug for A2aRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A2aRuntime")
            .field("active", &self.handle.is_some())
            .field("reserved_mcp", &self.reserved_mcp)
            .finish_non_exhaustive()
    }
}

impl Drop for A2aRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl A2aRuntime {
    /// Start A2A listeners for all enabled DUTs on the shared Tokio `handle`.
    #[must_use]
    pub fn start_with_handle(
        duts: &DutsFile,
        settings: &SettingsFile,
        state: Arc<dyn McpState>,
        secrets: Arc<dyn duthub_core::keys::SecretStore>,
        handle: tokio::runtime::Handle,
    ) -> Self {
        let inner = Arc::new(duthub_a2a::listener::A2aRuntime::with_token_source(
            Arc::new(duthub_a2a::auth::SecretStoreTokenSource(secrets)),
        ));
        let configs = start_configs(duts);
        let reserved_mcp = reserved_mcp_ports(settings);
        let started_ids = configs.iter().map(|config| config.dut_id.clone()).collect();
        let inner_bg = inner.clone();
        let reserved_bg = reserved_mcp.clone();
        handle.spawn(async move {
            let outcomes = inner_bg.start(configs, state, reserved_bg).await;
            for (dut_id, status) in outcomes {
                if let A2aStatus::Failed { reason } | A2aStatus::NeedsProductSignoff { reason } =
                    &status
                {
                    tracing::warn!(dut_id = %dut_id, %reason, "A2A listener start failed");
                }
            }
        });
        Self {
            inner,
            handle: Some(handle),
            started: Mutex::new(started_ids),
            reserved_mcp,
        }
    }

    /// Current status of one DUT (unstarted DUT = Disabled).
    #[must_use]
    pub fn status(&self, dut_id: &str) -> A2aStatus {
        if self.handle.is_none() {
            return A2aStatus::Failed {
                reason: "A2A runtime unavailable".into(),
            };
        }
        self.inner.status(dut_id)
    }

    /// Clone the underlying lock-free `duthub_a2a::listener::A2aRuntime` handle.
    #[must_use]
    pub fn inner_arc(&self) -> Arc<duthub_a2a::listener::A2aRuntime> {
        Arc::clone(&self.inner)
    }

    /// Whether any configured A2A listener is currently running.
    #[must_use]
    pub fn any_running(&self) -> bool {
        let started = lock_unpoisoned(&self.started);
        started
            .iter()
            .any(|dut_id| matches!(self.inner.status(dut_id), A2aStatus::Running { .. }))
    }

    /// Rotate the bearer token and hot-swap any running listener.
    pub fn set_token(&self, dut_id: &str, token: &str) -> Result<(), String> {
        let Some(handle) = self.handle.as_ref() else {
            return Err("A2A runtime unavailable".into());
        };
        handle.block_on(self.inner.set_token(dut_id, token))
    }

    /// Reconcile and start newly enabled DUT listeners asynchronously.
    pub fn start_duts(&self, duts: &DutsFile, state: Arc<dyn McpState>) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let configs = start_configs(duts);
        {
            let mut started = lock_unpoisoned(&self.started);
            for config in &configs {
                if !started.contains(&config.dut_id) {
                    started.push(config.dut_id.clone());
                }
            }
        }
        let inner = self.inner.clone();
        let reserved = self.reserved_mcp.clone();
        handle.spawn(async move {
            let _ = inner.start(configs, state, reserved).await;
        });
    }

    /// Stop one DUT's listener asynchronously and release its port.
    pub fn stop_dut(&self, dut_id: &str) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let inner = self.inner.clone();
        let dut = dut_id.to_owned();
        handle.spawn(async move {
            inner.stop_dut(&dut).await;
        });
    }

    /// Stop one DUT's listener synchronously and wait for the port to close.
    pub fn stop_dut_sync(&self, dut_id: &str) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        lock_unpoisoned(&self.started).retain(|id| id != dut_id);
        handle.block_on(self.inner.stop_dut(dut_id));
    }

    /// Reconcile running A2A listeners with `duts.json` (stop disabled/removed DUTs, start enabled ones).
    pub fn reconcile_duts(&self, duts: &DutsFile, state: Arc<dyn McpState>) {
        let configs = start_configs(duts);
        let desired_ids: Vec<String> = configs.iter().map(|c| c.dut_id.clone()).collect();
        let to_stop: Vec<String> = {
            let mut started = lock_unpoisoned(&self.started);
            let removed: Vec<String> = started
                .iter()
                .filter(|id| !desired_ids.contains(id))
                .cloned()
                .collect();
            started.retain(|id| desired_ids.contains(id));
            removed
        };
        for dut_id in to_stop {
            self.stop_dut(&dut_id);
        }
        if !configs.is_empty() {
            self.start_duts(duts, state);
        }
    }

    /// Stop all listeners synchronously before daemon exit (idempotent).
    pub fn shutdown(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        handle.block_on(self.inner.shutdown());
    }
}
