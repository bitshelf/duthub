//! Transport-agnostic [`DaemonCore`] owning all hardware, protocol, agent,
//! configuration, alert, and scheduling subsystems.
//!
//! `DaemonCore` has zero dependency on IPC framing (`duthub-proto` / `duthub-ipc`
//! / `duthub-remote`), platform FFI (`duthub-platform`), or GPUI (`gpui-kit`).
//! `apps/duthubd` wraps `DaemonCore` with local IPC, SSH `bridge`, single-instance
//! guards, and OS secret/HID backends.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use duthub_agent::host::{HostEvents, HostManager, SessionStatus, SessionView};
use duthub_control::Ch340RelayDriver;
use duthub_core::agent_access::AgentAccessRuntime;
use duthub_core::alerts::{
    AlertCenter, AlertCode, AlertItem, AlertLevel, AlertSource, AlertText, ReportRejection,
};
use duthub_core::audit::AuditSink;
use duthub_core::dut_artifacts::OrphanedDir;
use duthub_core::dut_quota::DutQuota;
use duthub_core::ipc::EventEnvelope;
use duthub_core::keys::SecretStore;
use duthub_core::lease::ControlLeaseManager;
use duthub_core::model::{AlertSettings, DutConfig, DutsFile, RelayConfig, SettingsFile};
use duthub_core::node::{DutNode, DutNodeSummary, NodeRecipe, RecipeStep, ResourceConflict};
use duthub_core::util::{lock_unpoisoned, unix_ms, write_unpoisoned};
use duthub_core::{ApprovalManager, ControlBackend};
use duthub_device::DeviceService;
use duthub_device::control::{ControlRelayProbe, ControlService};
use duthub_device::heartbeat::HeartbeatService;
use duthub_device::relay_watch::{RelayBoardState, RelayWatchService, board_probe_channels};
use duthub_device::usb_shell::UsbShellSession;
use duthub_hid::{HidBackend, MockHidBackend};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::snapshot::{SnapshotDut, StateSnapshot};
use duthub_mcp::state::{McpState, RelayBrief, RelayChannelsBrief, SerialBindInfo};
use duthub_media::{
    DeviceWatchEvent, DeviceWatchService, MediaManager, RealDeviceProbe, Source as MediaSource,
    WatchedMedia, WatchedUsb,
};
use duthub_tooldown::install_center::{InstallFinished, ToolInstallCenter};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;

use crate::a2a_host::A2aRuntime;
use crate::config::{ConfigError, ConfigKind, ConfigRevisions, ConfigSnapshot, ConfigStore};
use crate::hold_lease::HoldLeaseManager;
use crate::mcp_host::{McpRuntimeHandles, RuntimeMcpState, RuntimeToolsConfig, spawn_mcp_runtime};
use crate::probe_host::ProbeHost;

/// Default scheduler cadence (replaces the old GPUI 50 ms UI timer).
pub const SCHEDULER_INTERVAL: Duration = Duration::from_millis(50);

/// Default MCP snapshot publish cadence.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(250);

/// Capacity of the unified [`DaemonEvent`] broadcast channel.
pub const DAEMON_EVENT_CAPACITY: usize = 4096;

/// Startup configuration passed by the composition root (`duthubd` or tests).
pub struct DaemonOptions {
    /// Directory containing `settings.json` and `duts.json` (normally `<exe>/.duthub`).
    pub config_dir: PathBuf,
    /// Runtime data directory (`<config>/.duthub/data`).
    pub work_dir: PathBuf,
    /// Workspace root owning per-DUT artifact directories.
    pub artifact_root: PathBuf,
    /// Injected secret backend (OS keyring on Windows, file store on Linux, memory in tests).
    pub secrets: Arc<dyn SecretStore>,
    /// Injected HID backend (`NativeHidBackend` in `duthubd`, `MockHidBackend` in tests).
    pub hid_backend: Option<Arc<dyn HidBackend>>,
    /// Optional custom control backend (defaults to `Ch340RelayDriver` when `None`).
    pub control_backend: Option<Arc<dyn ControlBackend>>,
    /// Whether to start MCP & A2A HTTP listeners automatically on boot.
    pub start_protocol_servers: bool,
    /// Whether to spawn background hardware watch threads (relay / HDMI / USB debug).
    pub start_device_watchers: bool,
    /// Demo serial line delay in ms (used by demo sessions & self-tests).
    pub demo_delay_ms: u64,
}

impl std::fmt::Debug for DaemonOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonOptions")
            .field("config_dir", &self.config_dir)
            .field("work_dir", &self.work_dir)
            .field("artifact_root", &self.artifact_root)
            .field("start_protocol_servers", &self.start_protocol_servers)
            .field("start_device_watchers", &self.start_device_watchers)
            .finish_non_exhaustive()
    }
}

/// Errors produced during [`DaemonCore`] construction.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DaemonError {
    #[error("failed to create Tokio runtime: {0}")]
    Runtime(String),
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("IO error: {0}")]
    Io(String),
}

/// Failure of [`DaemonCore::takeover_dut_directory`].
#[derive(Debug, Error)]
pub enum TakeoverDirError {
    #[error("DUT not found: {0}")]
    DutNotFound(String),
    #[error(transparent)]
    Directory(#[from] std::io::Error),
}

/// Unified asynchronous events fanned out by [`DaemonCore::subscribe`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DaemonEvent {
    /// Serial or USB-shell event envelope from `DeviceService`.
    Serial { envelope: EventEnvelope },
    /// Configuration file changed on the daemon.
    ConfigChanged {
        config_kind: ConfigKind,
        revisions: ConfigRevisions,
    },
    /// New alert accepted by `AlertCenter`.
    Alert { item: AlertItem },
    /// Pending alerts dropped or suppressed for a `(dut_id, source)`.
    AlertResolved { dut_id: String, source: AlertSource },
    /// Agent session state or transcript updated.
    Agent {
        dut_id: String,
        status: String,
        detail: String,
    },
    /// Tool download/install completion event.
    ToolProgress {
        tool_id: String,
        ok: bool,
        message: String,
    },
    /// Daemon is entering graceful shutdown.
    DaemonStopping,
}

/// Read-only status summary returned by `daemon.status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatus {
    pub epoch: u64,
    pub revision: u64,
    pub active_sessions: usize,
    pub active_agents: usize,
    pub active_recordings: bool,
    pub active_holds: usize,
    pub scheduler_ticks: u64,
    pub has_active_work: bool,
}

struct AgentEventBridge {
    tx: broadcast::Sender<DaemonEvent>,
}

impl HostEvents for AgentEventBridge {
    fn on_started(&self, dut: &str, session: &str) {
        let _ = self.tx.send(DaemonEvent::Agent {
            dut_id: dut.to_owned(),
            status: "started".to_owned(),
            detail: session.to_owned(),
        });
    }

    fn on_exited(&self, dut: &str, code: Option<i32>) {
        let _ = self.tx.send(DaemonEvent::Agent {
            dut_id: dut.to_owned(),
            status: "exited".to_owned(),
            detail: code.map_or_else(String::new, |c| format!("exit code {c}")),
        });
    }

    fn on_failed(&self, dut: &str, message: &str) {
        let _ = self.tx.send(DaemonEvent::Agent {
            dut_id: dut.to_owned(),
            status: "failed".to_owned(),
            detail: message.to_owned(),
        });
    }
}

/// Transport-agnostic headless core owning every daemon subsystem.
pub struct DaemonCore {
    runtime: Option<tokio::runtime::Runtime>,
    handle: tokio::runtime::Handle,
    epoch: u64,
    config: Arc<ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    audit: Arc<AuditSink>,
    leases: Arc<ControlLeaseManager>,
    quota: Arc<DutQuota>,
    device: Arc<DeviceService>,
    control: Arc<ControlService>,
    approval: Arc<ApprovalManager>,
    heartbeat: Arc<HeartbeatService>,
    relay_watch: Arc<RelayWatchService>,
    device_watch: Arc<DeviceWatchService>,
    relay_probe: Arc<ControlRelayProbe>,
    alerts: Arc<Mutex<AlertCenter>>,
    snapshot: Arc<Mutex<StateSnapshot>>,
    tools_config: Arc<Mutex<RuntimeToolsConfig>>,
    locale: Arc<RwLock<duthub_mcp::i18n::McpLocale>>,
    access: Arc<AccessContext>,
    probes: Arc<ProbeHost>,
    holds: Arc<HoldLeaseManager>,
    media: Arc<Mutex<MediaManager>>,
    mcp_state: Arc<RuntimeMcpState>,
    mcp_handles: Mutex<McpRuntimeHandles>,
    mcp_main_endpoint: OnceLock<SocketAddr>,
    a2a: Mutex<Option<A2aRuntime>>,
    agents: Arc<Mutex<HostManager>>,
    usb_shells: Arc<Mutex<HashMap<String, UsbShellSession>>>,
    tools: Arc<Mutex<ToolInstallCenter>>,
    events_tx: broadcast::Sender<DaemonEvent>,
    scheduler_stop: Arc<AtomicBool>,
    scheduler_ticks: Arc<AtomicU64>,
    scheduler_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    device_bus_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    watch_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    shut_down: AtomicBool,
}

impl std::fmt::Debug for DaemonCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonCore")
            .field("epoch", &self.epoch)
            .field("work_dir", &self.config.work_dir())
            .field("scheduler_ticks", &self.scheduler_ticks())
            .field("shut_down", &self.shut_down.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl DaemonCore {
    /// Construct a new `DaemonCore` owning its own 2-worker Tokio runtime.
    pub fn start(options: DaemonOptions) -> Result<Arc<Self>, DaemonError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("duthubd-rt")
            .enable_all()
            .build()
            .map_err(|err| DaemonError::Runtime(err.to_string()))?;
        let handle = runtime.handle().clone();
        Self::start_inner(options, Some(runtime), handle)
    }

    /// Construct a new `DaemonCore` borrowing an existing Tokio runtime handle
    /// (useful inside `#[tokio::test]` integration suites).
    pub fn start_with_handle(
        options: DaemonOptions,
        handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>, DaemonError> {
        Self::start_inner(options, None, handle)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "composition constructor wires all DaemonCore subsystems in explicit dependency order"
    )]
    fn start_inner(
        options: DaemonOptions,
        runtime: Option<tokio::runtime::Runtime>,
        handle: tokio::runtime::Handle,
    ) -> Result<Arc<Self>, DaemonError> {
        // Consume `handle` directly in `Self` below.
        let handle_ref = handle.clone();
        std::fs::create_dir_all(&options.config_dir)
            .map_err(|err| DaemonError::Io(err.to_string()))?;
        std::fs::create_dir_all(&options.work_dir)
            .map_err(|err| DaemonError::Io(err.to_string()))?;
        std::fs::create_dir_all(&options.artifact_root)
            .map_err(|err| DaemonError::Io(err.to_string()))?;

        // Retry any pending DUT/agent cleanup items recorded before a previous exit.
        let _ = crate::cleanup::retry_pending_cleanup(&options.work_dir, options.secrets.as_ref());

        let config = Arc::new(ConfigStore::load(
            options.config_dir,
            options.work_dir.clone(),
            options.secrets.clone(),
        )?);
        let settings = config.settings();
        let duts = config.duts();

        let epoch = unix_ms();
        let audit_dir = options.work_dir.join("logs").join("audit");
        let audit = AuditSink::at_dir(audit_dir);
        let leases = Arc::new(ControlLeaseManager::new(Some(audit.clone())));
        let quota = DutQuota::new(u64::from(settings.dut_storage_gib()) * 1024 * 1024 * 1024);

        let logs_dir = options.work_dir.join("logs");
        let scrollback = settings
            .serial
            .scrollback_rows
            .map_or(duthub_device::term::SCROLLBACK_HISTORY, |n| {
                usize::try_from(n).unwrap_or(duthub_device::term::SCROLLBACK_HISTORY)
            });
        let device = Arc::new(
            DeviceService::with_runtime(handle.clone(), 1024, logs_dir, options.demo_delay_ms)
                .with_log_archives(true)
                .with_session_logging(true)
                .with_scrollback(scrollback)
                .with_portable_archives(options.artifact_root.clone(), true, quota.clone())
                .with_lease_authority(leases.clone())
                .with_audit_sink(audit.clone()),
        );

        let approval = Arc::new(ApprovalManager::new());
        let control_backend: Arc<dyn ControlBackend> = options
            .control_backend
            .unwrap_or_else(|| Arc::new(Ch340RelayDriver::new()));
        let control = Arc::new(
            ControlService::with_runtime(Some(control_backend), approval.clone(), handle.clone())
                .with_lease_authority(leases.clone())
                .with_audit_sink(audit.clone()),
        );

        // Wire control log/power-boundary sinks to DeviceService.
        {
            let dev = device.clone();
            control.set_log_sink(Arc::new(move |dut_id, label| {
                let _ = dev.log_mark(dut_id, label);
            }));
        }
        {
            let dev = device.clone();
            control.set_power_boundary_sink(Arc::new(move |dut_id, label| {
                let _ = dev.log_mark(dut_id, label);
                dev.flush_session_logs(dut_id);
                Ok(())
            }));
        }
        {
            let dev = device.clone();
            control.set_power_outcome_sink(Arc::new(move |dut_id, label| {
                let _ = dev.log_mark(dut_id, label);
            }));
        }

        // Wire Heartbeat persistence hook directly through single-writer ConfigStore.
        let cfg_for_hb = config.clone();
        let heartbeat = Arc::new(HeartbeatService::new(device.clone()).with_persist(Arc::new(
            move |dut_id, hb_cfg| {
                cfg_for_hb
                    .update_duts_internal(|file| {
                        let Some(target) = file.duts.iter_mut().find(|d| d.id == dut_id) else {
                            return false;
                        };
                        target.heartbeat = hb_cfg.clone();
                        true
                    })
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            },
        )));

        let alerts = Arc::new(Mutex::new(AlertCenter::default()));
        let media = Arc::new(Mutex::new(MediaManager::new(
            options.artifact_root.clone(),
            quota.clone(),
            settings.tools.capture.clone(),
        )));
        let (media_urls, media_ops) = {
            let guard = lock_unpoisoned(&media);
            (guard.urls_handle(), guard.submitter())
        };

        let snapshot = Arc::new(Mutex::new(StateSnapshot::default()));
        let tools_config = Arc::new(Mutex::new(RuntimeToolsConfig {
            flash_tools: settings.flash_tools.clone(),
            adb_executable: settings.tools.adb_executable.clone(),
        }));
        let locale = Arc::new(RwLock::new(duthub_mcp::i18n::McpLocale::from_setting(
            &settings.appearance.language,
        )));

        let auth = AgentAccessRuntime::from_settings(settings.agent_access.clone());
        let access = Arc::new(AccessContext::new(auth, leases.clone(), audit.clone()));

        let hid_backend: Arc<dyn HidBackend> = options
            .hid_backend
            .unwrap_or_else(|| Arc::new(MockHidBackend::default()));
        let probes = Arc::new(ProbeHost::new(hid_backend, options.artifact_root.clone()));

        // Created before the services that raise alerts so they share one stream.
        let (events_tx, _) = broadcast::channel(DAEMON_EVENT_CAPACITY);
        let holds = Arc::new(HoldLeaseManager::new(
            control.clone(),
            Some((alerts.clone(), events_tx.clone())),
        ));

        let mcp_state = Arc::new(RuntimeMcpState::new(
            config.clone(),
            device.clone(),
            snapshot.clone(),
            control.clone(),
            approval.clone(),
            heartbeat.clone(),
            media_urls,
            media_ops,
            alerts.clone(),
            probes.clone(),
            handle.clone(),
            locale.clone(),
            options.work_dir.clone(),
            options.artifact_root.clone(),
            Some(access.clone()),
            tools_config.clone(),
            events_tx.clone(),
        ));

        let agent_events: Arc<dyn HostEvents> = Arc::new(AgentEventBridge {
            tx: events_tx.clone(),
        });
        let agents = Arc::new(Mutex::new(HostManager::new(
            options.work_dir.clone(),
            mcp_state.clone(),
            access.clone(),
            Some(agent_events),
        )));

        let relay_probe = Arc::new(ControlRelayProbe::new(control.clone()));
        let relay_watch = Arc::new(RelayWatchService::new(relay_probe.clone()));
        let device_watch = Arc::new(DeviceWatchService::new(Arc::new(RealDeviceProbe)));

        let core = Arc::new(Self {
            runtime,
            handle,
            epoch,
            config,
            secrets: options.secrets,
            audit,
            leases,
            quota,
            device,
            control,
            approval,
            heartbeat,
            relay_watch,
            device_watch,
            relay_probe,
            alerts,
            snapshot,
            tools_config,
            locale,
            access,
            probes,
            holds,
            media,
            mcp_state,
            mcp_handles: Mutex::new(McpRuntimeHandles::default()),
            mcp_main_endpoint: OnceLock::new(),
            a2a: Mutex::new(None),
            agents,
            usb_shells: Arc::new(Mutex::new(HashMap::new())),
            tools: Arc::new(Mutex::new(ToolInstallCenter::new())),
            events_tx,
            scheduler_stop: Arc::new(AtomicBool::new(false)),
            scheduler_ticks: Arc::new(AtomicU64::new(0)),
            scheduler_task: Mutex::new(None),
            device_bus_task: Mutex::new(None),
            watch_thread: Mutex::new(None),
            shut_down: AtomicBool::new(false),
        });

        // Apply initial config to every subsystem.
        core.apply_duts_side_effects(&duts);
        core.apply_settings_side_effects(&settings);
        core.refresh_mcp_snapshot();

        if options.start_protocol_servers {
            let state_dyn: Arc<dyn McpState> = core.mcp_state.clone();
            let handles = spawn_mcp_runtime(
                &state_dyn,
                Some(core.mcp_state.clone()),
                Some(&core.access),
                settings.agent_access.http_port,
                settings.agent_access.lan_access,
                settings.agent_access.listeners.clone(),
                core.snapshot.clone(),
                core.config.work_dir(),
                &core.mcp_main_endpoint,
            );
            *lock_unpoisoned(&core.mcp_handles) = handles;

            let a2a_rt =
                A2aRuntime::start_with_handle(&duts, &settings, core.mcp_state.clone(), handle_ref);
            *lock_unpoisoned(&core.a2a) = Some(a2a_rt);
        }

        core.spawn_device_event_pump();
        core.spawn_scheduler();
        if options.start_device_watchers {
            core.spawn_watch_thread();
        }

        Ok(core)
    }

    /// Startup epoch (Unix ms) identifying this daemon instance.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    #[must_use]
    pub fn runtime_handle(&self) -> &tokio::runtime::Handle {
        &self.handle
    }

    #[must_use]
    pub fn config(&self) -> &Arc<ConfigStore> {
        &self.config
    }

    #[must_use]
    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.secrets
    }

    #[must_use]
    pub fn audit(&self) -> &Arc<AuditSink> {
        &self.audit
    }

    #[must_use]
    pub fn leases(&self) -> &Arc<ControlLeaseManager> {
        &self.leases
    }

    #[must_use]
    pub fn quota(&self) -> &Arc<DutQuota> {
        &self.quota
    }

    #[must_use]
    pub fn device(&self) -> &Arc<DeviceService> {
        &self.device
    }

    #[must_use]
    pub fn control(&self) -> &Arc<ControlService> {
        &self.control
    }

    #[must_use]
    pub fn approval(&self) -> &Arc<ApprovalManager> {
        &self.approval
    }

    #[must_use]
    pub fn heartbeat(&self) -> &Arc<HeartbeatService> {
        &self.heartbeat
    }

    #[must_use]
    pub fn alerts(&self) -> &Arc<Mutex<AlertCenter>> {
        &self.alerts
    }

    #[must_use]
    pub fn probes(&self) -> &Arc<ProbeHost> {
        &self.probes
    }

    #[must_use]
    pub fn holds(&self) -> &Arc<HoldLeaseManager> {
        &self.holds
    }

    #[must_use]
    pub fn media(&self) -> &Arc<Mutex<MediaManager>> {
        &self.media
    }

    #[must_use]
    pub fn agents(&self) -> &Arc<Mutex<HostManager>> {
        &self.agents
    }

    #[must_use]
    pub fn usb_shells(&self) -> &Arc<Mutex<HashMap<String, UsbShellSession>>> {
        &self.usb_shells
    }

    #[must_use]
    pub fn tools(&self) -> &Arc<Mutex<ToolInstallCenter>> {
        &self.tools
    }

    #[must_use]
    pub fn mcp_state(&self) -> &Arc<RuntimeMcpState> {
        &self.mcp_state
    }

    #[must_use]
    pub fn access(&self) -> &Arc<AccessContext> {
        &self.access
    }

    /// Subscribe to the unified daemon event stream.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// Total number of 50 ms scheduler ticks completed since startup.
    #[must_use]
    pub fn scheduler_ticks(&self) -> u64 {
        self.scheduler_ticks.load(Ordering::Relaxed)
    }

    /// Current configuration snapshot including resource conflict analysis.
    #[must_use]
    pub fn config_snapshot(&self) -> ConfigSnapshot {
        self.config.snapshot()
    }

    /// Describe one `DutNode` topology, capabilities, and available recipes.
    pub fn describe_node(&self, dut_id: &str) -> Result<DutNodeSummary, ConfigError> {
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| ConfigError::NotFound(dut_id.to_owned()))?;
        Ok(DutNode::new(&duts, dut).summary())
    }

    /// Plan and run a compound `DutNode` recipe on `dut_id` as the local operator.
    pub fn run_node_recipe(
        &self,
        dut_id: &str,
        recipe: NodeRecipe,
        hold_ms: u64,
        off_ms: u64,
    ) -> Result<Vec<RecipeStep>, String> {
        self.mcp_state.node_run_recipe(
            dut_id,
            recipe,
            hold_ms,
            off_ms,
            duthub_core::lease::WriteIdentity::gui(),
        )
    }

    /// Commit `settings.json`, run the side-effect chain, and broadcast `ConfigChanged`.
    pub fn commit_settings(
        &self,
        settings: SettingsFile,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let revisions = self.config.commit_settings(settings, base_revision)?;
        let saved = self.config.settings();
        self.apply_settings_side_effects(&saved);
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Settings,
            revisions,
        });
        Ok(revisions)
    }

    /// Commit `duts.json`, run the side-effect chain, and broadcast `ConfigChanged`.
    pub fn commit_duts(
        &self,
        duts: DutsFile,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, Vec<ResourceConflict>), ConfigError> {
        let (revisions, conflicts) = self.config.commit_duts(duts, base_revision)?;
        let saved = self.config.duts();
        self.apply_duts_side_effects(&saved);
        self.refresh_mcp_snapshot();
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok((revisions, conflicts))
    }

    /// Insert or update a single DUT record without clobbering siblings.
    pub fn upsert_dut(
        &self,
        dut: DutConfig,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, Vec<ResourceConflict>), ConfigError> {
        let (revisions, conflicts) = self.config.upsert_dut(dut, base_revision)?;
        let duts = self.config.duts();
        self.apply_duts_side_effects(&duts);
        self.refresh_mcp_snapshot();
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok((revisions, conflicts))
    }

    /// Remove a single DUT record and stop its runtime actors.
    pub fn remove_dut(
        &self,
        dut_id: &str,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let revisions = self.config.remove_dut(dut_id, base_revision)?;
        let _ = lock_unpoisoned(&self.agents).stop_and_join(dut_id, Duration::from_secs(3));
        let _ = self.device.close_session(dut_id);
        if let Some(a2a) = lock_unpoisoned(&self.a2a).as_ref() {
            a2a.stop_dut(dut_id);
        }
        let duts = self.config.duts();
        self.apply_duts_side_effects(&duts);
        self.refresh_mcp_snapshot();
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok(revisions)
    }

    /// Update alert preferences for a single DUT.
    pub fn set_dut_alerts(
        &self,
        dut_id: &str,
        alerts: AlertSettings,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let revisions = self.config.set_dut_alerts(dut_id, alerts, base_revision)?;
        let duts = self.config.duts();
        self.sync_alert_settings(&duts);
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok(revisions)
    }

    /// Start an Agent session on `dut_id` using the daemon's current settings and secret store.
    pub fn start_agent_session(&self, dut_id: &str) -> Result<Option<Arc<SessionView>>, String> {
        let settings = self.config.settings();
        let binding = duthub_agent::host::model_env::resolve_binding_with_store(
            &settings,
            self.secrets.as_ref(),
        )?;
        let mut mgr = lock_unpoisoned(&self.agents);
        mgr.start(dut_id, binding).map_err(|err| err.to_string())?;
        Ok(mgr.view(dut_id))
    }

    fn count_active_agents(&self) -> usize {
        let duts = self.config.duts();
        let mgr = lock_unpoisoned(&self.agents);
        duts.duts
            .iter()
            .filter_map(|dut| mgr.view(&dut.id))
            .filter(|view| {
                !matches!(
                    view.status(),
                    SessionStatus::Stopped | SessionStatus::Failed(_)
                )
            })
            .count()
    }

    /// Whether the daemon has active non-idle work that prevents idle exit.
    #[must_use]
    pub fn has_active_work(&self) -> bool {
        let agents_active = self.count_active_agents() > 0;
        let media_recording = lock_unpoisoned(&self.media).has_active_recordings();
        let holds_active = self.holds.active_count() > 0;
        let tools_installing = lock_unpoisoned(&self.tools).any_active();
        agents_active || media_recording || holds_active || tools_installing
    }

    /// Snapshot status summary for `daemon.status`.
    #[must_use]
    pub fn status(&self) -> DaemonStatus {
        let active_sessions = self.device.sessions().len();
        let active_agents = self.count_active_agents();
        let active_recordings = lock_unpoisoned(&self.media).has_active_recordings();
        let active_holds = self.holds.active_count();
        DaemonStatus {
            epoch: self.epoch,
            revision: self.config.revisions().overall,
            active_sessions,
            active_agents,
            active_recordings,
            active_holds,
            scheduler_ticks: self.scheduler_ticks(),
            has_active_work: self.has_active_work(),
        }
    }

    /// Apply all side effects triggered when `settings.json` changes.
    fn apply_settings_side_effects(&self, settings: &SettingsFile) {
        *write_unpoisoned(&self.locale) =
            duthub_mcp::i18n::McpLocale::from_setting(&settings.appearance.language);
        {
            let mut tools = lock_unpoisoned(&self.tools_config);
            tools.flash_tools.clone_from(&settings.flash_tools);
            tools
                .adb_executable
                .clone_from(&settings.tools.adb_executable);
        }
        lock_unpoisoned(&self.media).update_settings(settings.tools.capture.clone());
        self.access.auth.update(settings.agent_access.clone());
        self.sync_device_watch_targets(&self.config.duts(), settings);
    }

    /// Apply all side effects triggered when `duts.json` changes.
    fn apply_duts_side_effects(&self, duts: &DutsFile) {
        for dut in &duts.duts {
            let mut resolved = dut.clone();
            resolved.relay = duts.resolve_relay(&dut.relay);
            self.control.register_dut(resolved);
            self.heartbeat.register(&dut.id, dut.heartbeat.clone());
        }
        self.sync_alert_settings(duts);
        self.relay_watch.sync_boards(&duts.relay_boards);
        lock_unpoisoned(&self.media).reconcile_bindings(&duts.duts);
        self.probes.reconcile_duts(duts);
        self.mcp_state.reconcile_dut_dir_alerts(duts);
        // The monitor reads one bound channel per board; an empty map turns
        // every probe into `Unsupported` (legacy `sync_relay_watch` behavior).
        self.relay_probe
            .set_channels(&board_probe_channels(&duts.relay_boards, &duts.duts));
        let settings = self.config.settings();
        self.sync_device_watch_targets(duts, &settings);
    }

    fn sync_alert_settings(&self, duts: &DutsFile) {
        lock_unpoisoned(&self.alerts).set_dut_settings(&duts.alerts_by_dut);
    }

    fn sync_device_watch_targets(&self, duts: &DutsFile, settings: &SettingsFile) {
        let mut media_targets = Vec::new();
        let mut usb_targets = Vec::new();
        for dut in &duts.duts {
            for (source, label, input) in [
                (MediaSource::Hdmi, "HDMI", &dut.media.hdmi),
                (MediaSource::Camera, "Camera", &dut.media.camera),
            ] {
                if input.has_video() {
                    media_targets.push(WatchedMedia {
                        dut_id: dut.id.clone(),
                        dut_name: dut.name.clone(),
                        source,
                        source_label: label.to_owned(),
                        video: input.video.clone(),
                    });
                }
            }
            if dut.adb.mode != "disabled" && !dut.adb.serial.trim().is_empty() {
                usb_targets.push(WatchedUsb {
                    dut_id: dut.id.clone(),
                    dut_name: dut.name.clone(),
                    tool: dut.adb.tool.clone(),
                    serial: dut.adb.serial.clone(),
                });
            }
        }
        let adb_exe =
            duthub_tooldown::resolve::effective_spec(&settings.tools.adb_executable, "adb");
        let hdc_exe =
            duthub_tooldown::resolve::effective_spec(&settings.tools.hdc_executable, "hdc");
        self.device_watch.sync_targets(
            media_targets,
            usb_targets,
            settings.tools.capture.clone(),
            adb_exe,
            hdc_exe,
        );
    }

    /// Refresh the shared MCP snapshot from live `ConfigStore` + `DeviceService`.
    pub fn refresh_mcp_snapshot(&self) {
        let duts = self.config.duts();
        let mut snap_duts = Vec::with_capacity(duts.duts.len());
        for dut in &duts.duts {
            let source = self
                .device
                .session_source(&dut.id)
                .map_or_else(|| "idle".to_owned(), str::to_owned);
            let resolved_relay = duts.resolve_relay(&dut.relay);
            let relay_brief = match &resolved_relay {
                RelayConfig::Disabled => None,
                RelayConfig::UsbSerial {
                    node,
                    driver,
                    channels,
                    ..
                } => {
                    let brief_channels = RelayChannelsBrief {
                        power: channels.power,
                        reset: channels.reset,
                        recovery: channels.recovery,
                        maskrom: channels.maskrom,
                        power_key: channels.power_key,
                    };
                    let capabilities = brief_channels.capabilities();
                    Some(RelayBrief {
                        mode: "usb_serial".into(),
                        board_id: match &dut.relay {
                            RelayConfig::UsbBoard { board_id, .. } => Some(board_id.clone()),
                            _ => None,
                        },
                        board_name: None,
                        node: Some(node.clone()),
                        driver: Some(driver.clone()),
                        power_outlet: None,
                        channels: brief_channels,
                        capabilities,
                    })
                }
                RelayConfig::SnmpPdu { snmp, outlets } => Some(RelayBrief {
                    mode: "snmp_pdu".into(),
                    board_id: None,
                    board_name: None,
                    node: Some(snmp.address.clone()),
                    driver: None,
                    power_outlet: Some(outlets.power),
                    channels: RelayChannelsBrief::default(),
                    capabilities: vec!["power".into()],
                }),
                RelayConfig::UsbBoard { board_id, .. } => Some(RelayBrief {
                    mode: "usb_board".into(),
                    board_id: Some(board_id.clone()),
                    board_name: None,
                    node: None,
                    driver: None,
                    power_outlet: None,
                    channels: RelayChannelsBrief::default(),
                    capabilities: Vec::new(),
                }),
            };
            snap_duts.push(SnapshotDut {
                dut_id: dut.id.clone(),
                name: dut.name.clone(),
                source,
                serial: SerialBindInfo {
                    host: dut.serial.host.clone(),
                    port: dut.serial.port.clone(),
                    baud: dut.serial.baud,
                    format: dut.serial.format.clone(),
                },
                adb_serial: (!dut.adb.serial.trim().is_empty()).then(|| dut.adb.serial.clone()),
                relay: relay_brief,
                mcp_label: None,
                lines: Vec::new(),
            });
        }
        let mut guard = lock_unpoisoned(&self.snapshot);
        guard.version = 1;
        guard.ts_unix_ms = unix_ms();
        guard.duts = snap_duts;
        guard.artifact_root = Some(self.config.work_dir().to_path_buf());
    }

    fn spawn_device_event_pump(self: &Arc<Self>) {
        let mut rx = self.device.subscribe();
        let tx = self.events_tx.clone();
        let stop = self.scheduler_stop.clone();
        let task = self.handle.spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv().await {
                    Ok(envelope) => {
                        let _ = tx.send(DaemonEvent::Serial { envelope });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        *lock_unpoisoned(&self.device_bus_task) = Some(task);
    }

    fn spawn_scheduler(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let stop = self.scheduler_stop.clone();
        let task = self.handle.spawn(async move {
            let mut interval = tokio::time::interval(SCHEDULER_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_snapshot = Instant::now();
            loop {
                interval.tick().await;
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(core) = weak.upgrade() else {
                    break;
                };
                core.run_scheduler_tick(&mut last_snapshot);
            }
        });
        *lock_unpoisoned(&self.scheduler_task) = Some(task);
    }

    fn spawn_watch_thread(self: &Arc<Self>) {
        let relay_watch = self.relay_watch.clone();
        let device_watch = self.device_watch.clone();
        let stop = self.scheduler_stop.clone();
        let handle = std::thread::Builder::new()
            .name("duthubd-watch".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let now = unix_ms();
                    let _ = relay_watch.tick_at(now);
                    let _ = device_watch.tick_at(now);
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
            .ok();
        *lock_unpoisoned(&self.watch_thread) = handle;
    }

    fn run_scheduler_tick(&self, last_snapshot: &mut Instant) {
        self.scheduler_ticks.fetch_add(1, Ordering::Relaxed);

        let duts = self.config.duts();

        // 1. Media capture demand ledger & op queue.
        lock_unpoisoned(&self.media).tick(&duts.duts);

        // 2. Heartbeat probes and alert drain.
        let _ = self.heartbeat.tick();
        for hb_alert in self.heartbeat.drain_alerts() {
            let text = AlertText::templated(
                AlertCode::HeartbeatLost,
                vec![
                    ("dut".into(), hb_alert.dut_id.clone()),
                    ("detail".into(), hb_alert.message),
                ],
            );
            self.push_alert(
                &hb_alert.dut_id,
                AlertSource::Heartbeat,
                AlertLevel::Warning,
                text,
            );
        }

        // 3. Agent host tick.
        let _ = lock_unpoisoned(&self.agents).tick();

        // 4. Relay watch events.
        for event in self.relay_watch.drain_events() {
            match event.state {
                RelayBoardState::Offline => {
                    let text = AlertText::templated(
                        AlertCode::RelayBoardOffline,
                        vec![
                            ("board".into(), event.name),
                            ("detail".into(), event.detail),
                        ],
                    );
                    self.push_alert(
                        &event.board_id,
                        AlertSource::Relay,
                        AlertLevel::Warning,
                        text,
                    );
                }
                RelayBoardState::Online | RelayBoardState::Recovered => {
                    self.resolve_alert(&event.board_id, AlertSource::Relay);
                }
                RelayBoardState::Unobservable => {}
            }
        }

        // 5. Device watch events (HDMI/camera & ADB/HDC disconnects).
        for event in self.device_watch.drain_events() {
            match event {
                DeviceWatchEvent::MediaOffline {
                    dut_id,
                    dut_name,
                    source_label,
                    device_name,
                } => {
                    let text = AlertText::templated(
                        AlertCode::MediaDisconnected,
                        vec![
                            ("dut".into(), dut_name),
                            ("source".into(), source_label),
                            ("device".into(), device_name),
                        ],
                    );
                    self.push_alert(&dut_id, AlertSource::Media, AlertLevel::Warning, text);
                }
                DeviceWatchEvent::MediaRecovered { dut_id, .. } => {
                    self.resolve_alert(&dut_id, AlertSource::Media);
                }
                DeviceWatchEvent::UsbOffline {
                    dut_id,
                    dut_name,
                    tool,
                    serial,
                } => {
                    let text = AlertText::templated(
                        AlertCode::UsbDebugDisconnected,
                        vec![
                            ("dut".into(), dut_name),
                            ("tool".into(), tool),
                            ("serial".into(), serial),
                        ],
                    );
                    self.push_alert(&dut_id, AlertSource::UsbDebug, AlertLevel::Warning, text);
                }
                DeviceWatchEvent::UsbRecovered { dut_id, .. } => {
                    self.resolve_alert(&dut_id, AlertSource::UsbDebug);
                }
            }
        }

        // 6. Tool install completions.
        for finished in lock_unpoisoned(&self.tools).drain() {
            let InstallFinished { tool, outcome, .. } = finished;
            let (ok, message) = match outcome {
                Ok(done) => (true, format!("installed: {done:?}")),
                Err(err) => (false, format!("{err:?}")),
            };
            let _ = self.events_tx.send(DaemonEvent::ToolProgress {
                tool_id: tool.to_owned(),
                ok,
                message,
            });
        }

        // 7. Throttled MCP snapshot refresh (250 ms).
        if last_snapshot.elapsed() >= SNAPSHOT_INTERVAL {
            self.refresh_mcp_snapshot();
            *last_snapshot = Instant::now();
        }
    }

    fn push_alert(&self, dut_id: &str, source: AlertSource, level: AlertLevel, text: AlertText) {
        let _ = report_alert(&self.alerts, &self.events_tx, dut_id, source, level, text);
    }

    fn resolve_alert(&self, dut_id: &str, source: AlertSource) {
        withdraw_alert(&self.alerts, &self.events_tx, dut_id, source);
    }

    /// Hand the orphaned folder named after `dut_id` over to that DUT, as the
    /// operator requested from the folder-ownership alert. The orphan
    /// condition is re-checked here, so a folder owned by another configured
    /// DUT is never handed over.
    ///
    /// Returns the removed owner, or `None` when the DUT already owns the
    /// folder.
    pub fn takeover_dut_directory(
        &self,
        dut_id: &str,
    ) -> Result<Option<OrphanedDir>, TakeoverDirError> {
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|dut| dut.id == dut_id)
            .ok_or_else(|| TakeoverDirError::DutNotFound(dut_id.to_owned()))?;
        let live: Vec<&str> = duts.duts.iter().map(|dut| dut.id.as_str()).collect();
        let Some(root) = self.mcp_state.dut_artifact_root() else {
            return Err(TakeoverDirError::Directory(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "artifact root is unavailable",
            )));
        };
        let taken = duthub_core::dut_artifacts::take_over_orphaned_dir(
            &root,
            &dut.id,
            &dut.name,
            &live,
        )?;
        if let Some(previous) = &taken {
            tracing::warn!(
                dut_id = %dut.id,
                directory = %previous.directory,
                previous_owner = %previous.owner,
                "operator handed the orphaned DUT directory over to the configured DUT"
            );
            // The folder is usable now, so recompute everything that opens it.
            self.apply_duts_side_effects(&duts);
        }
        Ok(taken)
    }

    /// Execute the strict 9-step ordered shutdown sequence (idempotent):
    /// 1. Notify connected clients (`DaemonStopping`).
    /// 2. Release all `HoldLease`s and join hold worker threads (relay OFF before teardown).
    /// 3. Stop media capture / recordings (`MediaManager::stop_all`).
    /// 4. Stop `OpenOCD` sessions and HID handles (`ProbeHost::shutdown`).
    /// 5. Stop all hosted Agents (`HostManager::stop_all`).
    /// 6. Shut down A2A HTTP listeners.
    /// 7. Shut down MCP HTTP listeners and flush final snapshot.
    /// 8. Close all serial & USB-shell sessions cleanly so raw logs finish writing.
    /// 9. Stop watch thread and cancel scheduler / device event pump tasks.
    pub fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }

        // Step 1: Notify online subscribers before tearing down resources.
        let _ = self.events_tx.send(DaemonEvent::DaemonStopping);

        // Step 2: Release every active relay hold lease so channels return OFF.
        self.holds.release_all();

        // Step 3: Stop media recordings & ffmpeg subprocesses.
        lock_unpoisoned(&self.media).stop_all();

        // Step 4: Stop OpenOCD probe sessions.
        self.probes.shutdown();

        // Step 5: Stop hosted Agent sessions (consumers of MCP/A2A).
        lock_unpoisoned(&self.agents).stop_all();

        // Step 6: Stop A2A listeners.
        if let Some(mut a2a) = lock_unpoisoned(&self.a2a).take() {
            a2a.shutdown();
        }

        // Step 7: Flush final snapshot and shut down MCP HTTP listeners.
        self.refresh_mcp_snapshot();
        lock_unpoisoned(&self.mcp_handles).shutdown();

        // Step 8: Close serial and USB shell sessions so raw RX/TX logs flush cleanly.
        let open_sessions = self.device.sessions();
        for session in open_sessions {
            let _ = self.device.close_session(&session.dut_id);
        }
        {
            let mut shells = lock_unpoisoned(&self.usb_shells);
            for (_, mut shell) in shells.drain() {
                shell.close();
            }
        }

        // Step 9: Signal watch thread and cancel scheduler + device event pump.
        self.scheduler_stop.store(true, Ordering::Release);
        if let Some(task) = lock_unpoisoned(&self.scheduler_task).take() {
            task.abort();
        }
        if let Some(task) = lock_unpoisoned(&self.device_bus_task).take() {
            task.abort();
        }
        if let Some(handle) = lock_unpoisoned(&self.watch_thread).take() {
            let _ = handle.join();
        }
    }

    /// Config root path for diagnostics.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        self.config.config_dir()
    }
}

/// Push an alert the shared center accepted to every connected thin client. An
/// alert that is only queued stays invisible until a client reconnects and
/// reads the pending list. The caller must already have released the center's
/// lock, so clients handle the event without waiting on the queue it came from.
pub(crate) fn emit_alert(
    events_tx: &broadcast::Sender<DaemonEvent>,
    accepted: Result<AlertItem, ReportRejection>,
) -> Result<AlertItem, ReportRejection> {
    if let Ok(item) = &accepted {
        let _ = events_tx.send(DaemonEvent::Alert { item: item.clone() });
    }
    accepted
}

/// Report into the shared alert center and push the item to connected thin
/// clients when it is accepted.
pub(crate) fn report_alert(
    alerts: &Mutex<AlertCenter>,
    events_tx: &broadcast::Sender<DaemonEvent>,
    dut_id: &str,
    source: AlertSource,
    level: AlertLevel,
    text: AlertText,
) -> Result<AlertItem, ReportRejection> {
    let accepted = lock_unpoisoned(alerts).report_text_for(dut_id, source, level, text);
    emit_alert(events_tx, accepted)
}

/// Drop every pending alert of `source` on `dut_id` and tell connected thin
/// clients, so a condition that went away also leaves their screens. The dedup
/// state is cleared the same way, which lets a later report raise again.
pub(crate) fn withdraw_alert(
    alerts: &Mutex<AlertCenter>,
    events_tx: &broadcast::Sender<DaemonEvent>,
    dut_id: &str,
    source: AlertSource,
) {
    let mut center = lock_unpoisoned(alerts);
    center.clear_dedup_for(dut_id, source);
    let dropped = center.drop_source_for(dut_id, source);
    drop(center);
    if dropped > 0 {
        let _ = events_tx.send(DaemonEvent::AlertResolved {
            dut_id: dut_id.to_owned(),
            source,
        });
    }
}

impl Drop for DaemonCore {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_core::keys::MemorySecretStore;
    use duthub_core::model::{
        AdbConfig, DutA2aConfig, DutMediaConfig, FlashConfig, HidConfig, McpConfig, OpenOcdConfig,
        RelayChannels, RelayConfig, SerialConfig,
    };
    use duthub_hid::HidDeviceInfo;

    fn test_options(dir: &Path) -> DaemonOptions {
        let config_dir = dir.join(".duthub");
        let work_dir = config_dir.join("data");
        let artifact_root = dir.to_path_buf();
        DaemonOptions {
            config_dir,
            work_dir,
            artifact_root,
            secrets: Arc::new(MemorySecretStore::default()),
            hid_backend: Some(Arc::new(MockHidBackend::with_devices(vec![
                HidDeviceInfo {
                    path: "mock://hid0".into(),
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                    serial: "SN-01".into(),
                    product_name: "Mock Keyboard".into(),
                    usage_page: 0x01,
                    usage: 0x06,
                },
            ]))),
            control_backend: None,
            start_protocol_servers: false,
            start_device_watchers: false,
            demo_delay_ms: 10,
        }
    }

    #[test]
    fn scheduler_ticks_independently_of_ui() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        std::thread::sleep(Duration::from_millis(220));
        let ticks = core.scheduler_ticks();
        assert!(
            ticks >= 2,
            "50ms Tokio scheduler must tick independently of any UI (observed {ticks})"
        );
        core.shutdown();
    }

    #[test]
    fn dut_node_describe_and_hid_inject_work_headlessly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");

        let dut = DutConfig {
            id: "board-a".into(),
            name: "Board A".into(),
            serial: SerialConfig {
                host: "local".into(),
                port: "COM9".into(),
                baud: 115_200,
                format: "8N1".into(),
                reference_log: None,
                reference_similarity: None,
                split_logs: false,
            },
            adb: AdbConfig::default(),
            relay: RelayConfig::UsbSerial {
                host: "local".into(),
                node: "COM25".into(),
                driver: "ch340".into(),
                channels: RelayChannels {
                    power: Some(1),
                    reset: Some(2),
                    recovery: Some(3),
                    maskrom: None,
                    power_key: None,
                },
            },
            mcp: McpConfig::StreamableHttp { url: String::new() },
            a2a: DutA2aConfig::default(),
            flash: FlashConfig::default(),
            media: DutMediaConfig::default(),
            heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig {
                enabled: true,
                vendor_id: Some(0x1234),
                product_id: Some(0x5678),
                ..HidConfig::default()
            },
        };

        let rev = core.config().revisions().duts;
        let (_new_rev, conflicts) = core.upsert_dut(dut, Some(rev)).expect("upsert dut");
        assert_eq!(conflicts.len(), 0);

        let summary = core.describe_node("board-a").expect("describe node");
        assert_eq!(summary.dut_id, "board-a");
        assert!(summary.recipes.contains(&NodeRecipe::Reboot));
        assert!(summary.recipes.contains(&NodeRecipe::RebootIntoLoader));

        let hid_res = core
            .mcp_state()
            .hid_exec(
                "board-a",
                "type_text",
                Some("hi"),
                None,
                None,
                None,
                None,
                duthub_core::lease::WriteIdentity::gui(),
            )
            .expect("hid inject succeeds");
        // Two ASCII chars -> 4 HID keyboard packets (press+release each) * 9 bytes = 36 bytes.
        assert_eq!(hid_res.reports_sent, 36);

        core.shutdown();
    }
}
