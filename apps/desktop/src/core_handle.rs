//! Thin-client RPC handle bridging the GPUI UI thread to local or SSH-remote `duthubd`.
//!
//! Every target switch increments an atomic connection `epoch` so late async
//! results from a previous daemon target are cleanly discarded by the UI.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use duthub_core::agent_config::{AgentBindingsFile, AgentsFile};
use duthub_core::alerts::{AlertItem, AlertSource};
use duthub_core::domain::DutDomain;
use duthub_core::ipc::ScreenSnapshot;
use duthub_core::model::{DutConfig, DutsFile, SettingsFile};
use duthub_core::node::DutNodeSummary;
use duthub_core::util::lock_unpoisoned;
use duthub_ipc::{
    DEFAULT_SPAWN_TIMEOUT, IpcClient, connect_local, ensure_local_daemon_with_parent,
    read_daemon_record, remove_daemon_record, sibling_daemon_executable,
};
use duthub_proto::dto::{
    AgentSessionSummaryDto, BaudSwitchOutcomeDto, DaemonStatusDto, DomainDetailDto, DomainImageDto,
    ExportedClientConfigDto, HeartbeatStatusDto, HostRuntimeInfoDto, LeaseStatusDto, McpStatusDto,
    MediaDeviceChoicesDto, MediaFrameDto, MediaStreamStatusDto, PortInfoDto, ProcessResultDto,
    SandboxStatusDto, SerialChunkDto, SessionSummaryDto, ToolStatusDto, TranscriptEntryDto,
    UsbDeviceDto, VideoModesDto,
};
use duthub_proto::{Method, ServerEvent};
use duthub_remote::{ConnectionState, RemoteConnectOptions, RemoteSession, connect_remote};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinHandle;

const MAX_COALESCED_WRITE_BYTES: usize = 4096;
const BOOT_LEARN_TIMEOUT: Duration =
    Duration::from_secs(duthub_core::model::BOOT_LEARN_RPC_TIMEOUT_SECS);
type SerialWriteItem = (String, Vec<u8>);
type SerialWriteTx = mpsc::UnboundedSender<SerialWriteItem>;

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
    pub agents: AgentsFile,
    pub bindings: AgentBindingsFile,
    pub overall_revision: u64,
    pub settings_revision: u64,
    pub duts_revision: u64,
    pub agents_revision: u64,
    pub bindings_revision: u64,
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

/// Tokio runtime wrapper that bounds shutdown on drop so an unresponsive
/// blocking task cannot stall desktop teardown indefinitely.
struct BoundedRuntime(Option<Runtime>);

impl Deref for BoundedRuntime {
    type Target = Runtime;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("CoreHandle runtime stays alive until Drop")
    }
}

impl Drop for BoundedRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

/// Thread-safe handle owned by the desktop UI for talking to `duthubd`.
pub struct CoreHandle {
    runtime: BoundedRuntime,
    transport: Mutex<Option<Arc<ClientTransport>>>,
    target: Mutex<TargetIdentity>,
    connection_state: Mutex<ConnectionState>,
    host: Mutex<Option<HostRuntimeInfoDto>>,
    epoch: AtomicU64,
    event_notify: Arc<Notify>,
    event_watcher: Mutex<Option<JoinHandle<()>>>,
    serial_writer: Mutex<Option<SerialWriteTx>>,
    serial_writer_task: Mutex<Option<JoinHandle<()>>>,
    last_serial_write_error: Arc<Mutex<Option<(String, String)>>>,
    local_daemon_pid: Mutex<Option<u32>>,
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
        let runtime = BoundedRuntime(Some(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("duthub-desktop-ipc")
                .enable_all()
                .build()
                .context("build desktop IPC tokio runtime")?,
        ));
        Ok(Arc::new(Self {
            runtime,
            transport: Mutex::new(None),
            target: Mutex::new(TargetIdentity::local()),
            connection_state: Mutex::new(ConnectionState::Disconnected),
            host: Mutex::new(None),
            epoch: AtomicU64::new(0),
            event_notify: Arc::new(Notify::new()),
            event_watcher: Mutex::new(None),
            serial_writer: Mutex::new(None),
            serial_writer_task: Mutex::new(None),
            last_serial_write_error: Arc::new(Mutex::new(None)),
            local_daemon_pid: Mutex::new(None),
            local_config_dir,
            local_workdir,
            explicit_workdir,
            embedded_daemon,
            client_name: format!("duthub-desktop/{}", env!("CARGO_PKG_VERSION")),
        }))
    }

    /// Wakeup signal notified whenever the active daemon event stream receives a message.
    #[must_use]
    pub fn event_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.event_notify)
    }

    /// Take the most recent async `session.write` error `(dut_id, message)` if any.
    #[must_use]
    pub fn take_serial_write_error(&self) -> Option<(String, String)> {
        lock_unpoisoned(&self.last_serial_write_error).take()
    }

    fn stop_background_workers(&self) {
        *lock_unpoisoned(&self.serial_writer) = None;
        if let Some(handle) = lock_unpoisoned(&self.event_watcher).take() {
            handle.abort();
        }
        if let Some(handle) = lock_unpoisoned(&self.serial_writer_task).take() {
            handle.abort();
        }
    }

    fn take_transport(&self) -> Option<Arc<ClientTransport>> {
        self.stop_background_workers();
        lock_unpoisoned(&self.transport).take()
    }

    fn install_transport(&self, transport: Arc<ClientTransport>) {
        self.stop_background_workers();

        let mut rx = transport.client().subscribe();
        let notify = Arc::clone(&self.event_notify);
        let watcher_task = self.runtime.spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        notify.notify_one();
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        notify.notify_one();
                        break;
                    }
                }
            }
        });
        *lock_unpoisoned(&self.event_watcher) = Some(watcher_task);

        let (tx, mut write_rx) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        *lock_unpoisoned(&self.serial_writer) = Some(tx);
        let writer_transport = Arc::clone(&transport);
        let write_err_slot = Arc::clone(&self.last_serial_write_error);
        let write_notify = Arc::clone(&self.event_notify);
        let writer_task = self.runtime.spawn(async move {
            let mut pending: Option<(String, Vec<u8>)> = None;
            loop {
                let next = match pending.take() {
                    Some(item) => Some(item),
                    None => write_rx.recv().await,
                };
                let Some((dut_id, mut merged)) = next else {
                    break;
                };
                coalesce_pending_writes(
                    &mut write_rx,
                    &dut_id,
                    &mut merged,
                    &mut pending,
                    MAX_COALESCED_WRITE_BYTES,
                );
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    writer_transport.client().call(
                        Method::SessionWrite,
                        json!({ "dutId": dut_id, "bytes": merged }),
                    ),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(dut_id = %dut_id, %err, "async serial write failed");
                        *lock_unpoisoned(&write_err_slot) = Some((dut_id.clone(), err.to_string()));
                        write_notify.notify_one();
                    }
                    Err(_) => {
                        tracing::warn!(dut_id = %dut_id, "async serial write timed out");
                    }
                }
            }
        });
        *lock_unpoisoned(&self.serial_writer_task) = Some(writer_task);

        *lock_unpoisoned(&self.transport) = Some(transport);
        self.event_notify.notify_one();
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

    /// Explicit `--workdir` override passed to the desktop executable, if any.
    #[must_use]
    pub fn explicit_workdir(&self) -> Option<&Path> {
        self.explicit_workdir.as_deref()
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
            .block_on(ensure_local_daemon_with_parent(
                &self.local_config_dir,
                &daemon_exe,
                self.explicit_workdir.as_deref(),
                0,
                Some(std::process::id()),
                &self.client_name,
                locale,
                DEFAULT_SPAWN_TIMEOUT,
            ))
            .context("connect to local duthubd")?;
        let daemon_pid = read_daemon_record(&self.local_config_dir)
            .ok()
            .flatten()
            .map(|r| r.pid);
        *lock_unpoisoned(&self.local_daemon_pid) = daemon_pid;
        let handshake = client.handshake().clone();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *lock_unpoisoned(&self.target) = TargetIdentity::local();
        (*lock_unpoisoned(&self.host)).clone_from(&handshake.host);
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Live {
            epoch: handshake.epoch,
            host: handshake.host,
        };
        self.install_transport(Arc::new(ClientTransport::Local(client)));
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
                let mut state = lock_unpoisoned(&self.connection_state);
                match &err {
                    duthub_remote::RemoteError::HostKeyMismatch {
                        expected,
                        presented,
                        ..
                    } => {
                        *state = ConnectionState::HostKeyRejected {
                            expected: expected.clone(),
                            presented: presented.clone(),
                        };
                    }
                    duthub_remote::RemoteError::HostKeyUntrusted { .. } => {
                        *state = ConnectionState::Disconnected;
                    }
                    _ => {
                        *state = ConnectionState::Stale {
                            last_error: err.to_string(),
                        };
                    }
                }
                anyhow::Error::new(err)
            })?;
        let handshake = session.client().handshake().clone();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *lock_unpoisoned(&self.target) = target;
        (*lock_unpoisoned(&self.host)).clone_from(&handshake.host);
        *lock_unpoisoned(&self.connection_state) = ConnectionState::Live {
            epoch: handshake.epoch,
            host: handshake.host,
        };
        self.install_transport(Arc::new(ClientTransport::Remote(session)));
        Ok(handshake.pending_alerts)
    }

    /// Mark the current connection as stale (read-only dimmed state).
    pub fn mark_stale(&self, reason: impl Into<String>) {
        self.stop_background_workers();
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

    /// Execute a synchronous RPC call against the active `duthubd` with a 10 s default timeout.
    pub fn call(&self, method: Method, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, Duration::from_secs(10))
    }

    /// Execute a synchronous RPC call with an explicit caller-supplied timeout.
    pub fn call_with_timeout(
        &self,
        method: Method,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let transport = lock_unpoisoned(&self.transport)
            .clone()
            .context("not connected to duthubd")?;
        let method_name = format!("{method:?}");
        self.runtime.block_on(async move {
            tokio::time::timeout(timeout, transport.client().call(method, params))
                .await
                .map_err(|_| anyhow::anyhow!("RPC {method_name} timed out after {timeout:?}"))?
                .map_err(|err| anyhow::anyhow!("{err}"))
        })
    }

    /// Snapshot the active transport and spawn a timed RPC on the handle's
    /// dedicated runtime. Unlike [`Self::call_with_timeout`], this never blocks
    /// the calling thread; a target switch drops the old transport, so a late
    /// request cannot land on the replacement daemon.
    fn spawn_transport_call_value(
        &self,
        method: Method,
        params: Value,
        timeout: Duration,
    ) -> Result<tokio::task::JoinHandle<Result<Value>>> {
        let transport = lock_unpoisoned(&self.transport)
            .clone()
            .context("not connected to duthubd")?;
        let method_name = format!("{method:?}");
        Ok(self.runtime.spawn(async move {
            tokio::time::timeout(timeout, transport.client().call(method, params))
                .await
                .map_err(|_| anyhow::anyhow!("RPC {method_name} timed out after {timeout:?}"))?
                .map_err(|err| anyhow::anyhow!("{err}"))
        }))
    }

    fn spawn_transport_call(
        &self,
        method: Method,
        params: Value,
        timeout: Duration,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        let task = self.spawn_transport_call_value(method, params, timeout)?;
        Ok(self.runtime.spawn(async move {
            task.await
                .map_err(|err| anyhow::anyhow!("RPC task failed: {err}"))??;
            Ok(())
        }))
    }

    fn spawn_media_string_field(
        &self,
        method: Method,
        dut_id: &str,
        source: Option<&str>,
        field: &'static str,
        timeout: Duration,
    ) -> Result<tokio::task::JoinHandle<Result<String>>> {
        let task = self.spawn_transport_call_value(
            method,
            json!({ "dutId": dut_id, "source": source }),
            timeout,
        )?;
        Ok(self.runtime.spawn(async move {
            let val = task
                .await
                .map_err(|err| anyhow::anyhow!("RPC task failed: {err}"))??;
            Ok(val[field].as_str().unwrap_or_default().to_owned())
        }))
    }

    /// Start a monitor capture without blocking the caller. The returned task
    /// may be awaited for the result or dropped to detach it.
    pub fn spawn_media_start(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.spawn_transport_call(
            Method::MediaStart,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(30),
        )
    }

    /// Release a monitor capture without blocking the caller.
    pub fn spawn_media_stop(
        &self,
        dut_id: &str,
        source: Option<&str>,
        force: bool,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.spawn_transport_call(
            Method::MediaStop,
            json!({ "dutId": dut_id, "source": source, "force": force }),
            Duration::from_secs(10),
        )
    }

    /// Query active daemon capture stream statuses without blocking the caller.
    pub fn spawn_media_status(
        &self,
    ) -> Result<tokio::task::JoinHandle<Result<Vec<MediaStreamStatusDto>>>> {
        let task = self.spawn_transport_call_value(
            Method::MediaStatus,
            json!({}),
            Duration::from_secs(10),
        )?;
        Ok(self.runtime.spawn(async move {
            let val = task
                .await
                .map_err(|err| anyhow::anyhow!("RPC task failed: {err}"))??;
            serde_json::from_value(val["streams"].clone())
                .context("parse MediaStreamStatusDto list")
        }))
    }

    /// Capture one PNG screenshot without blocking the calling thread.
    pub fn spawn_media_screenshot(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<tokio::task::JoinHandle<Result<String>>> {
        self.spawn_media_string_field(
            Method::MediaScreenshot,
            dut_id,
            source,
            "path",
            Duration::from_secs(30),
        )
    }

    /// Start manual recording without blocking the calling thread.
    pub fn spawn_media_record_start(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<tokio::task::JoinHandle<Result<String>>> {
        self.spawn_media_string_field(
            Method::MediaRecordStart,
            dut_id,
            source,
            "path",
            Duration::from_secs(30),
        )
    }

    /// Stop manual recording without blocking the calling thread.
    pub fn spawn_media_record_stop(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<tokio::task::JoinHandle<Result<()>>> {
        self.spawn_transport_call(
            Method::MediaRecordStop,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(10),
        )
    }

    /// Launch external `ffplay` preview without blocking the calling thread.
    pub fn spawn_media_preview_external(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<tokio::task::JoinHandle<Result<String>>> {
        self.spawn_media_string_field(
            Method::MediaPreviewExternal,
            dut_id,
            source,
            "url",
            Duration::from_secs(30),
        )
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
        let agents: AgentsFile = val
            .get("agents")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let bindings: AgentBindingsFile = val
            .get("bindings")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let revisions = val.get("revisions");
        Ok(DaemonConfigSnapshot {
            settings,
            duts,
            agents,
            bindings,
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
            agents_revision: revisions
                .and_then(|r| r.get("agents"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            bindings_revision: revisions
                .and_then(|r| r.get("bindings"))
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

    /// Open a serial (or demo) session on the target daemon and return its session ID.
    pub fn session_open(
        &self,
        dut_id: &str,
        name: Option<&str>,
        port: Option<&str>,
        baud: Option<u32>,
        demo: bool,
    ) -> Result<String> {
        self.session_open_with_seq(dut_id, name, port, baud, demo)
            .map(|(session_id, _)| session_id)
    }

    /// Open a serial (or demo) session and return `(session_id, start_seq)`.
    /// Older daemons that omit `seq` default the watermark to `0`.
    pub fn session_open_with_seq(
        &self,
        dut_id: &str,
        name: Option<&str>,
        port: Option<&str>,
        baud: Option<u32>,
        demo: bool,
    ) -> Result<(String, u64)> {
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
        let session_id = val
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let start_seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
        Ok((session_id, start_seq))
    }

    /// Close a serial session on the target daemon.
    pub fn session_close(&self, dut_id: &str) -> Result<()> {
        self.call(Method::SessionClose, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    /// Queue raw keyboard/paste bytes onto the ordered non-blocking serial write queue.
    pub fn enqueue_session_write_bytes(&self, dut_id: &str, bytes: Vec<u8>) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let guard = lock_unpoisoned(&self.serial_writer);
        let sender = guard.as_ref().context("not connected to duthubd")?;
        sender
            .send((dut_id.to_owned(), bytes))
            .map_err(|_| anyhow::anyhow!("serial writer task stopped"))
    }

    /// Write raw bytes to a DUT serial session synchronously.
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

    /// Run a named `DutNode` recipe (`reboot`, `reboot_into_download`).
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

    /// Export `.mcp.json` and plaintext Bearer token for a specific domain (`"root"` or custom `dom-*`).
    pub fn mcp_export_config_for_domain(&self, domain_id: &str) -> Result<ExportedClientConfigDto> {
        let val = self.call(Method::McpExportConfig, json!({ "domainId": domain_id }))?;
        serde_json::from_value(val).context("parse ExportedClientConfigDto")
    }

    /// List hosted domain Agent sessions running on the target daemon.
    pub fn agent_session_list(&self) -> Result<Vec<AgentSessionSummaryDto>> {
        let val = self.call(Method::AgentSessionList, json!({}))?;
        Ok(val
            .get("sessions")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Start a hosted Agent session for `domain_id` on the target daemon.
    pub fn agent_session_start(&self, domain_id: &str) -> Result<()> {
        self.call(Method::AgentSessionStart, json!({ "domainId": domain_id }))?;
        Ok(())
    }

    /// Stop a hosted Agent session for `domain_id` on the target daemon.
    pub fn agent_session_stop(&self, domain_id: &str) -> Result<()> {
        self.call(Method::AgentSessionStop, json!({ "domainId": domain_id }))?;
        Ok(())
    }

    /// Send a prompt to the hosted Agent session owned by `domain_id`.
    pub fn agent_prompt(&self, domain_id: &str, text: &str) -> Result<()> {
        self.call(
            Method::AgentPrompt,
            json!({ "domainId": domain_id, "text": text }),
        )?;
        Ok(())
    }

    /// Fetch the transcript of a hosted Agent session owned by `domain_id`.
    pub fn agent_transcript(&self, domain_id: &str) -> Result<Vec<TranscriptEntryDto>> {
        let val = self.call(Method::AgentTranscript, json!({ "domainId": domain_id }))?;
        Ok(val
            .get("entries")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    // --- Domains (cgroup-style hierarchy) ---

    /// List all domains (`root` plus custom domains) in deterministic tree order.
    pub fn domain_list(&self) -> Result<Vec<DomainDetailDto>> {
        let val = self.call(Method::DomainList, json!({}))?;
        Ok(val
            .get("domains")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Create or update a custom domain record.
    pub fn domain_upsert(
        &self,
        domain: &DutDomain,
        base_revision: Option<u64>,
    ) -> Result<DutDomain> {
        let val = self.call(
            Method::DomainUpsert,
            json!({ "domain": domain, "baseRevision": base_revision }),
        )?;
        serde_json::from_value(val["domain"].clone()).context("parse saved DutDomain")
    }

    /// Delete a custom domain (reparenting child domains and DUTs to its parent).
    pub fn domain_delete(&self, domain_id: &str, base_revision: Option<u64>) -> Result<()> {
        self.call(
            Method::DomainDelete,
            json!({ "domainId": domain_id, "baseRevision": base_revision }),
        )?;
        Ok(())
    }

    /// Move a custom domain under `parent_id` (`None` moves directly under `"root"`).
    pub fn domain_move(
        &self,
        domain_id: &str,
        parent_id: Option<&str>,
        base_revision: Option<u64>,
    ) -> Result<()> {
        self.call(
            Method::DomainMove,
            json!({
                "domainId": domain_id,
                "parentId": parent_id,
                "baseRevision": base_revision,
            }),
        )?;
        Ok(())
    }

    /// Assign a DUT to `domain_id` (`None` or `"root"` assigns to built-in root).
    pub fn domain_assign_dut(
        &self,
        dut_id: &str,
        domain_id: Option<&str>,
        base_revision: Option<u64>,
    ) -> Result<()> {
        self.call(
            Method::DomainAssignDut,
            json!({
                "dutId": dut_id,
                "domainId": domain_id,
                "baseRevision": base_revision,
            }),
        )?;
        Ok(())
    }

    /// Update MCP switches (`enabled`, `loopback_only`, `port`) for a domain.
    pub fn domain_set_mcp(
        &self,
        domain_id: &str,
        enabled: Option<bool>,
        loopback_only: Option<bool>,
        port: Option<u16>,
        base_revision: Option<u64>,
    ) -> Result<()> {
        self.call(
            Method::DomainSetMcp,
            json!({
                "domainId": domain_id,
                "enabled": enabled,
                "loopbackOnly": loopback_only,
                "port": port,
                "baseRevision": base_revision,
            }),
        )?;
        Ok(())
    }

    /// List shared firmware images for `domain_id` (optionally including ancestor images).
    pub fn domain_images_list(
        &self,
        domain_id: &str,
        include_inherited: bool,
    ) -> Result<Vec<DomainImageDto>> {
        let val = self.call(
            Method::DomainImagesList,
            json!({ "domainId": domain_id, "includeInherited": include_inherited }),
        )?;
        Ok(val
            .get("images")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    /// Import a local firmware image file into `domain_id`'s shared `image/` folder.
    pub fn domain_image_import(
        &self,
        domain_id: &str,
        source_path: &Path,
        filename: Option<&str>,
    ) -> Result<DomainImageDto> {
        let val = self.call_with_timeout(
            Method::DomainImageImport,
            json!({
                "domainId": domain_id,
                "sourcePath": source_path.to_string_lossy(),
                "filename": filename,
            }),
            Duration::from_secs(300),
        )?;
        serde_json::from_value(val).context("parse DomainImageDto")
    }

    /// Delete a shared firmware image owned directly by `domain_id`.
    pub fn domain_image_delete(&self, domain_id: &str, filename: &str) -> Result<()> {
        self.call(
            Method::DomainImageDelete,
            json!({ "domainId": domain_id, "filename": filename }),
        )?;
        Ok(())
    }

    /// Take over an orphaned domain directory for `domain_id`.
    pub fn domain_takeover_dir(&self, domain_id: &str) -> Result<bool> {
        let val = self.call(Method::DomainTakeoverDir, json!({ "domainId": domain_id }))?;
        Ok(val["takenOver"].as_bool().unwrap_or(false))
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

    /// Change and persist the serial baud rate for `dut_id` (reopens live if connected).
    pub fn session_set_baud(&self, dut_id: &str, baud: u32) -> Result<BaudSwitchOutcomeDto> {
        let val = self.call(
            Method::SessionSetBaud,
            json!({ "dutId": dut_id, "baud": baud, "persist": true }),
        )?;
        serde_json::from_value(val).context("parse BaudSwitchOutcomeDto")
    }

    /// Revert any active temporary Agent baud override back to the human baseline.
    pub fn session_revert_baud(&self, dut_id: &str) -> Result<BaudSwitchOutcomeDto> {
        let val = self.call(
            Method::SessionSetBaud,
            json!({ "dutId": dut_id, "revert": true }),
        )?;
        serde_json::from_value(val).context("parse BaudSwitchOutcomeDto")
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

    // --- Serial extensions, Heartbeat & Boot Learning ---

    pub fn session_resize(&self, dut_id: &str, cols: usize, rows: usize) -> Result<()> {
        self.call(
            Method::SessionResize,
            json!({ "dutId": dut_id, "cols": cols, "rows": rows }),
        )?;
        Ok(())
    }

    pub fn session_reconnect(&self, dut_id: &str) -> Result<()> {
        self.call(Method::SessionReconnect, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    pub fn session_reset(&self, dut_id: &str) -> Result<()> {
        self.call(Method::SessionReset, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    pub fn session_history(&self, dut_id: &str, skip: usize) -> Result<Value> {
        self.call(
            Method::SessionHistory,
            json!({ "dutId": dut_id, "skip": skip }),
        )
    }

    pub fn heartbeat_status(&self, dut_id: &str) -> Result<HeartbeatStatusDto> {
        let val = self.call(Method::HeartbeatStatus, json!({ "dutId": dut_id }))?;
        serde_json::from_value(val).context("parse HeartbeatStatusDto")
    }

    pub fn heartbeat_probe(&self, dut_id: &str) -> Result<HeartbeatStatusDto> {
        let val = self.call_with_timeout(
            Method::HeartbeatProbe,
            json!({ "dutId": dut_id }),
            Duration::from_secs(30),
        )?;
        serde_json::from_value(val).context("parse HeartbeatStatusDto")
    }

    fn boot_learn_params(dut_id: &str, min_similarity: Option<u8>) -> Value {
        let mut params = json!({ "dutId": dut_id });
        if let Some(sim) = min_similarity {
            params["minSimilarity"] = json!(sim);
        }
        params
    }

    fn parse_boot_learn_result(val: &Value) -> (String, f64) {
        let path = val["path"].as_str().unwrap_or_default().to_owned();
        let sim = val["similarity"].as_f64().unwrap_or(0.0);
        (path, sim)
    }

    pub fn boot_learn_start(
        &self,
        dut_id: &str,
        min_similarity: Option<u8>,
    ) -> Result<(String, f64)> {
        let params = Self::boot_learn_params(dut_id, min_similarity);
        let val = self.call_with_timeout(Method::BootLearnStart, params, BOOT_LEARN_TIMEOUT)?;
        Ok(Self::parse_boot_learn_result(&val))
    }

    /// Start boot log learning without blocking the calling UI thread.
    pub fn spawn_boot_learn_start(
        &self,
        dut_id: &str,
        min_similarity: Option<u8>,
    ) -> Result<tokio::task::JoinHandle<Result<(String, f64)>>> {
        let transport = lock_unpoisoned(&self.transport)
            .clone()
            .context("not connected to duthubd")?;
        let params = Self::boot_learn_params(dut_id, min_similarity);
        let method_name = format!("{:?}", Method::BootLearnStart);
        Ok(self.runtime.spawn(async move {
            let val = tokio::time::timeout(
                BOOT_LEARN_TIMEOUT,
                transport.client().call(Method::BootLearnStart, params),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!("RPC {method_name} timed out after {BOOT_LEARN_TIMEOUT:?}")
            })?
            .map_err(|err| anyhow::anyhow!("{err}"))?;
            Ok(Self::parse_boot_learn_result(&val))
        }))
    }

    // --- Hardware control, Relay & Control Lease ---

    pub fn control_power(&self, dut_id: &str, on: bool) -> Result<()> {
        self.call(Method::ControlPower, json!({ "dutId": dut_id, "on": on }))?;
        Ok(())
    }

    pub fn control_reset(&self, dut_id: &str) -> Result<()> {
        self.call(Method::ControlReset, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    pub fn control_power_key(&self, dut_id: &str, long_press: bool) -> Result<()> {
        self.call(
            Method::ControlPowerKey,
            json!({ "dutId": dut_id, "longPress": long_press }),
        )?;
        Ok(())
    }

    pub fn control_power_cycle(&self, dut_id: &str, off_ms: u64) -> Result<()> {
        self.call_with_timeout(
            Method::ControlPowerCycle,
            json!({ "dutId": dut_id, "offMs": off_ms }),
            Duration::from_secs(60),
        )?;
        Ok(())
    }

    pub fn control_enter_download(&self, dut_id: &str, hold_ms: u64) -> Result<()> {
        self.call_with_timeout(
            Method::ControlEnterDownload,
            json!({ "dutId": dut_id, "holdMs": hold_ms }),
            Duration::from_secs(30),
        )?;
        Ok(())
    }

    pub fn relay_status(&self, dut_id: &str) -> Result<Vec<(u8, bool)>> {
        let val = self.call(Method::RelayStatus, json!({ "dutId": dut_id }))?;
        serde_json::from_value(val["channels"].clone()).context("parse relay channels")
    }

    pub fn relay_test(&self, dut_id: &str, channel: u8) -> Result<Value> {
        self.call_with_timeout(
            Method::RelayTest,
            json!({ "dutId": dut_id, "channel": channel }),
            Duration::from_secs(30),
        )
    }

    pub fn relay_probe_board(&self, board_id: Option<&str>, node: Option<&str>) -> Result<Value> {
        self.call_with_timeout(
            Method::RelayProbeBoard,
            json!({ "boardId": board_id, "node": node }),
            Duration::from_secs(30),
        )
    }

    pub fn relay_hold_start_channel(&self, dut_id: &str, channel: u8) -> Result<()> {
        self.call(
            Method::RelayHoldStart,
            json!({ "dutId": dut_id, "channel": channel }),
        )?;
        Ok(())
    }

    pub fn relay_hold_stop_channel(&self, dut_id: &str, channel: u8) -> Result<()> {
        self.call(
            Method::RelayHoldStop,
            json!({ "dutId": dut_id, "channel": channel }),
        )?;
        Ok(())
    }

    pub fn relay_hold_stop_all(&self) -> Result<()> {
        self.call(Method::RelayHoldStop, json!({}))?;
        Ok(())
    }

    pub fn lease_status(&self, dut_id: &str) -> Result<LeaseStatusDto> {
        let val = self.call(Method::LeaseStatus, json!({ "dutId": dut_id }))?;
        serde_json::from_value(val).context("parse LeaseStatusDto")
    }

    pub fn lease_set_manual_control(&self, enabled: bool) -> Result<()> {
        self.call(Method::LeaseSetManualControl, json!({ "enabled": enabled }))?;
        Ok(())
    }

    pub fn lease_force_takeover(&self, dut_id: &str) -> Result<LeaseStatusDto> {
        let val = self.call(Method::LeaseForceTakeover, json!({ "dutId": dut_id }))?;
        serde_json::from_value(val).context("parse LeaseStatusDto")
    }

    pub fn lease_release_gui(&self, dut_id: &str) -> Result<()> {
        self.call(Method::LeaseReleaseGui, json!({ "dutId": dut_id }))?;
        Ok(())
    }

    // --- Flash Tools ---

    pub fn flash_test_preset(
        &self,
        driver: duthub_core::model::FlashDriverKind,
        executable: &str,
    ) -> Result<ProcessResultDto> {
        let val = self.call_with_timeout(
            Method::FlashTestPreset,
            json!({ "driver": driver.id(), "executable": executable }),
            Duration::from_secs(30),
        )?;
        serde_json::from_value(val).context("parse ProcessResultDto")
    }

    pub fn flash_list_driver(
        &self,
        driver: duthub_core::model::FlashDriverKind,
        executable: &str,
    ) -> Result<ProcessResultDto> {
        let val = self.call_with_timeout(
            Method::FlashList,
            json!({ "driver": driver.id(), "executable": executable }),
            Duration::from_secs(30),
        )?;
        serde_json::from_value(val).context("parse ProcessResultDto")
    }

    pub fn flash_list(&self, preset_id: Option<&str>) -> Result<ProcessResultDto> {
        let val = self.call_with_timeout(
            Method::FlashList,
            json!({ "presetId": preset_id }),
            Duration::from_secs(30),
        )?;
        serde_json::from_value(val).context("parse ProcessResultDto")
    }

    pub fn flash_update(
        &self,
        dut_id: &str,
        image_path: &str,
        preset_id: Option<&str>,
    ) -> Result<ProcessResultDto> {
        let val = self.call_with_timeout(
            Method::FlashUpdate,
            json!({ "dutId": dut_id, "imagePath": image_path, "presetId": preset_id }),
            Duration::from_secs(610),
        )?;
        serde_json::from_value(val).context("parse ProcessResultDto")
    }

    // --- Media Capture & 30 fps Frame Streaming ---

    pub fn media_list_devices(&self) -> Result<MediaDeviceChoicesDto> {
        let val =
            self.call_with_timeout(Method::MediaListDevices, json!({}), Duration::from_secs(30))?;
        serde_json::from_value(val).context("parse MediaDeviceChoicesDto")
    }

    pub fn media_video_modes(&self, endpoint: &str) -> Result<VideoModesDto> {
        let val = self.call_with_timeout(
            Method::MediaVideoModes,
            json!({ "endpoint": endpoint }),
            Duration::from_secs(30),
        )?;
        serde_json::from_value(val).context("parse VideoModesDto")
    }

    pub fn media_start(&self, dut_id: &str, source: Option<&str>) -> Result<String> {
        let val = self.call_with_timeout(
            Method::MediaStart,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(30),
        )?;
        Ok(val["url"].as_str().unwrap_or_default().to_owned())
    }

    pub fn media_stop(&self, dut_id: &str, source: Option<&str>, force: bool) -> Result<()> {
        self.call(
            Method::MediaStop,
            json!({ "dutId": dut_id, "source": source, "force": force }),
        )?;
        Ok(())
    }

    pub fn media_status(&self) -> Result<Vec<MediaStreamStatusDto>> {
        let val = self.call(Method::MediaStatus, json!({}))?;
        serde_json::from_value(val["streams"].clone()).context("parse MediaStreamStatusDto list")
    }

    pub fn media_frame(
        &self,
        dut_id: &str,
        source: Option<&str>,
        after_seq: u64,
    ) -> Result<MediaFrameDto> {
        let val = self.call(
            Method::MediaFrame,
            json!({ "dutId": dut_id, "source": source, "afterSeq": after_seq }),
        )?;
        serde_json::from_value(val).context("parse MediaFrameDto")
    }

    pub fn media_screenshot(&self, dut_id: &str, source: Option<&str>) -> Result<String> {
        let val = self.call_with_timeout(
            Method::MediaScreenshot,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(30),
        )?;
        Ok(val["path"].as_str().unwrap_or_default().to_owned())
    }

    pub fn media_record_start(&self, dut_id: &str, source: Option<&str>) -> Result<String> {
        let val = self.call_with_timeout(
            Method::MediaRecordStart,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(30),
        )?;
        Ok(val["path"].as_str().unwrap_or_default().to_owned())
    }

    pub fn media_record_stop(&self, dut_id: &str, source: Option<&str>) -> Result<()> {
        self.call(
            Method::MediaRecordStop,
            json!({ "dutId": dut_id, "source": source }),
        )?;
        Ok(())
    }

    pub fn media_preview_external(&self, dut_id: &str, source: Option<&str>) -> Result<String> {
        let val = self.call_with_timeout(
            Method::MediaPreviewExternal,
            json!({ "dutId": dut_id, "source": source }),
            Duration::from_secs(30),
        )?;
        Ok(val["url"].as_str().unwrap_or_default().to_owned())
    }

    // --- USB / ADB / HDC ---

    pub fn usb_list_devices(&self) -> Result<Vec<UsbDeviceDto>> {
        let val =
            self.call_with_timeout(Method::UsbListDevices, json!({}), Duration::from_secs(30))?;
        serde_json::from_value(val["devices"].clone()).context("parse UsbDeviceDto list")
    }

    pub fn adb_screencap(&self, dut_id: &str) -> Result<String> {
        let val = self.call_with_timeout(
            Method::AdbScreencap,
            json!({ "dutId": dut_id }),
            Duration::from_secs(30),
        )?;
        Ok(val["pngBase64"].as_str().unwrap_or_default().to_owned())
    }

    pub fn usb_shell_open(&self, dut_id: &str, rows: u16, cols: u16) -> Result<()> {
        self.call(
            Method::UsbShellOpen,
            json!({ "dutId": dut_id, "rows": rows, "cols": cols }),
        )?;
        Ok(())
    }

    pub fn usb_shell_close(&self, dut_id: &str) -> Result<bool> {
        let val = self.call(Method::UsbShellClose, json!({ "dutId": dut_id }))?;
        Ok(val["closed"].as_bool().unwrap_or(false))
    }

    pub fn usb_shell_write(&self, dut_id: &str, bytes: &[u8]) -> Result<()> {
        self.call(
            Method::UsbShellWrite,
            json!({ "dutId": dut_id, "bytes": bytes }),
        )?;
        Ok(())
    }

    pub fn usb_shell_resize(&self, dut_id: &str, rows: u16, cols: u16) -> Result<()> {
        self.call(
            Method::UsbShellResize,
            json!({ "dutId": dut_id, "rows": rows, "cols": cols }),
        )?;
        Ok(())
    }

    pub fn usb_shell_screen(&self, dut_id: &str) -> Result<Option<(ScreenSnapshot, bool)>> {
        let val = self.call(Method::UsbShellScreen, json!({ "dutId": dut_id }))?;
        if val["screen"].is_null() {
            return Ok(None);
        }
        let screen: ScreenSnapshot =
            serde_json::from_value(val["screen"].clone()).context("parse USB ScreenSnapshot")?;
        let stopped = val["stopped"].as_bool().unwrap_or(false);
        Ok(Some((screen, stopped)))
    }

    // --- Tools & Alerts ---

    pub fn tools_cancel(&self, tool_id: &str) -> Result<bool> {
        let val = self.call(Method::ToolsCancel, json!({ "toolId": tool_id }))?;
        Ok(val["cancelled"].as_bool().unwrap_or(false))
    }

    pub fn alert_ack_id(&self, id: u64) -> Result<()> {
        self.call(Method::AlertAck, json!({ "id": id }))?;
        Ok(())
    }

    pub fn alert_suppress(&self, source: AlertSource) -> Result<()> {
        self.call(Method::AlertSuppress, json!({ "source": source.key() }))?;
        Ok(())
    }

    pub fn alert_unsuppress(&self, source: AlertSource) -> Result<()> {
        self.call(Method::AlertUnsuppress, json!({ "source": source.key() }))?;
        Ok(())
    }

    // --- MCP, A2A, Sandbox, Agent, Provider & Config ---

    pub fn mcp_export_skill(
        &self,
        dut_id: Option<&str>,
        domain_id: Option<&str>,
    ) -> Result<String> {
        let val = self.call(
            Method::McpExportSkill,
            json!({ "dutId": dut_id, "domainId": domain_id }),
        )?;
        Ok(val["skillMarkdown"].as_str().unwrap_or_default().to_owned())
    }

    pub fn mcp_credential_rotate(&self, credential_id: &str) -> Result<String> {
        let val = self.call(
            Method::McpCredentialRotate,
            json!({ "credentialId": credential_id }),
        )?;
        Ok(val["token"].as_str().unwrap_or_default().to_owned())
    }

    pub fn a2a_status(&self, dut_id: &str) -> Result<(String, Option<String>)> {
        let val = self.call(Method::A2aStatus, json!({ "dutId": dut_id }))?;
        let status = val["status"].as_str().unwrap_or("disabled").to_owned();
        let detail = val["detail"].as_str().map(str::to_owned);
        Ok((status, detail))
    }

    pub fn a2a_get_token(&self, dut_id: &str) -> Result<String> {
        let val = self.call(Method::A2aGetToken, json!({ "dutId": dut_id }))?;
        Ok(val["token"].as_str().unwrap_or_default().to_owned())
    }

    pub fn a2a_rotate_token(&self, dut_id: &str) -> Result<String> {
        let val = self.call(Method::A2aRotateToken, json!({ "dutId": dut_id }))?;
        Ok(val["token"].as_str().unwrap_or_default().to_owned())
    }

    pub fn a2a_export_config(&self, dut_id: &str) -> Result<(String, String)> {
        let val = self.call(Method::A2aExportConfig, json!({ "dutId": dut_id }))?;
        let url = val["url"].as_str().unwrap_or_default().to_owned();
        let cfg = val["configJson"].as_str().unwrap_or_default().to_owned();
        Ok((url, cfg))
    }

    pub fn sandbox_status(&self) -> Result<SandboxStatusDto> {
        let val = self.call(Method::SandboxStatus, json!({}))?;
        serde_json::from_value(val).context("parse SandboxStatusDto")
    }

    pub fn agent_cancel(&self, domain_id: &str) -> Result<()> {
        self.call(Method::AgentCancel, json!({ "domainId": domain_id }))?;
        Ok(())
    }

    pub fn agent_probe(&self, program: &str, is_goose: bool) -> Result<(String, String)> {
        let val = self.call_with_timeout(
            Method::AgentProbe,
            json!({ "program": program, "isGoose": is_goose }),
            Duration::from_secs(30),
        )?;
        let version_line = val["versionLine"].as_str().unwrap_or_default().to_owned();
        let sha256 = val["sha256"].as_str().unwrap_or_default().to_owned();
        Ok((version_line, sha256))
    }

    pub fn agent_env_set(&self, agent_id: &str, key: &str, value: &str) -> Result<()> {
        self.call(
            Method::AgentEnvSet,
            json!({ "agentId": agent_id, "key": key, "value": value }),
        )?;
        Ok(())
    }

    pub fn agent_env_delete(&self, agent_id: &str, key: &str) -> Result<()> {
        self.call(
            Method::AgentEnvDelete,
            json!({ "agentId": agent_id, "key": key }),
        )?;
        Ok(())
    }

    pub fn provider_test(
        &self,
        provider: &str,
        base_url: &str,
        model: &str,
        api_key: Option<&str>,
        credential_id: Option<&str>,
        mode: &str,
    ) -> Result<Value> {
        self.call_with_timeout(
            Method::ProviderTest,
            json!({
                "provider": provider,
                "baseUrl": base_url,
                "model": model,
                "apiKey": api_key,
                "credentialId": credential_id,
                "mode": mode,
            }),
            Duration::from_secs(30),
        )
    }

    pub fn provider_key_set(&self, credential_id: &str, api_key: &str) -> Result<()> {
        self.call(
            Method::ProviderKeySet,
            json!({ "credentialId": credential_id, "apiKey": api_key }),
        )?;
        Ok(())
    }

    pub fn provider_key_delete(&self, credential_id: &str) -> Result<()> {
        self.call(
            Method::ProviderKeyDelete,
            json!({ "credentialId": credential_id }),
        )?;
        Ok(())
    }

    pub fn config_export(&self) -> Result<String> {
        let val = self.call(Method::ConfigExport, json!({}))?;
        Ok(val["settingsJson"].as_str().unwrap_or_default().to_owned())
    }

    pub fn config_import(&self, settings_json: &str) -> Result<()> {
        self.call(
            Method::ConfigImport,
            json!({ "settingsJson": settings_json }),
        )?;
        Ok(())
    }

    pub fn config_save_agents(
        &self,
        agents: &AgentsFile,
        base_revision: Option<u64>,
    ) -> Result<()> {
        let mut params = json!({ "agents": agents });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigSaveAgents, params)?;
        Ok(())
    }

    pub fn config_save_bindings(
        &self,
        bindings: &AgentBindingsFile,
        base_revision: Option<u64>,
    ) -> Result<()> {
        let mut params = json!({ "bindings": bindings });
        if let Some(rev) = base_revision {
            params["baseRevision"] = json!(rev);
        }
        self.call(Method::ConfigSaveBindings, params)?;
        Ok(())
    }

    /// Gracefully shut down the local companion `duthubd` process (idempotent),
    /// waiting up to 6 seconds for `duthubd` to close serial ports, relays,
    /// MCP/A2A listeners, and Agent subprocesses before forcefully terminating a
    /// hung local daemon PID.
    ///
    /// Never shuts down a remote SSH-connected `duthubd` server.
    pub fn shutdown_local_daemon(&self) {
        let record_pid = read_daemon_record(&self.local_config_dir)
            .ok()
            .flatten()
            .map(|r| r.pid);
        let cached_pid = *lock_unpoisoned(&self.local_daemon_pid);
        let target_pid = record_pid.or(cached_pid);

        let is_remote = lock_unpoisoned(&self.target).is_remote;
        if is_remote {
            // Drop the remote SSH transport cleanly without shutting down the remote host.
            let _ = self.take_transport();
        } else {
            let transport = self.take_transport();
            if let Some(t) = transport {
                let sent_ok = self.runtime.block_on(async move {
                    matches!(
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            t.client().call(Method::DaemonShutdown, json!({})),
                        )
                        .await,
                        Ok(Ok(_))
                    )
                });
                if sent_ok {
                    self.wait_for_local_daemon_exit(target_pid);
                    *lock_unpoisoned(&self.local_daemon_pid) = None;
                    return;
                }
            }
        }

        // Fallback: if we switched away to a remote host, already dropped the local
        // transport, or the cached transport failed, stop any running local
        // companion daemon tied to `local_config_dir`.
        if let Ok(Some(record)) = read_daemon_record(&self.local_config_dir) {
            let client_name = self.client_name.clone();
            self.runtime.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    if let Ok(stream) = connect_local(&record.endpoint).await
                        && let Ok(client) =
                            IpcClient::connect_stream(stream, &client_name, &record.token, "en-US")
                                .await
                    {
                        let _ = client.call(Method::DaemonShutdown, json!({})).await;
                    }
                })
                .await;
            });
            self.wait_for_local_daemon_exit(target_pid.or(Some(record.pid)));
        } else {
            self.wait_for_local_daemon_exit(target_pid);
        }
        *lock_unpoisoned(&self.local_daemon_pid) = None;
    }

    fn wait_for_local_daemon_exit(&self, target_pid: Option<u32>) {
        wait_or_terminate_daemon_pid(
            &self.runtime,
            &self.local_config_dir,
            target_pid,
            Duration::from_secs(6),
        );
    }
}

fn wait_or_terminate_daemon_pid(
    runtime: &Runtime,
    config_dir: &Path,
    target_pid: Option<u32>,
    graceful_timeout: Duration,
) {
    let config_dir_buf = config_dir.to_path_buf();
    runtime.block_on(async move {
        let deadline = tokio::time::Instant::now() + graceful_timeout;
        loop {
            if let Some(pid) = target_pid {
                if !duthub_platform::process::is_alive(pid) {
                    break;
                }
            } else {
                match read_daemon_record(&config_dir_buf) {
                    Ok(None) | Err(_) => break,
                    Ok(Some(record)) => {
                        if !duthub_platform::process::is_alive(record.pid) {
                            break;
                        }
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    if let Some(pid) = target_pid
        && duthub_platform::process::is_alive(pid)
    {
        tracing::warn!(
            pid,
            timeout_ms = graceful_timeout.as_millis(),
            "local duthubd did not exit within graceful timeout; forcing termination"
        );
        if let Err(err) = duthub_platform::process::terminate(pid) {
            tracing::warn!(pid, %err, "failed to terminate hung local duthubd");
        }
        if let Ok(Some(record)) = read_daemon_record(config_dir)
            && record.pid == pid
        {
            remove_daemon_record(config_dir);
        }
    }
}

impl Drop for CoreHandle {
    fn drop(&mut self) {
        self.stop_background_workers();
    }
}

fn coalesce_pending_writes(
    rx: &mut mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    dut_id: &str,
    merged: &mut Vec<u8>,
    pending: &mut Option<(String, Vec<u8>)>,
    max_bytes: usize,
) {
    while merged.len() < max_bytes {
        match rx.try_recv() {
            Ok((next_dut, piece))
                if next_dut == dut_id && merged.len().saturating_add(piece.len()) <= max_bytes =>
            {
                merged.extend_from_slice(&piece);
            }
            Ok(other) => {
                *pending = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use duthub_ipc::{DaemonRecord, read_daemon_record, write_daemon_record};

    use super::{coalesce_pending_writes, wait_or_terminate_daemon_pid};
    use tokio::sync::mpsc;

    fn spawn_unresponsive_child() -> std::process::Child {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new("cmd")
                .args(["/C", "more"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .expect("spawn dummy child on windows")
        }
        #[cfg(not(windows))]
        {
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dummy child on unix")
        }
    }

    #[test]
    fn terminates_unresponsive_daemon_and_cleans_matching_record() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&config_dir).expect("mkdir config_dir");
        let mut child = spawn_unresponsive_child();
        let pid = child.id();

        let record = DaemonRecord {
            pid,
            epoch: 1,
            proto: 1,
            endpoint: "unused".to_owned(),
            token: "unused".to_owned(),
            version: "0.2.0".to_owned(),
        };
        write_daemon_record(&config_dir, &record).expect("write daemon.json");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build runtime");
        wait_or_terminate_daemon_pid(&runtime, &config_dir, Some(pid), Duration::from_millis(120));

        let _ = child.wait();
        assert!(
            !duthub_platform::process::is_alive(pid),
            "unresponsive daemon pid must be terminated after graceful deadline"
        );
        assert_eq!(
            read_daemon_record(&config_dir).expect("read daemon.json"),
            None,
            "stale daemon.json for terminated pid must be removed"
        );
    }

    #[test]
    fn coalesces_same_dut_chunks_while_preserving_cross_dut_fifo() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(("dut-a".into(), b"l".to_vec())).unwrap();
        tx.send(("dut-a".into(), b"s".to_vec())).unwrap();
        tx.send(("dut-a".into(), b"\r".to_vec())).unwrap();
        tx.send(("dut-b".into(), b"pwd\r".to_vec())).unwrap();
        tx.send(("dut-a".into(), b"id\r".to_vec())).unwrap();

        let (dut1, mut buf1) = rx.try_recv().unwrap();
        let mut pending = None;
        coalesce_pending_writes(&mut rx, &dut1, &mut buf1, &mut pending, 4096);
        assert_eq!(dut1, "dut-a");
        assert_eq!(buf1, b"ls\r");
        assert_eq!(pending, Some(("dut-b".into(), b"pwd\r".to_vec())));

        let (dut2, mut buf2) = pending.take().unwrap();
        coalesce_pending_writes(&mut rx, &dut2, &mut buf2, &mut pending, 4096);
        assert_eq!(dut2, "dut-b");
        assert_eq!(buf2, b"pwd\r");
        assert_eq!(pending, Some(("dut-a".into(), b"id\r".to_vec())));
    }

    #[test]
    fn coalescing_enforces_max_bytes_without_exceeding_cap() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(("dut-a".into(), vec![b'a'; 6])).unwrap();
        tx.send(("dut-a".into(), vec![b'b'; 3])).unwrap();
        tx.send(("dut-a".into(), vec![b'c'; 4])).unwrap();

        let (dut, mut buf) = rx.try_recv().unwrap();
        let mut pending = None;
        coalesce_pending_writes(&mut rx, &dut, &mut buf, &mut pending, 10);
        assert_eq!(buf.len(), 9);
        assert_eq!(pending, Some(("dut-a".into(), vec![b'c'; 4])));
    }
}
