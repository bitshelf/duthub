//! Thin-client RPC handle bridging the GPUI UI thread to local or SSH-remote `duthubd`.
//!
//! Every target switch increments an atomic connection `epoch` so late async
//! results from a previous daemon target are cleanly discarded by the UI.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use duthub_core::alerts::{AlertItem, AlertSource};
use duthub_core::ipc::ScreenSnapshot;
use duthub_core::model::{DutConfig, DutsFile, SettingsFile};
use duthub_core::node::DutNodeSummary;
use duthub_core::util::lock_unpoisoned;
use duthub_ipc::{
    DEFAULT_SPAWN_TIMEOUT, IpcClient, ensure_local_daemon, sibling_daemon_executable,
};
use duthub_proto::dto::{
    AgentSessionSummaryDto, DaemonStatusDto, ExportedClientConfigDto, HostRuntimeInfoDto,
    McpStatusDto, PortInfoDto, SerialChunkDto, SessionSummaryDto, ToolStatusDto,
    TranscriptEntryDto,
};
use duthub_proto::{Method, ServerEvent};
use duthub_remote::{ConnectionState, RemoteConnectOptions, RemoteSession, connect_remote};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;

/// Active transport backing [`CoreHandle`].
enum ClientTransport {
    Local(IpcClient),
    Remote(RemoteSession),
}

impl ClientTransport {
    fn client(&self) -> &IpcClient {
        match self {
            Self::Local(client) => client,
            Self::Remote(remote) => remote.client(),
        }
    }
}

/// Snapshot of daemon configuration returned by `config.get`.
#[derive(Debug, Clone)]
pub struct DaemonConfigSnapshot {
    pub settings: SettingsFile,
    pub duts: DutsFile,
    pub overall_revision: u64,
    pub settings_revision: u64,
    pub duts_revision: u64,
}

/// Description of the currently targeted daemon (`Local` or `Remote`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetIdentity {
    pub id: String,
    pub label: String,
    pub is_remote: bool,
    pub address: Option<String>,
}

impl TargetIdentity {
    #[must_use]
    pub fn local() -> Self {
        Self {
            id: "local".to_owned(),
            label: "Local".to_owned(),
            is_remote: false,
            address: None,
        }
    }

    #[must_use]
    pub fn remote(
        id: impl Into<String>,
        label: impl Into<String>,
        address: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            is_remote: true,
            address: Some(address.into()),
        }
    }
}

/// Rich screen payload returned by `session.screen`.
#[derive(Debug, Clone, Default)]
pub struct SessionScreenPayload {
    pub screen_text: String,
    pub seq: u64,
    pub snapshot: Option<ScreenSnapshot>,
    pub recent_chunks: Vec<SerialChunkDto>,
}

/// Thread-safe handle owned by the desktop UI for talking to `duthubd`.
pub struct CoreHandle {
    runtime: Arc<Runtime>,
    transport: Mutex<Option<Arc<ClientTransport>>>,
    target: Mutex<TargetIdentity>,
    connection_state: Mutex<ConnectionState>,
    host: Mutex<Option<HostRuntimeInfoDto>>,
    epoch: AtomicU64,
    local_config_dir: PathBuf,
    local_workdir: PathBuf,
    explicit_workdir: Option<PathBuf>,
    embedded_daemon: bool,
    client_name: String,
}

impl fmt::Debug for CoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreHandle")
            .field("target", &*lock_unpoisoned(&self.target))
            .field("epoch", &self.epoch.load(Ordering::Acquire))
            .field("state", &*lock_unpoisoned(&self.connection_state))
            .finish_non_exhaustive()
    }
}

impl CoreHandle {
    /// Construct a new [`CoreHandle`] backed by a dedicated 2-thread Tokio runtime.
    pub fn new(
        local_config_dir: PathBuf,
        local_workdir: PathBuf,
        explicit_workdir: Option<PathBuf>,
    ) -> Result<Arc<Self>> {
        Self::new_with_mode(local_config_dir, local_workdir, explicit_workdir, false)
    }

    /// Construct a [`CoreHandle`] with explicit local daemon spawn mode.
    pub fn new_with_mode(
        local_config_dir: PathBuf,
        local_workdir: PathBuf,
        explicit_workdir: Option<PathBuf>,
        embedded_daemon: bool,
    ) -> Result<Arc<Self>> {
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("duthub-desktop-ipc")
                .enable_all()
                .build()
                .context("build desktop IPC tokio runtime")?,
        );
        Ok(Arc::new(Self {
            runtime,
            transport: Mutex::new(None),
            target: Mutex::new(TargetIdentity::local()),
            connection_state: Mutex::new(ConnectionState::Disconnected),
            host: Mutex::new(None),
            epoch: AtomicU64::new(0),
            local_config_dir,
            local_workdir,
            explicit_workdir,
            embedded_daemon,
            client_name: format!("duthub-desktop/{}", env!("CARGO_PKG_VERSION")),
        }))
    }

    /// Monotonic client-side target epoch; increments on every connect/switch.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Current target identity (`Local` or remote host).
    #[must_use]
    pub fn target(&self) -> TargetIdentity {
        lock_unpoisoned(&self.target).clone()
    }

    /// Current connection lifecycle state.
    #[must_use]
    pub fn connection_state(&self) -> ConnectionState {
        lock_unpoisoned(&self.connection_state).clone()
    }

    /// Cached daemon host metadata (`os`, `arch`, `hostname`, `lanIp`).
    #[must_use]
    pub fn host_info(&self) -> Option<HostRuntimeInfoDto> {
        lock_unpoisoned(&self.host).clone()
    }

    /// Client-local config directory (`.duthub/` next to desktop executable or `--workdir`).
    #[must_use]
    pub fn local_config_dir(&self) -> &Path {
        &self.local_config_dir
    }

    /// Client-local working directory.
    #[must_use]
    pub fn local_workdir(&self) -> &Path {
        &self.local_workdir
    }

    /// Connect to (or spawn detached) the local `duthubd` instance.
    pub fn connect_local(&self, locale: &str) -> Result<Vec<AlertItem>> {
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Connecting;
        let daemon_exe = if self.embedded_daemon {
            std::env::current_exe().context("resolve current unified duthub executable")?
        } else {
            sibling_daemon_executable().context("locate sibling duthubd executable")?
        };
        let client = self
            .runtime
            .block_on(ensure_local_daemon(
                &self.local_config_dir,
                &daemon_exe,
                self.explicit_workdir.as_deref(),
                0,
                &self.client_name,
                locale,
                DEFAULT_SPAWN_TIMEOUT,
            ))
            .context("connect to local duthubd")?;
        let handshake = client.handshake().clone();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *lock_unpoisoned(&self.target) = TargetIdentity::local();
        (*lock_unpoisoned(&self.host)).clone_from(&handshake.host);
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Live {
            epoch: handshake.epoch,
            host: handshake.host,
        };
        *lock_unpoisoned(&self.transport) = Some(Arc::new(ClientTransport::Local(client)));
        Ok(handshake.pending_alerts)
    }

    /// Connect to a remote `duthubd` over pure-Rust SSH (`russh`).
    pub fn connect_remote_target(
        &self,
        target: TargetIdentity,
        options: RemoteConnectOptions,
    ) -> Result<Vec<AlertItem>> {
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Connecting;
        let session = self
            .runtime
            .block_on(connect_remote(options))
            .map_err(|err| {
                *lock_unpoisoned(&self.connection_state) = ConnectionState::Stale {
                    last_error: err.to_string(),
                };
                anyhow::anyhow!("{err}")
            })?;
        let handshake = session.client().handshake().clone();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *lock_unpoisoned(&self.target) = target;
        (*lock_unpoisoned(&self.host)).clone_from(&handshake.host);
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Live {
            epoch: handshake.epoch,
            host: handshake.host,
        };
        *lock_unpoisoned(&self.transport) = Some(Arc::new(ClientTransport::Remote(session)));
        Ok(handshake.pending_alerts)
    }

    /// Mark the current connection as stale (read-only dimmed state).
    pub fn mark_stale(&self, reason: impl Into<String>) {
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Stale {
            last_error: reason.into(),
        };
    }

    /// Subscribe to server-pushed [`ServerEvent`]s for the current transport.
    #[must_use]
    pub fn subscribe_events(&self) -> Option<broadcast::Receiver<ServerEvent>> {
        lock_unpoisoned(&self.transport)
            .as_ref()
            .map(|t| t.client().subscribe())
    }

    /// Execute a synchronous RPC call against the active `duthubd`.
    pub fn call(&self, method: Method, params: Value) -> Result<Value> {
        let transport = lock_unpoisoned(&self.transport)
            .clone()
            .context("not connected to duthubd")?;
        self.runtime.block_on(async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                transport.client().call(method, params),
            )
            .await
            .map_err(|_| anyhow::anyhow!("RPC timed out"))?
            .map_err(|err| anyhow::anyhow!("{err}"))
        })
    }

    /// Fetch the daemon's current configuration and revision numbers.
    pub fn config_get(&self) -> Result<DaemonConfigSnapshot> {
        let val = self.call(Method::ConfigGet, json!({}))?;
        let settings: SettingsFile = serde_json::from_value(
            val.get("settings")
                .cloned()
                .context("missing settings in config.get")?,
        )?;
        let duts: DutsFile = serde_json::from_value(
            val.get("duts")
                .cloned()
                .context("missing duts in config.get")?,
        )?;
        let revisions = val.get("revisions");
        Ok(DaemonConfigSnapshot {
            settings,
            duts,
            overall_revision: revisions
                .and_then(|r| r.get("overall"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            settings_revision: revisions
                .and_then(|r| r.get("settings"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            duts_revision: revisions
                .and_then(|r| r.get("duts"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
    }

    /// Commit updated target-daemon settings with optimistic concurrency.
    pub fn config_save_settings(
        &self,
        settings: &SettingsFile,
        base_revision: Option<u64>,
    ) -> Result<()> {
        let mut params = json!({ "settings": settings });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigSaveSettings, params)?;
        Ok(())
    }

    /// Upsert one DUT record on the target daemon.
    pub fn config_upsert_dut(&self, dut: &DutConfig, base_revision: Option<u64>) -> Result<()> {
        let mut params = json!({ "dut": dut });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigUpsertDut, params)?;
        Ok(())
    }

    /// Remove one DUT record on the target daemon.
    pub fn config_remove_dut(&self, dut_id: &str, base_revision: Option<u64>) -> Result<()> {
        let mut params = json!({ "dutId": dut_id });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigRemoveDut, params)?;
        Ok(())
    }

    /// List serial ports available on the target daemon host.
    pub fn ports_list(&self) -> Result<Vec<PortInfoDto>> {
        let val = self.call(Method::PortsList, json!({}))?;
        Ok(val
            .get("ports")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// List active sessions on the target daemon.
    pub fn session_list(&self) -> Result<Vec<SessionSummaryDto>> {
        let val = self.call(Method::SessionList, json!({}))?;
        Ok(val
            .get("sessions")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Open a serial (or demo) session on the target daemon.
    pub fn session_open(
        &self,
        dut_id: &str,
        name: Option<&str>,
        port: Option<&str>,
        baud: Option<u32>,
        demo: bool,
    ) -> Result<String> {
        let mut params = json!({ "dutId": dut_id, "demo": demo });
        if let Some(n) = name {
            params["name"] = json!(n);
        }
        if let Some(p) = port {
            params["port"] = json!(p);
        }
        if let Some(b) = baud {
            params["baud"] = json!(b);
        }
        let val = self.call(Method::SessionOpen, params)?;
        Ok(val
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// Close a serial session on the target daemon.
    pub fn session_close(&self, dut_id: &str) -> Result<()> {
        self.call(Method::SessionClose, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    /// Write raw bytes to a DUT serial session.
    pub fn session_write_bytes(&self, dut_id: &str, bytes: &[u8]) -> Result<()> {
        self.call(
            Method::SessionWrite,
            json!({ "dutId": dut_id, "bytes": bytes }),
        )?;
        Ok(())
    }

    /// Write a command line (CR-terminated by daemon) to a DUT serial session.
    pub fn session_write_line(&self, dut_id: &str, text: &str) -> Result<()> {
        self.call(
            Method::SessionWrite,
            json!({ "dutId": dut_id, "text": text }),
        )?;
        Ok(())
    }

    /// Fetch the rendered serial screen text and latest sequence number.
    pub fn session_screen(&self, dut_id: &str) -> Result<(String, u64)> {
        let val = self.call(Method::SessionScreen, json!({ "dutId": dut_id }))?;
        let screen = val
            .get("screen")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
        Ok((screen, seq))
    }

    /// Run a named `DutNode` recipe (`reboot`, `enter_maskrom`, `enter_loader`, `flash_boot`).
    pub fn node_run_recipe(&self, dut_id: &str, recipe: &str) -> Result<Value> {
        self.call(
            Method::NodeRunRecipe,
            json!({ "dutId": dut_id, "recipe": recipe }),
        )
    }

    /// Describe a DUT's unified `DutNode` topology and capabilities.
    pub fn node_describe(&self, dut_id: &str) -> Result<DutNodeSummary> {
        let val = self.call(Method::NodeDescribe, json!({ "dutId": dut_id }))?;
        serde_json::from_value(val).context("parse DutNodeSummary")
    }

    /// Start a hold-to-test relay channel (auto-released on disconnect/blur).
    pub fn relay_hold_start(&self, dut_id: &str, role: &str) -> Result<()> {
        self.call(
            Method::RelayHoldStart,
            json!({ "dutId": dut_id, "role": role }),
        )?;
        Ok(())
    }

    /// Stop a hold-to-test relay channel.
    pub fn relay_hold_stop(&self, dut_id: &str, role: &str) -> Result<()> {
        self.call(
            Method::RelayHoldStop,
            json!({ "dutId": dut_id, "role": role }),
        )?;
        Ok(())
    }

    /// Query MCP HTTP listener status and advertised LAN host on the target daemon.
    pub fn mcp_status(&self) -> Result<McpStatusDto> {
        let val = self.call(Method::McpStatus, json!({}))?;
        serde_json::from_value(val).context("parse McpStatusDto")
    }

    /// Export `.mcp.json` from the target daemon (resolves real LAN IP when `lanAccess` is enabled).
    pub fn mcp_export_config(&self, dut_id: Option<&str>) -> Result<ExportedClientConfigDto> {
        let params = match dut_id {
            Some(id) => json!({ "dutId": id }),
            None => json!({}),
        };
        let val = self.call(Method::McpExportConfig, params)?;
        serde_json::from_value(val).context("parse ExportedClientConfigDto")
    }

    /// List hosted Agent sessions running on the target daemon.
    pub fn agent_session_list(&self) -> Result<Vec<AgentSessionSummaryDto>> {
        let val = self.call(Method::AgentSessionList, json!({}))?;
        Ok(val
            .get("sessions")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Start a hosted Agent session for `dut_id` on the target daemon.
    pub fn agent_session_start(&self, dut_id: &str) -> Result<()> {
        self.call(Method::AgentSessionStart, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    /// Stop a hosted Agent session for `dut_id` on the target daemon.
    pub fn agent_session_stop(&self, dut_id: &str) -> Result<()> {
        self.call(Method::AgentSessionStop, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    /// Send a prompt to the hosted Agent session on the target daemon.
    pub fn agent_prompt(&self, dut_id: &str, text: &str) -> Result<()> {
        self.call(
            Method::AgentPrompt,
            json!({ "dutId": dut_id, "text": text }),
        )?;
        Ok(())
    }

    /// Fetch the transcript of a hosted Agent session on the target daemon.
    pub fn agent_transcript(&self, dut_id: &str) -> Result<Vec<TranscriptEntryDto>> {
        let val = self.call(Method::AgentTranscript, json!({ "dutId": dut_id }))?;
        Ok(val
            .get("entries")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Acknowledge a pending alert on the target daemon.
    pub fn alert_ack(&self, dut_id: &str, source: AlertSource) -> Result<()> {
        self.call(
            Method::AlertAck,
            json!({ "dutId": dut_id, "source": source }),
        )?;
        Ok(())
    }

    /// Hand the orphaned folder named after `dut_id` over to that DUT, as the
    /// operator requested from the folder-ownership alert. Returns the folder
    /// that was handed over, or `None` when the DUT already owned it.
    pub fn dut_dir_takeover(&self, dut_id: &str) -> Result<Option<String>> {
        let value = self.call(Method::DutTakeoverDir, json!({ "dutId": dut_id }))?;
        Ok(value
            .get("directory")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    /// Fetch rich screen state (`snapshot`, plain text, seq, and recent status/RX chunks).
    pub fn session_screen_full(&self, dut_id: &str) -> Result<SessionScreenPayload> {
        let val = self.call(Method::SessionScreen, json!({ "dutId": dut_id }))?;
        let screen_text = val
            .get("screen")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let snapshot: Option<ScreenSnapshot> = val
            .get("snapshot")
            .filter(|v| !v.is_null())
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok());
        let recent_chunks: Vec<SerialChunkDto> = val
            .get("recentChunks")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Ok(SessionScreenPayload {
            screen_text,
            seq,
            snapshot,
            recent_chunks,
        })
    }

    /// Change the active serial session baud rate on the target daemon.
    pub fn session_set_baud(&self, dut_id: &str, baud: u32) -> Result<()> {
        self.call(
            Method::SessionSetBaud,
            json!({ "dutId": dut_id, "baud": baud }),
        )?;
        Ok(())
    }

    /// Change the active serial session line ending (`off`, `lf`, `crlf`).
    pub fn session_set_ending(&self, dut_id: &str, ending: &str) -> Result<()> {
        self.call(
            Method::SessionSetEnding,
            json!({ "dutId": dut_id, "ending": ending }),
        )?;
        Ok(())
    }

    /// Query built-in downloadable tool statuses on the target daemon.
    pub fn tools_status(&self) -> Result<Vec<ToolStatusDto>> {
        let val = self.call(Method::ToolsStatus, json!({}))?;
        Ok(val
            .get("tools")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Start downloading/installing a built-in tool on the target daemon.
    pub fn tools_install(&self, tool_id: &str, force: bool) -> Result<()> {
        self.call(
            Method::ToolsInstall,
            json!({ "toolId": tool_id, "force": force }),
        )?;
        Ok(())
    }

    /// List live ADB/HDC devices discovered on the target daemon.
    pub fn adb_list_devices(&self) -> Result<Vec<Value>> {
        let val = self.call(Method::AdbListDevices, json!({}))?;
        Ok(val
            .get("devices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Query live HDMI/Camera media stream URLs for a DUT on the target daemon.
    pub fn media_urls(&self, dut_id: &str) -> Result<std::collections::BTreeMap<String, String>> {
        let val = self.call(Method::MediaUrls, json!({ "dutId": dut_id }))?;
        Ok(val
            .get("urls")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Save the full `duts.json` document (including relay boards) with optimistic concurrency.
    pub fn config_save_duts(&self, duts: &DutsFile, base_revision: Option<u64>) -> Result<()> {
        let mut params = json!({ "duts": duts });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigSaveDuts, params)?;
        Ok(())
    }

    /// Fetch daemon runtime status (`daemon.status`).
    pub fn daemon_status(&self) -> Result<DaemonStatusDto> {
        let val = self.call(Method::DaemonStatus, json!({}))?;
        serde_json::from_value(val).context("parse DaemonStatusDto")
    }

    /// Request graceful shutdown of the connected daemon (used by `--self-test` cleanup).
    pub fn daemon_shutdown(&self) -> Result<()> {
        let _ = self.call(Method::DaemonShutdown, json!({}))?;
        Ok(())
    }
}
