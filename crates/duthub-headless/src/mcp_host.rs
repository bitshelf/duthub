//! Bridge desktop state into the MCP runtime.
//!
//! A background thread hosts HTTP, bound to loopback by default or all interfaces when LAN access is enabled.
//! Workbench publishes DUT summaries and recent logs to a shared snapshot.
//!   A background writer persists the snapshot about every two seconds for the stdio process.
//! `RuntimeMcpState` consumes each approval token once.

use std::collections::{BTreeSet, HashMap};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::time::Duration;

use duthub_core::ApprovalManager;
use duthub_core::alerts::{
    AlertCenter, AlertCode, AlertLevel, AlertSource, AlertText, ReportRejection, now_ms,
};
use duthub_core::lease::{
    ControlLeaseManager, LeaseAuthority as _, LeaseError, LeasePhase, WriteIdentity,
};
use duthub_core::media_op::MediaOpSubmitter;
use duthub_core::model::DutsFile;
use duthub_core::node::{DutNode, DutNodeSummary, NodeRecipe, RecipeStep, plan_recipe};
use duthub_core::util::{lock_unpoisoned, read_unpoisoned};
use duthub_device::DeviceService;
use duthub_device::control::{ControlAction, ControlEntryError, ControlService};
use duthub_device::heartbeat::HeartbeatService;
use duthub_mcp::auth_http::{AccessContext, lease_error_code};
use duthub_mcp::notify::{
    MESSAGE_MAX_CHARS, NotifyLevel, NotifyOutcome, NotifyRequest, TITLE_MAX_CHARS, ThrottleReason,
    UserNotifier,
};
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, ControlStatusDto, DutInfo, DutSummary,
    FlashPresetSummaryDto, HeartbeatUpdate, HeartbeatViewDto, HidResultDto, LeaseGrantDto,
    LogLineDto, LogReadResult, McpState, OpenOcdResultDto, ProcessResultDto,
};
use duthub_mcp::transport::ListenerHandle;
use duthub_media::MediaUrls;

use crate::config::ConfigStore;
use crate::core::{emit_alert, report_alert, withdraw_alert};
use crate::probe_host::ProbeHost;

/// `notify_user` burst/rate per authenticated credential.
const CREDENTIAL_BURST: u32 = 2;
const CREDENTIAL_PER_MINUTE: u32 = 3;
/// `notify_user` burst/rate across every credential.
const GLOBAL_BURST: u32 = 4;
const GLOBAL_PER_MINUTE: u32 = 10;
/// Upper bound of per-credential buckets kept in memory.
const MAX_CREDENTIAL_BUCKETS: usize = 128;

/// Discrete token bucket; `refill_per_ms` keeps fractional tokens.
#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_ms: f64,
    last_ms: Option<u64>,
}

impl TokenBucket {
    fn new(capacity: u32, per_minute: u32) -> Self {
        Self {
            tokens: f64::from(capacity),
            capacity: f64::from(capacity),
            refill_per_ms: f64::from(per_minute) / 60_000.0,
            last_ms: None,
        }
    }

    /// Refill up to `now_ms` and report whether at least one token is free.
    fn has_token(&mut self, now_ms: u64) -> bool {
        let last = self.last_ms.unwrap_or(now_ms);
        #[expect(
            clippy::cast_precision_loss,
            reason = "elapsed ms between rate-limit refills fits well within f64 mantissa"
        )]
        let elapsed = now_ms.saturating_sub(last) as f64;
        self.tokens = (self.tokens + elapsed * self.refill_per_ms).min(self.capacity);
        self.last_ms = Some(now_ms);
        self.tokens >= 1.0
    }

    fn take(&mut self) {
        self.tokens = (self.tokens - 1.0).max(0.0);
    }

    fn is_full(&self) -> bool {
        self.tokens >= self.capacity
    }
}

/// Host-side rate limiter for `notify_user`. A credential can only spend its
/// own bucket, so one chatty Agent cannot starve the others; the global bucket
/// caps the total rate a user's UI can be woken at.
#[derive(Debug)]
struct NotifyRateLimiter {
    per_credential: Mutex<HashMap<String, TokenBucket>>,
    global: Mutex<TokenBucket>,
}

impl NotifyRateLimiter {
    fn new() -> Self {
        Self {
            per_credential: Mutex::new(HashMap::new()),
            global: Mutex::new(TokenBucket::new(GLOBAL_BURST, GLOBAL_PER_MINUTE)),
        }
    }

    /// Consume one token from every applicable bucket, or nothing at all.
    fn try_acquire(&self, credential_id: Option<&str>, now_ms: u64) -> bool {
        let mut global = self
            .global
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let global_ok = global.has_token(now_ms);
        let mut buckets = self
            .per_credential
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if buckets.len() > MAX_CREDENTIAL_BUCKETS {
            buckets.retain(|_, bucket| !bucket.is_full());
        }
        let credential_ok = match credential_id {
            Some(id) => buckets
                .entry(id.to_owned())
                .or_insert_with(|| TokenBucket::new(CREDENTIAL_BURST, CREDENTIAL_PER_MINUTE))
                .has_token(now_ms),
            None => true,
        };
        if !(global_ok && credential_ok) {
            return false;
        }
        global.take();
        if let Some(id) = credential_id
            && let Some(bucket) = buckets.get_mut(id)
        {
            bucket.take();
        }
        true
    }
}

/// Live tool configuration synced from `settings.json` into `RuntimeMcpState`.
#[derive(Debug, Clone, Default)]
pub struct RuntimeToolsConfig {
    pub flash_tools: Vec<duthub_core::model::FlashToolPreset>,
    pub adb_executable: String,
}

pub struct RuntimeMcpState {
    config: Arc<ConfigStore>,
    device: Arc<DeviceService>,
    baud_overrides: Arc<crate::core::BaudOverrideManager>,
    snapshot: Arc<std::sync::Mutex<duthub_mcp::snapshot::StateSnapshot>>,
    approval: Arc<ApprovalManager>,
    /// Shared device control entry point: authorization, bindings, capabilities, and driver dispatch.
    control: Arc<ControlService>,
    /// Heartbeat service (allows updating command/interval via MCP).
    heartbeat: Arc<HeartbeatService>,
    media_urls: MediaUrls,
    /// Headless media-op submission port backed by [`duthub_media::MediaManager`].
    media_ops: Arc<dyn MediaOpSubmitter>,
    /// Alert center shared across daemon services and pushed to connected thin clients.
    alerts: Arc<std::sync::Mutex<AlertCenter>>,
    /// Pushes accepted alerts to connected thin clients, the same stream device alerts use.
    events_tx: tokio::sync::broadcast::Sender<crate::core::DaemonEvent>,
    /// Configured DUTs whose folder-ownership decision was already raised in
    /// this daemon session. Config commits do not ask again for them; a
    /// blocked Agent call may, once the operator dismissed the alert.
    dut_dir_announced: Mutex<BTreeSet<String>>,
    /// `OpenOCD` + HID probe host.
    probes: Arc<ProbeHost>,
    /// Shared Tokio handle used for async probe RPC calls inside blocking MCP handlers.
    runtime_handle: tokio::runtime::Handle,
    /// Active locale synced from `settings.appearance.language`.
    locale: Arc<RwLock<duthub_mcp::i18n::McpLocale>>,
    /// Runtime directory (`<config>/.duthub/data`): anchor for logs and skill export.
    work_dir: PathBuf,
    /// Workspace root that owns the per-DUT artifact directories.
    artifact_root: PathBuf,
    /// Agent access context (auth / leases / audit) shared with `DeviceService`.
    access: Option<Arc<AccessContext>>,
    /// Live flash presets and ADB executable path synced from `settings.json`.
    tools_config: Arc<Mutex<RuntimeToolsConfig>>,
    /// Host-side `notify_user` rate limiting (per credential + global).
    notify_limiter: NotifyRateLimiter,
    /// Monotonic media-op request ID generator.
    media_op_seq: std::sync::atomic::AtomicU64,
    /// Process startup timestamp used as the live serial `sessionEpoch` so Agents detect restarts.
    process_epoch_ms: u64,
}

impl std::fmt::Debug for RuntimeMcpState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeMcpState")
            .field("work_dir", &self.work_dir)
            .field("artifact_root", &self.artifact_root)
            .field("process_epoch_ms", &self.process_epoch_ms)
            .finish_non_exhaustive()
    }
}

impl RuntimeMcpState {
    #[expect(
        clippy::too_many_arguments,
        reason = "runtime state constructor injects all DaemonCore services in one call"
    )]
    pub(crate) fn new(
        config: Arc<ConfigStore>,
        device: Arc<DeviceService>,
        baud_overrides: Arc<crate::core::BaudOverrideManager>,
        snapshot: Arc<std::sync::Mutex<duthub_mcp::snapshot::StateSnapshot>>,
        control: Arc<ControlService>,
        approval: Arc<ApprovalManager>,
        heartbeat: Arc<HeartbeatService>,
        media_urls: MediaUrls,
        media_ops: Arc<dyn MediaOpSubmitter>,
        alerts: Arc<std::sync::Mutex<AlertCenter>>,
        probes: Arc<ProbeHost>,
        runtime_handle: tokio::runtime::Handle,
        locale: Arc<RwLock<duthub_mcp::i18n::McpLocale>>,
        work_dir: PathBuf,
        artifact_root: PathBuf,
        access: Option<Arc<AccessContext>>,
        tools_config: Arc<Mutex<RuntimeToolsConfig>>,
        events_tx: tokio::sync::broadcast::Sender<crate::core::DaemonEvent>,
    ) -> Self {
        Self {
            config,
            device,
            baud_overrides,
            snapshot,
            approval,
            control,
            heartbeat,
            media_urls,
            media_ops,
            alerts,
            events_tx,
            dut_dir_announced: Mutex::new(BTreeSet::new()),
            probes,
            runtime_handle,
            locale,
            work_dir,
            artifact_root,
            access,
            tools_config,
            notify_limiter: NotifyRateLimiter::new(),
            media_op_seq: std::sync::atomic::AtomicU64::new(1),
            process_epoch_ms: duthub_core::util::unix_ms(),
        }
    }

    fn resolve_flash_preset(
        &self,
        dut_id: Option<&str>,
        preset_id: Option<&str>,
    ) -> Result<duthub_core::model::FlashToolPreset, String> {
        let cfg = self
            .tools_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dut_flash = dut_id.and_then(|id| {
            self.config
                .duts()
                .duts
                .into_iter()
                .find(|d| d.id == id)
                .map(|d| d.flash)
        });
        let preset = if let Some(wanted) = preset_id.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.flash_tools
                .iter()
                .find(|p| p.id == wanted || p.name.eq_ignore_ascii_case(wanted))
                .ok_or_else(|| format!("flash preset not found: {wanted}"))?
        } else if let Some(df) = dut_flash.as_ref() {
            df.preset_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|pid| cfg.flash_tools.iter().find(|p| p.id == pid))
                .or_else(|| {
                    let exe = df.executable.trim();
                    (!exe.is_empty())
                        .then(|| {
                            cfg.flash_tools
                                .iter()
                                .find(|p| p.executable.trim().eq_ignore_ascii_case(exe))
                        })
                        .flatten()
                })
                .or_else(|| {
                    cfg.flash_tools
                        .iter()
                        .find(|p| !p.executable.trim().is_empty())
                })
                .or_else(|| cfg.flash_tools.first())
                .ok_or_else(|| "no flash tool preset is configured in settings.json".to_string())?
        } else {
            cfg.flash_tools
                .iter()
                .find(|p| !p.executable.trim().is_empty())
                .or_else(|| cfg.flash_tools.first())
                .ok_or_else(|| "no flash tool preset is configured in settings.json".to_string())?
        };
        if preset.executable.trim().is_empty() {
            return Err(format!(
                "flash preset {} has no executable configured",
                preset.id
            ));
        }
        Ok(preset.clone())
    }

    fn resolve_adb_executable(&self) -> String {
        let cfg = lock_unpoisoned(&self.tools_config);
        duthub_tooldown::resolve::effective_spec(&cfg.adb_executable, "adb")
    }

    fn begin_agent_action(
        lease: Option<&Arc<ControlLeaseManager>>,
    ) -> Result<Option<impl Drop + '_>, String> {
        lease
            .map(|lease| lease.begin_agent_action().map_err(|err| lease_err(&err)))
            .transpose()
    }

    /// Route control actions through the shared device entry point and return typed authorization errors.
    /// An action that fails during device execution also queues an alert.
    /// `ApprovalRequired` tells the client to request approval as part of normal operation.
    /// That response does not queue an alert.
    fn control_execute(
        &self,
        dut_id: &str,
        action: ControlAction,
        approval_token: &str,
        writer: &WriteIdentity,
    ) -> Result<(), String> {
        let clears_context = matches!(
            action,
            ControlAction::Reset
                | ControlAction::Power { on: false }
                | ControlAction::PowerCycle { .. }
                | ControlAction::EnterDownload { .. }
        );
        let action_label = action.mark_label().to_string();
        let res = self
            .control
            .execute_by_id_as(dut_id, action, approval_token, writer)
            .map_err(|err| match err {
                ControlEntryError::Approval(approval) => {
                    format!(
                        "ApprovalRequired/{}: {}",
                        code_of(approval),
                        approval.message()
                    )
                }
                ControlEntryError::Device(err) => {
                    if !matches!(err, duthub_core::DeviceError::Lease(_)) {
                        self.report_control_failure(dut_id, &action_label, &err.to_string());
                    }
                    err.to_string()
                }
            });
        if res.is_ok() && clears_context {
            self.device.clear_terminal_context(dut_id);
        }
        res
    }

    /// Relay write failures queue alerts. Read-only relay status queries do not.
    fn relay_test_execute(
        &self,
        dut_id: &str,
        channel: u8,
        approval_token: &str,
        writer: &WriteIdentity,
    ) -> Result<duthub_core::backend::ChannelTestReport, String> {
        self.control
            .channel_test_as(dut_id, channel, approval_token, writer)
            .map_err(|err| match &err {
                ControlEntryError::Device(device_err) => {
                    if !matches!(device_err, duthub_core::DeviceError::Lease(_)) {
                        self.report_control_failure(
                            dut_id,
                            &format!("relay round-trip test CH{channel}"),
                            &device_err.to_string(),
                        );
                    }
                    err.to_string()
                }
                ControlEntryError::Approval(_) => err.to_string(),
            })
    }

    /// Shared lease operations report an error when no access context was configured.
    fn lease_manager(&self) -> Result<&Arc<ControlLeaseManager>, String> {
        self.access.as_ref().map(|a| &a.lease).ok_or_else(|| {
            "control lease is unavailable on this state source (daemon HTTP runtime only)".into()
        })
    }

    /// Report a structured alert through the shared center, which checks
    /// deduplication and suppression, and push it to connected thin clients.
    fn report_control_failure(&self, dut_id: &str, action: &str, err: &str) {
        let text = AlertText::templated(
            AlertCode::ControlFailed,
            vec![
                ("dut".into(), dut_id.to_owned()),
                ("action".into(), action.to_owned()),
                ("error".into(), err.to_owned()),
            ],
        );
        let _ = report_alert(
            &self.alerts,
            &self.events_tx,
            dut_id,
            AlertSource::Control,
            AlertLevel::Warning,
            text,
        );
    }

    /// Raise the folder-ownership decision for every configured DUT whose named
    /// folder still carries the marker of a removed DUT, and withdraw it once
    /// the folder is no longer orphaned. Each orphan is announced once per
    /// daemon session, so an operator who chose to decide later is not asked
    /// again on every config commit.
    pub(crate) fn reconcile_dut_dir_alerts(&self, duts: &DutsFile) {
        let live: Vec<&str> = duts.duts.iter().map(|dut| dut.id.as_str()).collect();
        let mut orphans = Vec::new();
        let mut settled = Vec::new();
        for dut in &duts.duts {
            match duthub_core::dut_artifacts::orphaned_dir(
                &self.artifact_root,
                &dut.id,
                &dut.name,
                &live,
            ) {
                Ok(Some(found)) => orphans.push((dut, found)),
                Ok(None) => settled.push(dut.id.as_str()),
                Err(error) => tracing::debug!(
                    dut_id = %dut.id,
                    %error,
                    "DUT folder ownership cannot be checked"
                ),
            }
        }

        let mut withdrawn = Vec::new();
        let fresh: Vec<usize> = {
            let mut announced = lock_unpoisoned(&self.dut_dir_announced);
            // A DUT that left the configuration has nothing left to decide.
            announced.retain(|dut_id| live.contains(&dut_id.as_str()));
            for dut_id in &settled {
                if announced.remove(*dut_id) {
                    withdrawn.push((*dut_id).to_owned());
                }
            }
            orphans
                .iter()
                .enumerate()
                .filter(|(_, (dut, _))| announced.insert(dut.id.clone()))
                .map(|(index, _)| index)
                .collect()
        };
        for dut_id in withdrawn {
            withdraw_alert(
                &self.alerts,
                &self.events_tx,
                &dut_id,
                AlertSource::DutDirectory,
            );
        }
        for index in fresh {
            let (dut, found) = &orphans[index];
            tracing::warn!(
                dut_id = %dut.id,
                directory = %found.directory,
                previous_owner = %found.owner,
                "DUT directory is owned by a removed DUT and waits for an operator decision"
            );
            self.raise_dut_dir_orphan(&dut.id, &found.directory, &found.owner, &dut.name);
        }
    }

    /// Queue the folder-ownership decision for `dut_id` unless one is already
    /// pending, and remember that this session asked. Returns whether the
    /// operator is being told.
    fn raise_dut_dir_orphan(&self, dut_id: &str, directory: &str, owner: &str, name: &str) -> bool {
        let already_pending = lock_unpoisoned(&self.alerts)
            .pending_items()
            .iter()
            .any(|item| item.dut_id == dut_id && item.source == AlertSource::DutDirectory);
        let told = already_pending
            || report_alert(
                &self.alerts,
                &self.events_tx,
                dut_id,
                AlertSource::DutDirectory,
                AlertLevel::Warning,
                AlertText::templated(
                    AlertCode::DutDirectoryOrphaned,
                    vec![
                        ("dut".into(), name.to_owned()),
                        ("directory".into(), directory.to_owned()),
                        ("owner".into(), owner.to_owned()),
                    ],
                ),
            )
            .is_ok();
        if told {
            lock_unpoisoned(&self.dut_dir_announced).insert(dut_id.to_owned());
        }
        told
    }
}

/// Redact host-side directory prefixes from subprocess output so remote Agents
/// never see Windows host paths or usernames while keeping plain filenames clear.
fn redact_host_dir(text: &str, host_dir: &std::path::Path) -> String {
    let raw = host_dir.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut out = text.to_owned();
    for prefix in [
        format!(r"\\?\{stripped}\"),
        format!(r"\\?\{stripped}/"),
        format!(r"{stripped}\"),
        format!("{stripped}/"),
        format!(r"\\?\{stripped}"),
        stripped.to_owned(),
    ] {
        if !prefix.is_empty() {
            let replacement = if prefix.ends_with('\\') || prefix.ends_with('/') {
                "<dut-dir>/"
            } else {
                "<dut-dir>"
            };
            out = out.replace(&prefix, replacement);
        }
    }
    out
}

/// Format lease errors with the same prefix as the MCP server.
fn lease_err(err: &LeaseError) -> String {
    format!("LeaseRequired/{}: {}", lease_error_code(err), err.message())
}

fn code_of(err: duthub_core::ApprovalError) -> &'static str {
    match err {
        duthub_core::ApprovalError::Missing => "Missing",
        duthub_core::ApprovalError::Unknown => "Unknown",
        duthub_core::ApprovalError::Mismatch => "Mismatch",
    }
}

impl McpState for RuntimeMcpState {
    fn has_media_binding(&self, dut_id: &str) -> Option<bool> {
        let snapshot = self.snapshot.lock().unwrap();
        snapshot
            .duts
            .iter()
            .any(|dut| dut.dut_id == dut_id)
            .then(|| snapshot.media_bindings.iter().any(|id| id == dut_id))
    }

    fn log_archive_dir(&self) -> Option<PathBuf> {
        Some(self.work_dir.clone())
    }

    fn dut_artifact_root(&self) -> Option<PathBuf> {
        Some(self.artifact_root.clone())
    }

    fn report_dut_dir_orphan(&self, dut_id: &str, directory: &str, owner: &str) -> bool {
        // Re-check the folder instead of trusting the caller's `owner`: a folder
        // that belongs to another configured DUT, or that was already taken
        // over, leaves no decision to raise.
        let duts = self.config.duts();
        let live: Vec<&str> = duts.duts.iter().map(|dut| dut.id.as_str()).collect();
        let orphaned =
            duthub_core::dut_artifacts::orphaned_dir(&self.artifact_root, dut_id, directory, &live);
        if !matches!(orphaned, Ok(Some(_))) {
            return false;
        }
        let name = self
            .dut_info(dut_id)
            .map_or_else(|| dut_id.to_owned(), |info| info.name);
        self.raise_dut_dir_orphan(dut_id, directory, owner, &name)
    }

    fn media_streams(&self, dut_id: &str) -> std::collections::BTreeMap<String, String> {
        lock_unpoisoned(&self.media_urls)
            .get(dut_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Submit one capture op to the headless media queue.
    fn media_op(
        &self,
        dut_id: String,
        source: Option<String>,
        op: duthub_core::media_op::MediaOp,
    ) -> Option<duthub_core::media_op::OpReceiver> {
        let req_id = self
            .media_op_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (request, rx) =
            duthub_core::media_op::MediaOpRequest::channel(req_id, dut_id, source, op);
        let _ = self.media_ops.submit(request);
        Some(rx)
    }

    fn list_duts(&self) -> Vec<DutSummary> {
        let topology = self.domain_topology();
        let guard = lock_unpoisoned(&self.snapshot);
        guard
            .duts
            .iter()
            .map(|d| {
                let domain_id = topology.dut_domain(&d.dut_id).to_owned();
                let domain_path = topology.domain_path_display(&domain_id);
                DutSummary {
                    dut_id: d.dut_id.clone(),
                    name: d.name.clone(),
                    source: d.source.clone(),
                    port: d.serial.port.clone(),
                    baud: d.serial.baud,
                    domain_id,
                    domain_path,
                }
            })
            .collect()
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        let topology = self.domain_topology();
        let guard = lock_unpoisoned(&self.snapshot);
        let d = guard.duts.iter().find(|d| d.dut_id == dut_id)?;
        let domain_id = topology.dut_domain(&d.dut_id).to_owned();
        let domain_path = topology.domain_path_display(&domain_id);
        Some(DutInfo {
            dut_id: d.dut_id.clone(),
            name: d.name.clone(),
            source: d.source.clone(),
            domain_id,
            domain_path,
            serial: d.serial.clone(),
            adb_serial: d.adb_serial.clone(),
            relay: d.relay.clone(),
            captures: d.captures.clone(),
            mcp_label: d.mcp_label.clone(),
            session_lines: d.lines.last().map(|l| l.seq),
        })
    }

    fn list_domains(&self) -> Vec<duthub_mcp::state::DomainSummaryDto> {
        let topology = self.domain_topology();
        topology
            .all_domain_ids()
            .iter()
            .map(|id| duthub_mcp::state::DomainSummaryDto {
                domain_id: id.clone(),
                name: topology.domain_display_name(id).to_owned(),
                parent_id: topology.parent_of(id).map(str::to_owned),
                path: topology.domain_path_display(id),
                description: topology
                    .domain(id)
                    .map_or_default(|d| d.description.clone()),
                direct_dut_ids: topology.direct_dut_ids(id).iter().cloned().collect(),
                effective_dut_ids: topology.effective_dut_ids(id).iter().cloned().collect(),
                child_domain_ids: topology.child_domain_ids(id).to_vec(),
                effective_actions: topology
                    .effective_actions(id)
                    .iter()
                    .map(|a| a.as_str().to_owned())
                    .collect(),
            })
            .collect()
    }

    fn domain_topology(&self) -> duthub_core::domain::DomainTopology {
        let duts = self.config.duts();
        duthub_core::domain::DomainTopology::from_duts(&duts)
    }

    fn serial_read(&self, dut_id: &str, since_seq: u64, limit: usize) -> Option<LogReadResult> {
        self.device.session_source(dut_id)?;
        let session_id = format!("sess-{dut_id}");
        let (last_seq, envelopes) = self.device.read_serial_page(&session_id, since_seq, limit);
        let lines: Vec<LogLineDto> = envelopes
            .iter()
            .filter_map(|e| match &e.event {
                duthub_core::UiEvent::SerialChunk { text, style } => Some(LogLineDto {
                    seq: e.seq,
                    text: text.clone(),
                    is_tx: matches!(style, duthub_core::ChunkStyle::Good)
                        && text.starts_with("[TX] "),
                }),
                _ => None,
            })
            .collect();
        Some(LogReadResult {
            dut_id: dut_id.to_string(),
            session_id: Some(session_id),
            last_seq,
            lines,
        })
    }

    fn serial_screen(&self, dut_id: &str) -> Option<String> {
        self.device.serial_screen_text(dut_id)
    }

    // The lease tools share a control lease manager with serial writes.

    fn dut_acquire_control(
        &self,
        dut_id: &str,
        holder: duthub_core::LeaseHolder,
        wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        let mgr = self.lease_manager()?;
        let wait = if wait_ms > 0 {
            Some(Duration::from_millis(wait_ms))
        } else {
            None
        };
        let grant = mgr
            .acquire(dut_id, &holder, wait)
            .map_err(|e| lease_err(&e))?;
        Ok(LeaseGrantDto {
            lease_id: grant.lease_id,
            dut_id: grant.dut_id,
            generation: grant.generation,
            expires_at_unix_ms: grant.expires_at_unix_ms,
            holder: grant.holder,
            session_name: grant.session_name,
            acquired_at_unix_ms: grant.acquired_at_unix_ms,
        })
    }

    fn dut_acquire_control_with_session(
        &self,
        dut_id: &str,
        holder: duthub_core::LeaseHolder,
        session_name: &str,
        wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        let mgr = self.lease_manager()?;
        let wait = if wait_ms > 0 {
            Some(Duration::from_millis(wait_ms))
        } else {
            None
        };
        let grant = mgr
            .acquire_with_session(dut_id, &holder, session_name, wait)
            .map_err(|e| lease_err(&e))?;
        Ok(LeaseGrantDto {
            lease_id: grant.lease_id,
            dut_id: grant.dut_id,
            generation: grant.generation,
            expires_at_unix_ms: grant.expires_at_unix_ms,
            holder: grant.holder,
            session_name: grant.session_name,
            acquired_at_unix_ms: grant.acquired_at_unix_ms,
        })
    }

    fn dut_renew_control(&self, dut_id: &str, lease_id: &str) -> Result<LeaseGrantDto, String> {
        let grant = self
            .lease_manager()?
            .renew(dut_id, lease_id)
            .map_err(|e| lease_err(&e))?;
        Ok(LeaseGrantDto {
            lease_id: grant.lease_id,
            dut_id: grant.dut_id,
            generation: grant.generation,
            expires_at_unix_ms: grant.expires_at_unix_ms,
            holder: grant.holder,
            session_name: grant.session_name,
            acquired_at_unix_ms: grant.acquired_at_unix_ms,
        })
    }

    fn dut_release_control(&self, dut_id: &str, lease_id: &str) -> Result<(), String> {
        self.lease_manager()?
            .release(dut_id, lease_id)
            .map_err(|e| lease_err(&e))
    }

    fn dut_control_status(&self, dut_id: &str) -> Result<ControlStatusDto, String> {
        let status = self.lease_manager()?.status(dut_id);
        let state = match status.phase {
            LeasePhase::Free => "free",
            LeasePhase::Held => "held",
            LeasePhase::Protected => "protected",
        };
        Ok(ControlStatusDto {
            dut_id: status.dut_id,
            state: state.to_string(),
            holder: status.holder,
            session_name: status.session_name,
            acquired_at_unix_ms: status.acquired_at_unix_ms,
            occupied_secs: status.occupied_secs,
            remaining_secs: status.remaining_secs,
            generation: status.generation,
            queue_len: status.queue_len,
            protected_op: status.protected_op,
            protected_file: status.protected_file,
            temporary: status.temporary,
        })
    }

    fn serial_write(&self, dut_id: &str, text: &str, writer: WriteIdentity) -> Result<(), String> {
        // The MCP server checks that the credential owns the lease and constructs the write identity.
        // The device rechecks at queue admission and at I/O. GUI priority applies at both points.
        self.device
            .write_line(dut_id, writer, text)
            .map_err(|e| e.to_string())
    }

    fn serial_write_raw(
        &self,
        dut_id: &str,
        bytes: &[u8],
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.device
            .write_bytes(dut_id, writer, bytes)
            .map_err(|e| e.to_string())
    }

    fn agent_command_marker(&self, dut_id: &str) -> Option<String> {
        self.config.agent_command_marker_for_dut(dut_id)
    }

    fn agent_highlight_mode(&self, dut_id: &str) -> duthub_mcp::state::AgentHighlightMode {
        let marker = self.config.agent_command_marker_for_dut(dut_id);
        let proto = self.device.semantic_shell_protocol(dut_id);
        resolve_agent_highlight_mode(marker, proto)
    }

    fn serial_write_highlighted(
        &self,
        dut_id: &str,
        text: &str,
        writer: WriteIdentity,
        osc_highlight: bool,
    ) -> Result<(), String> {
        self.device
            .write_line_with_osc_highlight(dut_id, writer, text, osc_highlight)
            .map_err(|e| e.to_string())
    }

    fn set_highlight_agent_commands(&self, dut_id: &str, enabled: bool) -> Result<bool, String> {
        let lease = self.device.lease_manager();
        let _agent_action = Self::begin_agent_action(lease.as_ref())?;
        let mut found = false;
        let mut changed = false;
        let revisions = self
            .config
            .update_duts_internal(|file| {
                if let Some(dut) = file.duts.iter_mut().find(|d| d.id == dut_id) {
                    found = true;
                    if dut.serial.highlight_agent_commands != enabled {
                        dut.serial.highlight_agent_commands = enabled;
                        changed = true;
                        return true;
                    }
                }
                false
            })
            .map_err(|err| err.to_string())?;
        if !found {
            return Err(format!("DUT not found: {dut_id}"));
        }
        if changed {
            // No connected UI subscribers is non-fatal for config persistence.
            let _sent = self
                .events_tx
                .send(crate::core::DaemonEvent::ConfigChanged {
                    config_kind: crate::config::ConfigKind::Duts,
                    revisions,
                });
        }
        Ok(enabled)
    }

    fn serial_override_baud(
        &self,
        dut_id: &str,
        req: duthub_mcp::state::BaudOverrideRequest,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        let lease = self.device.lease_manager();
        let _agent_action = Self::begin_agent_action(lease.as_ref())?;
        self.baud_overrides.apply_agent_override(
            dut_id,
            req.baud,
            req.ttl_secs,
            req.holder,
            req.reason,
            req.bound_lease,
        )
    }

    fn serial_revert_baud(
        &self,
        dut_id: &str,
        reason: &str,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        let lease = self.device.lease_manager();
        let _agent_action = Self::begin_agent_action(lease.as_ref())?;
        self.baud_overrides.revert_agent_override(dut_id, reason)
    }

    fn serial_active_baud(&self, dut_id: &str) -> Option<u32> {
        self.device.active_baud(dut_id)
    }

    fn serial_garble_stats(&self, dut_id: &str) -> Option<duthub_core::ipc::GarbledStats> {
        self.device.garble_stats(dut_id)
    }

    fn serial_baud_override(&self, dut_id: &str) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        self.baud_overrides.active_info(dut_id)
    }

    fn serial_terminal_context(
        &self,
        dut_id: &str,
    ) -> Option<duthub_core::ipc::TerminalContextSnapshot> {
        self.device.terminal_context(dut_id)
    }

    fn adb_list(&self) -> Vec<AdbDeviceDto> {
        self.discover_adb_devices().unwrap_or_default()
    }

    fn discover_com_ports(
        &self,
        probe_status: bool,
    ) -> Result<Vec<duthub_core::SerialPortInfo>, String> {
        Ok(self.device.list_ports_with_status(probe_status))
    }

    fn discover_adb_devices(&self) -> Result<Vec<AdbDeviceDto>, String> {
        let devices = duthub_adb::list_local_server_devices().or_else(|_| {
            let spec = self.resolve_adb_executable();
            duthub_adb::AdbClient::real().devices_l(&spec)
        });
        devices
            .map(|devices| {
                devices
                    .into_iter()
                    .map(|device| AdbDeviceDto {
                        serial: device.serial,
                        state: device.state,
                        model: device.model,
                    })
                    .collect()
            })
            .map_err(|error| error.to_string())
    }

    fn adb_shell(
        &self,
        _dut_id: &str,
        _argv: &[String],
        _writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("adb_shell is deprecated; use adb_exec instead".into())
    }

    fn adb_exec(
        &self,
        dut_id: &str,
        op: &str,
        command: Option<&str>,
        file_id: Option<&str>,
        remote_path: Option<&str>,
        timeout_ms: u64,
        _writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        use duthub_core::process::{ProcessRunner, RealProcessRunner, resolve_executable};

        let lease = self.device.lease_manager();
        let _agent_action = if matches!(op, "logcat" | "pull") {
            None
        } else {
            Self::begin_agent_action(lease.as_ref())?
        };
        let dut = self
            .dut_info(dut_id)
            .ok_or_else(|| "DUT not found".to_string())?;
        let serial = dut
            .adb_serial
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "DUT has no bound ADB serial configured".to_string())?;
        let adb_spec = self.resolve_adb_executable();
        let devices = duthub_adb::AdbClient::real()
            .devices_l(&adb_spec)
            .map_err(|err| format!("ADB discovery failed: {err}"))?;
        let Some(target) = devices.iter().find(|d| d.serial == serial) else {
            let bound_serials: std::collections::HashSet<String> = {
                let guard = lock_unpoisoned(&self.snapshot);
                guard
                    .duts
                    .iter()
                    .filter_map(|d| {
                        d.adb_serial
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                    .collect()
            };
            let has_unbound = devices
                .iter()
                .any(|d| !bound_serials.contains(d.serial.trim()));
            if has_unbound {
                return Err(format!(
                    "bound ADB device {serial} is not connected (host has unbound ADB device(s))"
                ));
            }
            return Err(format!("bound ADB device {serial} is not connected"));
        };
        if !matches!(target.state.as_str(), "device" | "recovery") {
            return Err(format!(
                "bound ADB device {serial} is not ready (state: {})",
                target.state
            ));
        }

        let mut argv: Vec<String> = vec!["-s".into(), serial.to_owned()];
        match op {
            "shell" => {
                let cmd = command
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "command is required for adb_exec(op=\"shell\")".to_string())?;
                argv.push("shell".into());
                argv.push(cmd.to_owned());
            }
            "reboot" => {
                let _ = self.device.log_mark(dut_id, "adb reboot");
                argv.push("reboot".into());
            }
            "reboot_loader" => {
                let _ = self.device.log_mark(dut_id, "adb reboot loader");
                argv.push("reboot".into());
                argv.push("loader".into());
            }
            "logcat" => {
                argv.extend(["logcat".into(), "-d".into(), "-t".into(), "200".into()]);
            }
            "push" => {
                let root = self
                    .dut_artifact_root()
                    .ok_or_else(|| "DUT artifact directory unavailable".to_string())?;
                let fid = file_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "fileId is required for adb push".to_string())?;
                let remote = remote_path
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "remotePath is required for adb push".to_string())?;
                let verified_src = duthub_core::dut_artifacts::resolve_owned_file(
                    &root,
                    &dut.dut_id,
                    &dut.name,
                    fid,
                )
                .map_err(|err| format!("file fence rejected push source: {err}"))?;
                argv.extend([
                    "push".into(),
                    verified_src.to_string_lossy().into_owned(),
                    remote.to_owned(),
                ]);
            }
            "pull" => {
                let root = self
                    .dut_artifact_root()
                    .ok_or_else(|| "DUT artifact directory unavailable".to_string())?;
                let fid = file_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "fileId is required for adb pull".to_string())?;
                let remote = remote_path
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "remotePath is required for adb pull".to_string())?;
                let verified_dst = duthub_core::dut_artifacts::prepare_owned_destination(
                    &root,
                    &dut.dut_id,
                    &dut.name,
                    fid,
                )
                .map_err(|err| format!("file fence rejected pull destination: {err}"))?;
                argv.extend([
                    "pull".into(),
                    remote.to_owned(),
                    verified_dst.to_string_lossy().into_owned(),
                ]);
            }
            other => return Err(format!("unsupported adb_exec op: {other}")),
        }

        let exe = resolve_executable(&adb_spec).map_err(|err| err.to_string())?;
        let out = RealProcessRunner
            .run(&exe, &argv, Duration::from_millis(timeout_ms))
            .map_err(|err| err.to_string())?;
        if matches!(op, "reboot" | "reboot_loader") && out.exit_code == Some(0) {
            self.device.clear_terminal_context(dut_id);
        }
        let dut_dir = self.dut_artifact_root().map(|root| root.join(&dut.name));
        let (stdout, stderr) = match dut_dir.as_deref() {
            Some(dir) => (
                redact_host_dir(&out.stdout, dir),
                redact_host_dir(&out.stderr, dir),
            ),
            None => (out.stdout, out.stderr),
        };
        Ok(ProcessResultDto {
            exit_code: out.exit_code,
            stdout,
            stderr,
            elapsed_ms: out.elapsed_ms,
        })
    }

    fn control_power(
        &self,
        dut_id: &str,
        on: bool,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(dut_id, ControlAction::Power { on }, approval_token, &writer)
    }

    fn control_reset(
        &self,
        dut_id: &str,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(dut_id, ControlAction::Reset, approval_token, &writer)
    }

    fn control_power_key(
        &self,
        dut_id: &str,
        long_press: bool,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(
            dut_id,
            ControlAction::PowerKey { long_press },
            approval_token,
            &writer,
        )
    }

    fn control_power_cycle(
        &self,
        dut_id: &str,
        off_ms: u64,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(
            dut_id,
            ControlAction::PowerCycle { off_ms },
            approval_token,
            &writer,
        )
    }

    fn control_enter_download(
        &self,
        dut_id: &str,
        hold_ms: u64,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(
            dut_id,
            ControlAction::EnterDownload { hold_ms },
            approval_token,
            &writer,
        )
    }

    fn control_custom_key(
        &self,
        dut_id: &str,
        key_id: &str,
        hold_ms: u64,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<(), String> {
        self.control_execute(
            dut_id,
            ControlAction::CustomKey {
                key_id: key_id.to_owned(),
                hold_ms,
            },
            approval_token,
            &writer,
        )
    }

    fn relay_status(&self, dut_id: &str) -> Result<Vec<(u8, bool)>, String> {
        self.control
            .channel_status(dut_id)
            .map_err(|err| err.to_string())
    }

    fn relay_test(
        &self,
        dut_id: &str,
        channel: u8,
        approval_token: &str,
        writer: WriteIdentity,
    ) -> Result<duthub_core::backend::ChannelTestReport, String> {
        self.relay_test_execute(dut_id, channel, approval_token, &writer)
    }

    fn heartbeat_get(&self, dut_id: &str) -> Result<HeartbeatViewDto, String> {
        Ok(HeartbeatViewDto::new(
            dut_id,
            self.heartbeat.config(dut_id),
            self.heartbeat.state_or_default(dut_id),
        ))
    }

    fn heartbeat_set(
        &self,
        dut_id: &str,
        update: HeartbeatUpdate,
    ) -> Result<HeartbeatViewDto, String> {
        let lease = self.device.lease_manager();
        let _agent_action = lease
            .as_ref()
            .map(|lease| lease.begin_agent_action().map_err(|err| lease_err(&err)))
            .transpose()?;
        let applied = self.heartbeat.update_config(dut_id, |mut cfg| {
            if let Some(command) = update.command {
                command.trim().clone_into(&mut cfg.command);
                cfg.enabled = true;
            }
            if let Some(secs) = update.interval_secs {
                cfg.interval_secs = secs;
            }
            if let Some(enabled) = update.enabled {
                cfg.enabled = enabled;
            }
            if let Some(expected) = update.expected_response {
                let expected = expected.trim();
                cfg.expected_response = (!expected.is_empty()).then(|| expected.to_owned());
            }
            if let Some(pause) = update.pause_secs {
                cfg.paused_until_unix_ms = (pause > 0)
                    .then(|| duthub_device::heartbeat::now_unix_ms() + u64::from(pause) * 1000);
            }
            if update.enabled == Some(false) {
                cfg.paused_until_unix_ms = None;
            }
            cfg
        })?;
        Ok(HeartbeatViewDto::new(
            dut_id,
            applied,
            self.heartbeat.state_or_default(dut_id),
        ))
    }

    fn log_mark(&self, dut_id: &str, label: &str) -> Result<(), String> {
        self.device
            .log_mark(dut_id, label)
            .map_err(|e| e.to_string())
    }

    /// Export the skill under the work directory using the same generator as the settings button.
    fn skill_export_for_listener(&self, port: Option<u16>) -> Result<String, String> {
        duthub_mcp::skill::export_skill_for_listener_localized(&self.work_dir, port, self.locale())
            .map(|path| path.display().to_string())
            .map_err(|e| e.to_string())
    }

    fn locale(&self) -> duthub_mcp::i18n::McpLocale {
        *read_unpoisoned(&self.locale)
    }

    fn blocked_notice_texts(
        &self,
        kind: duthub_mcp::i18n::BlockedNoticeKind<'_>,
    ) -> (&'static str, String, &'static str) {
        duthub_mcp::i18n::blocked_notice_texts(self.locale(), kind)
    }

    fn session_epoch(&self, dut_id: &str) -> Option<u64> {
        self.device
            .session_source(dut_id)
            .map(|_| self.process_epoch_ms)
    }

    fn flash_presets(&self) -> Vec<FlashPresetSummaryDto> {
        let cfg = self
            .tools_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let default_id = cfg
            .flash_tools
            .iter()
            .find(|p| !p.executable.trim().is_empty())
            .map(|p| p.id.as_str());
        cfg.flash_tools
            .iter()
            .filter(|p| !p.executable.trim().is_empty())
            .map(|p| FlashPresetSummaryDto {
                id: p.id.clone(),
                name: p.name.clone(),
                driver: p.driver.id().to_owned(),
                soc_vendor: p.driver.soc_vendor().to_owned(),
                is_default: default_id == Some(p.id.as_str()),
            })
            .collect()
    }

    fn flash_preset_config(
        &self,
        dut_id: Option<&str>,
        preset_id: Option<&str>,
    ) -> Option<duthub_core::model::FlashToolPreset> {
        self.resolve_flash_preset(dut_id, preset_id).ok()
    }

    fn flash_list(&self, preset_id: Option<&str>) -> Result<ProcessResultDto, String> {
        let preset = self.resolve_flash_preset(None, preset_id)?;
        let out = duthub_flash::FlashTester::real()
            .list_devices_preset(&preset)
            .map_err(|err| err.to_string())?
            .process;
        Ok(ProcessResultDto {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            elapsed_ms: out.elapsed_ms,
        })
    }

    fn flash_list_for_dut(
        &self,
        dut_id: &str,
        preset_id: Option<&str>,
    ) -> Result<ProcessResultDto, String> {
        let preset = self.resolve_flash_preset(Some(dut_id), preset_id)?;
        let out = duthub_flash::FlashTester::real()
            .list_devices_preset(&preset)
            .map_err(|err| err.to_string())?
            .process;
        Ok(ProcessResultDto {
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
            elapsed_ms: out.elapsed_ms,
        })
    }

    fn flash_update(
        &self,
        dut_id: &str,
        file_id: &str,
        preset_id: Option<&str>,
        writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        self.flash_update_target(dut_id, file_id, preset_id, None, writer)
    }

    fn flash_update_target(
        &self,
        dut_id: &str,
        file_id: &str,
        preset_id: Option<&str>,
        target_id: Option<&str>,
        _writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        let lease = self.device.lease_manager();
        let _agent_action = Self::begin_agent_action(lease.as_ref())?;
        let root = self
            .dut_artifact_root()
            .ok_or_else(|| "DUT artifact directory unavailable".to_string())?;
        let dut = self
            .dut_info(dut_id)
            .ok_or_else(|| "DUT not found".to_string())?;
        let topology = self.domain_topology();
        let resolved = duthub_core::domain_artifacts::resolve_dut_or_inherited_image(
            &root,
            &dut.dut_id,
            &dut.name,
            &topology,
            file_id,
        )
        .map_err(|err| format!("file fence rejected firmware image: {err}"))?;
        let verified_image = resolved.path;
        let preset = self.resolve_flash_preset(Some(dut_id), preset_id)?;
        let mark_suffix = target_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(String::new, |tid| format!(" [target={tid}]"));
        let _ = self
            .device
            .log_mark(dut_id, &format!("flash start {file_id}{mark_suffix}"));
        let dut_dir = root.join(&dut.name);
        let domains_dir = root.join(duthub_core::domain_artifacts::DOMAINS_DIR);
        match duthub_flash::FlashTester::real().upgrade_firmware_preset(
            &preset,
            &verified_image,
            target_id,
        ) {
            Ok(out) => {
                let status = if out.exit_code == Some(0) {
                    "done"
                } else {
                    "failed"
                };
                let _ = self
                    .device
                    .log_mark(dut_id, &format!("flash {status} {file_id}{mark_suffix}"));
                Ok(ProcessResultDto {
                    exit_code: out.exit_code,
                    stdout: redact_host_dir(&redact_host_dir(&out.stdout, &dut_dir), &domains_dir),
                    stderr: redact_host_dir(&redact_host_dir(&out.stderr, &dut_dir), &domains_dir),
                    elapsed_ms: out.elapsed_ms,
                })
            }
            Err(err) => {
                let msg = err.to_string();
                let _ = self
                    .device
                    .log_mark(dut_id, &format!("flash failed {file_id}{mark_suffix}"));
                self.report_control_failure(dut_id, "flash_update", &msg);
                Err(msg)
            }
        }
    }

    fn node_describe(&self, dut_id: &str) -> Result<DutNodeSummary, String> {
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))?;
        Ok(DutNode::new(&duts, dut).summary())
    }

    fn node_plan_recipe(
        &self,
        dut_id: &str,
        recipe: NodeRecipe,
    ) -> Result<Vec<RecipeStep>, String> {
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))?;
        let node = DutNode::new(&duts, dut);
        plan_recipe(&node, recipe).map_err(|err| err.to_string())
    }

    fn node_run_recipe(
        &self,
        dut_id: &str,
        recipe: NodeRecipe,
        hold_ms: u64,
        off_ms: u64,
        writer: WriteIdentity,
    ) -> Result<Vec<RecipeStep>, String> {
        let steps = self.node_plan_recipe(dut_id, recipe)?;
        for step in &steps {
            match step {
                RecipeStep::PowerCycle => {
                    let args_json = serde_json::json!({ "offMs": off_ms }).to_string();
                    let tok = self.approval_issue(dut_id, "control.power_cycle", &args_json);
                    self.control_power_cycle(dut_id, off_ms, &tok.token, writer.clone())?;
                }
                RecipeStep::Reset => {
                    let tok = self.approval_issue(dut_id, "control.reset", "{}");
                    self.control_reset(dut_id, &tok.token, writer.clone())?;
                }
                RecipeStep::EnterDownload => {
                    let args_json = serde_json::json!({ "holdMs": hold_ms }).to_string();
                    let tok = self.approval_issue(dut_id, "control.enter_download", &args_json);
                    self.control_enter_download(dut_id, hold_ms, &tok.token, writer.clone())?;
                }
                _ => return Err("unsupported recipe step".into()),
            }
        }
        Ok(steps)
    }

    fn openocd_exec(
        &self,
        dut_id: &str,
        op: &str,
        file_id: Option<&str>,
        address: Option<u64>,
        value: Option<u32>,
        count: Option<u32>,
        writer: WriteIdentity,
    ) -> Result<OpenOcdResultDto, String> {
        let lease = self.device.lease_manager();
        let _agent_action = if op != "status" && !matches!(writer, WriteIdentity::Gui) {
            Self::begin_agent_action(lease.as_ref())?
        } else {
            None
        };
        if op != "status"
            && let Some(lease) = lease.as_ref()
        {
            lease
                .admit_write(dut_id, &writer)
                .map_err(|err| lease_err(&err))?;
        }
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))?
            .clone();
        self.runtime_handle.block_on(
            self.probes
                .openocd_exec(&dut, op, file_id, address, value, count),
        )
    }

    fn hid_exec(
        &self,
        dut_id: &str,
        op: &str,
        text: Option<&str>,
        keys: Option<&[String]>,
        dx: Option<i8>,
        dy: Option<i8>,
        buttons: Option<u8>,
        writer: WriteIdentity,
    ) -> Result<HidResultDto, String> {
        let lease = self.device.lease_manager();
        let _agent_action = if matches!(writer, WriteIdentity::Gui) {
            None
        } else {
            Self::begin_agent_action(lease.as_ref())?
        };
        if let Some(lease) = lease.as_ref() {
            lease
                .admit_write(dut_id, &writer)
                .map_err(|err| lease_err(&err))?;
        }
        let duts = self.config.duts();
        let dut = duts
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))?;
        self.probes.hid_exec(dut, op, text, keys, dx, dy, buttons)
    }

    fn approval_issue(&self, dut_id: &str, action: &str, args_json: &str) -> ApprovalIssueResult {
        let t = self.approval.issue(dut_id, action, args_json);
        ApprovalIssueResult {
            token: t.token,
            dut_id: t.dut_id,
            action: t.action,
            expires_in_secs: t.expires_in_secs,
        }
    }

    fn approval_validate(
        &self,
        token: &str,
        dut_id: &str,
        action: &str,
        args_json: &str,
    ) -> Result<(), ApprovalErr> {
        self.approval
            .validate(token, dut_id, action, args_json)
            .map_err(|kind| ApprovalErr { kind })
    }
}

/// `notify_user` bridge: the MCP tool hands a validated notice to the GUI
/// alert center and gets back the outcome it actually observed.
///
/// Rejection order is fixed (`enabled → suppressed → dedup → capacity →
/// rate`) so a switched-off DUT never looks like a suppression, and a
/// dedup rejection never consumes a rate token. Messages and titles are
/// sanitized/truncated again here even though the server already did it: the
/// host must not trust a caller-supplied string to be bounded.
impl UserNotifier for RuntimeMcpState {
    fn notify(&self, request: &NotifyRequest) -> NotifyOutcome {
        let now = now_ms();
        let dut_id = request.dut_id.clone().unwrap_or_default();
        let reported = {
            let mut center = lock_unpoisoned(&self.alerts);
            if let Err(rejection) = center.check_report(&dut_id, AlertSource::AgentNotice, now) {
                return match rejection {
                    ReportRejection::Disabled => NotifyOutcome::Disabled,
                    ReportRejection::Suppressed => NotifyOutcome::Suppressed,
                    ReportRejection::Duplicate => NotifyOutcome::Throttled(ThrottleReason::Dedup),
                    ReportRejection::Capacity => NotifyOutcome::Throttled(ThrottleReason::Capacity),
                };
            }
            if !self
                .notify_limiter
                .try_acquire(request.credential_id.as_deref(), now)
            {
                return NotifyOutcome::Throttled(ThrottleReason::Rate);
            }
            let raw_title = request
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Agent notice");
            let level = match request.level {
                NotifyLevel::Info => AlertLevel::Info,
                NotifyLevel::Warning => AlertLevel::Warning,
                NotifyLevel::Error => AlertLevel::Error,
            };
            let title = duthub_mcp::notify::sanitize_notify_text(raw_title, TITLE_MAX_CHARS);
            let detail =
                duthub_mcp::notify::sanitize_notify_text(&request.message, MESSAGE_MAX_CHARS);
            center.report_text_at_for(
                now,
                &dut_id,
                AlertSource::AgentNotice,
                level,
                AlertText::raw(title, detail),
            )
        };
        // The block above released the center lock, so the alert is pushed the
        // same way device alerts are instead of only sitting in the queue.
        match emit_alert(&self.events_tx, reported) {
            Ok(_) => NotifyOutcome::Queued,
            Err(ReportRejection::Disabled) => NotifyOutcome::Disabled,
            Err(ReportRejection::Suppressed) => NotifyOutcome::Suppressed,
            Err(ReportRejection::Duplicate) => NotifyOutcome::Throttled(ThrottleReason::Dedup),
            Err(ReportRejection::Capacity) => NotifyOutcome::Throttled(ThrottleReason::Capacity),
        }
    }

    fn ui_connected(&self) -> Option<bool> {
        Some(self.events_tx.receiver_count() > 0)
    }
}

/// Handles for the main MCP listener and any extra or DUT-specific listeners.
///
/// `spawn_mcp_runtime` hands these handles to Workbench.
/// `Self::shutdown` signals the services before joining to release the ports and threads.
#[derive(Default)]
pub struct McpRuntimeHandles {
    snapshot_writer: Option<SnapshotWriter>,
    pub main: Option<ListenerHandle>,
    main_bind: Option<(u16, bool)>,
    domain_dedicated: HashMap<String, (String, ListenerHandle)>,
    domain_dedicated_binds: HashMap<String, (String, u16, bool)>,
    dedicated: HashMap<String, (String, ListenerHandle)>,
    dedicated_binds: HashMap<String, (String, u16, bool)>,
    /// Capture binding or startup failures as port and reason pairs.
    pub failures: Vec<(u16, String)>,
}

impl std::fmt::Debug for McpRuntimeHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRuntimeHandles")
            .field("has_main", &self.main.is_some())
            .field("domain_dedicated", &self.domain_dedicated.len())
            .field("dedicated", &self.dedicated.len())
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl McpRuntimeHandles {
    /// Stop all HTTP listeners, waiting up to 500 ms for each.
    pub fn shutdown(&mut self) {
        if let Some(writer) = self.snapshot_writer.take() {
            writer.shutdown();
        }
        let timeout = Duration::from_millis(500);
        if let Some(handle) = self.main.take() {
            let _ = handle.shutdown_and_join_with_timeout(timeout);
        }
        self.main_bind = None;
        for (_, (_, handle)) in self.domain_dedicated.drain() {
            let _ = handle.shutdown_and_join_with_timeout(timeout);
        }
        self.domain_dedicated_binds.clear();
        for (_, (_, handle)) in self.dedicated.drain() {
            let _ = handle.shutdown_and_join_with_timeout(timeout);
        }
        self.dedicated_binds.clear();
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dedicated domain listener sync takes state, notifier, access, loopback policy, and network provider"
    )]
    pub fn sync_domain_dedicated<'a>(
        &mut self,
        desired: impl Iterator<Item = &'a duthub_core::agent_access::AgentListener>,
        state: &Arc<dyn McpState>,
        notifier: Option<&Arc<dyn UserNotifier>>,
        access: Option<&Arc<AccessContext>>,
        loopback_only: &std::collections::BTreeSet<String>,
        lan_enabled: bool,
        network_provider: Option<&Arc<dyn duthub_core::net::NetworkInterfaceProvider>>,
    ) {
        let auth_enabled = access.is_some_and(|ctx| ctx.auth.settings().enabled);
        let desired: HashMap<_, _> = desired
            .filter(|_| auth_enabled)
            .filter_map(|listener| {
                let dom_id = listener.scope.as_domain_id()?;
                if dom_id == duthub_core::domain::ROOT_DOMAIN_ID {
                    return None;
                }
                Some((listener.id.as_str(), (dom_id, listener.port)))
            })
            .map(|(id, (dom, port))| (id, (dom, port, lan_enabled && !loopback_only.contains(dom))))
            .collect();
        let stopped: Vec<_> = self
            .domain_dedicated
            .keys()
            .filter(|id| {
                desired.get(id.as_str()).is_none_or(|(dom, port, lan)| {
                    let meta = self.domain_dedicated_binds.get(id.as_str());
                    let dom_changed = self.domain_dedicated[*id].0 != *dom;
                    let bind_changed = meta.is_some_and(|(_, old_port, old_lan)| {
                        (*port != 0 && *old_port != *port) || *old_lan != *lan
                    });
                    dom_changed || bind_changed
                })
            })
            .cloned()
            .collect();
        for id in stopped {
            if let Some((_, old_port, _)) = self.domain_dedicated_binds.remove(&id) {
                self.failures.retain(|(failed, _)| *failed != old_port);
            }
            if let Some((_, handle)) = self.domain_dedicated.remove(&id) {
                let _ = handle.shutdown_and_join_with_timeout(Duration::from_millis(500));
            }
        }
        let Some(access) = access else {
            return;
        };
        if !auth_enabled {
            return;
        }
        for (id, (dom, port, lan)) in desired {
            if self.domain_dedicated.contains_key(id) {
                continue;
            }
            let ip = if lan {
                Ipv4Addr::UNSPECIFIED
            } else {
                Ipv4Addr::LOCALHOST
            };
            self.failures.retain(|(failed, _)| *failed != port);
            let result = std::net::TcpListener::bind((ip, port))
                .map_err(|e| e.to_string())
                .and_then(|listener| {
                    let bound_port = listener.local_addr().map_or(port, |a| a.port());
                    duthub_mcp::transport::spawn_http_listener_on_with_network(
                        listener,
                        state.clone(),
                        Some(access.clone()),
                        Some(Arc::from(id)),
                        duthub_core::agent_access::EndpointScope::domain(dom),
                        notifier.cloned(),
                        network_provider.cloned(),
                    )
                    .map(|handle| (bound_port, handle))
                });
            match result {
                Ok((bound_port, handle)) => {
                    self.domain_dedicated
                        .insert(id.to_owned(), (dom.to_owned(), handle));
                    self.domain_dedicated_binds
                        .insert(id.to_owned(), (dom.to_owned(), bound_port, lan));
                }
                Err(error) => self.failures.push((port, error)),
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dedicated DUT listener sync takes state, notifier, access, loopback policy, and network provider"
    )]
    pub fn sync_dedicated<'a>(
        &mut self,
        desired: impl Iterator<Item = &'a duthub_core::agent_access::AgentListener>,
        state: &Arc<dyn McpState>,
        notifier: Option<&Arc<dyn UserNotifier>>,
        access: Option<&Arc<AccessContext>>,
        loopback_only: &std::collections::BTreeSet<String>,
        lan_enabled: bool,
        network_provider: Option<&Arc<dyn duthub_core::net::NetworkInterfaceProvider>>,
    ) {
        let auth_enabled = access.is_some_and(|ctx| ctx.auth.settings().enabled);
        let desired: HashMap<_, _> = desired
            .filter(|_| auth_enabled)
            .filter_map(|listener| {
                Some((
                    listener.id.as_str(),
                    (listener.scope.as_dut_id()?, listener.port),
                ))
            })
            .map(|(id, (dut, port))| (id, (dut, port, lan_enabled && !loopback_only.contains(dut))))
            .collect();
        let stopped: Vec<_> = self
            .dedicated
            .keys()
            .filter(|id| {
                desired.get(id.as_str()).is_none_or(|(dut, port, lan)| {
                    let meta = self.dedicated_binds.get(id.as_str());
                    let dut_changed = self.dedicated[*id].0 != *dut;
                    let bind_changed = meta.is_some_and(|(_, old_port, old_lan)| {
                        (*port != 0 && *old_port != *port) || *old_lan != *lan
                    });
                    dut_changed || bind_changed
                })
            })
            .cloned()
            .collect();
        for id in stopped {
            self.dedicated_binds.remove(&id);
            if let Some((_, handle)) = self.dedicated.remove(&id) {
                let _ = handle.shutdown_and_join_with_timeout(Duration::from_millis(500));
            }
        }
        let Some(access) = access else {
            return;
        };
        if !auth_enabled {
            tracing::info!("MCP authentication is disabled; dedicated DUT endpoints are stopped");
            return;
        }
        for (id, (dut, port, lan)) in desired {
            if self.dedicated.contains_key(id) {
                continue;
            }
            let ip = if lan {
                Ipv4Addr::UNSPECIFIED
            } else {
                Ipv4Addr::LOCALHOST
            };
            self.failures.retain(|(failed, _)| *failed != port);
            let result = std::net::TcpListener::bind((ip, port))
                .map_err(|e| e.to_string())
                .and_then(|listener| {
                    let bound_port = listener.local_addr().map_or(port, |a| a.port());
                    duthub_mcp::transport::spawn_http_listener_on_with_network(
                        listener,
                        state.clone(),
                        Some(access.clone()),
                        Some(Arc::from(id)),
                        duthub_core::agent_access::EndpointScope::dut(dut),
                        notifier.cloned(),
                        network_provider.cloned(),
                    )
                    .map(|handle| (bound_port, handle))
                });
            match result {
                Ok((bound_port, handle)) => {
                    self.dedicated
                        .insert(id.to_owned(), (dut.to_owned(), handle));
                    self.dedicated_binds
                        .insert(id.to_owned(), (dut.to_owned(), bound_port, lan));
                }
                Err(error) => self.failures.push((port, error)),
            }
        }
    }

    /// Reconcile main (`root` domain), custom domain, and per-DUT dedicated MCP listeners.
    #[expect(
        clippy::too_many_arguments,
        reason = "The daemon passes listener state and bind policy together"
    )]
    pub fn reconcile(
        &mut self,
        state: &Arc<dyn McpState>,
        notifier: Option<&Arc<dyn UserNotifier>>,
        access: Option<&Arc<AccessContext>>,
        port: u16,
        lan_requested: bool,
        listeners: &[duthub_core::agent_access::AgentListener],
        loopback_only_duts: &std::collections::BTreeSet<String>,
        loopback_only_domains: &std::collections::BTreeSet<String>,
        network_provider: Option<&Arc<dyn duthub_core::net::NetworkInterfaceProvider>>,
    ) {
        let auth_enabled = access.is_some_and(|ctx| ctx.auth.settings().enabled);
        let lan_access = lan_requested && auth_enabled;
        if lan_requested && !auth_enabled {
            tracing::warn!("MCP LAN access requested while auth is disabled; binding 127.0.0.1");
        }
        let bind_ip = if lan_access {
            Ipv4Addr::UNSPECIFIED
        } else {
            Ipv4Addr::LOCALHOST
        };
        let timeout = Duration::from_millis(500);

        // 1. Reconcile main listener (built-in root global domain).
        let main_matches = self.main.is_some() && self.main_bind == Some((port, lan_access));
        if !main_matches {
            if let Some(old_port) = self.main_bind.map(|(p, _)| p) {
                self.failures.retain(|(p, _)| *p != old_port);
            }
            if let Some(handle) = self.main.take() {
                let _ = handle.shutdown_and_join_with_timeout(timeout);
            }
            self.main_bind = None;
            self.failures.retain(|(p, _)| *p != port);
            let bind_addr = SocketAddr::from((bind_ip, port));
            match std::net::TcpListener::bind(bind_addr) {
                Ok(listener) => {
                    let bound_port = listener.local_addr().map_or(port, |a| a.port());
                    match duthub_mcp::transport::spawn_http_listener_on_with_network(
                        listener,
                        state.clone(),
                        access.cloned(),
                        None,
                        duthub_core::agent_access::EndpointScope::root_domain(),
                        notifier.cloned(),
                        network_provider.cloned(),
                    ) {
                        Ok(handle) => {
                            self.main = Some(handle);
                            self.main_bind = Some((bound_port, lan_access));
                        }
                        Err(error) => {
                            self.failures
                                .push((port, format!("failed to start HTTP listener: {error}")));
                        }
                    }
                }
                Err(error) => {
                    self.failures
                        .push((port, format!("failed to bind {bind_addr}: {error}")));
                }
            }
        }

        // 2. Reconcile custom domain listeners.
        self.sync_domain_dedicated(
            listeners
                .iter()
                .filter(|l| l.scope.as_domain_id().is_some()),
            state,
            notifier,
            access,
            loopback_only_domains,
            lan_requested,
            network_provider,
        );

        // 3. Reconcile per-DUT dedicated listeners.
        self.sync_dedicated(
            listeners.iter().filter(|l| l.scope.as_dut_id().is_some()),
            state,
            notifier,
            access,
            loopback_only_duts,
            lan_requested,
            network_provider,
        );
    }

    /// Return whether a configured listener is actively bound.
    #[must_use]
    pub fn listener_running(
        &self,
        id: &str,
        scope: &duthub_core::agent_access::EndpointScope,
    ) -> bool {
        match scope {
            duthub_core::agent_access::EndpointScope::Dut { .. } => self.dedicated.contains_key(id),
            duthub_core::agent_access::EndpointScope::Domain { domain_id } => {
                if domain_id == duthub_core::domain::ROOT_DOMAIN_ID {
                    self.main.is_some()
                } else {
                    self.domain_dedicated.contains_key(id)
                }
            }
        }
    }

    /// Return the actual bound port for an active domain-dedicated listener (resolves ephemeral `0`).
    #[must_use]
    pub fn bound_port_for_domain_listener(&self, id: &str) -> Option<u16> {
        self.domain_dedicated_binds
            .get(id)
            .map(|(_, port, _)| *port)
    }

    /// Return a port's startup failure for display, if present.
    #[must_use]
    pub fn failure_for_port(&self, port: u16) -> Option<&str> {
        self.failures
            .iter()
            .find(|(failed, _)| *failed == port)
            .map(|(_, reason)| reason.as_str())
    }
}

struct SnapshotWriter {
    stop: mpsc::Sender<()>,
    finished: mpsc::Receiver<()>,
}

impl SnapshotWriter {
    fn spawn(
        snapshot: Arc<Mutex<duthub_mcp::snapshot::StateSnapshot>>,
        path: PathBuf,
        interval: Duration,
    ) -> std::io::Result<Self> {
        let (stop, commands) = mpsc::channel();
        let (finished, completion) = mpsc::channel();
        std::thread::Builder::new()
            .name("duthub-mcp-snapshot".into())
            .spawn(move || {
                let mut last_digest: Option<String> = None;
                while commands.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                    let current = snapshot.lock().unwrap().clone();
                    // Skip SSD writes when snapshot content (excluding timestamp) is unchanged.
                    let content_digest = snapshot_content_digest(&current);
                    if last_digest.as_deref() == Some(content_digest.as_str()) {
                        continue;
                    }
                    if let Err(error) = duthub_core::store::save_json_atomic(&path, &current) {
                        eprintln!("[mcp] writing snapshot {}: {error}", path.display());
                    } else {
                        last_digest = Some(content_digest);
                    }
                }
                let _ = finished.send(());
            })?;
        Ok(Self {
            stop,
            finished: completion,
        })
    }

    fn shutdown(self) {
        let _ = self.stop.send(());
        if self.finished.recv_timeout(Duration::from_millis(500))
            == Err(mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("[mcp] snapshot writer did not finish before the shutdown deadline");
        }
    }
}

fn snapshot_content_digest(snapshot: &duthub_mcp::snapshot::StateSnapshot) -> String {
    let mut normalized = snapshot.clone();
    normalized.ts_unix_ms = 0;
    let bytes = serde_json::to_vec(&normalized).unwrap_or_default();
    duthub_core::util::sha256_hex(&bytes)
}

/// Start the HTTP listeners and the background snapshot writer.
/// `lan_requested` binds to all interfaces, which includes loopback.
/// If authentication is disabled, a LAN request falls back to loopback.
/// Return the main and extra `ListenerHandle` values to the caller.
/// Bind and startup failures are recorded in `McpRuntimeHandles::failures`.
#[expect(
    clippy::too_many_arguments,
    reason = "Workbench supplies these runtime dependencies together at startup"
)]
pub fn spawn_mcp_runtime(
    state: &Arc<dyn duthub_mcp::state::McpState>,
    notifier: Option<&Arc<dyn duthub_mcp::notify::UserNotifier>>,
    access: Option<&Arc<duthub_mcp::auth_http::AccessContext>>,
    port: u16,
    lan_requested: bool,
    listeners: &[duthub_core::agent_access::AgentListener],
    loopback_only_duts: &std::collections::BTreeSet<String>,
    loopback_only_domains: &std::collections::BTreeSet<String>,
    snapshot: Arc<Mutex<duthub_mcp::snapshot::StateSnapshot>>,
    data_dir: &std::path::Path,
    main_bound_endpoint: &OnceLock<SocketAddr>,
    network_provider: Option<&Arc<dyn duthub_core::net::NetworkInterfaceProvider>>,
) -> McpRuntimeHandles {
    let mut handles = McpRuntimeHandles::default();
    handles.reconcile(
        state,
        notifier,
        access,
        port,
        lan_requested,
        listeners,
        loopback_only_duts,
        loopback_only_domains,
        network_provider,
    );
    if let Some(handle) = handles.main.as_ref() {
        let _ = main_bound_endpoint.set(handle.endpoint);
    }

    let path = data_dir.join("runtime").join("mcp-state.json");
    match SnapshotWriter::spawn(snapshot, path, Duration::from_secs(2)) {
        Ok(writer) => handles.snapshot_writer = Some(writer),
        Err(error) => tracing::warn!(%error, "failed to start MCP snapshot writer"),
    }
    handles
}

fn resolve_agent_highlight_mode(
    marker: Option<String>,
    proto: Option<duthub_device::SemanticProtocol>,
) -> duthub_mcp::state::AgentHighlightMode {
    let Some(marker) = marker else {
        return duthub_mcp::state::AgentHighlightMode::Disabled;
    };
    match proto {
        Some(duthub_device::SemanticProtocol::Osc3008) => {
            duthub_mcp::state::AgentHighlightMode::SemanticOsc(
                duthub_mcp::state::SemanticHighlightProtocol::Osc3008,
            )
        }
        Some(duthub_device::SemanticProtocol::Osc133) => {
            duthub_mcp::state::AgentHighlightMode::SemanticOsc(
                duthub_mcp::state::SemanticHighlightProtocol::Osc133,
            )
        }
        None => duthub_mcp::state::AgentHighlightMode::Marker(marker),
    }
}

#[cfg(test)]
mod tests {
    use super::NotifyRateLimiter;
    use duthub_core::AgentAccessRuntime;

    #[test]
    fn dedicated_endpoints_stop_and_resume_independently() {
        use duthub_core::agent_access::{AgentAccessSettings, AgentListener};
        use duthub_mcp::{auth_http::AccessContext, snapshot::SnapshotState, state::McpState};
        use std::net::TcpStream;
        use std::sync::Arc;
        let access = Arc::new(AccessContext::new(
            duthub_core::AgentAccessRuntime::from_settings(AgentAccessSettings {
                enabled: true,
                ..Default::default()
            }),
            Arc::new(duthub_core::lease::ControlLeaseManager::new(None)),
            duthub_core::audit::AuditSink::memory(),
        ));
        let state: Arc<dyn McpState> = Arc::new(SnapshotState::empty());
        let mut handles = super::McpRuntimeHandles::default();
        let mut listeners = ["a", "b"].map(|id| AgentListener {
            id: id.into(),
            scope: duthub_core::agent_access::EndpointScope::dut(id),
            port: 0,
        });
        let loopback: std::collections::BTreeSet<String> =
            ["a", "b"].into_iter().map(str::to_owned).collect();
        handles.sync_dedicated(
            listeners.iter(),
            &state,
            None,
            Some(&access),
            &loopback,
            false,
            None,
        );
        let a = handles.dedicated["a"].1.endpoint;
        let b = handles.dedicated["b"].1.endpoint;
        listeners[0].port = a.port();
        drop(TcpStream::connect(a).unwrap());
        handles.sync_dedicated(
            listeners[1..].iter(),
            &state,
            None,
            Some(&access),
            &loopback,
            false,
            None,
        );
        assert!(std::net::TcpListener::bind(a).is_ok());
        drop(TcpStream::connect(b).unwrap());
        handles.sync_dedicated(
            listeners.iter(),
            &state,
            None,
            Some(&access),
            &loopback,
            false,
            None,
        );
        drop(TcpStream::connect(a).unwrap());
        assert_eq!(handles.dedicated["b"].1.endpoint, b);
        handles.shutdown();
    }

    /// The auth switch is the master switch of the dedicated endpoints too:
    /// a token there holds every action for its DUT, so an endpoint must stop
    /// while authentication is off and come back once it is on again.
    #[test]
    fn dedicated_endpoints_stop_while_global_auth_is_off() {
        use duthub_core::agent_access::{AgentAccessSettings, AgentListener};
        use duthub_mcp::{auth_http::AccessContext, snapshot::SnapshotState, state::McpState};
        use std::net::TcpStream;
        use std::sync::Arc;
        let listener = AgentListener {
            id: "dut-a".into(),
            scope: duthub_core::agent_access::EndpointScope::dut("dut-a"),
            port: 0,
        };
        let settings = |enabled: bool| {
            AgentAccessRuntime::from_settings(AgentAccessSettings {
                enabled,
                listeners: vec![listener.clone()],
                ..Default::default()
            })
        };
        let lease = || Arc::new(duthub_core::lease::ControlLeaseManager::new(None));
        let audit = || duthub_core::audit::AuditSink::memory();
        let auth_off = Arc::new(AccessContext::new(settings(false), lease(), audit()));
        let auth_on = Arc::new(AccessContext::new(settings(true), lease(), audit()));
        let state: Arc<dyn McpState> = Arc::new(SnapshotState::empty());
        let mut handles = super::McpRuntimeHandles::default();
        let loopback = std::collections::BTreeSet::from(["dut-a".to_owned()]);

        handles.sync_dedicated(
            [listener.clone()].iter(),
            &state,
            None,
            Some(&auth_off),
            &loopback,
            true,
            None,
        );
        assert!(
            handles.dedicated.is_empty(),
            "no dedicated endpoint may listen while authentication is off"
        );

        handles.sync_dedicated(
            [listener.clone()].iter(),
            &state,
            None,
            Some(&auth_on),
            &loopback,
            true,
            None,
        );
        let endpoint = handles.dedicated["dut-a"].1.endpoint;
        drop(TcpStream::connect(endpoint).expect("endpoint answers once auth is on"));

        // Toggling authentication off live stops the running endpoint and
        // frees its port.
        handles.sync_dedicated(
            [listener].iter(),
            &state,
            None,
            Some(&auth_off),
            &loopback,
            true,
            None,
        );
        assert!(handles.dedicated.is_empty());
        assert!(handles.dedicated_binds.is_empty());
        assert!(
            std::net::TcpListener::bind(endpoint).is_ok(),
            "the endpoint must release its port when authentication goes off"
        );
        handles.shutdown();
    }

    #[test]
    fn dedicated_endpoints_bind_per_dut_lan_mode() {
        use duthub_core::agent_access::{AgentAccessSettings, AgentListener};
        use duthub_mcp::{auth_http::AccessContext, snapshot::SnapshotState, state::McpState};
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;
        let access = Arc::new(AccessContext::new(
            duthub_core::AgentAccessRuntime::from_settings(AgentAccessSettings {
                enabled: true,
                ..Default::default()
            }),
            Arc::new(duthub_core::lease::ControlLeaseManager::new(None)),
            duthub_core::audit::AuditSink::memory(),
        ));
        let state: Arc<dyn McpState> = Arc::new(SnapshotState::empty());
        let mut handles = super::McpRuntimeHandles::default();
        let listeners = ["lan", "local"].map(|id| AgentListener {
            id: id.into(),
            scope: duthub_core::agent_access::EndpointScope::dut(id),
            port: 0,
        });
        let loopback = std::collections::BTreeSet::from(["local".to_owned()]);
        handles.sync_dedicated(
            listeners.iter(),
            &state,
            None,
            Some(&access),
            &loopback,
            true,
            None,
        );
        assert!(handles.dedicated_binds["lan"].2);
        assert!(!handles.dedicated_binds["local"].2);
        assert_eq!(
            handles.dedicated["local"].1.endpoint.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        if let Some(ip) = crate::detect_lan_ipv4() {
            assert_eq!(handles.dedicated["lan"].1.endpoint.ip(), ip);
        }

        // Master switch off forces loopback even without a per-DUT opt-in.
        handles.sync_dedicated(
            listeners.iter(),
            &state,
            None,
            Some(&access),
            &std::collections::BTreeSet::new(),
            false,
            None,
        );
        assert!(!handles.dedicated_binds["lan"].2);
        assert_eq!(
            handles.dedicated["lan"].1.endpoint.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        handles.shutdown();
    }

    #[test]
    fn credential_bucket_allows_burst_then_refills() {
        let limiter = NotifyRateLimiter::new();
        assert!(limiter.try_acquire(Some("cred-a"), 0));
        assert!(limiter.try_acquire(Some("cred-a"), 0));
        assert!(
            !limiter.try_acquire(Some("cred-a"), 0),
            "3/min with burst 2 must refuse the third immediate call"
        );
        // 3/min = one token every 20s.
        assert!(!limiter.try_acquire(Some("cred-a"), 19_000));
        assert!(limiter.try_acquire(Some("cred-a"), 20_000));
    }

    #[test]
    fn one_credential_exhaustion_does_not_starve_another() {
        let limiter = NotifyRateLimiter::new();
        assert!(limiter.try_acquire(Some("cred-a"), 0));
        assert!(limiter.try_acquire(Some("cred-a"), 0));
        assert!(!limiter.try_acquire(Some("cred-a"), 0));
        assert!(
            limiter.try_acquire(Some("cred-b"), 0),
            "credential B keeps its own bucket"
        );
    }

    #[test]
    fn global_bucket_caps_the_total_rate() {
        let limiter = NotifyRateLimiter::new();
        for credential in ["c1", "c2"] {
            assert!(limiter.try_acquire(Some(credential), 0));
            assert!(limiter.try_acquire(Some(credential), 0));
        }
        assert!(
            !limiter.try_acquire(Some("c3"), 0),
            "the global burst of 4 is exhausted before c3's first call"
        );
        assert!(limiter.try_acquire(Some("c3"), 24_000), "10/min refills");
    }

    #[test]
    fn local_admin_uses_only_the_global_bucket() {
        let limiter = NotifyRateLimiter::new();
        for _ in 0..4 {
            assert!(limiter.try_acquire(None, 0));
        }
        assert!(!limiter.try_acquire(None, 0));
    }

    #[test]
    fn ut_resolve_agent_highlight_mode_covers_all_tiers() {
        use duthub_device::SemanticProtocol;
        use duthub_mcp::state::{AgentHighlightMode, SemanticHighlightProtocol};

        assert_eq!(
            super::resolve_agent_highlight_mode(None, Some(SemanticProtocol::Osc3008)),
            AgentHighlightMode::Disabled
        );
        assert_eq!(
            super::resolve_agent_highlight_mode(Some("# [agent]".into()), None),
            AgentHighlightMode::Marker("# [agent]".into())
        );
        assert_eq!(
            super::resolve_agent_highlight_mode(
                Some("# [agent]".into()),
                Some(SemanticProtocol::Osc3008),
            ),
            AgentHighlightMode::SemanticOsc(SemanticHighlightProtocol::Osc3008)
        );
        assert_eq!(
            super::resolve_agent_highlight_mode(
                Some("# [agent]".into()),
                Some(SemanticProtocol::Osc133),
            ),
            AgentHighlightMode::SemanticOsc(SemanticHighlightProtocol::Osc133)
        );
    }
}
