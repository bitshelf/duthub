//! State interface used by MCP tools to access the live runtime or a read-only snapshot.

use serde::{Deserialize, Serialize};

/// DUT summary returned by discovery.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DutSummary {
    pub dut_id: String,
    pub name: String,
    /// Session source: demo, device, or idle.
    pub source: String,
    pub port: String,
    pub baud: u32,
    /// Owning domain ID (`"root"` when directly in the built-in global domain).
    #[serde(default)]
    pub domain_id: String,
    /// Human-readable domain path (`"/"` for `root`, `"/LabA/RK3576"` for nested).
    #[serde(default)]
    pub domain_path: String,
}

/// Summary of one cgroup-style DUT domain exposed over MCP.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DomainSummaryDto {
    pub domain_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub direct_dut_ids: Vec<String>,
    pub effective_dut_ids: Vec<String>,
    pub child_domain_ids: Vec<String>,
    pub effective_actions: Vec<String>,
}

/// Detailed DUT information.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DutInfo {
    pub dut_id: String,
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub domain_id: String,
    #[serde(default)]
    pub domain_path: String,
    pub serial: SerialBindInfo,
    pub adb_serial: Option<String>,
    pub relay: Option<RelayBrief>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captures: Vec<CaptureBrief>,
    pub mcp_label: Option<String>,
    /// Number of lines received in the current session, if connected.
    pub session_lines: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CaptureBrief {
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub has_video: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SerialBindInfo {
    pub host: String,
    pub port: String,
    pub baud: u32,
    pub format: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RelayChannelsBrief {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_key: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<u8>,
}

impl RelayChannelsBrief {
    /// Human/machine-readable list of bound relay capabilities for this DUT.
    #[must_use]
    pub fn capabilities(&self) -> Vec<String> {
        let mut caps = Vec::new();
        if self.power.is_some() {
            caps.push("power".into());
        }
        if self.reset.is_some() {
            caps.push("reset".into());
        }
        if self.power_key.is_some() {
            caps.push("power_key".into());
        }
        if self.download.is_some() {
            caps.push("download".into());
        }
        caps
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RelayKeyBrief {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub channel: u8,
    pub builtin: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RelayBrief {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_outlet: Option<u16>,
    #[serde(default)]
    pub channels: RelayChannelsBrief,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<RelayKeyBrief>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// One line returned by the serial read tool.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LogLineDto {
    pub seq: u64,
    pub text: String,
    /// True when the line is a daemon-generated `[TX] ` annotation rather than device output.
    #[serde(skip)]
    pub is_tx: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LogReadResult {
    pub dut_id: String,
    pub session_id: Option<String>,
    /// Cursor for the next read.
    pub last_seq: u64,
    pub lines: Vec<LogLineDto>,
}

/// ADB device information.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AdbDeviceDto {
    pub serial: String,
    pub state: String,
    pub model: Option<String>,
}

/// Redacted flash tool preset summary safe to expose over MCP (never reveals host paths).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FlashPresetSummaryDto {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub driver: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub soc_vendor: String,
    pub is_default: bool,
}

/// Result of an executed device command or flash utility probe.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProcessResultDto {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: u64,
}

/// Approval failure with a machine-readable tool error code.
#[derive(Debug)]
pub struct ApprovalErr {
    pub kind: duthub_core::ApprovalError,
}

impl ApprovalErr {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self.kind {
            duthub_core::ApprovalError::Missing => "Missing",
            duthub_core::ApprovalError::Unknown => "Unknown",
            duthub_core::ApprovalError::Mismatch => "Mismatch",
        }
    }

    #[must_use]
    pub fn message(&self) -> &'static str {
        self.kind.message()
    }
}

/// Result of issuing an approval token.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApprovalIssueResult {
    pub token: String,
    pub dut_id: String,
    pub action: String,
    pub expires_in_secs: u64,
}

// Heartbeat data and operations

/// Heartbeat configuration with the shape stored in the DUT file.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HeartbeatConfigDto {
    pub enabled: bool,
    pub interval_secs: u32,
    pub command: String,
    pub expected_response: Option<String>,
    pub paused_until_unix_ms: Option<u64>,
    pub loss_threshold: u32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatUpdate {
    /// A shell command or newline-separated command group. Omit to keep the current command.
    pub command: Option<String>,
    pub interval_secs: Option<u32>,
    /// False disables probes until explicitly enabled again.
    pub enabled: Option<bool>,
    /// Pause duration in seconds. Zero resumes probing.
    pub pause_secs: Option<u32>,
    /// Expected literal response text. An empty string clears the requirement.
    pub expected_response: Option<String>,
}

/// System information extracted from the response. Unknown values are absent.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SysInfoDto {
    pub uptime: Option<String>,
    pub mem: Option<String>,
    pub cpu: Option<String>,
    pub hostname: Option<String>,
}

/// Latest heartbeat state. An absent result means no probe has completed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HeartbeatStateDto {
    pub last_ok: Option<bool>,
    pub last_at_unix_ms: u64,
    pub loss_count: u32,
    pub last_response: String,
    /// The last attempted probe was blocked by device control.
    pub paused_by_lease: bool,
    pub sysinfo: SysInfoDto,
}

/// Heartbeat configuration and latest state returned by the tools.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HeartbeatViewDto {
    pub dut_id: String,
    pub config: HeartbeatConfigDto,
    pub state: HeartbeatStateDto,
}

impl HeartbeatViewDto {
    /// Convert the current core configuration and status to the tool response.
    #[must_use]
    pub fn new(
        dut_id: &str,
        config: duthub_core::heartbeat::HeartbeatConfig,
        state: duthub_core::heartbeat::HeartbeatState,
    ) -> Self {
        Self {
            dut_id: dut_id.to_string(),
            config: HeartbeatConfigDto {
                enabled: config.enabled,
                interval_secs: config.interval_secs,
                command: config.command,
                expected_response: config.expected_response,
                paused_until_unix_ms: config
                    .paused_until_unix_ms
                    .filter(|until| *until > duthub_core::audit::unix_ms()),
                loss_threshold: config.loss_threshold,
            },
            state: HeartbeatStateDto {
                last_ok: state.last_ok,
                last_at_unix_ms: state.last_at_unix_ms,
                loss_count: state.loss_count,
                last_response: state.last_response,
                paused_by_lease: state.paused_by_lease,
                sysinfo: SysInfoDto {
                    uptime: state.sysinfo.uptime,
                    mem: state.sysinfo.mem,
                    cpu: state.sysinfo.cpu,
                    hostname: state.sysinfo.hostname,
                },
            },
        }
    }
}

// Control leases and status

/// Credentials returned by grant and renewal operations.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeaseGrantDto {
    pub lease_id: String,
    pub dut_id: String,
    pub generation: u64,
    pub expires_at_unix_ms: u64,
    pub holder: String,
    #[serde(default)]
    pub session_name: String,
    #[serde(default)]
    pub acquired_at_unix_ms: u64,
}

/// Control status shared by the MCP tool and desktop panel.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ControlStatusDto {
    pub dut_id: String,
    /// free | held | protected
    pub state: String,
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupied_secs: Option<u64>,
    pub remaining_secs: Option<u64>,
    pub generation: u64,
    pub queue_len: usize,
    pub protected_op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_file: Option<String>,
    /// True when the active lease is a temporary mutual-exclusion lease for a
    /// brief desktop hardware-control action.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary: bool,
}

/// Result of one `openocd` probe operation.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpenOcdResultDto {
    pub op: String,
    pub output: String,
    pub elapsed_ms: u64,
}

/// Result of one `hid` input injection operation.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HidResultDto {
    pub op: String,
    pub reports_sent: usize,
}

/// Request payload for applying a temporary leased Agent baud-rate override.
#[derive(Debug, Clone)]
pub struct BaudOverrideRequest {
    pub baud: u32,
    pub ttl_secs: u64,
    pub holder: Option<String>,
    pub reason: Option<String>,
    /// Explicit multi-step control lease binding (`(lease_id, generation)`).
    /// Never populated from ephemeral single-step auto-leases.
    pub bound_lease: Option<(String, u64)>,
}

/// Semantic shell integration protocol used for native VT command highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticHighlightProtocol {
    /// UAPI.15 OSC 3008 hierarchical terminal context signals.
    Osc3008,
    /// `FinalTerm` / Ghostty / VS Code OSC 133 semantic prompt boundaries.
    Osc133,
}

impl SemanticHighlightProtocol {
    /// Stable lowercase label exposed in `dut_status.serial.agentHighlightMode`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Osc3008 => "osc3008",
            Self::Osc133 => "osc133",
        }
    }
}

/// Active strategy for highlighting Agent commands on a DUT's serial terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentHighlightMode {
    /// Per-DUT Agent command highlighting is disabled.
    Disabled,
    /// Live shell emits OSC 3008 or OSC 133 semantic command boundaries; send clean
    /// commands without a `# [agent]` suffix and track exact VT spans natively.
    SemanticOsc(SemanticHighlightProtocol),
    /// Fallback for legacy shells/bootloaders: append the configured shell comment marker.
    Marker(String),
}

impl AgentHighlightMode {
    /// Stable lowercase label exposed in `dut_status.serial.agentHighlightMode`.
    #[must_use]
    pub const fn as_label(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::SemanticOsc(proto) => proto.as_str(),
            Self::Marker(_) => "marker",
        }
    }
}

/// The host bridges tool calls to device services or a persisted snapshot.
pub trait McpState: Send + Sync + 'static {
    fn media_streams(&self, _dut_id: &str) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }

    fn has_media_binding(&self, _dut_id: &str) -> Option<bool> {
        None
    }

    /// Submit one capture operation (`media_streams` with an `op`) to the
    /// desktop bridge and return the receiver the tool awaits.
    ///
    /// The implementing side creates the request/receiver pair
    /// (`MediaOpRequest::channel`), enqueues the request and hands the receiver
    /// back, so the oneshot `Sender` travels only queue → GUI and can never be
    /// cloned or answered twice. `None` means "this state source has no capture
    /// capability" (stdio snapshot, evidence server, desktop not running) and
    /// the tool answers `MEDIA_CAPTURE_UNAVAILABLE` without waiting. The default
    /// implementation does exactly that.
    fn media_op(
        &self,
        _dut_id: String,
        _source: Option<String>,
        _op: duthub_core::media_op::MediaOp,
    ) -> Option<duthub_core::media_op::OpReceiver> {
        None
    }

    fn list_duts(&self) -> Vec<DutSummary>;
    fn dut_info(&self, dut_id: &str) -> Option<DutInfo>;

    /// List all cgroup-style DUT domains including built-in `"root"`.
    fn list_domains(&self) -> Vec<DomainSummaryDto> {
        let duts = self.list_duts();
        let all_ids: Vec<String> = duts.into_iter().map(|d| d.dut_id).collect();
        vec![DomainSummaryDto {
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.to_owned(),
            name: duthub_core::domain::ROOT_DOMAIN_ID.to_owned(),
            parent_id: None,
            path: "/".to_owned(),
            description: String::new(),
            direct_dut_ids: all_ids.clone(),
            effective_dut_ids: all_ids,
            child_domain_ids: Vec::new(),
            effective_actions: duthub_core::agent_access::DutAction::ALL_DOMAIN_ACTIONS
                .iter()
                .map(|a| a.as_str().to_owned())
                .collect(),
        }]
    }

    /// Return the live domain topology snapshot used for scoping and image inheritance.
    fn domain_topology(&self) -> duthub_core::domain::DomainTopology {
        duthub_core::domain::DomainTopology::default()
    }

    /// Resolve the folder name beneath `<workDir>/domains/` for `domain_id`.
    fn domain_folder_name(&self, domain_id: &str) -> Option<String> {
        self.domain_topology()
            .domain_folder_name(domain_id)
            .map(str::to_owned)
    }

    /// Ask the host to raise an alert when a domain folder marker belongs to a removed domain.
    fn report_domain_dir_orphan(&self, _domain_id: &str, _directory: &str, _owner: &str) -> bool {
        false
    }

    // Live control leases are available through desktop HTTP only.

    /// Acquire an exclusive lease, optionally waiting in FIFO order.
    /// The server verifies the required grant before calling this method.
    fn dut_acquire_control(
        &self,
        _dut_id: &str,
        _holder: duthub_core::LeaseHolder,
        _wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        Err("control lease is unavailable on this state source (desktop HTTP runtime only)".into())
    }

    /// Acquire an exclusive lease while registering the caller's session name.
    fn dut_acquire_control_with_session(
        &self,
        dut_id: &str,
        holder: duthub_core::LeaseHolder,
        _session_name: &str,
        wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        self.dut_acquire_control(dut_id, holder, wait_ms)
    }

    /// Reset the lease TTL without advancing its generation.
    fn dut_renew_control(&self, _dut_id: &str, _lease_id: &str) -> Result<LeaseGrantDto, String> {
        Err("control lease is unavailable on this state source (desktop HTTP runtime only)".into())
    }

    /// Release a lease owned by the caller. Protected operations reject release.
    fn dut_release_control(&self, _dut_id: &str, _lease_id: &str) -> Result<(), String> {
        Err("control lease is unavailable on this state source (desktop HTTP runtime only)".into())
    }

    /// Return a read-only control status snapshot.
    fn dut_control_status(&self, _dut_id: &str) -> Result<ControlStatusDto, String> {
        Err("control lease is unavailable on this state source (desktop HTTP runtime only)".into())
    }

    /// Read up to the limit of log entries after the supplied sequence number.
    fn serial_read(&self, dut_id: &str, since_seq: u64, limit: usize) -> Option<LogReadResult>;
    /// Return the latest rendered VT100 screen text for this DUT, if available.
    fn serial_screen(&self, _dut_id: &str) -> Option<String> {
        None
    }
    /// Runtime directory (`<config>/.duthub/data`) holding archived serial logs.
    fn log_archive_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Workspace root that owns the per-DUT artifact directories.
    fn dut_artifact_root(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Ask the host to raise the folder-ownership decision for a DUT whose
    /// named folder is owned by a removed DUT. Returns `true` when the operator
    /// is being told: the alert is already pending or was just accepted.
    ///
    /// The default never notifies. Snapshot and evidence sources have no
    /// operator to ask, and a folder owned by another configured DUT is a
    /// conflict the host does not raise a decision for.
    fn report_dut_dir_orphan(&self, _dut_id: &str, _directory: &str, _owner: &str) -> bool {
        false
    }
    /// Write one line to the session.
    /// The device rechecks the server-supplied identity at admission and execution.
    fn serial_write(
        &self,
        dut_id: &str,
        text: &str,
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String>;
    /// Write raw control/keyboard bytes without line-ending normalization.
    fn serial_write_raw(
        &self,
        dut_id: &str,
        bytes: &[u8],
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            "raw non-UTF-8 serial write is unavailable on this state source".to_string()
        })?;
        self.serial_write(dut_id, text, writer)
    }

    /// Return the shell-comment marker MCP should append to single-line Agent commands
    /// for `dut_id`, or `None` when command tagging is disabled for that DUT.
    fn agent_command_marker(&self, _dut_id: &str) -> Option<String> {
        None
    }

    /// Return the active Agent command highlight strategy for `dut_id`.
    /// Defaults to legacy marker tagging based on [`Self::agent_command_marker`].
    fn agent_highlight_mode(&self, dut_id: &str) -> AgentHighlightMode {
        self.agent_command_marker(dut_id)
            .map_or(AgentHighlightMode::Disabled, AgentHighlightMode::Marker)
    }

    /// Write one line to the session and optionally bracket it with semantic
    /// OSC 3008 / OSC 133 command boundaries in the terminal emulator.
    fn serial_write_highlighted(
        &self,
        dut_id: &str,
        text: &str,
        writer: duthub_core::lease::WriteIdentity,
        _osc_highlight: bool,
    ) -> Result<(), String> {
        self.serial_write(dut_id, text, writer)
    }

    /// Persist the per-DUT Agent command tagging switch (`highlightAgentCommands`).
    fn set_highlight_agent_commands(&self, _dut_id: &str, _enabled: bool) -> Result<bool, String> {
        Err("commandTag toggle is unavailable on this state source".into())
    }

    /// Apply a temporary TTL-leased baud-rate override without modifying `duts.json`.
    fn serial_override_baud(
        &self,
        _dut_id: &str,
        _req: BaudOverrideRequest,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        Err("temporary baud override is unavailable on this state source".into())
    }

    /// Revert any active temporary baud override back to the human-configured baseline.
    fn serial_revert_baud(
        &self,
        _dut_id: &str,
        _reason: &str,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        Err("temporary baud override is unavailable on this state source".into())
    }

    /// Live active baud rate of an open serial session, if known.
    fn serial_active_baud(&self, _dut_id: &str) -> Option<u32> {
        None
    }

    /// Latest raw-byte garble statistics for an open serial session, if known.
    fn serial_garble_stats(&self, _dut_id: &str) -> Option<duthub_core::ipc::GarbledStats> {
        None
    }

    /// Active temporary MCP Agent baud override metadata, if any.
    fn serial_baud_override(&self, _dut_id: &str) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        None
    }

    /// Passive UAPI.15 OSC 3008 terminal context snapshot, if emitted by the target OS.
    fn serial_terminal_context(
        &self,
        _dut_id: &str,
    ) -> Option<duthub_core::ipc::TerminalContextSnapshot> {
        None
    }

    fn adb_list(&self) -> Vec<AdbDeviceDto>;
    fn discover_adb_devices(&self) -> Result<Vec<AdbDeviceDto>, String> {
        Ok(self.adb_list())
    }
    /// Enumerate serial/COM ports on the host, optionally probing availability non-destructively.
    fn discover_com_ports(
        &self,
        _probe_status: bool,
    ) -> Result<Vec<duthub_core::SerialPortInfo>, String> {
        Ok(Vec::new())
    }
    fn supports_adb_shell(&self) -> bool {
        false
    }
    /// Run an ADB shell command as an argument vector with approval and lease checks.
    fn adb_shell(
        &self,
        dut_id: &str,
        argv: &[String],
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String>;

    /// Pass the request identity and approval to the shared control service.
    /// It verifies approval, the DUT binding, and the backend's capabilities.
    /// The driver receives only the physical target and action.
    /// Device authorization is handled before dispatch.
    fn control_power(
        &self,
        dut_id: &str,
        on: bool,
        approval_token: &str,
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String>;
    fn control_reset(
        &self,
        dut_id: &str,
        approval_token: &str,
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String>;
    /// Pulse and release the relay channel connected to the DUT power key.
    fn control_power_key(
        &self,
        dut_id: &str,
        long_press: bool,
        approval_token: &str,
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String>;

    /// Atomic power cycle (`power OFF → wait → power ON`).
    fn control_power_cycle(
        &self,
        _dut_id: &str,
        _off_ms: u64,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control.power_cycle is unavailable on this state source".into())
    }

    /// Atomic Download entry (`download ON → reset/power_cycle → hold → download OFF`).
    fn control_enter_download(
        &self,
        _dut_id: &str,
        _hold_ms: u64,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control.enter_download is unavailable on this state source".into())
    }

    /// Pulse a user-defined custom relay key (`ON → hold_ms → OFF`).
    fn control_custom_key(
        &self,
        _dut_id: &str,
        _key_id: &str,
        _hold_ms: u64,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control.custom_key is unavailable on this state source".into())
    }

    /// Query relay channel states without an approval token.
    /// Return channels that responded or an error if the backend cannot perform the query.
    fn relay_status(&self, _dut_id: &str) -> Result<Vec<(u8, bool)>, String> {
        Err("relay.status is unavailable on this state source (desktop runtime only)".into())
    }

    /// Energize, verify, and release one relay channel.
    /// The control service validates the lease and consumes the test approval token.
    fn relay_test(
        &self,
        _dut_id: &str,
        _channel: u8,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<duthub_core::backend::ChannelTestReport, String> {
        Err("relay.test is unavailable on this state source (desktop runtime only)".into())
    }

    /// Return heartbeat configuration, latest status, and extracted system information.
    fn heartbeat_get(&self, _dut_id: &str) -> Result<HeartbeatViewDto, String> {
        Err("heartbeat.get is unavailable on this state source (desktop runtime only)".into())
    }

    /// Update heartbeat command, interval, or enablement.
    /// Return the resulting configuration and status.
    fn heartbeat_set(
        &self,
        _dut_id: &str,
        _update: HeartbeatUpdate,
    ) -> Result<HeartbeatViewDto, String> {
        Err("heartbeat.set is unavailable on this state source (desktop runtime only)".into())
    }

    /// Add a segment marker to the DUT session log.
    fn log_mark(&self, _dut_id: &str, _label: &str) -> Result<(), String> {
        Err("log_mark is unavailable on this state source (desktop runtime only)".into())
    }

    /// Export the skill under the work directory and return its path.
    /// The host resolves that directory using the shared configuration rules.
    fn skill_export(&self) -> Result<String, String> {
        Err("skill.export is unavailable on this state source".into())
    }
    fn skill_export_for_listener(&self, _port: Option<u16>) -> Result<String, String> {
        self.skill_export()
    }

    /// Active display locale for localized MCP text (follows duthub's active UI language).
    fn locale(&self) -> crate::i18n::McpLocale {
        crate::i18n::McpLocale::ZhCn
    }

    /// Localize a blocked DUT access event using the host's display catalog.
    fn blocked_notice_texts(
        &self,
        kind: crate::i18n::BlockedNoticeKind<'_>,
    ) -> (&'static str, String, &'static str) {
        crate::i18n::blocked_notice_texts(self.locale(), kind)
    }

    /// Return a monotonic or startup-bound epoch identifier for the DUT's active serial session,
    /// allowing Agents to detect restarts when `seq` resets to 0.
    fn session_epoch(&self, _dut_id: &str) -> Option<u64> {
        None
    }

    /// Return redacted summaries of host-configured flash presets (no host executable paths).
    fn flash_presets(&self) -> Vec<FlashPresetSummaryDto> {
        Vec::new()
    }

    /// Return the full configuration for a flash preset (falling back to the built-in
    /// Rockchip `upgrade_tool` preset for mocks/older state sources that do not override this).
    fn flash_preset_config(
        &self,
        _dut_id: Option<&str>,
        _preset_id: Option<&str>,
    ) -> Option<duthub_core::model::FlashToolPreset> {
        Some(duthub_core::model::FlashToolPreset::builtin_rockchip_upgrade_tool())
    }

    /// List connected flashing devices using a host-configured flash preset.
    fn flash_list(&self, _preset_id: Option<&str>) -> Result<ProcessResultDto, String> {
        Err("flash_list is unavailable on this state source".into())
    }

    /// List connected flashing devices scoped to `dut_id`'s configured flash preset when
    /// `preset_id` is omitted.
    fn flash_list_for_dut(
        &self,
        _dut_id: &str,
        preset_id: Option<&str>,
    ) -> Result<ProcessResultDto, String> {
        self.flash_list(preset_id)
    }

    /// Flash a firmware image strictly inside the DUT's owned directory (or an authorized
    /// ancestor domain) using a host-configured flash preset.
    fn flash_update(
        &self,
        _dut_id: &str,
        _file_id: &str,
        _preset_id: Option<&str>,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("flash_update is unavailable on this state source".into())
    }

    /// Flash a firmware image targeting a specific tool-native device selector (e.g. `LocationID`).
    fn flash_update_target(
        &self,
        dut_id: &str,
        file_id: &str,
        preset_id: Option<&str>,
        _target_id: Option<&str>,
        writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        self.flash_update(dut_id, file_id, preset_id, writer)
    }

    /// Bound-DUT ADB debugging action (`shell` | `reboot` | `reboot_loader` | `logcat` | `push` | `pull`).
    /// File transfer paths are strictly confined to the DUT's owned directory.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors MCP adb_exec tool schema parameters directly"
    )]
    fn adb_exec(
        &self,
        _dut_id: &str,
        _op: &str,
        _command: Option<&str>,
        _file_id: Option<&str>,
        _remote_path: Option<&str>,
        _timeout_ms: u64,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("adb_exec is unavailable on this state source".into())
    }

    /// Describe the aggregated `DutNode` topology, capabilities, and recipes for a DUT.
    fn node_describe(&self, _dut_id: &str) -> Result<duthub_core::node::DutNodeSummary, String> {
        Err("dut_node.describe is unavailable on this state source".into())
    }

    /// Plan ordered steps for a `dut_node` compound recipe so authorization can
    /// verify the full union of required actions before dispatching hardware I/O.
    fn node_plan_recipe(
        &self,
        _dut_id: &str,
        _recipe: duthub_core::node::NodeRecipe,
    ) -> Result<Vec<duthub_core::node::RecipeStep>, String> {
        Err("dut_node.run is unavailable on this state source".into())
    }

    /// Execute a planned `dut_node` compound recipe on the target DUT.
    fn node_run_recipe(
        &self,
        _dut_id: &str,
        _recipe: duthub_core::node::NodeRecipe,
        _hold_ms: u64,
        _off_ms: u64,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<Vec<duthub_core::node::RecipeStep>, String> {
        Err("dut_node.run is unavailable on this state source".into())
    }

    /// Execute one `OpenOCD` probe operation on the DUT's bound probe.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors MCP openocd tool schema parameters directly"
    )]
    fn openocd_exec(
        &self,
        _dut_id: &str,
        _op: &str,
        _file_id: Option<&str>,
        _address: Option<u64>,
        _value: Option<u32>,
        _count: Option<u32>,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<OpenOcdResultDto, String> {
        Err("openocd is unavailable on this state source".into())
    }

    /// Execute one HID keyboard/mouse injection operation on the DUT's bound HID device.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors MCP hid tool schema parameters directly"
    )]
    fn hid_exec(
        &self,
        _dut_id: &str,
        _op: &str,
        _text: Option<&str>,
        _keys: Option<&[String]>,
        _dx: Option<i8>,
        _dy: Option<i8>,
        _buttons: Option<u8>,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<HidResultDto, String> {
        Err("hid is unavailable on this state source".into())
    }

    /// Issue an approval token valid for one use within five minutes.
    fn approval_issue(&self, dut_id: &str, action: &str, args_json: &str) -> ApprovalIssueResult;
    /// Validate and consume an approval token.
    fn approval_validate(
        &self,
        token: &str,
        dut_id: &str,
        action: &str,
        args_json: &str,
    ) -> Result<(), ApprovalErr>;
}
