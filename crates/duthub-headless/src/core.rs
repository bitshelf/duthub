//! Transport-agnostic [`DaemonCore`] owning all hardware, protocol, agent,
//! configuration, alert, and scheduling subsystems.
//!
//! `DaemonCore` has zero dependency on IPC framing (`duthub-proto` / `duthub-ipc`
//! / `duthub-remote`), platform FFI (`duthub-platform`), or GPUI (`gpui-kit`).
//! `apps/duthubd` wraps `DaemonCore` with local IPC, SSH `bridge`, single-instance
//! guards, and OS secret/HID backends.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use duthub_agent::host::{BindingSource, HostEvents, HostManager, SessionStatus, SessionView};
use duthub_control::Ch340RelayDriver;
use duthub_core::agent_access::{
    AgentAccessRuntime, AgentCredential, AgentListener, DutAction, EndpointScope, generate_token,
};
use duthub_core::agent_config::AgentDefinition;
use duthub_core::alerts::{
    AlertCenter, AlertCode, AlertItem, AlertLevel, AlertSource, AlertText, ReportRejection,
};
use duthub_core::audit::AuditSink;
use duthub_core::domain::{DomainTopology, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID};
use duthub_core::dut_artifacts::OrphanedDir;
use duthub_core::dut_quota::DutQuota;
use duthub_core::ipc::{
    ChunkStyle, EventEnvelope, GarbleLevel, SERIAL_CONNECTED_NOTICE, ScreenSnapshot, UiEvent,
};
use duthub_core::keys::SecretStore;
use duthub_core::lease::{ControlLeaseManager, WriteIdentity};
use duthub_core::model::{
    AlertSettings, DEFAULT_AUX_CAPTURE_DESC, DEFAULT_CAMERA_CAPTURE_DESC,
    DEFAULT_HDMI_CAPTURE_DESC, DutConfig, DutsFile, RelayChannels, RelayConfig, SettingsFile,
};
use duthub_core::node::{DutNode, DutNodeSummary, NodeRecipe, RecipeStep, ResourceConflict};
use duthub_core::util::{lock_unpoisoned, unix_ms, write_unpoisoned};
use duthub_core::{ApprovalManager, ControlBackend};
use duthub_device::control::{ControlRelayProbe, ControlService};
use duthub_device::heartbeat::HeartbeatService;
use duthub_device::relay_watch::{RelayBoardState, RelayWatchService, board_probe_channels};
use duthub_device::usb_shell::UsbShellSession;
use duthub_device::{DeviceService, SerialLogOptions};
use duthub_hid::{HidBackend, MockHidBackend};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::snapshot::{SnapshotDut, SnapshotLine, StateSnapshot};
use duthub_mcp::state::{
    CaptureBrief, McpState, RelayBrief, RelayChannelsBrief, RelayKeyBrief, SerialBindInfo,
};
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

/// Default network interface provider using UDP route probes when no OS adapter
/// enumerator is injected by the host binary.
#[derive(Debug, Default)]
struct ProbeFallbackNetworkProvider;

impl duthub_core::net::NetworkInterfaceProvider for ProbeFallbackNetworkProvider {
    fn list_interfaces(&self) -> Vec<duthub_core::net::HostNetworkInterface> {
        duthub_mcp::transport::probe_fallback_interfaces()
    }
}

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
    /// Optional live host network interface provider (defaults to UDP route-probe fallback).
    pub network_provider: Option<Arc<dyn duthub_core::net::NetworkInterfaceProvider>>,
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

/// One transcript item emitted inside [`DaemonEvent::AgentTranscript`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptEventEntry {
    pub kind: String,
    pub text: String,
    pub at_unix_ms: u64,
}

/// Failure of [`DaemonCore::takeover_dut_directory`].
#[derive(Debug, Error)]
pub enum TakeoverDirError {
    #[error("DUT not found: {0}")]
    DutNotFound(String),
    #[error(transparent)]
    Directory(#[from] std::io::Error),
}

/// Failure of [`DaemonCore::start_boot_learning`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum BootLearnError {
    #[error("DUT not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("Boot learning is already in progress for DUT {0}")]
    Busy(String),
    #[error("{0}")]
    Failed(String),
}

struct BootLearningGuard<'a> {
    active: &'a Mutex<HashSet<String>>,
    dut_id: String,
}

impl Drop for BootLearningGuard<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(self.active).remove(&self.dut_id);
    }
}

/// Unified asynchronous events fanned out by [`DaemonCore::subscribe`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DaemonEvent {
    /// Serial event envelope from `DeviceService`.
    Serial { envelope: EventEnvelope },
    /// Live USB debug PTY terminal screen update.
    UsbShellScreen {
        dut_id: String,
        screen: ScreenSnapshot,
    },
    /// Configuration file changed on the daemon.
    ConfigChanged {
        config_kind: ConfigKind,
        revisions: ConfigRevisions,
    },
    /// New alert accepted by `AlertCenter`.
    Alert { item: AlertItem },
    /// Pending alerts dropped or suppressed for a `(dut_id, source)`.
    AlertResolved { dut_id: String, source: AlertSource },
    /// Agent session state updated.
    Agent {
        domain_id: String,
        status: String,
        detail: String,
    },
    /// Agent session transcript updated.
    AgentTranscript {
        domain_id: String,
        entries: Vec<TranscriptEventEntry>,
    },
    /// Tool download/install completion event.
    ToolProgress {
        tool_id: String,
        ok: bool,
        message: String,
    },
    /// Live byte progress update for an in-flight tool download.
    ToolDownloadBytes {
        tool_id: String,
        bytes_received: u64,
        bytes_total: Option<u64>,
    },
    /// Control lease or manual-takeover state changed.
    LeaseChanged { lease: crate::ops::LeaseView },
    /// Daemon is entering graceful shutdown.
    DaemonStopping,
}

/// Snapshot of one built-in downloadable tool's installation state.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatusSnapshot {
    pub id: String,
    pub name: String,
    pub version: String,
    pub installed: bool,
    pub installing: bool,
    pub bytes_received: u64,
    pub bytes_total: Option<u64>,
    pub effective_path: Option<String>,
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
    fn on_started(&self, domain: &str, session: &str) {
        let _ = self.tx.send(DaemonEvent::Agent {
            domain_id: domain.to_owned(),
            status: "started".to_owned(),
            detail: session.to_owned(),
        });
    }

    fn on_exited(&self, domain: &str, code: Option<i32>) {
        let _ = self.tx.send(DaemonEvent::Agent {
            domain_id: domain.to_owned(),
            status: "exited".to_owned(),
            detail: code.map_or_else(String::new, |c| format!("exit code {c}")),
        });
    }

    fn on_failed(&self, domain: &str, message: &str) {
        let _ = self.tx.send(DaemonEvent::Agent {
            domain_id: domain.to_owned(),
            status: "failed".to_owned(),
            detail: message.to_owned(),
        });
    }
}

/// Transport-agnostic headless core owning every daemon subsystem.
#[derive(Debug)]
struct ActiveBaudOverride {
    info: duthub_core::ipc::BaudOverrideInfo,
    expires_at: Instant,
    bound_lease_id: Option<String>,
    bound_lease_generation: Option<u64>,
}

/// Coordinates temporary, TTL-leased Agent baud-rate overrides against the
/// human-configured canonical `dut.serial.baud` baseline in `duts.json`.
#[derive(Debug)]
pub(crate) struct BaudOverrideManager {
    config: Arc<ConfigStore>,
    device: Arc<DeviceService>,
    audit: Arc<AuditSink>,
    entries: Mutex<HashMap<String, ActiveBaudOverride>>,
    last_configured_baud: Mutex<HashMap<String, u32>>,
}

impl BaudOverrideManager {
    fn new(config: Arc<ConfigStore>, device: Arc<DeviceService>, audit: Arc<AuditSink>) -> Self {
        Self {
            config,
            device,
            audit,
            entries: Mutex::new(HashMap::new()),
            last_configured_baud: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn active_info(&self, dut_id: &str) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        lock_unpoisoned(&self.entries)
            .get(dut_id)
            .map(|entry| entry.info.clone())
    }

    fn has_any(&self) -> bool {
        !lock_unpoisoned(&self.entries).is_empty()
    }

    fn configured_baud(&self, dut_id: &str) -> Result<u32, String> {
        self.config
            .duts()
            .duts
            .into_iter()
            .find(|dut| dut.id == dut_id)
            .map(|dut| dut.serial.baud)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))
    }

    /// Clear any active temporary override and its snapshot badge without touching hardware.
    fn clear_entry(&self, dut_id: &str) -> Option<ActiveBaudOverride> {
        let removed = lock_unpoisoned(&self.entries).remove(dut_id);
        if removed.is_some() {
            self.device.set_baud_override_badge(dut_id, None);
        }
        removed
    }

    /// Apply a temporary TTL-leased Agent baud override. Never mutates `duts.json`.
    pub(crate) fn apply_agent_override(
        &self,
        dut_id: &str,
        baud: u32,
        ttl_secs: u64,
        holder: Option<String>,
        reason: Option<String>,
        bound_lease: Option<(String, u64)>,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        if !duthub_core::model::is_valid_serial_baud(baud) {
            return Err(format!(
                "INVALID_BAUD: baud {baud} is outside {}..={}",
                duthub_core::model::MIN_SERIAL_BAUD,
                duthub_core::model::MAX_SERIAL_BAUD
            ));
        }
        let configured_baud = self.configured_baud(dut_id)?;
        let Some(previous_baud) = self.device.active_baud(dut_id) else {
            return Err(format!(
                "SESSION_NOT_OPEN: serial session for DUT '{dut_id}' is not open"
            ));
        };
        if baud == configured_baud {
            return self.revert_agent_override(dut_id, "agent_matched_configured");
        }
        if previous_baud != baud {
            self.device
                .set_baud_checked(dut_id, baud)
                .map_err(|err| format!("BAUD_SWITCH_FAILED: {err}"))?;
        }
        let clamped_ttl = ttl_secs.clamp(
            duthub_core::model::MIN_BAUD_OVERRIDE_TTL_SECS,
            duthub_core::model::MAX_BAUD_OVERRIDE_TTL_SECS,
        );
        let expires_at = Instant::now() + Duration::from_secs(clamped_ttl);
        let expires_at_unix_ms = unix_ms().saturating_add(clamped_ttl.saturating_mul(1_000));
        let info = duthub_core::ipc::BaudOverrideInfo {
            baud,
            configured_baud,
            expires_at_unix_ms,
            holder,
            reason,
        };
        let (bound_lease_id, bound_lease_generation) = match bound_lease {
            Some((id, generation)) => (Some(id), Some(generation)),
            None => (None, None),
        };
        lock_unpoisoned(&self.entries).insert(
            dut_id.to_owned(),
            ActiveBaudOverride {
                info: info.clone(),
                expires_at,
                bound_lease_id,
                bound_lease_generation,
            },
        );
        self.device
            .set_baud_override_badge(dut_id, Some(info.clone()));
        let detail = format!(
            "temporary override {previous_baud} -> {baud} (baseline {configured_baud}, ttl={clamped_ttl}s){}",
            info.reason
                .as_deref()
                .map_or_else(String::new, |r| format!(" reason={r}"))
        );
        self.device
            .emit_session_note(dut_id, &format!("[serial] [baud-override] {detail}"));
        self.audit.record(
            "serial.baud_override",
            None,
            None,
            Some(dut_id),
            duthub_core::audit::AuditOutcome::Ok,
            Some(&detail),
        );
        Ok(duthub_core::BaudSwitchOutcome {
            previous_baud,
            baud,
            configured_baud,
            applied_live: true,
            persisted: false,
            baud_override: Some(info),
        })
    }

    /// Revert any active temporary baud override back to the human-configured baseline.
    pub(crate) fn revert_agent_override(
        &self,
        dut_id: &str,
        reason: &str,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        let configured_baud = self.configured_baud(dut_id)?;
        let active_opt = self.device.active_baud(dut_id);
        let previous_baud = active_opt.unwrap_or(configured_baud);
        let had_override = self.clear_entry(dut_id).is_some();
        let mut applied_live = false;
        if let Some(active) = active_opt
            && active != configured_baud
        {
            self.device
                .set_baud_checked(dut_id, configured_baud)
                .map_err(|err| format!("BAUD_SWITCH_FAILED: {err}"))?;
            applied_live = true;
            self.device.emit_session_note(
                dut_id,
                &format!(
                    "[serial] [baud-override] reverted {active} -> {configured_baud} ({reason})"
                ),
            );
        }
        if had_override || applied_live {
            self.audit.record(
                "serial.baud_revert",
                None,
                None,
                Some(dut_id),
                duthub_core::audit::AuditOutcome::Ok,
                Some(&format!(
                    "reverted {previous_baud} -> {configured_baud} ({reason})"
                )),
            );
        }
        Ok(duthub_core::BaudSwitchOutcome {
            previous_baud,
            baud: configured_baud,
            configured_baud,
            applied_live,
            persisted: false,
            baud_override: None,
        })
    }

    /// Apply a human-initiated baud change (optionally persisted to `duts.json`).
    /// Clears any active temporary Agent override on `dut_id`.
    pub(crate) fn set_human_baud(
        &self,
        dut_id: &str,
        baud: u32,
        persist: bool,
    ) -> Result<
        (
            duthub_core::BaudSwitchOutcome,
            Option<crate::config::ConfigRevisions>,
        ),
        String,
    > {
        if !duthub_core::model::is_valid_serial_baud(baud) {
            return Err(format!(
                "INVALID_BAUD: baud {baud} is outside {}..={}",
                duthub_core::model::MIN_SERIAL_BAUD,
                duthub_core::model::MAX_SERIAL_BAUD
            ));
        }
        let configured_before = self.configured_baud(dut_id)?;
        let active_opt = self.device.active_baud(dut_id);
        let previous_baud = active_opt.unwrap_or(configured_before);
        let mut applied_live = false;
        if active_opt.is_some() {
            self.device
                .set_baud_checked(dut_id, baud)
                .map_err(|err| format!("BAUD_SWITCH_FAILED: {err}"))?;
            applied_live = true;
        }
        self.clear_entry(dut_id);
        let mut revisions = None;
        let mut persisted = false;
        let mut configured_after = configured_before;
        if persist {
            let revs = self
                .config
                .update_duts_internal(|file| {
                    if let Some(dut) = file.duts.iter_mut().find(|d| d.id == dut_id)
                        && dut.serial.baud != baud
                    {
                        dut.serial.baud = baud;
                        return true;
                    }
                    false
                })
                .map_err(|err| err.to_string())?;
            lock_unpoisoned(&self.last_configured_baud).insert(dut_id.to_owned(), baud);
            revisions = Some(revs);
            persisted = true;
            configured_after = baud;
        }
        self.audit.record(
            "serial.set_baud",
            None,
            None,
            Some(dut_id),
            duthub_core::audit::AuditOutcome::Ok,
            Some(&format!(
                "human baud {previous_baud} -> {baud} (persist={persist}, applied_live={applied_live})"
            )),
        );
        Ok((
            duthub_core::BaudSwitchOutcome {
                previous_baud,
                baud,
                configured_baud: configured_after,
                applied_live,
                persisted,
                baud_override: None,
            },
            revisions,
        ))
    }

    /// Collect DUTs whose override TTL expired (or silently prune closed sessions).
    pub(crate) fn collect_expired(&self, now: Instant) -> Vec<String> {
        let mut expired = Vec::new();
        let mut closed = Vec::new();
        {
            let entries = lock_unpoisoned(&self.entries);
            for (dut_id, entry) in entries.iter() {
                if self.device.active_baud(dut_id).is_none() {
                    closed.push(dut_id.clone());
                } else if now >= entry.expires_at {
                    expired.push(dut_id.clone());
                }
            }
        }
        for dut_id in closed {
            self.clear_entry(&dut_id);
        }
        expired
    }

    /// Collect DUTs whose override must revert because of a lease or Manual Takeover change.
    pub(crate) fn collect_for_lease_event(
        &self,
        event: &duthub_core::lease::LeaseChangeEvent,
    ) -> Vec<(String, &'static str)> {
        if !self.has_any() {
            return Vec::new();
        }
        let entries = lock_unpoisoned(&self.entries);
        if event.manual_control {
            return entries
                .keys()
                .map(|dut_id| (dut_id.clone(), "manual_takeover"))
                .collect();
        }
        let Some(entry) = entries.get(&event.status.dut_id) else {
            return Vec::new();
        };
        let Some(bound_id) = entry.bound_lease_id.as_deref() else {
            return Vec::new();
        };
        let _ = bound_id;
        let ended = event.status.phase == duthub_core::LeasePhase::Free
            || Some(event.status.generation) != entry.bound_lease_generation
            || event.status.holder.as_deref() == Some("GUI");
        if ended {
            vec![(event.status.dut_id.clone(), "control_lease_ended")]
        } else {
            Vec::new()
        }
    }

    /// Detect explicit human edits to `dut.serial.baud` inside `duts.json` without
    /// clobbering active temporary Agent overrides on unrelated saves.
    pub(crate) fn sync_configured_bauds(&self, duts: &DutsFile) -> Vec<(String, u32)> {
        let mut live_updates = Vec::new();
        let mut prev_map = lock_unpoisoned(&self.last_configured_baud);
        let current_ids: HashSet<String> = duts.duts.iter().map(|d| d.id.clone()).collect();
        prev_map.retain(|id, _| current_ids.contains(id));
        for dut in &duts.duts {
            let prev = prev_map.insert(dut.id.clone(), dut.serial.baud);
            if let Some(old_baud) = prev
                && old_baud != dut.serial.baud
            {
                self.clear_entry(&dut.id);
                if self
                    .device
                    .active_baud(&dut.id)
                    .is_some_and(|active| active != dut.serial.baud)
                {
                    live_updates.push((dut.id.clone(), dut.serial.baud));
                }
            }
        }
        live_updates
    }
}

pub struct DaemonCore {
    runtime: Option<tokio::runtime::Runtime>,
    handle: tokio::runtime::Handle,
    epoch: u64,
    artifact_root: PathBuf,
    config: Arc<ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    audit: Arc<AuditSink>,
    leases: Arc<ControlLeaseManager>,
    quota: Arc<DutQuota>,
    device: Arc<DeviceService>,
    baud_overrides: Arc<BaudOverrideManager>,
    control: Arc<ControlService>,
    approval: Arc<ApprovalManager>,
    heartbeat: Arc<HeartbeatService>,
    relay_probe: Arc<ControlRelayProbe>,
    relay_watch: Arc<RelayWatchService>,
    device_watch: Arc<DeviceWatchService>,
    alerts: Arc<Mutex<AlertCenter>>,
    snapshot: Arc<Mutex<StateSnapshot>>,
    tools_config: Arc<Mutex<RuntimeToolsConfig>>,
    locale: Arc<RwLock<duthub_mcp::i18n::McpLocale>>,
    access: Arc<AccessContext>,
    probes: Arc<ProbeHost>,
    holds: Arc<HoldLeaseManager>,
    media: Arc<Mutex<MediaManager>>,
    mcp_state: Arc<RuntimeMcpState>,
    network_provider: Arc<dyn duthub_core::net::NetworkInterfaceProvider>,
    mcp_handles: Mutex<McpRuntimeHandles>,
    mcp_main_endpoint: OnceLock<SocketAddr>,
    protocol_servers_started: AtomicBool,
    a2a: Mutex<Option<A2aRuntime>>,
    agents: Arc<Mutex<HostManager>>,
    last_transcript_lens: Mutex<HashMap<String, (u64, usize)>>,
    usb_shells: Arc<Mutex<HashMap<String, UsbShellSession>>>,
    tools: Arc<Mutex<ToolInstallCenter>>,
    last_tool_bytes: Mutex<HashMap<String, (u64, Option<u64>)>>,
    events_tx: broadcast::Sender<DaemonEvent>,
    scheduler_stop: Arc<AtomicBool>,
    scheduler_ticks: Arc<AtomicU64>,
    scheduler_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    device_bus_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    watch_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    boot_learning_duts: Mutex<HashSet<String>>,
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
        // Sweep orphaned `.tooldown-*` staging directories left behind by interrupted downloads.
        let _ = duthub_tooldown::install_center::sweep_staging_leftovers(
            &options.config_dir.join("tools"),
        );

        let artifact_root = options.artifact_root.clone();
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
        let resolved_capture = duthub_media::backend::resolved_capture_settings_in(
            &settings.tools.capture,
            Some(&config.config_dir().join("tools")),
        );
        let media = Arc::new(Mutex::new(MediaManager::new(
            options.artifact_root.clone(),
            quota.clone(),
            resolved_capture,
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

        let auth = AgentAccessRuntime::from_settings_and_topology(
            settings.agent_access.clone(),
            DomainTopology::from_duts(&duts),
        );
        let access = Arc::new(AccessContext::new(auth, leases.clone(), audit.clone()));

        let hid_backend: Arc<dyn HidBackend> = options
            .hid_backend
            .unwrap_or_else(|| Arc::new(MockHidBackend::default()));
        let probes = Arc::new(ProbeHost::new(hid_backend, options.artifact_root.clone()));

        let baud_overrides = Arc::new(BaudOverrideManager::new(
            config.clone(),
            device.clone(),
            audit.clone(),
        ));

        // Created before the services that raise alerts so they share one stream.
        let (events_tx, _) = broadcast::channel(DAEMON_EVENT_CAPACITY);
        {
            let tx_for_lease = events_tx.clone();
            let overrides_for_lease = baud_overrides.clone();
            let handle_for_lease = handle.clone();
            leases.set_change_callback(Arc::new(move |event| {
                let lease_view =
                    crate::ops::LeaseView::from_status(&event.status, event.manual_control);
                let _ = tx_for_lease.send(DaemonEvent::LeaseChanged { lease: lease_view });
                for (dut_id, reason) in overrides_for_lease.collect_for_lease_event(event) {
                    let mgr = overrides_for_lease.clone();
                    handle_for_lease.spawn_blocking(move || {
                        if let Err(err) = mgr.revert_agent_override(&dut_id, reason) {
                            tracing::warn!(%dut_id, %reason, %err, "failed to auto-revert baud override");
                        }
                    });
                }
            }));
        }
        let holds = Arc::new(HoldLeaseManager::new(
            control.clone(),
            Some((alerts.clone(), events_tx.clone())),
        ));

        let mcp_state = Arc::new(RuntimeMcpState::new(
            config.clone(),
            device.clone(),
            baud_overrides.clone(),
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

        let protocol_servers_enabled = options.start_protocol_servers;
        let network_provider: Arc<dyn duthub_core::net::NetworkInterfaceProvider> = options
            .network_provider
            .unwrap_or_else(|| Arc::new(ProbeFallbackNetworkProvider));
        let core = Arc::new(Self {
            runtime,
            handle,
            epoch,
            artifact_root,
            config,
            secrets: options.secrets,
            audit,
            leases,
            quota,
            device,
            baud_overrides,
            control,
            approval,
            heartbeat,
            relay_probe,
            relay_watch,
            device_watch,
            alerts,
            snapshot,
            tools_config,
            locale,
            access,
            probes,
            holds,
            media,
            mcp_state,
            network_provider,
            mcp_handles: Mutex::new(McpRuntimeHandles::default()),
            mcp_main_endpoint: OnceLock::new(),
            protocol_servers_started: AtomicBool::new(false),
            a2a: Mutex::new(None),
            agents,
            last_transcript_lens: Mutex::new(HashMap::new()),
            usb_shells: Arc::new(Mutex::new(HashMap::new())),
            tools: Arc::new(Mutex::new(ToolInstallCenter::new())),
            last_tool_bytes: Mutex::new(HashMap::new()),
            events_tx,
            scheduler_stop: Arc::new(AtomicBool::new(false)),
            scheduler_ticks: Arc::new(AtomicU64::new(0)),
            scheduler_task: Mutex::new(None),
            device_bus_task: Mutex::new(None),
            watch_thread: Mutex::new(None),
            boot_learning_duts: Mutex::new(HashSet::new()),
            shut_down: AtomicBool::new(false),
        });

        // Ensure every enabled DUT and domain has a dedicated MCP listener and
        // Bearer credential, and the built-in `root` global domain always has
        // `cred-domain-root`, before subsystems bind sockets or expose snapshots.
        core.ensure_dut_mcp_endpoints(&duts);
        core.ensure_domain_mcp_endpoints(&duts);
        let settings = core.config.settings();

        // Apply initial config to every subsystem.
        core.apply_duts_side_effects(&duts);
        core.apply_settings_side_effects(&settings);
        core.refresh_mcp_snapshot();

        if protocol_servers_enabled {
            let state_dyn: Arc<dyn McpState> = core.mcp_state.clone();
            let notifier: Arc<dyn duthub_mcp::notify::UserNotifier> = core.mcp_state.clone();
            let handles = spawn_mcp_runtime(
                &state_dyn,
                Some(&notifier),
                Some(&core.access),
                settings.agent_access.http_port,
                settings.agent_access.lan_access,
                &settings.agent_access.listeners,
                &duts.mcp_loopback_only_duts,
                &duts.mcp_loopback_only_domains,
                core.snapshot.clone(),
                core.config.work_dir(),
                &core.mcp_main_endpoint,
                Some(&core.network_provider),
            );
            *lock_unpoisoned(&core.mcp_handles) = handles;

            let a2a_rt = A2aRuntime::start_with_handle(
                &duts,
                &settings,
                core.mcp_state.clone(),
                core.secrets.clone(),
                handle_ref,
            );
            *lock_unpoisoned(&core.a2a) = Some(a2a_rt);
            core.protocol_servers_started.store(true, Ordering::Release);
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
    pub fn artifact_root(&self) -> &Path {
        &self.artifact_root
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

    #[must_use]
    pub fn mcp_handles(&self) -> &Mutex<McpRuntimeHandles> {
        &self.mcp_handles
    }

    /// Enumerate active, usable IPv4 network interfaces on this host.
    #[must_use]
    pub fn list_network_interfaces(&self) -> Vec<duthub_core::net::HostNetworkInterface> {
        duthub_core::net::normalize_and_sort_interfaces(self.network_provider.list_interfaces())
    }

    /// Return the preferred non-loopback host IPv4 address for advertising MCP HTTP URLs.
    #[must_use]
    pub fn preferred_lan_ipv4(&self) -> Option<std::net::IpAddr> {
        duthub_core::net::preferred_lan_ipv4(&self.list_network_interfaces())
            .map(std::net::IpAddr::V4)
    }

    /// Construct a scoped direct-IPC `McpServerCore` for `duthub mcp-stdio`.
    #[must_use]
    pub fn build_stdio_mcp_server(
        &self,
        scope: EndpointScope,
    ) -> duthub_mcp::server::McpServerCore {
        let state_dyn: Arc<dyn McpState> = self.mcp_state.clone();
        let notifier: Arc<dyn duthub_mcp::notify::UserNotifier> = self.mcp_state.clone();
        let max_bytes = self
            .config
            .settings()
            .agent_access
            .max_binary_resource_bytes;
        duthub_mcp::server::McpServerCore::for_direct_stdio(
            state_dyn,
            Some(self.access.clone()),
            scope,
            Some(notifier),
            max_bytes,
        )
    }

    /// Query the live A2A listener status for `dut_id`.
    #[must_use]
    pub fn a2a_status(&self, dut_id: &str) -> duthub_a2a::listener::A2aStatus {
        lock_unpoisoned(&self.a2a)
            .as_ref()
            .map_or(duthub_a2a::listener::A2aStatus::Disabled, |rt| {
                rt.status(dut_id)
            })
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
    /// Commit the full `DutsFile` and emit `ConfigChanged` + side effects.
    pub fn commit_duts(
        &self,
        duts: DutsFile,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, Vec<ResourceConflict>), ConfigError> {
        let (revisions, conflicts) = self.config.commit_duts(duts, base_revision)?;
        let saved = self.config.duts();
        self.apply_duts_side_effects(&saved);
        self.ensure_dut_mcp_endpoints(&saved);
        self.ensure_domain_mcp_endpoints(&saved);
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
        self.ensure_dut_mcp_endpoints(&duts);
        self.ensure_domain_mcp_endpoints(&duts);
        self.refresh_mcp_snapshot();
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok((revisions, conflicts))
    }

    /// Remove a single DUT record and run full ordered cleanup:
    /// strip MCP -> persist removal -> stop & join -> delete A2A token -> delete agent dir.
    pub fn remove_dut(
        &self,
        dut_id: &str,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        struct DaemonCleanupOps<'a> {
            core: &'a DaemonCore,
            base_revision: Option<u64>,
            persist_result: Option<Result<ConfigRevisions, ConfigError>>,
        }

        impl crate::cleanup::DutCleanupOps for DaemonCleanupOps<'_> {
            fn strip_mcp(&mut self, dut_id: &str) -> bool {
                let Some(listener) = self
                    .core
                    .config
                    .settings()
                    .agent_access
                    .listener_for_dut(dut_id)
                    .cloned()
                else {
                    return true;
                };
                let mut removed_creds = Vec::new();
                let updated = self.core.config.update_settings_internal(|settings| {
                    removed_creds = settings
                        .agent_access
                        .agents
                        .iter()
                        .filter(|c| c.listener_id.as_deref() == Some(listener.id.as_str()))
                        .map(|c| c.id.clone())
                        .collect();
                    settings
                        .agent_access
                        .agents
                        .retain(|c| c.listener_id.as_deref() != Some(listener.id.as_str()));
                    settings
                        .agent_access
                        .listeners
                        .retain(|l| l.id != listener.id);
                    true
                });
                if updated.is_err() {
                    return false;
                }
                for cred_id in &removed_creds {
                    let _ = duthub_core::keys::delete_mcp_token_with(
                        self.core.secrets.as_ref(),
                        cred_id,
                    );
                    self.core.leases.revoke_credential(cred_id);
                }
                let saved = self.core.config.settings();
                self.core.apply_settings_side_effects(&saved);
                true
            }

            fn persist_removal(&mut self, dut_id: &str) -> Result<(), String> {
                let res = self.core.config.remove_dut(dut_id, self.base_revision);
                let out = res.as_ref().map(|_| ()).map_err(ToString::to_string);
                self.persist_result = Some(res);
                out
            }

            fn stop_and_join(&mut self, dut_id: &str) {
                let _ = self.core.device.close_session(dut_id);
                if let Some(mut shell) = lock_unpoisoned(&self.core.usb_shells).remove(dut_id) {
                    shell.close();
                }
                if let Some(a2a) = lock_unpoisoned(&self.core.a2a).as_ref() {
                    a2a.stop_dut_sync(dut_id);
                }
                self.core.probes.reconcile_duts(&self.core.config.duts());
            }

            fn delete_a2a_token(&mut self, dut_id: &str) -> Result<(), String> {
                duthub_core::keys::delete_secret_with(
                    self.core.secrets.as_ref(),
                    "a2a",
                    dut_id,
                    "a2a",
                )
                .map_err(|err| err.to_string())
            }

            fn record_pending_cleanup(
                &mut self,
                dut_id: &str,
                step: crate::cleanup::CleanupStep,
                reason: &str,
            ) {
                let _ = crate::cleanup::append_pending_cleanup(
                    self.core.config.work_dir(),
                    dut_id,
                    step,
                    reason,
                );
            }
        }

        let mut ops = DaemonCleanupOps {
            core: self,
            base_revision,
            persist_result: None,
        };
        let cleanup_res = crate::cleanup::run_remove_dut(&mut ops, dut_id);
        let revisions = match (cleanup_res, ops.persist_result) {
            (Ok(outcome), Some(Ok(revisions))) => {
                if !outcome.warnings.is_empty() {
                    tracing::warn!(dut_id = %dut_id, warnings = ?outcome.warnings, "DUT removal completed with pending cleanup warnings");
                }
                revisions
            }
            (_, Some(Err(err))) => return Err(err),
            (Err(err), _) => return Err(ConfigError::Io(err)),
            (Ok(_), None) => return Err(ConfigError::Io("DUT removal did not persist".into())),
        };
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

    /// Probe native OS sandbox capabilities (`mxc-sdk` on Windows, `bwrap` on Linux).
    #[must_use]
    pub fn sandbox_status(&self) -> duthub_sandbox::SandboxStatus {
        duthub_sandbox::status()
    }

    /// Start an Agent session owned by `domain_id` using the bound Agent entry from
    /// `agents.json` / `agent-bindings.json` and the daemon's current settings/secrets.
    pub fn start_agent_session(&self, domain_id: &str) -> Result<Option<Arc<SessionView>>, String> {
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err("isolated domain does not host Agents".to_owned());
        }
        let duts = self.config.duts();
        let topology = DomainTopology::from_duts(&duts);
        if !topology.domain_exists(domain_id) {
            return Err(format!("domain not found: {domain_id}"));
        }
        let settings = self.config.settings();
        let agents = self.config.agents();
        let bindings = self.config.bindings();
        let bound_id = bindings.agent_id_for_domain(domain_id);
        let agent = agents
            .agent(&bound_id)
            .cloned()
            .or_else(|| agents.goose().cloned())
            .unwrap_or_else(AgentDefinition::goose);
        let resolved_binding = if agent.is_goose() {
            Some(duthub_agent::host::model_env::resolve_binding_with_store(
                &settings,
                self.secrets.as_ref(),
            )?)
        } else {
            None
        };
        let source = match resolved_binding.as_ref() {
            Some(binding) => BindingSource::Resolved(binding.clone()),
            None => BindingSource::None,
        };
        let mut mgr = lock_unpoisoned(&self.agents);
        mgr.start_entry(domain_id, source, agent)
            .map_err(|err| err.to_string())?;
        Ok(mgr.view(domain_id))
    }

    /// Capture a boot reference log on `dut_id`, save it under `<artifact_root>/<dut>/references/`,
    /// and persist `dut.serial.reference_log`.
    pub fn start_boot_learning(
        &self,
        dut_id: &str,
        min_similarity: Option<u8>,
    ) -> Result<(String, f64), BootLearnError> {
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .cloned()
            .ok_or_else(|| BootLearnError::NotFound(dut_id.to_owned()))?;
        if dut.serial.disable_log_persistence {
            return Err(BootLearnError::Invalid(
                "serial disk logging is disabled for this DUT".to_owned(),
            ));
        }
        let similarity = min_similarity
            .or(dut.serial.reference_similarity)
            .unwrap_or(duthub_core::model::DEFAULT_BOOT_SIMILARITY);
        if !(1..=100).contains(&similarity) {
            return Err(BootLearnError::Invalid(format!(
                "boot similarity {similarity} must be in 1..=100"
            )));
        }
        {
            let mut active = lock_unpoisoned(&self.boot_learning_duts);
            if !active.insert(dut_id.to_owned()) {
                return Err(BootLearnError::Busy(dut_id.to_owned()));
            }
        }
        let _guard = BootLearningGuard {
            active: &self.boot_learning_duts,
            dut_id: dut_id.to_owned(),
        };
        if !self.control.reboot_configured(dut_id) {
            return Err(BootLearnError::Failed(
                "Power or reset control is required for boot learning".to_owned(),
            ));
        }
        let (reference, score) = duthub_device::boot_reference::learn_with_cycle_files(
            &self.device,
            &self.control,
            dut_id,
            similarity,
            |cycle| {
                crate::boot_learning::create_cycle_file(
                    &self.artifact_root,
                    dut_id,
                    &dut.name,
                    cycle,
                )
            },
        )
        .map_err(BootLearnError::Failed)?;
        let saved_path =
            crate::boot_learning::save(&self.artifact_root, dut_id, &dut.name, &reference)
                .map_err(|err| BootLearnError::Failed(err.to_string()))?;
        self.device
            .configure_serial_log(
                dut_id,
                SerialLogOptions {
                    enabled: true,
                    split: true,
                    reference: Some(&saved_path),
                },
            )
            .map_err(|err| BootLearnError::Failed(err.to_string()))?;
        let rel_path = crate::boot_learning::reference_path_text(&self.artifact_root, &saved_path);
        let revisions = self
            .config
            .update_duts_internal(|file| {
                crate::boot_learning::record_learned_reference(
                    file,
                    dut_id,
                    &rel_path,
                    min_similarity,
                )
            })
            .map_err(|err| BootLearnError::Failed(err.to_string()))?;
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Duts,
            revisions,
        });
        Ok((rel_path, score))
    }

    /// Open (or reuse) a USB debug shell PTY (`adb shell` / `hdc shell`) for `dut_id`.
    pub fn open_usb_shell(&self, dut_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        {
            let shells = lock_unpoisoned(&self.usb_shells);
            if let Some(existing) = shells.get(dut_id)
                && !existing.is_stopped()
            {
                return Ok(());
            }
        }
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))?;
        let (tool_id, args) = duthub_device::usb_shell::shell_command_args(&dut.adb)
            .ok_or_else(|| "DUT has no enabled ADB/HDC binding".to_owned())?;
        let settings = self.config.settings();
        let configured = if tool_id == "hdc" {
            &settings.tools.hdc_executable
        } else {
            &settings.tools.adb_executable
        };
        let tools_root = self.config.config_dir().join("tools");
        let program =
            duthub_tooldown::resolve::effective_spec_in(configured, &tool_id, &tools_root);
        let session =
            UsbShellSession::spawn(&program, &args, rows, cols).map_err(|err| err.to_string())?;
        let mut shells = lock_unpoisoned(&self.usb_shells);
        if let Some(mut old) = shells.insert(dut_id.to_owned(), session) {
            old.close();
        }
        Ok(())
    }

    /// Close the USB debug shell PTY for `dut_id`.
    pub fn close_usb_shell(&self, dut_id: &str) -> bool {
        if let Some(mut shell) = lock_unpoisoned(&self.usb_shells).remove(dut_id) {
            shell.close();
            true
        } else {
            false
        }
    }

    /// Forward raw terminal bytes to a DUT's USB debug shell PTY, enforcing lease admission.
    pub fn write_usb_shell(&self, dut_id: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.leases
            .admit_queued_write(dut_id, &WriteIdentity::gui())
            .map_err(|err| err.message())?;
        let shells = lock_unpoisoned(&self.usb_shells);
        let shell = shells
            .get(dut_id)
            .ok_or_else(|| format!("USB shell is not open for '{dut_id}'"))?;
        shell.write(bytes).map_err(|err| err.to_string())
    }

    /// Resize a DUT's USB debug shell PTY grid.
    pub fn resize_usb_shell(&self, dut_id: &str, rows: u16, cols: u16) -> Result<(), String> {
        let mut shells = lock_unpoisoned(&self.usb_shells);
        let shell = shells
            .get_mut(dut_id)
            .ok_or_else(|| format!("USB shell is not open for '{dut_id}'"))?;
        shell.resize(rows, cols).map_err(|err| err.to_string())
    }

    /// Return the latest non-destructive USB debug shell screen snapshot for `dut_id`.
    #[must_use]
    pub fn screen_usb_shell(&self, dut_id: &str) -> Option<(ScreenSnapshot, bool)> {
        let shells = lock_unpoisoned(&self.usb_shells);
        shells
            .get(dut_id)
            .and_then(|shell| shell.current_screen().map(|s| (s, shell.is_stopped())))
    }

    /// Update global alert suppression for `source` and persist it in `settings.json`.
    pub fn suppress_alert_source(
        &self,
        source: AlertSource,
        suppressed: bool,
    ) -> Result<ConfigRevisions, ConfigError> {
        let revisions = self.config.update_settings_internal(|settings| {
            let key = source.key().to_owned();
            if suppressed {
                if !settings.alerts.suppressed_sources.contains(&key) {
                    settings.alerts.suppressed_sources.push(key);
                    return true;
                }
                false
            } else {
                let before = settings.alerts.suppressed_sources.len();
                settings.alerts.suppressed_sources.retain(|k| k != &key);
                settings.alerts.suppressed_sources.len() != before
            }
        })?;
        let saved = self.config.settings();
        self.apply_settings_side_effects(&saved);
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind: ConfigKind::Settings,
            revisions,
        });
        Ok(revisions)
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

    /// List built-in downloadable tools and their current install / progress state.
    #[must_use]
    pub fn list_tool_statuses(&self) -> Vec<ToolStatusSnapshot> {
        let tools_root = self.config.config_dir().join("tools");
        let center = lock_unpoisoned(&self.tools);
        let progress = center.progress_snapshot();
        duthub_tooldown::builtin_specs()
            .iter()
            .map(|spec| {
                let installed = duthub_tooldown::is_installed(&tools_root, spec);
                let installing = center.active(spec.id).is_some();
                let prog = progress.get(spec.id).copied();
                let effective_path = duthub_tooldown::installed_executable(&tools_root, spec)
                    .map(|p| p.display().to_string());
                let tool_dir = duthub_tooldown::installed_tool_dir(&tools_root, spec);
                let manifest = duthub_tooldown::read_manifest(&tool_dir).ok().flatten();
                let version = manifest.map_or_else(
                    || "builtin".to_owned(),
                    |m| {
                        if m.installed_at.is_empty() {
                            "installed".to_owned()
                        } else {
                            m.installed_at
                        }
                    },
                );
                ToolStatusSnapshot {
                    id: spec.id.to_owned(),
                    name: spec.id.to_ascii_uppercase(),
                    version,
                    installed,
                    installing,
                    bytes_received: prog.map_or(0, |p| p.bytes),
                    bytes_total: prog.and_then(|p| p.total),
                    effective_path,
                }
            })
            .collect()
    }

    /// Start downloading/installing one built-in tool into `<config>/.duthub/tools`.
    pub fn start_tool_install(&self, tool_id: &str, force: bool) -> Result<(), String> {
        let Some(spec) = duthub_tooldown::spec_by_id(tool_id) else {
            return Err(format!("unknown tool id '{tool_id}'"));
        };
        let settings = self.config.settings();
        let proxy = match settings.tools.download.proxy.mode {
            duthub_core::model::DownloadProxyMode::Off => duthub_tooldown::ProxyConfig::Off,
            duthub_core::model::DownloadProxyMode::Env => duthub_tooldown::ProxyConfig::Env,
            duthub_core::model::DownloadProxyMode::Custom => {
                let url = settings.tools.download.proxy.url.trim().to_owned();
                if let Err(problem) =
                    duthub_tooldown::install_center::validate_custom_proxy_url(&url)
                {
                    return Err(problem.reason());
                }
                duthub_tooldown::ProxyConfig::Custom(url)
            }
        };
        let download_url = settings
            .tools
            .download
            .urls
            .get(tool_id)
            .map(String::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(spec.url)
            .to_owned();
        let tools_root = self.config.config_dir().join("tools");
        let purpose = if force {
            duthub_tooldown::install_center::ToolPurpose::Update
        } else {
            duthub_tooldown::install_center::ToolPurpose::Download
        };
        let mut center = lock_unpoisoned(&self.tools);
        center
            .start(spec, download_url, tools_root, proxy, purpose)
            .map_err(|_| format!("tool '{tool_id}' is already installing"))
    }

    /// Cancel an active tool download/install if running.
    #[must_use]
    pub fn cancel_tool_install(&self, tool_id: &str) -> bool {
        lock_unpoisoned(&self.tools).cancel_active(tool_id)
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
    pub(crate) fn apply_settings_side_effects(&self, settings: &SettingsFile) {
        *write_unpoisoned(&self.locale) =
            duthub_mcp::i18n::McpLocale::from_setting(&settings.appearance.language);
        self.device.configure_scrollback(
            settings
                .serial
                .scrollback_rows
                .and_then(|rows| usize::try_from(rows).ok()),
        );
        {
            let mut alerts = lock_unpoisoned(&self.alerts);
            alerts.set_suppressed_sources(&settings.alerts.suppressed_sources);
        }
        {
            let mut tools = lock_unpoisoned(&self.tools_config);
            tools.flash_tools.clone_from(&settings.flash_tools);
            tools
                .adb_executable
                .clone_from(&settings.tools.adb_executable);
        }
        let resolved_capture = duthub_media::backend::resolved_capture_settings_in(
            &settings.tools.capture,
            Some(&self.config.config_dir().join("tools")),
        );
        lock_unpoisoned(&self.media).update_settings(resolved_capture);
        self.access.auth.update(settings.agent_access.clone());
        self.leases.set_auth_enabled(settings.agent_access.enabled);
        self.leases.set_ttl(Duration::from_secs(u64::from(
            settings.agent_access.lease_ttl_secs.max(1),
        )));
        if self.protocol_servers_started.load(Ordering::Acquire) {
            let state_dyn: Arc<dyn McpState> = self.mcp_state.clone();
            let notifier: Arc<dyn duthub_mcp::notify::UserNotifier> = self.mcp_state.clone();
            let duts = self.config.duts();
            lock_unpoisoned(&self.mcp_handles).reconcile(
                &state_dyn,
                Some(&notifier),
                Some(&self.access),
                settings.agent_access.http_port,
                settings.agent_access.lan_access,
                &settings.agent_access.listeners,
                &duts.mcp_loopback_only_duts,
                &duts.mcp_loopback_only_domains,
                Some(&self.network_provider),
            );
        }
        self.sync_device_watch_targets(&self.config.duts(), settings);
    }

    /// Return the active temporary Agent baud override metadata for `dut_id`, if any.
    #[must_use]
    pub fn active_baud_override_info(
        &self,
        dut_id: &str,
    ) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        self.baud_overrides.active_info(dut_id)
    }

    /// Apply a human-initiated baud change (optionally persisted to `duts.json`).
    pub fn set_dut_baud_human(
        &self,
        dut_id: &str,
        baud: u32,
        persist: bool,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        let (outcome, revisions) = self.baud_overrides.set_human_baud(dut_id, baud, persist)?;
        if let Some(revs) = revisions {
            let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
                config_kind: ConfigKind::Duts,
                revisions: revs,
            });
        }
        self.refresh_mcp_snapshot();
        Ok(outcome)
    }

    /// Revert any active temporary Agent baud override back to the configured baseline.
    pub fn revert_agent_baud_override(
        &self,
        dut_id: &str,
        reason: &str,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        let outcome = self.baud_overrides.revert_agent_override(dut_id, reason)?;
        self.refresh_mcp_snapshot();
        Ok(outcome)
    }

    /// Apply all side effects triggered when `duts.json` changes.
    pub(crate) fn apply_duts_side_effects(&self, duts: &DutsFile) {
        for dut in &duts.duts {
            let mut resolved = dut.clone();
            resolved.relay = duts.resolve_relay(&dut.relay);
            self.control.register_dut(resolved);
            self.heartbeat.register(&dut.id, dut.heartbeat.clone());

            self.device
                .set_garbled_detection_for(&dut.id, dut.serial.garble_guard);

            let persist_enabled = !dut.serial.disable_log_persistence;
            let split_enabled = persist_enabled && dut.serial.split_logs;
            let reference = split_enabled
                .then(|| crate::boot_learning::boot_reference_path(&self.artifact_root, dut))
                .flatten();
            let log_opts = SerialLogOptions {
                enabled: persist_enabled,
                split: split_enabled,
                reference: reference.as_deref(),
            };
            if let Err(error) = self.device.configure_serial_log(&dut.id, log_opts) {
                tracing::warn!(dut_id = %dut.id, %error, "failed to update serial log mode");
            }
        }
        self.reconcile_serial_sessions(duts);
        for (dut_id, new_baud) in self.baud_overrides.sync_configured_bauds(duts) {
            let device = self.device.clone();
            self.handle.spawn_blocking(move || {
                if let Err(err) = device.set_baud_checked(&dut_id, new_baud) {
                    tracing::warn!(%dut_id, baud = new_baud, %err, "failed to live-apply saved baud rate");
                }
            });
        }
        self.sync_alert_settings(duts);
        self.mcp_state.reconcile_dut_dir_alerts(duts);
        // The monitor reads one bound channel per board; an empty map turns
        // every probe into `Unsupported` (legacy `sync_relay_watch` behavior).
        self.relay_probe
            .set_channels(&board_probe_channels(&duts.relay_boards, &duts.duts));
        self.relay_watch.sync_boards(&duts.relay_boards);
        let teardown = { lock_unpoisoned(&self.media).reconcile_bindings(&duts.duts) };
        drop(teardown);
        self.probes.reconcile_duts(duts);
        self.access
            .auth
            .update_topology(DomainTopology::from_duts(duts));
        self.leases.revoke_unauthorized_leases(|cred_id, dut_id| {
            self.access.auth.credential_can_access_dut(cred_id, dut_id)
        });
        let settings = self.config.settings();
        if self.protocol_servers_started.load(Ordering::Acquire) {
            if let Some(a2a) = lock_unpoisoned(&self.a2a).as_ref() {
                a2a.reconcile_duts(duts, self.mcp_state.clone());
            }
            // Rebind per-DUT and per-domain listeners so a saved MCP "loopback only" switch
            // takes effect without restarting the daemon.
            let state_dyn: Arc<dyn McpState> = self.mcp_state.clone();
            let notifier: Arc<dyn duthub_mcp::notify::UserNotifier> = self.mcp_state.clone();
            lock_unpoisoned(&self.mcp_handles).reconcile(
                &state_dyn,
                Some(&notifier),
                Some(&self.access),
                settings.agent_access.http_port,
                settings.agent_access.lan_access,
                &settings.agent_access.listeners,
                &duts.mcp_loopback_only_duts,
                &duts.mcp_loopback_only_domains,
                Some(&self.network_provider),
            );
        }
        self.sync_device_watch_targets(duts, &settings);
    }

    fn sync_alert_settings(&self, duts: &DutsFile) {
        lock_unpoisoned(&self.alerts).set_dut_settings(&duts.alerts_by_dut);
    }

    fn ports_equal(a: &str, b: &str) -> bool {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    /// Reconcile live serial sessions against the newly saved `duts.json`:
    /// close removed/cleared DUT sessions, and close-and-reopen sessions whose
    /// port or demo/real kind changed (baud-only changes are applied live).
    fn reconcile_serial_sessions(&self, duts: &DutsFile) {
        for session in self.device.sessions() {
            let Some(dut) = duts.duts.iter().find(|d| d.id == session.dut_id) else {
                self.baud_overrides.clear_entry(&session.dut_id);
                let _ = self.device.close_session(&session.dut_id);
                continue;
            };
            let target_port = dut.serial.port.trim();
            let target_kind = if target_port.eq_ignore_ascii_case("demo") {
                duthub_device::SessionKind::Demo
            } else {
                duthub_device::SessionKind::Real
            };
            if target_port.is_empty() && session.kind == duthub_device::SessionKind::Real {
                self.baud_overrides.clear_entry(&dut.id);
                let _ = self.device.close_session(&dut.id);
                continue;
            }
            let port_changed = !Self::ports_equal(&session.port, target_port);
            let switched_to_demo = target_kind == duthub_device::SessionKind::Demo
                && session.kind != duthub_device::SessionKind::Demo;
            if !target_port.is_empty() && (port_changed || switched_to_demo) {
                self.baud_overrides.clear_entry(&dut.id);
                let _ = self.device.close_session(&dut.id);
                let persist_enabled = !dut.serial.disable_log_persistence;
                let split = persist_enabled && dut.serial.split_logs;
                let reference = split
                    .then(|| crate::boot_learning::boot_reference_path(&self.artifact_root, dut))
                    .flatten();
                let deadline = Instant::now() + Duration::from_millis(600);
                let reopen = loop {
                    match self.device.open_named_session_with_log_options_and_seq(
                        &dut.id,
                        &dut.name,
                        target_port,
                        dut.serial.baud,
                        target_kind,
                        SerialLogOptions {
                            enabled: persist_enabled,
                            split,
                            reference: reference.as_deref(),
                        },
                    ) {
                        Ok(opened) => break Ok(opened),
                        Err(duthub_core::DeviceError::Busy)
                            if self.device.is_session_closing(&dut.id)
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(err) => break Err(err),
                    }
                };
                if let Err(err) = reopen {
                    tracing::warn!(
                        dut_id = %dut.id,
                        old_port = %session.port,
                        new_port = %target_port,
                        %err,
                        "failed to reopen serial session on updated port"
                    );
                }
            }
        }
    }

    fn sync_device_watch_targets(&self, duts: &DutsFile, settings: &SettingsFile) {
        let mut media_targets = Vec::new();
        let mut usb_targets = Vec::new();
        for dut in &duts.duts {
            for source in MediaSource::sources(&dut.media) {
                let input = source.input(&dut.media);
                if input.has_video() {
                    media_targets.push(WatchedMedia {
                        dut_id: dut.id.clone(),
                        dut_name: dut.name.clone(),
                        source,
                        source_label: source.named_label(&dut.media).to_owned(),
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
        let media_bindings: Vec<String> = duts
            .duts
            .iter()
            .filter(|dut| {
                MediaSource::sources(&dut.media).any(|source| source.input(&dut.media).has_video())
            })
            .map(|dut| dut.id.clone())
            .collect();
        let mut snap_duts = Vec::with_capacity(duts.duts.len());
        for dut in &duts.duts {
            let source = self
                .device
                .session_source(&dut.id)
                .map_or_else(|| "idle".to_owned(), str::to_owned);
            let session = format!("sess-{}", dut.id);
            let lines: Vec<SnapshotLine> = self
                .device
                .read_log_tail(&session, 150)
                .into_iter()
                .filter_map(|e| match e.event {
                    duthub_core::ipc::UiEvent::SerialChunk { text, .. } => {
                        Some(SnapshotLine { seq: e.seq, text })
                    }
                    _ => None,
                })
                .collect();
            let resolved_relay = duts.resolve_relay(&dut.relay);
            let board_name = match &dut.relay {
                RelayConfig::UsbBoard { board_id, .. } => duts
                    .relay_boards
                    .iter()
                    .find(|b| b.id == *board_id)
                    .map(|b| b.name.clone()),
                _ => None,
            };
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
                        power_key: channels.power_key,
                        download: channels.download,
                    };
                    let keys = build_relay_key_briefs(channels);
                    let capabilities = brief_channels.capabilities();
                    Some(RelayBrief {
                        mode: "usb_serial".into(),
                        board_id: match &dut.relay {
                            RelayConfig::UsbBoard { board_id, .. } => Some(board_id.clone()),
                            _ => None,
                        },
                        board_name,
                        node: Some(node.clone()),
                        driver: Some(driver.clone()),
                        power_outlet: None,
                        channels: brief_channels,
                        keys,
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
                    keys: Vec::new(),
                    capabilities: vec!["power".into()],
                }),
                RelayConfig::UsbBoard { board_id, .. } => Some(RelayBrief {
                    mode: "usb_board".into(),
                    board_id: Some(board_id.clone()),
                    board_name,
                    node: None,
                    driver: None,
                    power_outlet: None,
                    channels: RelayChannelsBrief::default(),
                    keys: Vec::new(),
                    capabilities: Vec::new(),
                }),
            };
            let captures = build_capture_briefs(&dut.media);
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
                adb_serial: (dut.adb.tool != "hdc" && !dut.adb.serial.trim().is_empty())
                    .then(|| dut.adb.serial.clone()),
                relay: relay_brief,
                captures,
                mcp_label: None,
                lines,
            });
        }
        let mut guard = lock_unpoisoned(&self.snapshot);
        guard.version = 1;
        guard.ts_unix_ms = unix_ms();
        guard.duts = snap_duts;
        guard.media_bindings = media_bindings;
        guard.artifact_root = self.mcp_state.dut_artifact_root();
    }

    fn spawn_device_event_pump(self: &Arc<Self>) {
        let mut rx = self.device.subscribe();
        let weak = Arc::downgrade(self);
        let tx = self.events_tx.clone();
        let stop = self.scheduler_stop.clone();
        let task = self.handle.spawn(async move {
            let mut prev_garble: HashMap<String, GarbleLevel> = HashMap::new();
            let mut crash_tails: HashMap<String, String> = HashMap::new();
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match rx.recv().await {
                    Ok(envelope) => {
                        if let Some(core) = weak.upgrade()
                            && let Some(dut_id) = envelope.dut_id.as_deref()
                        {
                            core.inspect_device_event(
                                dut_id,
                                &envelope.event,
                                &mut prev_garble,
                                &mut crash_tails,
                            );
                        }
                        let _ = tx.send(DaemonEvent::Serial { envelope });
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        *lock_unpoisoned(&self.device_bus_task) = Some(task);
    }

    fn inspect_device_event(
        &self,
        dut_id: &str,
        event: &UiEvent,
        prev_garble: &mut HashMap<String, GarbleLevel>,
        crash_tails: &mut HashMap<String, String>,
    ) {
        let dut_name = || {
            self.config
                .duts()
                .duts
                .into_iter()
                .find(|d| d.id == dut_id)
                .map_or_else(|| dut_id.to_owned(), |d| d.name)
        };
        match event {
            UiEvent::SerialScreen { screen } => {
                let prev = prev_garble
                    .insert(dut_id.to_owned(), screen.garbled.level)
                    .unwrap_or(GarbleLevel::Clean);
                if prev != GarbleLevel::Garbled && screen.garbled.level == GarbleLevel::Garbled {
                    let pct = format!("{:.1}%", f64::from(screen.garbled.control_permille) / 10.0);
                    let text = AlertText::templated(
                        AlertCode::SerialGarbled,
                        vec![("dut".into(), dut_name()), ("percent".into(), pct)],
                    );
                    self.push_alert(
                        dut_id,
                        AlertSource::SerialGarbled,
                        AlertLevel::Warning,
                        text,
                    );
                } else if prev == GarbleLevel::Garbled && screen.garbled.level == GarbleLevel::Clean
                {
                    self.resolve_alert(dut_id, AlertSource::SerialGarbled);
                }
            }
            UiEvent::SerialChunk { text, style } => {
                let is_device = self.device.session_source(dut_id) == Some("device");
                if is_device && *style == ChunkStyle::Normal {
                    let tail = crash_tails.entry(dut_id.to_owned()).or_default();
                    tail.push_str(text);
                    if let Some(end) = tail.rfind('\n') {
                        let remainder = tail.split_off(end + 1);
                        if let Some(line) = serial_crash_evidence(tail) {
                            let label = dut_name();
                            self.push_alert(
                                dut_id,
                                AlertSource::Agent,
                                AlertLevel::Error,
                                AlertText::raw(
                                    format!("Serial crash detected: {label}"),
                                    line.to_owned(),
                                ),
                            );
                        }
                        *tail = remainder;
                    }
                    if tail.len() > 8192 {
                        tail.clear();
                    }
                }
                if is_device && *style == ChunkStyle::Dim && is_serial_connected_notice(text) {
                    self.resolve_alert(dut_id, AlertSource::Serial);
                }
            }
            UiEvent::SerialDisconnected { .. } => {
                crash_tails.remove(dut_id);
            }
            _ => {}
        }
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
        let teardown = { lock_unpoisoned(&self.media).tick(&duts.duts) };
        drop(teardown);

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

        // 2b. Auto-revert expired temporary MCP baud overrides.
        for dut_id in self.baud_overrides.collect_expired(Instant::now()) {
            let mgr = self.baud_overrides.clone();
            self.handle.spawn_blocking(move || {
                if let Err(err) = mgr.revert_agent_override(&dut_id, "lease_expired") {
                    tracing::warn!(%dut_id, %err, "failed to revert expired baud override");
                }
            });
        }

        // 3. Agent host tick & transcript deltas across all domains.
        {
            let mut mgr = lock_unpoisoned(&self.agents);
            let _ = mgr.tick();
            let mut prev_lens = lock_unpoisoned(&self.last_transcript_lens);
            let topology = DomainTopology::from_duts(&duts);
            let live_domains: HashSet<&str> = topology
                .all_domain_ids()
                .iter()
                .map(String::as_str)
                .collect();
            for domain_id in topology.all_domain_ids() {
                if let Some(view) = mgr.view(domain_id) {
                    let snapshot = view.transcript_snapshot();
                    let len = snapshot.len();
                    let key = (view.view_id, len);
                    let changed = prev_lens.get(domain_id).copied() != Some(key);
                    if changed && len > 0 {
                        prev_lens.insert(domain_id.clone(), key);
                        let entries = snapshot
                            .into_iter()
                            .map(|e| TranscriptEventEntry {
                                kind: format!("{:?}", e.kind).to_ascii_lowercase(),
                                text: e.text,
                                at_unix_ms: e.at_unix_ms,
                            })
                            .collect();
                        let _ = self.events_tx.send(DaemonEvent::AgentTranscript {
                            domain_id: domain_id.clone(),
                            entries,
                        });
                    }
                } else {
                    prev_lens.remove(domain_id);
                }
            }
            prev_lens.retain(|id, _| live_domains.contains(id.as_str()));
        }

        // 3b. USB shell screen deltas.
        {
            let mut shells = lock_unpoisoned(&self.usb_shells);
            let mut exited = Vec::new();
            for (dut_id, shell) in shells.iter() {
                if let Some(screen) = shell.take_screen() {
                    let _ = self.events_tx.send(DaemonEvent::UsbShellScreen {
                        dut_id: dut_id.clone(),
                        screen,
                    });
                }
                if shell.is_stopped() {
                    exited.push(dut_id.clone());
                }
            }
            for dut_id in exited {
                if let Some(mut shell) = shells.remove(&dut_id) {
                    shell.close();
                }
            }
        }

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

        // 6. Tool install completions & in-flight byte deltas.
        {
            let mut center = lock_unpoisoned(&self.tools);
            let progress = center.progress_snapshot();
            let mut prev = lock_unpoisoned(&self.last_tool_bytes);
            for (tool, prog) in &progress {
                let current = (prog.bytes, prog.total);
                if prev.get(*tool).copied() != Some(current) {
                    prev.insert((*tool).to_owned(), current);
                    let _ = self.events_tx.send(DaemonEvent::ToolDownloadBytes {
                        tool_id: (*tool).to_owned(),
                        bytes_received: prog.bytes,
                        bytes_total: prog.total,
                    });
                }
            }
            for finished in center.drain() {
                let InstallFinished { tool, outcome, .. } = finished;
                prev.remove(tool);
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
        let taken = duthub_core::dut_artifacts::take_over_orphaned_dir(
            &self.artifact_root,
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
        let teardown = { lock_unpoisoned(&self.media).stop_all() };
        drop(teardown);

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
        let close_deadline = Instant::now() + Duration::from_millis(300);
        while !self.device.sessions().is_empty() && Instant::now() < close_deadline {
            std::thread::sleep(Duration::from_millis(20));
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
            // Wait briefly for the 500 ms watch loop to exit on its own, without
            // blocking daemon shutdown on a multi-second device probe (`ffmpeg`/`adb`).
            let watch_deadline = Instant::now() + Duration::from_millis(300);
            while !handle.is_finished() && Instant::now() < watch_deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }

    /// Config root path for diagnostics.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        self.config.config_dir()
    }

    pub(crate) fn emit_config_changed(&self, config_kind: ConfigKind, revisions: ConfigRevisions) {
        let _ = self.events_tx.send(DaemonEvent::ConfigChanged {
            config_kind,
            revisions,
        });
    }

    /// Ensure every enabled DUT has a non-conflicting dedicated MCP listener and
    /// a daemon-owned Bearer credential holding every action for that DUT
    /// (`DutAction::DEDICATED_ENDPOINT_ACTIONS`). Credentials the daemon created
    /// earlier are realigned to that grant, so an endpoint enabled under an
    /// older policy follows the switch again; operator-authored credentials on
    /// the same listener are left alone. Returns `true` when settings changed.
    pub fn ensure_dut_mcp_endpoints(&self, duts: &DutsFile) -> bool {
        let mut changed = false;
        let updated = self.config.update_settings_internal(|settings| {
            let mut mutated = false;
            for dut in &duts.duts {
                if duts.disabled_mcp_duts.contains(&dut.id) {
                    continue;
                }
                // Dedicated endpoints follow the LAN master switch; the
                // per-DUT switch can narrow them further to loopback.
                let lan_active = settings.agent_access.lan_access
                    && !duts.mcp_loopback_only_duts.contains(&dut.id);
                let listener_id = if let Some(existing) =
                    settings.agent_access.listener_for_dut(&dut.id)
                {
                    let id = existing.id.clone();
                    if existing.port == 0 {
                        if let Some(port) =
                            allocate_mcp_port_from(settings, duts, 8797, Some(&id), lan_active)
                        {
                            if let Some(target) = settings
                                .agent_access
                                .listeners
                                .iter_mut()
                                .find(|listener| listener.id == id)
                            {
                                target.port = port;
                                mutated = true;
                            }
                        } else {
                            tracing::warn!(dut_id = %dut.id, "no available MCP port");
                        }
                    }
                    id
                } else {
                    let Some(port) = allocate_mcp_port_from(settings, duts, 8797, None, lan_active)
                    else {
                        tracing::warn!(dut_id = %dut.id, "no available MCP port");
                        break;
                    };
                    let id = format!("{}{}", DutAction::DUT_LISTENER_PREFIX, uuid::Uuid::new_v4());
                    settings.agent_access.listeners.push(AgentListener {
                        id: id.clone(),
                        port,
                        scope: EndpointScope::dut(&dut.id),
                    });
                    mutated = true;
                    id
                };

                let expected_scope = EndpointScope::dut(&dut.id);
                if let Some(cred) = settings
                    .agent_access
                    .agents
                    .iter_mut()
                    .find(|c| c.listener_id.as_deref() == Some(listener_id.as_str()))
                {
                    if cred.token.trim().is_empty() {
                        cred.token = generate_token();
                        mutated = true;
                    }
                    // The switch is the only definition of this credential's
                    // reach, so a daemon-owned credential drifts back to it.
                    let aligned = cred.scope == expected_scope && cred.action_filter.is_none();
                    if cred
                        .id
                        .starts_with(DutAction::DUT_ENDPOINT_CREDENTIAL_PREFIX)
                        && !aligned
                    {
                        cred.scope = expected_scope;
                        cred.action_filter = None;
                        mutated = true;
                    }
                } else {
                    settings.agent_access.agents.push(AgentCredential {
                        id: format!(
                            "{}{}",
                            DutAction::DUT_ENDPOINT_CREDENTIAL_PREFIX,
                            uuid::Uuid::new_v4()
                        ),
                        listener_id: Some(listener_id),
                        agent_name: format!("{} MCP", dut.name),
                        token: generate_token(),
                        enabled: true,
                        scope: expected_scope,
                        action_filter: None,
                    });
                    mutated = true;
                }
            }
            changed = mutated;
            mutated
        });
        match updated {
            Ok(revisions) if changed => {
                let saved = self.config.settings();
                self.apply_settings_side_effects(&saved);
                self.emit_config_changed(ConfigKind::Settings, revisions);
                true
            }
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(%error, "failed to provision per-DUT MCP endpoints");
                false
            }
        }
    }

    /// Ensure the built-in `root` global domain always has `cred-domain-root`,
    /// every enabled custom domain has its dedicated `listener-domain-<id>` and
    /// `cred-domain-<id>`, and stale/disabled custom domain endpoints are pruned.
    ///
    /// Returns `true` when `settings.json` was modified.
    pub fn ensure_domain_mcp_endpoints(&self, duts: &DutsFile) -> bool {
        let mut changed = false;
        let mut removed_creds = Vec::new();
        let updated = self.config.update_settings_internal(|settings| {
            let mut mutated = false;

            // 1. Prune listeners/credentials for deleted or disabled custom domains.
            let active_custom: HashSet<&str> = duts
                .domains
                .iter()
                .filter(|d| {
                    d.id != duthub_core::domain::ISOLATED_DOMAIN_ID
                        && !duts.disabled_mcp_domains.contains(&d.id)
                })
                .map(|d| d.id.as_str())
                .collect();
            let before_listeners = settings.agent_access.listeners.len();
            let mut removed_listener_ids = Vec::new();
            settings.agent_access.listeners.retain(|l| {
                let keep = l
                    .scope
                    .as_domain_id()
                    .is_none_or(|id| id == ROOT_DOMAIN_ID || active_custom.contains(id));
                if !keep {
                    removed_listener_ids.push(l.id.clone());
                }
                keep
            });
            if settings.agent_access.listeners.len() != before_listeners {
                mutated = true;
            }
            let before_creds = settings.agent_access.agents.len();
            settings.agent_access.agents.retain(|c| {
                let stale_scope = c.scope.as_domain_id().is_some_and(|dom_id| {
                    dom_id != ROOT_DOMAIN_ID && !active_custom.contains(dom_id)
                });
                let stale_listener = c
                    .listener_id
                    .as_deref()
                    .is_some_and(|id| removed_listener_ids.iter().any(|r| r == id));
                if stale_scope || stale_listener {
                    removed_creds.push(c.id.clone());
                    false
                } else {
                    true
                }
            });
            if settings.agent_access.agents.len() != before_creds {
                mutated = true;
            }

            // 2. Always ensure built-in root global domain credential on main `http_port`.
            let root_scope = EndpointScope::root_domain();
            if let Some(root_cred) = settings
                .agent_access
                .agents
                .iter_mut()
                .find(|c| c.id == DutAction::ROOT_DOMAIN_CREDENTIAL_ID)
            {
                if root_cred.token.trim().is_empty() {
                    root_cred.token = generate_token();
                    mutated = true;
                }
                if root_cred.listener_id.is_some()
                    || root_cred.scope != root_scope
                    || root_cred.action_filter.is_some()
                {
                    root_cred.listener_id = None;
                    root_cred.scope = root_scope;
                    root_cred.action_filter = None;
                    mutated = true;
                }
            } else {
                settings.agent_access.agents.push(AgentCredential {
                    id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.to_owned(),
                    listener_id: None,
                    agent_name: "Global Domain (root)".to_owned(),
                    token: generate_token(),
                    enabled: true,
                    scope: root_scope,
                    action_filter: None,
                });
                mutated = true;
            }

            // 3. Ensure listener + credential for each enabled custom domain.
            for dom in &duts.domains {
                if dom.id == ISOLATED_DOMAIN_ID || duts.disabled_mcp_domains.contains(&dom.id) {
                    continue;
                }
                let lan_active = settings.agent_access.lan_access
                    && !duts.mcp_loopback_only_domains.contains(&dom.id);
                let listener_id = if let Some(existing) =
                    settings.agent_access.listener_for_domain(&dom.id)
                {
                    let id = existing.id.clone();
                    if existing.port == 0 {
                        if let Some(port) =
                            allocate_mcp_port_from(settings, duts, 8797, Some(&id), lan_active)
                        {
                            if let Some(target) = settings
                                .agent_access
                                .listeners
                                .iter_mut()
                                .find(|l| l.id == id)
                            {
                                target.port = port;
                                mutated = true;
                            }
                        } else {
                            tracing::warn!(domain_id = %dom.id, "no available MCP port for domain");
                        }
                    }
                    id
                } else {
                    let Some(port) = allocate_mcp_port_from(settings, duts, 8797, None, lan_active)
                    else {
                        tracing::warn!(domain_id = %dom.id, "no available MCP port for domain");
                        continue;
                    };
                    let id = format!("{}{}", DutAction::DOMAIN_LISTENER_PREFIX, dom.id);
                    settings.agent_access.listeners.push(AgentListener {
                        id: id.clone(),
                        port,
                        scope: EndpointScope::domain(&dom.id),
                    });
                    mutated = true;
                    id
                };

                let expected_scope = EndpointScope::domain(&dom.id);
                let cred_id = format!("{}{}", DutAction::DOMAIN_ENDPOINT_CREDENTIAL_PREFIX, dom.id);
                if let Some(cred) = settings
                    .agent_access
                    .agents
                    .iter_mut()
                    .find(|c| c.id == cred_id)
                {
                    if cred.token.trim().is_empty() {
                        cred.token = generate_token();
                        mutated = true;
                    }
                    if cred.listener_id.as_deref() != Some(listener_id.as_str())
                        || cred.scope != expected_scope
                        || cred.action_filter.is_some()
                    {
                        cred.listener_id = Some(listener_id);
                        cred.scope = expected_scope;
                        cred.action_filter = None;
                        mutated = true;
                    }
                } else {
                    settings.agent_access.agents.push(AgentCredential {
                        id: cred_id,
                        listener_id: Some(listener_id),
                        agent_name: format!("{} Domain MCP", dom.name),
                        token: generate_token(),
                        enabled: true,
                        scope: expected_scope,
                        action_filter: None,
                    });
                    mutated = true;
                }
            }

            changed = mutated;
            mutated
        });
        for cred_id in &removed_creds {
            if let Err(err) =
                duthub_core::keys::delete_mcp_token_with(self.secrets.as_ref(), cred_id)
            {
                let _ = crate::cleanup::append_pending_cleanup(
                    self.config.work_dir(),
                    cred_id,
                    crate::cleanup::CleanupStep::DeleteDomainMcpToken,
                    &err.to_string(),
                );
            }
            self.leases.revoke_credential(cred_id);
        }
        match updated {
            Ok(revisions) if changed => {
                let saved = self.config.settings();
                self.apply_settings_side_effects(&saved);
                self.emit_config_changed(ConfigKind::Settings, revisions);
                true
            }
            Ok(_) => false,
            Err(error) => {
                tracing::warn!(%error, "failed to provision domain MCP endpoints");
                false
            }
        }
    }

    /// Underlying A2A runtime handle so async callers can drop mutex guards before awaiting.
    #[must_use]
    pub fn a2a_inner(&self) -> Option<Arc<duthub_a2a::listener::A2aRuntime>> {
        lock_unpoisoned(&self.a2a)
            .as_ref()
            .map(A2aRuntime::inner_arc)
    }
}

pub(crate) fn mcp_port_configured(
    settings: &SettingsFile,
    duts: &DutsFile,
    port: u16,
    ignore_listener: Option<&str>,
) -> bool {
    if settings.agent_access.http_port == port {
        return true;
    }
    if settings
        .agent_access
        .listeners
        .iter()
        .any(|listener| listener.port == port && Some(listener.id.as_str()) != ignore_listener)
    {
        return true;
    }
    duts.duts
        .iter()
        .any(|dut| dut.a2a.enabled && dut.a2a.port == port)
}

fn mcp_port_is_free(port: u16, lan_active: bool) -> bool {
    let ip = if lan_active {
        std::net::Ipv4Addr::UNSPECIFIED
    } else {
        std::net::Ipv4Addr::LOCALHOST
    };
    std::net::TcpListener::bind((ip, port)).is_ok()
}

fn allocate_mcp_port_from(
    settings: &SettingsFile,
    duts: &DutsFile,
    start: u16,
    ignore_listener: Option<&str>,
    lan_active: bool,
) -> Option<u16> {
    (start..=u16::MAX).find(|&port| {
        port != 0
            && !mcp_port_configured(settings, duts, port, ignore_listener)
            && mcp_port_is_free(port, lan_active)
    })
}

/// Resolve a symbolic relay role (`power`, `reset`, `power_key`, `download`),
/// custom key id/name, or numeric channel string (`1`..`8`) against a DUT's resolved relay config.
#[must_use]
pub fn resolve_relay_channel(
    dut: &DutConfig,
    duts: &DutsFile,
    role_or_channel: &str,
) -> Option<u8> {
    let trimmed = role_or_channel.trim();
    if let Ok(ch) = trimmed.parse::<u8>()
        && ch > 0
    {
        return Some(ch);
    }
    let resolved = duts.resolve_relay(&dut.relay);
    let RelayConfig::UsbSerial { channels, .. } = resolved else {
        return None;
    };
    match trimmed.to_ascii_lowercase().as_str() {
        "power" => channels.power,
        "reset" => channels.reset,
        "power_key" | "powerkey" | "power-key" => channels.power_key,
        "download" => channels.download,
        _ => channels.find_custom_key(trimmed).and_then(|k| k.channel),
    }
}

fn build_relay_key_briefs(channels: &RelayChannels) -> Vec<RelayKeyBrief> {
    let mut keys = Vec::new();
    for (id, name, ch) in [
        ("power", "Power", channels.power),
        ("reset", "Reset", channels.reset),
        ("powerKey", "Power Key", channels.power_key),
        ("download", "Download", channels.download),
    ] {
        if let Some(channel) = ch {
            keys.push(RelayKeyBrief {
                id: id.to_owned(),
                name: name.to_owned(),
                description: channels.builtin_description(id).to_owned(),
                channel,
                builtin: true,
            });
        }
    }
    for custom in &channels.custom_keys {
        if let Some(channel) = custom.channel {
            let name = if custom.name.trim().is_empty() {
                custom.id.clone()
            } else {
                custom.name.trim().to_owned()
            };
            keys.push(RelayKeyBrief {
                id: custom.id.clone(),
                name,
                description: custom.description.trim().to_owned(),
                channel,
                builtin: false,
            });
        }
    }
    keys
}

fn build_capture_briefs(media: &duthub_core::model::DutMediaConfig) -> Vec<CaptureBrief> {
    if !media.is_enabled() {
        return Vec::new();
    }
    MediaSource::sources(media)
        .map(|src| {
            let input = src.input(media);
            let default_desc = match src {
                MediaSource::Hdmi => DEFAULT_HDMI_CAPTURE_DESC,
                MediaSource::Camera => DEFAULT_CAMERA_CAPTURE_DESC,
                MediaSource::Device(_) => DEFAULT_AUX_CAPTURE_DESC,
            };
            CaptureBrief {
                key: src.key().into_owned(),
                name: src.named_label(media).to_owned(),
                description: input.effective_description(default_desc).to_owned(),
                has_video: input.has_video(),
            }
        })
        .collect()
}

fn is_serial_connected_notice(text: &str) -> bool {
    text.trim() == SERIAL_CONNECTED_NOTICE
}

fn serial_crash_evidence(log: &str) -> Option<&str> {
    log.lines().rev().map(str::trim).find(|line| {
        let message = line
            .strip_prefix('[')
            .and_then(|timestamp| timestamp.split_once(']'))
            .filter(|(timestamp, _)| timestamp.trim().parse::<f64>().is_ok())
            .map_or(*line, |(_, message)| message.trim_start());
        [
            "Kernel panic - not syncing:",
            "Oops:",
            "Internal error: Oops:",
            "BUG: unable to handle kernel",
            "watchdog: BUG: soft lockup",
            "watchdog: BUG: hard LOCKUP",
        ]
        .iter()
        .any(|signature| message.starts_with(signature))
    })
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
            network_provider: None,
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
            domain_id: None,
            serial: SerialConfig {
                host: "local".into(),
                port: "COM9".into(),
                baud: 115_200,
                format: "8N1".into(),
                disable_log_persistence: false,
                reference_log: None,
                reference_similarity: None,
                split_logs: false,
                highlight_agent_commands: true,
                garble_guard: true,
            },
            adb: AdbConfig::default(),
            relay: RelayConfig::UsbSerial {
                host: "local".into(),
                node: "COM25".into(),
                driver: "ch340".into(),
                channels: RelayChannels {
                    power: Some(1),
                    reset: Some(2),
                    download: Some(3),
                    ..RelayChannels::default()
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
        assert!(summary.recipes.contains(&NodeRecipe::RebootIntoDownload));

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

    /// A serial-only DUT for endpoint provisioning tests. A nonzero `a2a_port`
    /// reserves that port so MCP listener allocation has to skip it.
    fn provisioning_dut(id: &str, name: &str, a2a_port: u16) -> DutConfig {
        DutConfig {
            id: id.into(),
            name: name.into(),
            domain_id: None,
            serial: SerialConfig {
                host: "local".into(),
                port: "COM9".into(),
                baud: 115_200,
                format: "8N1".into(),
                disable_log_persistence: false,
                reference_log: None,
                reference_similarity: None,
                split_logs: false,
                highlight_agent_commands: true,
                garble_guard: true,
            },
            adb: AdbConfig::default(),
            relay: RelayConfig::Disabled,
            mcp: McpConfig::StreamableHttp { url: String::new() },
            a2a: DutA2aConfig {
                enabled: a2a_port != 0,
                port: a2a_port,
                ..DutA2aConfig::default()
            },
            flash: FlashConfig::default(),
            media: DutMediaConfig::default(),
            heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig::default(),
        }
    }

    #[test]
    fn upsert_dut_provisions_unique_mcp_listener_and_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");

        let rev = core.config().revisions().duts;
        // Reserve 8798 as an enabled A2A port so the DUT MCP listener skips both 8797 and 8798.
        core.upsert_dut(provisioning_dut("dut-1", "Board One", 8798), Some(rev))
            .expect("upsert dut-1");
        let rev2 = core.config().revisions().duts;
        core.upsert_dut(provisioning_dut("dut-2", "Board Two", 0), Some(rev2))
            .expect("upsert dut-2");

        let settings = core.config().settings();
        let l1 = settings
            .agent_access
            .listener_for_dut("dut-1")
            .expect("listener 1");
        let l2 = settings
            .agent_access
            .listener_for_dut("dut-2")
            .expect("listener 2");
        assert!(l1.port >= 8797);
        assert_ne!(l1.port, settings.agent_access.http_port);
        assert_ne!(l1.port, 8798);
        assert!(l2.port >= 8797);
        assert_ne!(l2.port, l1.port);

        let c1 = settings
            .agent_access
            .credential_for_listener(&l1.id)
            .expect("cred 1");
        let c2 = settings
            .agent_access
            .credential_for_listener(&l2.id)
            .expect("cred 2");
        assert!(c1.token.starts_with("dth-"));
        assert!(c2.token.starts_with("dth-"));
        assert_ne!(c1.token, c2.token);
        assert_eq!(c1.scope, EndpointScope::dut("dut-1"));
        assert_eq!(c2.scope, EndpointScope::dut("dut-2"));
        assert!(c1.action_filter.is_none());
        assert!(c2.action_filter.is_none());

        core.shutdown();
    }

    /// A daemon-owned endpoint credential follows the switch back to the full
    /// grant. A credential carrying another id on the same listener belongs to
    /// the operator and keeps the grants it was given.
    #[test]
    fn dut_endpoint_credentials_realign_to_the_full_grant() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        let rev = core.config().revisions().duts;
        core.upsert_dut(provisioning_dut("dut-1", "Board One", 0), Some(rev))
            .expect("upsert dut-1");
        let rev2 = core.config().revisions().duts;
        core.upsert_dut(provisioning_dut("dut-2", "Board Two", 0), Some(rev2))
            .expect("upsert dut-2");

        // Age both endpoint credentials to the read-only grant an older build
        // wrote, and hand the second one an operator-chosen id.
        core.config()
            .update_settings_internal(|settings| {
                for (dut_id, id) in [("dut-1", None), ("dut-2", Some("cred-custom"))] {
                    let listener_id = settings
                        .agent_access
                        .listener_for_dut(dut_id)
                        .expect("listener")
                        .id
                        .clone();
                    let cred = settings
                        .agent_access
                        .agents
                        .iter_mut()
                        .find(|c| c.listener_id.as_deref() == Some(listener_id.as_str()))
                        .expect("endpoint credential");
                    cred.action_filter = Some(vec![DutAction::Read]);
                    if let Some(id) = id {
                        cred.id = id.into();
                    }
                }
                true
            })
            .expect("age endpoint credentials");

        let duts = core.config().duts();
        assert!(
            core.ensure_dut_mcp_endpoints(&duts),
            "the daemon-owned credential must be realigned"
        );
        let settings = core.config().settings();
        for (dut_id, expected_filter) in [("dut-1", None), ("dut-2", Some(vec![DutAction::Read]))] {
            let listener = settings
                .agent_access
                .listener_for_dut(dut_id)
                .expect("listener");
            let cred = settings
                .agent_access
                .credential_for_listener(&listener.id)
                .expect("endpoint credential");
            assert_eq!(cred.scope, EndpointScope::dut(dut_id), "scope of {dut_id}");
            assert_eq!(cred.action_filter, expected_filter, "filter of {dut_id}");
        }
        assert!(
            !core.ensure_dut_mcp_endpoints(&duts),
            "an aligned endpoint leaves settings untouched"
        );

        core.shutdown();
    }

    /// The settings-page board test must reach the backend with the channel a
    /// DUT bound and with the port currently shown in the editor, instead of
    /// constructing an empty probe and reporting `unsupported`.
    #[test]
    fn explicit_relay_probe_uses_the_bound_channel_and_draft_node() {
        struct Recorder {
            calls: std::sync::Mutex<Vec<(String, u8)>>,
        }

        #[async_trait::async_trait]
        impl ControlBackend for Recorder {
            async fn power(
                &self,
                _target: &duthub_core::backend::ControlTarget,
                _on: bool,
            ) -> duthub_core::error::DeviceResult<()> {
                Err(duthub_core::error::DeviceError::Unsupported)
            }

            async fn reset(
                &self,
                _target: &duthub_core::backend::ControlTarget,
            ) -> duthub_core::error::DeviceResult<()> {
                Err(duthub_core::error::DeviceError::Unsupported)
            }

            async fn power_key(
                &self,
                _target: &duthub_core::backend::ControlTarget,
                _long_press: bool,
            ) -> duthub_core::error::DeviceResult<()> {
                Err(duthub_core::error::DeviceError::Unsupported)
            }

            async fn probe_channel(
                &self,
                address: &str,
                channel: u8,
            ) -> duthub_core::error::DeviceResult<Option<bool>> {
                self.calls
                    .lock()
                    .expect("probe calls")
                    .push((address.to_owned(), channel));
                Ok(Some(true))
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let config_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("duts.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "relayBoards": [{
                    "id": "b1",
                    "name": "Relay",
                    "host": "local",
                    "node": "COM25",
                    "driver": "CH340",
                    "channelCount": 4
                }],
                "duts": [{
                    "id": "dut-a",
                    "name": "Board A",
                    "serial": {"host": "local", "port": "COM8"},
                    "relay": {
                        "mode": "usb_board",
                        "boardId": "b1",
                        "channels": {"reset": 3}
                    }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let recorder = Arc::new(Recorder {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut options = test_options(tmp.path());
        options.control_backend = Some(recorder.clone() as Arc<dyn ControlBackend>);
        let core = DaemonCore::start(options).expect("start core");

        let outcome = core.relay_probe_board(Some("b1"), None);
        assert_eq!(outcome.state, "online", "{}", outcome.detail);
        assert!(outcome.detail.contains("channel 3"), "{}", outcome.detail);

        // The editor may pass an unsaved port draft; the test must use it.
        let outcome = core.relay_probe_board(Some("b1"), Some("COM99"));
        assert_eq!(outcome.state, "online", "{}", outcome.detail);

        assert_eq!(
            recorder.calls.lock().expect("probe calls").as_slice(),
            &[("COM25".to_owned(), 3), ("COM99".to_owned(), 3)]
        );
        core.shutdown();
    }

    #[test]
    fn serial_connected_notice_is_recognized() {
        assert!(is_serial_connected_notice(SERIAL_CONNECTED_NOTICE));
        assert!(is_serial_connected_notice("  Connected.  "));
        assert!(!is_serial_connected_notice(
            "Connecting to COM8 @ 115200..."
        ));
        assert!(!is_serial_connected_notice(
            "Could not connect to COM8: Access is denied"
        ));
        assert!(!is_serial_connected_notice(""));
    }

    #[test]
    fn ensure_domain_mcp_endpoints_provisions_root_and_custom_domains() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");

        let settings = core.config().settings();
        let root_cred = settings
            .agent_access
            .credential_for_domain(ROOT_DOMAIN_ID)
            .expect("startup should provision cred-domain-root");
        assert_eq!(root_cred.id, DutAction::ROOT_DOMAIN_CREDENTIAL_ID);
        assert!(root_cred.token.starts_with("dth-"));
        assert!(root_cred.enabled);
        assert!(root_cred.listener_id.is_none());
        assert_eq!(root_cred.scope, EndpointScope::root_domain());
        assert!(root_cred.action_filter.is_none());

        let duts = core.config().duts();
        assert!(
            !core.ensure_domain_mcp_endpoints(&duts),
            "repeating provisioning when root credential is valid must be a no-op"
        );

        let rev = core.config().revisions().duts;
        let (_rev, dom) = core
            .upsert_domain(
                duthub_core::domain::DutDomain {
                    id: String::new(),
                    name: "LabA".to_owned(),
                    parent_id: None,
                    description: "Lab A".to_owned(),
                    allowed_actions: None,
                },
                Some(rev),
            )
            .expect("create domain");
        let settings = core.config().settings();
        let dom_listener = settings
            .agent_access
            .listener_for_domain(&dom.id)
            .expect("domain listener");
        let dom_cred = settings
            .agent_access
            .credential_for_domain(&dom.id)
            .expect("domain credential");
        assert_eq!(
            dom_cred.listener_id.as_deref(),
            Some(dom_listener.id.as_str())
        );
        assert!(dom_cred.token.starts_with("dth-"));

        // Deleting the custom domain removes its listener and credential.
        let rev = core.config().revisions().duts;
        core.delete_domain(&dom.id, Some(rev))
            .expect("delete domain");
        let after_delete = core.config().settings();
        assert!(
            after_delete
                .agent_access
                .listener_for_domain(&dom.id)
                .is_none()
        );
        assert!(
            after_delete
                .agent_access
                .credential_for_domain(&dom.id)
                .is_none()
        );
        assert!(
            after_delete
                .agent_access
                .credential_for_domain(ROOT_DOMAIN_ID)
                .is_some()
        );

        core.shutdown();
    }

    #[test]
    fn boot_learning_rejects_concurrent_runs_and_releases_guard_on_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).expect("create config dir");
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-learn",
                    "name": "DUT Learn",
                    "serial": { "host": "local", "port": "COM3" }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");

        {
            let mut active = lock_unpoisoned(&core.boot_learning_duts);
            active.insert("dut-learn".to_owned());
        }
        assert_eq!(
            core.start_boot_learning("dut-learn", Some(95)),
            Err(BootLearnError::Busy("dut-learn".to_owned()))
        );
        {
            let mut active = lock_unpoisoned(&core.boot_learning_duts);
            active.remove("dut-learn");
        }

        // Failure (no power/reset control configured) must release the per-DUT guard.
        let err = core
            .start_boot_learning("dut-learn", Some(95))
            .expect_err("learning without relay control should fail");
        assert!(matches!(err, BootLearnError::Failed(_)), "{err:?}");
        assert!(
            !lock_unpoisoned(&core.boot_learning_duts).contains("dut-learn"),
            "guard must release dut_id on failure"
        );

        let err2 = core
            .start_boot_learning("dut-learn", Some(95))
            .expect_err("subsequent attempt must not be stuck in Busy");
        assert!(matches!(err2, BootLearnError::Failed(_)), "{err2:?}");

        core.shutdown();
    }

    #[test]
    fn boot_learning_rejects_dut_with_disk_logging_disabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).expect("create config dir");
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-nodisk",
                    "name": "No Disk DUT",
                    "serial": {
                        "host": "local",
                        "port": "COM3",
                        "disableLogPersistence": true,
                        "splitLogs": true
                    }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        let err = core
            .start_boot_learning("dut-nodisk", Some(95))
            .expect_err("boot learning must reject when disk logging is disabled");
        assert!(matches!(err, BootLearnError::Invalid(_)), "{err:?}");
        core.shutdown();
    }

    #[test]
    fn apply_duts_side_effects_toggles_disk_logging_on_open_session() {
        fn total_log_bytes(root: &std::path::Path) -> u64 {
            let mut total = 0u64;
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else if matches!(
                        path.extension().and_then(|s| s.to_str()),
                        Some("log" | "txt")
                    ) {
                        total += entry.metadata().map_or(0, |m| m.len());
                    }
                }
            }
            total
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).expect("create config dir");
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-live",
                    "name": "Live DUT",
                    "serial": {
                        "host": "local",
                        "port": "COM3",
                        "disableLogPersistence": false,
                        "splitLogs": false
                    }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        core.device()
            .open_named_session_with_log_options(
                "dut-live",
                "Live DUT",
                "COM3",
                115_200,
                duthub_device::SessionKind::Demo,
                SerialLogOptions {
                    enabled: true,
                    split: false,
                    reference: None,
                },
            )
            .expect("open demo session");

        let identity = duthub_core::lease::WriteIdentity::gui();
        core.device()
            .write_line("dut-live", identity.clone(), "first-persisted-marker")
            .expect("write initial line");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let initial_bytes = loop {
            core.device().flush_session_logs("dut-live");
            let bytes = total_log_bytes(core.artifact_root());
            if bytes > 0 {
                break bytes;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "initial write did not reach portable archive"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };

        // Disable disk logging live on the open session.
        let _ = core
            .config()
            .update_duts_internal(|file| {
                let dut = file.duts.iter_mut().find(|d| d.id == "dut-live").unwrap();
                dut.serial.disable_log_persistence = true;
                true
            })
            .expect("disable persistence");
        core.apply_duts_side_effects(&core.config().duts());
        core.device().flush_session_logs("dut-live");
        let bytes_when_disabled = total_log_bytes(core.artifact_root());

        core.device()
            .write_line("dut-live", identity.clone(), "suppressed-disk-marker")
            .expect("write while disabled");
        let mut bus_saw_suppressed = false;
        let bus_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < bus_deadline {
            let events = core.device().read_log("sess-dut-live", 0, usize::MAX);
            if events.iter().any(|ev| match &ev.event {
                duthub_core::ipc::UiEvent::SerialChunk { text, .. } => {
                    text.contains("suppressed-disk-marker")
                }
                _ => false,
            }) {
                bus_saw_suppressed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            bus_saw_suppressed,
            "bus stream must continue while disk logging is disabled"
        );
        core.device().flush_session_logs("dut-live");
        assert_eq!(
            total_log_bytes(core.artifact_root()),
            bytes_when_disabled,
            "disk log bytes must not grow while disableLogPersistence is true"
        );

        // Re-enable disk logging live without reopening the session.
        let _ = core
            .config()
            .update_duts_internal(|file| {
                let dut = file.duts.iter_mut().find(|d| d.id == "dut-live").unwrap();
                dut.serial.disable_log_persistence = false;
                true
            })
            .expect("reenable persistence");
        core.apply_duts_side_effects(&core.config().duts());
        core.device()
            .write_line("dut-live", identity, "resumed-disk-marker")
            .expect("write after re-enable");
        let resume_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            core.device().flush_session_logs("dut-live");
            if total_log_bytes(core.artifact_root()) > bytes_when_disabled.max(initial_bytes) {
                break;
            }
            assert!(
                std::time::Instant::now() < resume_deadline,
                "disk logging did not resume on open session"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        core.device().close_session("dut-live").ok();
        core.shutdown();
    }

    #[test]
    fn lease_protected_emits_lease_changed_on_enter_and_exit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).expect("create config dir");
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-prot",
                    "name": "Board Protected",
                    "serial": { "host": "local", "port": "DEMO" }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        let mut rx = core.subscribe();

        let holder = duthub_core::lease::LeaseHolder::Agent {
            agent_name: "flasher".into(),
            credential_id: "cred-flash".into(),
        };
        let _grant = core.leases().acquire("dut-prot", &holder, None).unwrap();
        core.leases()
            .enter_protected("dut-prot", "flash_update image/update.img")
            .unwrap();

        let mut saw_protected_lease = false;
        while let Ok(ev) = rx.try_recv() {
            if let DaemonEvent::LeaseChanged { lease } = ev
                && lease.dut_id == "dut-prot"
                && lease.phase == "protected"
            {
                assert_eq!(
                    lease.protected_op.as_deref(),
                    Some("flash_update image/update.img")
                );
                saw_protected_lease = true;
            }
        }
        assert!(saw_protected_lease, "expected LeaseChanged(protected)");

        core.leases().exit_protected("dut-prot").unwrap();
        let mut saw_free_lease = false;
        while let Ok(ev) = rx.try_recv() {
            if let DaemonEvent::LeaseChanged { lease } = ev
                && lease.dut_id == "dut-prot"
                && lease.phase == "free"
            {
                assert!(lease.protected_op.is_none());
                saw_free_lease = true;
            }
        }
        assert!(saw_free_lease, "expected LeaseChanged(free)");

        core.shutdown();
    }

    /// UT for `RuntimeMcpState` Agent command marker lookup and `commandTag` self-toggle.
    /// # Brief
    /// 1. A DUT without `highlightAgentCommands` resolves the default `# [agent]` marker.
    /// 2. A custom settings marker is picked up live.
    /// 3. Disabling tagging persists `highlightAgentCommands: false`, broadcasts
    ///    `ConfigChanged(Duts)` with an incremented `duts` revision, and clears the marker.
    /// 4. Repeating disable is an idempotent no-op without a duplicate `ConfigChanged(Duts)`.
    /// 5. Re-enabling restores the marker, bumps `revisions.duts`, and omits the default
    ///    `highlightAgentCommands` key from `duts.json`.
    /// 6. Manual takeover rejects toggles, and unknown DUTs are rejected.
    #[test]
    fn ut_runtime_mcp_state_agent_command_marker_toggle_and_event() {
        use duthub_mcp::state::McpState as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).expect("create config dir");
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "board-tag",
                    "name": "Board Tag",
                    "serial": { "host": "local", "port": "DEMO" }
                }]
            }))
            .expect("duts json"),
        )
        .expect("write duts");

        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        let state = core.mcp_state().clone();
        assert_eq!(
            state.agent_command_marker("board-tag").as_deref(),
            Some("# [agent]")
        );
        assert_eq!(
            state.agent_highlight_mode("board-tag"),
            duthub_mcp::state::AgentHighlightMode::Marker("# [agent]".into())
        );
        assert_eq!(state.serial_terminal_context("board-tag"), None);

        core.config()
            .update_settings_internal(|settings| {
                settings.serial.agent_command_marker = Some("# [ci]".into());
                true
            })
            .expect("update marker");
        assert_eq!(
            state.agent_command_marker("board-tag").as_deref(),
            Some("# [ci]")
        );
        assert_eq!(
            state.agent_highlight_mode("board-tag"),
            duthub_mcp::state::AgentHighlightMode::Marker("# [ci]".into())
        );

        // Open a demo session so `serial_read` `is_tx` derivation and `serial_write_highlighted`
        // run against live EventBus envelopes.
        core.device
            .open_session(
                "board-tag",
                "DEMO",
                115_200,
                duthub_device::SessionKind::Demo,
            )
            .expect("open demo session");
        assert!(
            state
                .serial_write_highlighted(
                    "board-tag",
                    "echo runtime_check",
                    duthub_core::lease::WriteIdentity::system(),
                    false,
                )
                .is_ok()
        );
        let mut saw_tx = false;
        let mut page = None;
        for _ in 0..20 {
            if let Some(p) = state.serial_read("board-tag", 0, 200) {
                saw_tx = p
                    .lines
                    .iter()
                    .any(|l| l.is_tx && l.text.starts_with("[TX] "));
                page = Some(p);
                if saw_tx {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let page = page.expect("serial_read open session");
        assert!(
            saw_tx,
            "expected daemon TX annotation with is_tx == true: {:?}",
            page.lines
        );
        assert!(
            page.lines
                .iter()
                .filter(|l| !l.text.starts_with("[TX] "))
                .all(|l| !l.is_tx)
        );
        // Unknown or failed adb_exec op must not wipe session state.
        assert!(
            state
                .adb_exec(
                    "board-tag",
                    "unsupported",
                    None,
                    None,
                    None,
                    500,
                    duthub_core::lease::WriteIdentity::system(),
                )
                .is_err()
        );

        let initial_duts_rev = core.config().revisions().duts;
        let mut rx = core.subscribe();
        assert_eq!(
            state.set_highlight_agent_commands("board-tag", false),
            Ok(false)
        );
        assert_eq!(state.agent_command_marker("board-tag"), None);
        let persisted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(cfg_dir.join("duts.json")).expect("read duts"),
        )
        .expect("parse duts");
        assert_eq!(
            persisted["duts"][0]["serial"]["highlightAgentCommands"],
            serde_json::json!(false)
        );
        let mut rev_after_disable = None;
        while let Ok(ev) = rx.try_recv() {
            if let DaemonEvent::ConfigChanged {
                config_kind: crate::config::ConfigKind::Duts,
                revisions,
            } = ev
            {
                rev_after_disable = Some(revisions.duts);
            }
        }
        let rev_after_disable = rev_after_disable.expect("expected ConfigChanged(Duts)");
        assert!(
            rev_after_disable > initial_duts_rev,
            "expected duts revision to increment ({rev_after_disable} > {initial_duts_rev})"
        );

        // Idempotent no-op must not emit a duplicate ConfigChanged(Duts).
        assert_eq!(
            state.set_highlight_agent_commands("board-tag", false),
            Ok(false)
        );
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    DaemonEvent::ConfigChanged {
                        config_kind: crate::config::ConfigKind::Duts,
                        ..
                    }
                ),
                "unexpected duplicate ConfigChanged(Duts)"
            );
        }

        // Re-enabling restores the marker, bumps revisions, and omits default true in JSON.
        assert_eq!(
            state.set_highlight_agent_commands("board-tag", true),
            Ok(true)
        );
        assert_eq!(
            state.agent_command_marker("board-tag").as_deref(),
            Some("# [ci]")
        );
        let mut rev_after_enable = None;
        while let Ok(ev) = rx.try_recv() {
            if let DaemonEvent::ConfigChanged {
                config_kind: crate::config::ConfigKind::Duts,
                revisions,
            } = ev
            {
                rev_after_enable = Some(revisions.duts);
            }
        }
        let rev_after_enable = rev_after_enable.expect("expected ConfigChanged(Duts) on re-enable");
        assert!(
            rev_after_enable > rev_after_disable,
            "expected duts revision to increment on re-enable ({rev_after_enable} > {rev_after_disable})"
        );
        let persisted_enabled: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(cfg_dir.join("duts.json")).expect("read duts"),
        )
        .expect("parse duts");
        assert!(
            persisted_enabled["duts"][0]["serial"]
                .get("highlightAgentCommands")
                .is_none(),
            "highlightAgentCommands must be omitted when true: {persisted_enabled}"
        );

        // Manual takeover must block Agent toggles via begin_agent_action.
        core.leases()
            .set_manual_control(true)
            .expect("enable manual control");
        assert!(
            state
                .set_highlight_agent_commands("board-tag", false)
                .is_err(),
            "manual takeover must reject commandTag changes"
        );
        core.leases()
            .set_manual_control(false)
            .expect("disable manual control");

        assert!(
            state
                .set_highlight_agent_commands("missing-dut", false)
                .is_err()
        );

        core.shutdown();
    }

    #[test]
    fn baud_override_never_mutates_duts_json_and_reverts_on_expiry_lease_and_manual_takeover() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-baud",
                    "name": "Board",
                    "serial": { "host": "local", "port": "DEMO", "baud": 115_200, "format": "8N1" }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");

        core.device()
            .open_named_session(
                "dut-baud",
                "Board",
                "DEMO",
                115_200,
                duthub_device::SessionKind::Demo,
            )
            .expect("open demo session");
        assert_eq!(core.device().active_baud("dut-baud"), Some(115_200));

        // 1. Agent temporary override switches live baud without touching duts.json.
        let outcome = core
            .baud_overrides
            .apply_agent_override(
                "dut-baud",
                1_500_000,
                15,
                Some("agent:test".into()),
                Some("uboot 1.5M".into()),
                None,
            )
            .expect("apply agent override");
        assert_eq!(outcome.baud, 1_500_000);
        assert_eq!(outcome.configured_baud, 115_200);
        assert!(!outcome.persisted);
        assert_eq!(core.device().active_baud("dut-baud"), Some(1_500_000));
        assert!(core.active_baud_override_info("dut-baud").is_some());
        let saved: DutsFile =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("duts.json")).unwrap())
                .unwrap();
        assert_eq!(saved.duts[0].serial.baud, 115_200);

        // 2. Unrelated duts.json save must NOT clobber the active temporary override.
        core.config()
            .update_duts_internal(|file| {
                file.duts[0].name = "Board Renamed".into();
                true
            })
            .expect("rename dut");
        core.apply_duts_side_effects(&core.config().duts());
        assert_eq!(core.device().active_baud("dut-baud"), Some(1_500_000));
        assert!(core.active_baud_override_info("dut-baud").is_some());

        // 3. TTL expiry collects and reverts back to configured baseline.
        let expired = core
            .baud_overrides
            .collect_expired(Instant::now() + Duration::from_secs(20));
        assert_eq!(expired, vec!["dut-baud".to_owned()]);
        core.revert_agent_baud_override("dut-baud", "lease_expired")
            .expect("revert expired");
        assert_eq!(core.device().active_baud("dut-baud"), Some(115_200));
        assert!(core.active_baud_override_info("dut-baud").is_none());

        // 4. Bound explicit lease end triggers auto-revert.
        let grant = core
            .leases()
            .acquire(
                "dut-baud",
                &duthub_core::LeaseHolder::Agent {
                    credential_id: "c1".into(),
                    agent_name: "agent-c1".into(),
                },
                None,
            )
            .expect("acquire lease");
        core.baud_overrides
            .apply_agent_override(
                "dut-baud",
                1_500_000,
                180,
                Some("agent:c1".into()),
                None,
                Some((grant.lease_id.clone(), grant.generation)),
            )
            .expect("apply bound override");
        core.leases()
            .release("dut-baud", &grant.lease_id)
            .expect("release lease");
        let reverted = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            core.device().active_baud("dut-baud") == Some(115_200)
                && core.active_baud_override_info("dut-baud").is_none()
        });
        assert!(reverted, "bound lease release must auto-revert override");

        // 5. Manual takeover triggers auto-revert for active overrides.
        core.baud_overrides
            .apply_agent_override("dut-baud", 921_600, 180, None, None, None)
            .expect("apply override before manual takeover");
        core.leases()
            .set_manual_control(true)
            .expect("enable manual takeover");
        let reverted = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            core.device().active_baud("dut-baud") == Some(115_200)
                && core.active_baud_override_info("dut-baud").is_none()
        });
        assert!(reverted, "manual takeover must auto-revert override");
        core.leases()
            .set_manual_control(false)
            .expect("disable manual takeover");

        // 6. Human baud change persists to duts.json and clears override.
        core.baud_overrides
            .apply_agent_override("dut-baud", 921_600, 180, None, None, None)
            .expect("apply override");
        let human = core
            .set_dut_baud_human("dut-baud", 1_500_000, true)
            .expect("human set baud");
        assert!(human.persisted);
        assert_eq!(human.baud, 1_500_000);
        assert_eq!(human.configured_baud, 1_500_000);
        assert!(core.active_baud_override_info("dut-baud").is_none());
        let saved: DutsFile =
            serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("duts.json")).unwrap())
                .unwrap();
        assert_eq!(saved.duts[0].serial.baud, 1_500_000);

        core.shutdown();
    }

    #[test]
    fn upsert_dut_reconciles_serial_port_change_immediately() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".duthub");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("duts.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "version": 1,
                "duts": [{
                    "id": "dut-reconf",
                    "name": "Board",
                    "serial": { "host": "local", "port": "DEMO", "baud": 115_200, "format": "8N1" }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let core = DaemonCore::start(test_options(tmp.path())).expect("start core");
        core.device()
            .open_named_session(
                "dut-reconf",
                "Board",
                "DEMO",
                115_200,
                duthub_device::SessionKind::Demo,
            )
            .expect("open demo session");
        assert_eq!(
            core.device().session_summary("dut-reconf").map(|s| s.port),
            Some("DEMO".to_owned())
        );

        // Clearing the serial port for a Real session closes it; switching DEMO -> COM99 closes DEMO.
        let mut updated = core.config().duts().duts[0].clone();
        updated.serial.port = "COM99".to_owned();
        let _ = core.upsert_dut(updated, None).expect("upsert updated port");
        let summary = core.device().session_summary("dut-reconf");
        assert!(
            summary.as_ref().is_none_or(|s| s.port == "COM99"),
            "old DEMO port must be closed or replaced after save: {summary:?}"
        );
        core.shutdown();
    }
}
