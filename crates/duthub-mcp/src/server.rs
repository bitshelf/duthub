//! MCP tool registration, dispatch, and authorization.
//!
//! Check the tool allowlist before checking credentials and DUT grants.
//! The internal device services retain their own lease, approval, and permission checks.
//!
//! Layer the checks as follows.
//! Verify the credential has the requested DUT action grant.
//! Verify lease ownership and generation before constructing the write identity.
//! The device checks that identity at both admission and execution.
//! Approval tokens provide a separate confirmation for designated writes.
//!
//! Return authorization, lease, and approval failures as coded tool errors.

pub(crate) mod workflows;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use rmcp::{
    ServerHandler,
    handler::server::{
        router::tool::ToolRouter, tool::ToolCallContext, wrapper::Json, wrapper::Parameters,
    },
    model::{CallToolRequestParams, CallToolResponse, Implementation, InitializeResult},
    schemars, tool, tool_handler, tool_router,
};

use duthub_core::Principal;
use duthub_core::agent_access::{DutAction, EndpointScope};
use duthub_core::audit::AuditOutcome;
use duthub_core::domain::{ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID};
use duthub_core::lease::WriteIdentity;
use duthub_core::media_op::{MediaArtifact, MediaOp, MediaOpReply, RecordingHandle};

use crate::auth_http::{
    AccessContext, CurrentPrincipal, holder_for, lease_error, unauthorized_error,
};
use crate::notify::{
    AGENT_NOTICE_SOURCE, MESSAGE_MAX_CHARS, NotifyLevel, NotifyOutcome, NotifyRequest,
    TITLE_MAX_CHARS, ThrottleReason, UserNotifier, sanitize_notify_text,
};
use crate::state::{ApprovalErr, DutInfo, HeartbeatUpdate, McpState, RelayBrief};

/// Names of interactive/control tools exposed ONLY on user-configured HTTP
/// listeners (never on desktop-issued Agent sessions, stdio snapshot, or A2A).
pub const NOTIFY_TOOL_NAME: &str = "notify_user";
pub const DUT_CONTROL_TOOL_NAME: &str = "dut_control";
pub const FLASH_LIST_TOOL_NAME: &str = "flash_list";
pub const FLASH_UPDATE_TOOL_NAME: &str = "flash_update";
pub const SERIAL_EXEC_TOOL_NAME: &str = "serial_exec";
pub const SERIAL_SET_BAUD_TOOL_NAME: &str = "serial_set_baud";
pub const ADB_EXEC_TOOL_NAME: &str = "adb_exec";
pub const AGENT_FEEDBACK_TOOL_NAME: &str = "agent_feedback";
pub const DUT_NODE_TOOL_NAME: &str = "dut_node";
pub const OPENOCD_TOOL_NAME: &str = "openocd";
pub const HID_TOOL_NAME: &str = "hid";
pub const USER_EXTRA_TOOL_NAMES: &[&str] = &[
    NOTIFY_TOOL_NAME,
    DUT_CONTROL_TOOL_NAME,
    FLASH_UPDATE_TOOL_NAME,
    SERIAL_EXEC_TOOL_NAME,
    SERIAL_SET_BAUD_TOOL_NAME,
    ADB_EXEC_TOOL_NAME,
    AGENT_FEEDBACK_TOOL_NAME,
    DUT_NODE_TOOL_NAME,
    OPENOCD_TOOL_NAME,
    HID_TOOL_NAME,
];

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DutInfoArgs {
    pub dut_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaStreamsArgs {
    pub dut_id: String,
    /// Absent = status query; that response stays byte-for-byte what it was
    /// before `op` existed.
    #[serde(default)]
    pub op: Option<MediaOpArgs>,
    /// Whether to automatically notify the desktop user for human intervention
    /// when the `op` is blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

/// The `op` payload of `media_streams`.
///
/// `deny_unknown_fields` is part of the contract: any key the schema does not
/// declare is rejected as invalid params instead of being silently ignored.
/// No variant carries a duration field — a recording ends at its paired
/// `RecordStop`, not at a deadline.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields,
    tag = "kind"
)]
pub enum MediaOpArgs {
    /// Grab one PNG frame and return it as an artifact.
    Snapshot {
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Start recording; returns a `recordingId` the paired `RecordStop` needs.
    /// There is deliberately no duration field.
    RecordStart {
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Stop the recording that `recordingId` identifies and return its artifact.
    RecordStop { recording_id: u64 },
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SerialReadArgs {
    pub dut_id: String,
    /// Return chunks with seq > sinceSeq (cursor pagination). Ignored when `tail` is set.
    #[serde(default)]
    pub since_seq: u64,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Return the newest `tail` chunks (1..=400), replacing the legacy `analyze_serial` tool.
    #[serde(default)]
    pub tail: Option<usize>,
    /// Output mode: `"stream"` (default raw chunks) or `"screen"` (clean rendered VT100 terminal screen).
    #[serde(default)]
    pub mode: Option<String>,
    /// Optional literal substring to wait for on the live serial stream (bounded by `timeoutMs`).
    #[serde(default)]
    pub wait_for: Option<String>,
    /// Optional bounded regex pattern to wait for on the live serial stream (bounded by `timeoutMs`).
    #[serde(default)]
    pub wait_regex: Option<String>,
    /// Optional wait budget in ms when `waitFor` or `waitRegex` is set (default 5000, clamped 100..=30000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DutControlArgs {
    pub dut_id: String,
    /// Action: `power_on` | `power_off` | `power_cycle` | `reset` | `power_key_short` | `power_key_long` | `enter_download` | `custom_key` | `relay_test` | `acquire_lease` | `renew_lease` | `release_lease`.
    pub action: String,
    /// Custom relay key ID or name, required when action == "`custom_key`".
    #[serde(default)]
    pub key_id: Option<String>,
    /// Relay channel number (1-based), required only when action == "`relay_test`".
    #[serde(default)]
    pub channel: Option<u8>,
    /// Hold duration in ms for `enter_download` / `custom_key` (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub hold_ms: Option<u64>,
    /// Off duration in ms for `power_cycle` (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub off_ms: Option<u64>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")` (required for `renew_lease`/`release_lease`).
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Registered session name occupying the serial port (required for `action="acquire_lease"`, optional for single-step auto-leases).
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT (default 5000, max 60000; up to 120000 for `acquire_lease`).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to automatically raise a desktop alert asking for human intervention when access/lease is blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FlashListArgs {
    pub dut_id: String,
    /// Optional flash tool preset ID from `dut_status.flashPresets` (defaults to the DUT's bound or first configured preset).
    #[serde(default)]
    pub preset_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FlashUpdateArgs {
    pub dut_id: String,
    /// Firmware image reference: `"image/<filename>"` (DUT private), `"domain:<domainId>/image/<filename>"` (ancestor shared), or bare `"<filename>"` (resolved nearest-first).
    pub file_id: String,
    /// Optional flash tool preset ID from `dut_status.flashPresets` (defaults to the DUT's bound or first configured preset).
    #[serde(default)]
    pub preset_id: Option<String>,
    /// Optional explicit tool-native target device selector returned by `flash_list` (required when multiple flashable devices are attached).
    #[serde(default)]
    pub target_id: Option<String>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")`.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Registered session name occupying the serial port (optional for single-step auto-leases).
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT (default 5000, max 60000).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to automatically raise a desktop alert asking for human intervention when access/lease is blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdbExecArgs {
    pub dut_id: String,
    /// Operation: shell | reboot | `reboot_loader` | logcat | push | pull.
    pub op: String,
    /// Shell command executed on the target board (required when op == "shell").
    #[serde(default)]
    pub command: Option<String>,
    /// Plain filename strictly inside the DUT directory (required for op == "push" / "pull").
    #[serde(default)]
    pub file_id: Option<String>,
    /// Target path on the board (required for op == "push" / "pull", e.g. "/data/local/tmp/test.bin").
    #[serde(default)]
    pub remote_path: Option<String>,
    /// Execution timeout in ms (default 15000, clamped 500..=30000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")`.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Optional session name registered when acquiring a temporary serial lease.
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT (default 5000, max 60000).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to automatically notify the desktop user for human intervention when blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

/// How `serial_exec` restarts the board before repeating `keys`. The `download`
/// trigger drives the configured `download` relay channel through a reset or
/// power-cycle while `keys` covers boards whose boot loader wants a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RebootTrigger {
    /// Send a command on the serial console (the board must already run a shell).
    Soft,
    /// Pulse the relay reset channel.
    Reset,
    /// Cycle the power relay.
    PowerCycle,
    /// Hold the `download` relay channel through a reset or power-cycle.
    Download,
}

impl RebootTrigger {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RebootTrigger::Soft => "soft",
            RebootTrigger::Reset => "reset",
            RebootTrigger::PowerCycle => "powerCycle",
            RebootTrigger::Download => "download",
        }
    }

    /// The grant the trigger needs on top of `serialWrite`: the channel it
    /// drives, or none for a console command.
    #[must_use]
    pub fn extra_grant(self) -> Option<DutAction> {
        match self {
            RebootTrigger::Soft => None,
            RebootTrigger::Reset => Some(DutAction::Reset),
            RebootTrigger::PowerCycle => Some(DutAction::Power),
            RebootTrigger::Download => Some(DutAction::Relay),
        }
    }

    /// Label used in audit entries and blocked notices for a `serial_exec`
    /// call that restarts the board this way.
    #[must_use]
    fn notice_action(self) -> &'static str {
        match self {
            RebootTrigger::Reset => "serial_exec(reboot:reset)",
            RebootTrigger::Soft => "serial_exec(reboot:soft)",
            RebootTrigger::PowerCycle => "serial_exec(reboot:powerCycle)",
            RebootTrigger::Download => "serial_exec(reboot:download)",
        }
    }
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListComPortsArgs {
    /// Run a non-destructive open test on ports not currently held by `duthub` (default `true`).
    #[serde(default)]
    pub probe_status: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SerialExecArgs {
    pub dut_id: String,
    /// Plain text/command to send immediately when `waitFor` is not used.
    #[serde(default)]
    pub text: Option<String>,
    /// Sequential commands executed one by one in prompt-aware mode under a single lease (1..=32).
    #[serde(default)]
    pub commands: Option<Vec<String>>,
    /// Send `text` verbatim without appending a line ending (for control chars or sub-prompt replies).
    #[serde(default)]
    pub raw: bool,
    /// Send a bare CR (`\r`) before waiting to elicit a prompt/banner on an idle serial console.
    #[serde(default)]
    pub wake: bool,
    /// Wait until the tail line matches `promptRegex` (or the default CLI/U-Boot/switch prompt regex).
    #[serde(default)]
    pub wait_for_prompt: bool,
    /// Optional custom bounded regex overriding default tail-line prompt detection (implies `waitForPrompt: true`).
    #[serde(default)]
    pub prompt_regex: Option<String>,
    /// Auto-advance `--More--` pagers with a space in prompt-aware mode (default `true`, capped at 64 pages).
    #[serde(default)]
    pub auto_page: Option<bool>,
    /// Validated logical terminal keys to send as raw control bytes (e.g. `["ctrl+c"]`, `["esc"]`, `["up", "enter"]`).
    /// Combined with `reboot` they are sent the moment the
    /// reboot is triggered and then repeated every 100 ms until `waitFor`
    /// matches or `keysRepeatMs` elapses, so a zero-second autoboot window is
    /// still caught.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// How the board is restarted before `keys` are repeated:
    /// `soft` sends `rebootCommand` over the serial console (needs a shell),
    /// `reset` pulses the relay reset channel, `powerCycle` cycles the power
    /// relay for `offMs`, `download` holds the download boot-strap relay
    /// channel through a reset to enter Download / Loader / `MaskROM` mode by hardware.
    #[serde(default)]
    pub reboot: Option<RebootTrigger>,
    /// Command sent for `reboot: "soft"` (default "reboot\r").
    #[serde(default)]
    pub reboot_command: Option<String>,
    /// Power-off duration for `reboot: "powerCycle"` (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub off_ms: Option<u64>,
    /// How long the `download` channel is held for `reboot: "download"`
    /// (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub hold_ms: Option<u64>,
    /// How long to keep repeating `keys` after the reboot trigger (default
    /// 3000, clamped 500..=10000). Ignored without `keys` and a reboot trigger.
    #[serde(default)]
    pub keys_repeat_ms: Option<u64>,
    /// Wait until serial output contains this substring before sending `send` (e.g. "Hit any key").
    #[serde(default)]
    pub wait_for: Option<String>,
    /// Payload sent immediately after `waitFor` matches (defaults to "\r" when `waitFor` is set).
    #[serde(default)]
    pub send: Option<String>,
    /// Follow-up command sent ~250ms after `send` (e.g. "rockusb 0 mmc 0\r" or "reboot loader\r").
    #[serde(default)]
    pub then_send: Option<String>,
    /// Optional substring to wait for after sending commands to confirm completion.
    #[serde(default)]
    pub expect: Option<String>,
    /// Optional bounded regex pattern to wait for after sending commands to confirm completion.
    #[serde(default)]
    pub expect_regex: Option<String>,
    /// Optional quiet-settle window in ms (200..=5000): once output starts arriving, treat the command as done after `settleMs` of silence.
    #[serde(default)]
    pub settle_ms: Option<u64>,
    /// Stall detection threshold in ms (default 3000, clamped 200..=30000): flag `stalled: true` if zero response bytes arrive within this window.
    #[serde(default)]
    pub stall_timeout_ms: Option<u64>,
    /// Optional `[mark] {label}` written to the DUT serial log (creates a log segment boundary when split logs are enabled).
    #[serde(default)]
    pub mark_label: Option<String>,
    /// Overall wait budget in ms (default 5000, clamped 200..=30000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional idempotency key (1..=128 printable ASCII chars) for plain sends.
    #[serde(default)]
    pub request_id: Option<String>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")`.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Optional session name registered when acquiring a temporary serial lease.
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT (default 5000, max 60000).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to automatically notify the desktop user for human intervention when blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
    /// Enable or disable automatic shell-comment tagging (default `# [agent]`) on this DUT.
    #[serde(default)]
    pub command_tag: Option<bool>,
}

fn default_limit() -> usize {
    80
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SerialSetBaudArgs {
    pub dut_id: String,
    /// Temporary target baud rate (`1..=10000000`, e.g. `1500000` or `115200`). Never modifies `duts.json`.
    #[serde(default)]
    pub baud: Option<u32>,
    /// Revert any active temporary baud override back to the human-configured baseline.
    #[serde(default)]
    pub revert: bool,
    /// Override lease TTL in seconds (`15..=600`, default `180`). Auto-reverts on expiry.
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// Passive zero-TX RX verification window after switching in ms (`0..=3000`, default `300`).
    #[serde(default)]
    pub verify_ms: Option<u64>,
    /// Automatically revert when passive verification detects garbled RX (default `true`).
    #[serde(default)]
    pub revert_on_garble: Option<bool>,
    /// Optional short reason shown in the desktop override banner (max 80 chars).
    #[serde(default)]
    pub reason: Option<String>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")`.
    /// When supplied, the override also auto-reverts when that lease ends.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Optional session name registered when acquiring a temporary serial lease.
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to automatically notify the desktop user for human intervention when blocked.
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogSegmentsArgs {
    pub dut_id: String,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LogSegmentReadArgs {
    pub dut_id: String,
    pub segment_id: String,
    #[serde(default)]
    pub offset: u64,
}

/// Arguments of `log_export`: snapshot-bounded bulk export of archived serial log segments.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LogExportArgs {
    pub dut_id: String,
    /// Optional exclusive lower bound: export segments newer than this segment ID.
    #[serde(default)]
    pub since_segment_id: Option<String>,
    /// Optional limit keeping only the newest `tailSegments` segments.
    #[serde(default)]
    pub tail_segments: Option<usize>,
    /// Strip ANSI escape codes from exported log text (default `true`).
    #[serde(default)]
    pub strip_ansi: Option<bool>,
    /// Include merged plain text inline when the exported payload is <= 256 KiB (default `true` for small exports).
    #[serde(default)]
    pub inline: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct DutFilesArgs {
    /// Omit to discover all DUT folders in the working directory.
    dut_id: Option<String>,
    /// Optional category filter. Use an exact category name listed in the tool description.
    #[serde(default)]
    category: Option<String>,
    /// Include inherited shared domain images when listing all files or `category="image"` (default: `true`).
    #[serde(default)]
    include_shared: Option<bool>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct DomainFilesArgs {
    /// Target domain ID (`"root"` or custom `dom-*`). Defaults to the listener's domain.
    #[serde(default)]
    domain_id: Option<String>,
    /// Include shared images inherited from ancestor domains (default: `true`).
    #[serde(default)]
    include_ancestors: Option<bool>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}

const fn default_workspace_text_bytes() -> usize {
    64 * 1024
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct WorkspaceListArgs {
    /// Virtual POSIX path relative to the working directory root `/`. Defaults to `"/"`.
    #[serde(default)]
    path: Option<String>,
    /// Walk subdirectories recursively up to `maxDepth` (default shallow listing).
    #[serde(default)]
    recursive: bool,
    /// Maximum directory recursion depth (`1..=8`) when `recursive` is true.
    #[serde(default)]
    max_depth: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct WorkspaceReadTextArgs {
    /// Virtual POSIX path relative to the working directory root `/`, e.g. `"/README.txt"` or `"/BoardA/misc/notes.log"`.
    path: String,
    #[serde(default)]
    offset: u64,
    /// Maximum UTF-8 bytes per call (`1..=262144`, default 65536).
    #[serde(default = "default_workspace_text_bytes")]
    max_bytes: usize,
}

/// Arguments of `agent_feedback`: record structured Agent usage feedback under `feedback/`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentFeedbackArgs {
    /// Target DUT ID (auto-bound on a DUT-scoped listener; writes to `<work_dir>/feedback/` when omitted on a generic listener).
    #[serde(default)]
    pub dut_id: Option<String>,
    /// Feedback category: `bug` | `usability` | `missing_feature` | `performance` | `doc` | `other`.
    pub category: String,
    /// Severity: `low` | `medium` | `high` (default `medium`).
    #[serde(default)]
    pub severity: Option<String>,
    /// Short feedback summary (1..=120 characters).
    pub title: String,
    /// Detailed context, pain point, reproduction steps, or optimization suggestion (1..=8192 characters).
    pub detail: String,
    /// Optional related MCP tool name (e.g. `serial_exec`, `dut_control`).
    #[serde(default)]
    pub tool_name: Option<String>,
    /// Optional Agent session name.
    #[serde(default)]
    pub session_name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
struct DutFileReadArgs {
    dut_id: String,
    file_id: String,
    #[serde(default)]
    offset: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SerialWriteArgs {
    pub dut_id: String,
    pub text: String,
    /// Supply an approval token for the supported unleased compatibility path.
    /// A valid control lease is sufficient where the tool permits leased writes.
    #[serde(default)]
    pub approval_token: Option<String>,
    /// Lease handle issued by the acquire tool and verified against the current credential.
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SerialWriteRequest {
    #[serde(flatten)]
    args: SerialWriteArgs,
    /// Use a fresh ID for each operation. Retry within five minutes with the same ID and text.
    request_id: Option<String>,
}

const WRITE_RECEIPT_TTL: Duration = Duration::from_secs(300);
const WRITE_RECEIPT_LIMIT: usize = 4096;
const MAX_LEASE_WAIT_MS: u64 = 120_000;
const DEFAULT_SCOPED_LEASE_WAIT_MS: u64 = 5_000;
const MAX_SCOPED_LEASE_WAIT_MS: u64 = 60_000;
const MAX_CONCURRENT_LEASE_WAITS: usize = 16;
/// Default whole-file `resources/read` limit, matching the historical
/// hard-coded 4 MiB cap (`agentAccess.maxBinaryResourceBytes` overrides it).
const DEFAULT_MAX_BINARY_RESOURCE_BYTES: u64 =
    duthub_core::agent_access::DEFAULT_MAX_BINARY_RESOURCE_BYTES;
/// Server-side hard cap for the configurable limit (whole-file reads are
/// buffered in memory; see `with_max_binary_resource_bytes`).
const MAX_BINARY_RESOURCE_BYTES_CAP: u64 = duthub_core::agent_access::MAX_BINARY_RESOURCE_BYTES_CAP;

/// Client-side ceilings for one `media_streams` op. Each is a bound on a
/// single tool call, never on a recording: `recordStart` and `recordStop` are
/// two independent bounded calls, so how long the Agent records between them
/// is not part of any timer here.
pub const MEDIA_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
pub const MEDIA_RECORD_START_TIMEOUT: Duration = Duration::from_secs(30);
pub const MEDIA_RECORD_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// `note` is metadata only (it never becomes part of a file name).
const MEDIA_NOTE_MAX_CHARS: usize = 64;

type WriteReceiptKey = (String, String, String);

struct WriteReceipt {
    text_digest: [u8; 32],
    accepted_at: Instant,
}

struct PromptPollOutcome {
    output: String,
    matched_prompt: Option<String>,
    sub_prompt: Option<String>,
    matched_by: &'static str,
    timed_out: bool,
    truncated: bool,
    bytes_observed: usize,
    pages_advanced: u32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AdbShellArgs {
    pub dut_id: String,
    /// Pass the ADB arguments without the executable or the device-selection flags.
    pub argv: Vec<String>,
    pub approval_token: String,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ControlPowerArgs {
    pub dut_id: String,
    pub on: bool,
    pub approval_token: String,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ControlResetArgs {
    pub dut_id: String,
    pub approval_token: String,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ControlPowerKeyArgs {
    pub dut_id: String,
    /// Use false for a short power-key press and true for a long press.
    pub long_press: bool,
    pub approval_token: String,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RelayTestArgs {
    pub dut_id: String,
    /// One-based relay channel. The test affects only this channel.
    pub channel: u8,
    pub approval_token: String,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AcquireControlArgs {
    pub dut_id: String,
    /// Required session name occupying the serial port (1..=128 chars).
    pub session_name: String,
    /// Whether to wait in FIFO order when the lease is busy.
    #[serde(default)]
    pub wait: bool,
    /// Maximum wait in milliseconds. Zero returns immediately.
    #[serde(default)]
    pub deadline_ms: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LeaseIdArgs {
    pub dut_id: String,
    /// Handle returned by the control lease acquire tool.
    pub lease_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DutLabelArgs {
    pub dut_id: String,
    /// Text appended to the segment marker.
    pub label: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatSetArgs {
    pub dut_id: String,
    #[serde(flatten)]
    pub update: HeartbeatUpdate,
    pub lease_id: Option<String>,
}

/// Arguments of `notify_user`.
///
/// `level` stays a plain string so an unknown literal is reported as
/// `invalid_params` by the tool instead of being defaulted by serde.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NotifyUserArgs {
    /// Notification body (control characters removed, capped at 200 characters).
    pub message: String,
    #[serde(default)]
    pub title: Option<String>,
    /// `info` | `warning` | `error`; anything else is `invalid_params`.
    #[serde(default)]
    pub level: Option<String>,
    /// Optional DUT the notice is about. On a DUT-bound listener this is
    /// checked against the binding; omitting it binds the listener's DUT.
    #[serde(default)]
    pub dut_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DutNodeArgs {
    pub dut_id: String,
    /// Action: `describe` | `run`.
    pub action: String,
    /// Compound recipe name when `action == "run"`: `reboot` | `reboot_into_download`.
    #[serde(default)]
    pub recipe: Option<String>,
    /// Hold duration in ms for download recipes (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub hold_ms: Option<u64>,
    /// Off duration in ms for power-cycle reboot recipes (default 1500, clamped 200..=10000).
    #[serde(default)]
    pub off_ms: Option<u64>,
    /// Optional explicit multi-step lease handle from `dut_control(action="acquire_lease")`.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Optional session name registered when acquiring a temporary lease.
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional FIFO wait budget in ms when another Agent holds this DUT.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Whether to notify the operator when blocked (default true).
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenOcdArgs {
    pub dut_id: String,
    /// Operation: `status` | `halt` | `resume` | `reset` | `reset_halt` | `flash_write` | `mdw` | `mww` | `regs`.
    pub op: String,
    /// Image file ID strictly inside the DUT directory (required for `flash_write`).
    #[serde(default)]
    pub file_id: Option<String>,
    /// Target memory address (required for `mdw` and `mww`; optional base for `flash_write`).
    #[serde(default)]
    pub address: Option<u64>,
    /// 32-bit word value (required for `mww`).
    #[serde(default)]
    pub value: Option<u32>,
    /// Word count for `mdw` (clamped 1..=256).
    #[serde(default)]
    pub count: Option<u32>,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HidArgs {
    pub dut_id: String,
    /// Operation: `key_tap` | `key_chord` | `type_text` | `mouse_move` | `mouse_click`.
    pub op: String,
    /// Text string for `type_text` or single key name for `key_tap`.
    #[serde(default)]
    pub text: Option<String>,
    /// Key chord list for `key_chord` (for example `["ctrl", "alt", "del"]`).
    #[serde(default)]
    pub keys: Option<Vec<String>>,
    /// Relative horizontal pointer delta for `mouse_move`.
    #[serde(default)]
    pub dx: Option<i8>,
    /// Relative vertical pointer delta for `mouse_move`.
    #[serde(default)]
    pub dy: Option<i8>,
    /// Mouse button bitmask for `mouse_click` (1=left, 2=right, 4=middle).
    #[serde(default)]
    pub buttons: Option<u8>,
    #[serde(default)]
    pub lease_id: Option<String>,
    #[serde(default)]
    pub session_name: Option<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub notify_on_blocked: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequestArgs {
    pub dut_id: String,
    /// serial.write | adb.shell | control.power | control.reset | control.test
    pub action: String,
    /// JSON parameters bound to the approval. Channel tests bind the channel number.
    pub args: serde_json::Value,
}

/// Return a coded approval failure with recovery instructions.
fn approval_error(err: &ApprovalErr) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(
        format!("ApprovalRequired/{}: {}", err.code(), err.message()),
        Some(serde_json::json!({ "kind": "approval", "code": err.code().to_ascii_uppercase() })),
    )
}

fn map_baud_override_err(message: &str) -> rmcp::ErrorData {
    if message.starts_with("LeaseRequired/") {
        return state_err(message);
    }
    if message.starts_with("SESSION_NOT_OPEN:") {
        return rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            message.to_owned(),
            Some(serde_json::json!({ "kind": "session", "code": "SESSION_NOT_OPEN" })),
        );
    }
    if message.starts_with("INVALID_BAUD:") {
        return rmcp::ErrorData::invalid_params(
            message.to_owned(),
            Some(serde_json::json!({ "code": "INVALID_BAUD" })),
        );
    }
    if message.starts_with("BAUD_SWITCH_FAILED:") {
        return rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            message.to_owned(),
            Some(serde_json::json!({ "kind": "baud", "code": "BAUD_SWITCH_FAILED" })),
        );
    }
    state_err(message)
}

fn suggest_baud_alternative(current_baud: u32) -> u32 {
    if current_baud == 1_500_000 {
        115_200
    } else {
        1_500_000
    }
}

fn state_err(message: &str) -> rmcp::ErrorData {
    if let Some((code, _)) = message
        .strip_prefix("LeaseRequired/")
        .and_then(|detail| detail.split_once(':'))
    {
        return rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            message.to_owned(),
            Some(serde_json::json!({ "kind": "lease", "code": code })),
        );
    }
    rmcp::ErrorData::internal_error(message.to_string(), None)
}

fn configured_channel_names_brief(relay: Option<&RelayBrief>) -> Vec<String> {
    let Some(relay) = relay else {
        return Vec::new();
    };
    let mut names = Vec::new();
    if relay.channels.power.is_some() || relay.power_outlet.is_some() {
        names.push("power".into());
    }
    if relay.channels.reset.is_some() {
        names.push("reset".into());
    }
    if relay.channels.power_key.is_some() {
        names.push("powerKey".into());
    }
    if relay.channels.download.is_some() {
        names.push("download".into());
    }
    for key in &relay.keys {
        if !key.builtin {
            names.push(format!("custom:{}", key.id));
        }
    }
    names
}

fn relay_missing_channel_error(
    action: &str,
    missing_channel: &str,
    detail: &str,
    configured: &[String],
) -> rmcp::ErrorData {
    let configured_text = if configured.is_empty() {
        "none".to_owned()
    } else {
        configured.join(", ")
    };
    let has_reset = configured.iter().any(|c| c == "reset");
    let has_power = configured.iter().any(|c| c == "power");
    let hint = match missing_channel {
        "power" => {
            if has_reset {
                "Power relay channel is not wired on this DUT (reset is configured). Use dut_control(action=\"reset\") or serial_exec(text=\"reboot\\r\") instead."
            } else {
                "Power relay channel is not wired on this DUT. Check dut_status.capabilities and relay.channels, or use serial_exec / adb_exec."
            }
        }
        "download" => {
            "Download relay channel is not wired on this DUT. Check dut_status.capabilities and hardware bindings, or enter download mode via adb_exec(op=\"reboot_loader\") or serial_exec."
        }
        "reset" => {
            if has_power {
                "Reset relay channel is not wired on this DUT (power is configured). Use dut_control(action=\"power_cycle\") or serial_exec(text=\"reboot\\r\") instead."
            } else {
                "Reset relay channel is not wired on this DUT. Check dut_status.capabilities or use serial_exec(text=\"reboot\\r\")."
            }
        }
        "powerKey" => {
            "Power-key relay channel is not wired on this DUT. Check dut_status.relay.channels before invoking power_key_short/power_key_long."
        }
        "customKey" => {
            "Custom relay key is not bound on this DUT. Check dut_status.relay.keys for valid keyId values."
        }
        _ => {
            "No control unit / relay is configured on this DUT. Inspect dut_status.capabilities and use serial_exec or adb_exec instead."
        }
    };
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!("RELAY_CHANNEL_NOT_CONFIGURED: {detail} (configured: {configured_text})"),
        Some(serde_json::json!({
            "kind": "config",
            "code": "RELAY_CHANNEL_NOT_CONFIGURED",
            "action": action,
            "missingChannel": missing_channel,
            "configuredChannels": configured,
            "hint": hint,
        })),
    )
}

fn relay_config_err(
    action: &str,
    key_id: Option<&str>,
    info: Option<&DutInfo>,
) -> Option<rmcp::ErrorData> {
    let info = info?;
    let relay = info.relay.as_ref();
    let configured = configured_channel_names_brief(relay);
    let has_power = relay.is_some_and(|r| r.channels.power.is_some() || r.power_outlet.is_some());
    let has_reset = relay.is_some_and(|r| r.channels.reset.is_some());
    let has_power_key = relay.is_some_and(|r| r.channels.power_key.is_some());
    let has_download = relay.is_some_and(|r| r.channels.download.is_some());

    match action {
        "power_on" | "power_off" | "power_cycle" => {
            if relay.is_none() {
                Some(relay_missing_channel_error(
                    action,
                    "relay",
                    "Control unit is not configured on this DUT",
                    &configured,
                ))
            } else if !has_power {
                Some(relay_missing_channel_error(
                    action,
                    "power",
                    "Power relay channel is not configured on this DUT",
                    &configured,
                ))
            } else {
                None
            }
        }
        "reset" => {
            if relay.is_none() {
                Some(relay_missing_channel_error(
                    action,
                    "relay",
                    "Control unit is not configured on this DUT",
                    &configured,
                ))
            } else if !has_reset {
                Some(relay_missing_channel_error(
                    action,
                    "reset",
                    "Reset relay channel is not configured on this DUT",
                    &configured,
                ))
            } else {
                None
            }
        }
        "power_key_short" | "power_key_long" => {
            if relay.is_none() {
                Some(relay_missing_channel_error(
                    action,
                    "relay",
                    "Control unit is not configured on this DUT",
                    &configured,
                ))
            } else if !has_power_key {
                Some(relay_missing_channel_error(
                    action,
                    "powerKey",
                    "Power-key relay channel is not configured on this DUT",
                    &configured,
                ))
            } else {
                None
            }
        }
        "enter_download" => {
            if relay.is_none() {
                Some(relay_missing_channel_error(
                    action,
                    "relay",
                    "Control unit is not configured on this DUT",
                    &configured,
                ))
            } else if !has_download {
                Some(relay_missing_channel_error(
                    action,
                    "download",
                    "Download relay channel is not configured on this DUT",
                    &configured,
                ))
            } else if !has_reset && !has_power {
                Some(relay_missing_channel_error(
                    action,
                    "reset",
                    "Neither Reset nor Power relay channel is configured for Download mode entry",
                    &configured,
                ))
            } else {
                None
            }
        }
        "custom_key" => {
            let kid = key_id.map(str::trim).filter(|s| !s.is_empty())?;
            if relay.is_none() {
                Some(relay_missing_channel_error(
                    action,
                    "relay",
                    "Control unit is not configured on this DUT",
                    &configured,
                ))
            } else if !relay.is_some_and(|r| r.keys.iter().any(|k| !k.builtin && k.id == kid)) {
                Some(relay_missing_channel_error(
                    action,
                    "customKey",
                    &format!("Custom relay key '{kid}' is not bound on this DUT"),
                    &configured,
                ))
            } else {
                None
            }
        }
        "relay_test" if relay.is_none() => Some(relay_missing_channel_error(
            action,
            "relay",
            "Control unit is not configured on this DUT",
            &configured,
        )),
        _ => None,
    }
}

enum ControlExecErr {
    Rpc(Box<rmcp::ErrorData>),
    Msg(String),
}

impl From<String> for ControlExecErr {
    fn from(msg: String) -> Self {
        Self::Msg(msg)
    }
}

impl From<&str> for ControlExecErr {
    fn from(msg: &str) -> Self {
        Self::Msg(msg.to_owned())
    }
}

struct ProtectedFlashGuard<'a> {
    lease: Option<&'a duthub_core::lease::ControlLeaseManager>,
    dut_id: &'a str,
}

impl Drop for ProtectedFlashGuard<'_> {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take()
            && let Err(err) = lease.exit_protected(self.dut_id)
        {
            tracing::warn!(
                target: "duthub_mcp::lease",
                dut_id = %self.dut_id,
                error = %err,
                "failed to exit protected flash state"
            );
        }
    }
}

fn flash_not_in_download_error(
    dut_id: &str,
    preset_id: Option<&str>,
    driver_id: &str,
    dut_info: Option<&DutInfo>,
    preflight: &crate::state::ProcessResultDto,
    resolution: &duthub_flash::FlashTargetResolution,
) -> rmcp::ErrorData {
    let has_adb = dut_info
        .and_then(|d| d.adb_serial.as_deref())
        .is_some_and(|s| !s.trim().is_empty());
    let has_download_relay = dut_info.and_then(|d| d.relay.as_ref()).is_some_and(|r| {
        r.channels.download.is_some()
            && (r.channels.reset.is_some()
                || r.channels.power.is_some()
                || r.power_outlet.is_some())
    });
    let entry_hint = match (has_adb, has_download_relay) {
        (true, true) => {
            "Enter download mode via dut_control(action=\"enter_download\") or adb_exec(op=\"reboot_loader\")"
        }
        (true, false) => "Enter download mode via adb_exec(op=\"reboot_loader\") or serial_exec",
        (false, true) => "Enter download mode via dut_control(action=\"enter_download\")",
        (false, false) => "Put the board into download mode via serial_exec or manually",
    };
    let excluded_count = resolution.devices.iter().filter(|d| !d.flashable).count();
    let detail_note = if excluded_count > 0 {
        format!(" Ignored {excluded_count} excluded device(s) matching driver '{driver_id}' rules.")
    } else {
        String::new()
    };
    let hint = format!(
        "No flashable device detected in download mode.{detail_note} Flash was NOT started and the DUT was NOT locked. {entry_hint}, confirm inDownload and targetId via flash_list, then retry flash_update."
    );
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!(
            "FLASH_DEVICE_NOT_IN_DOWNLOAD: no flashable device detected in download mode for DUT '{dut_id}'"
        ),
        Some(serde_json::json!({
            "kind": "precondition",
            "code": "FLASH_DEVICE_NOT_IN_DOWNLOAD",
            "dutId": dut_id,
            "action": "flash_update",
            "presetId": preset_id,
            "driver": driver_id,
            "inDownload": false,
            "devices": resolution.devices,
            "candidates": resolution.candidates,
            "exitCode": preflight.exit_code,
            "stdout": preflight.stdout,
            "stderr": preflight.stderr,
            "hint": hint,
        })),
    )
}

fn flash_ambiguous_device_error(
    dut_id: &str,
    preset_id: Option<&str>,
    driver_id: &str,
    resolution: &duthub_flash::FlashTargetResolution,
) -> rmcp::ErrorData {
    let ids: Vec<String> = resolution
        .candidates
        .iter()
        .map(|d| {
            d.target_id
                .as_deref()
                .unwrap_or(d.raw_line.as_str())
                .to_owned()
        })
        .collect();
    let hint = format!(
        "Multiple flashable devices detected ({}). Refusing to guess a target. Compare flash_list snapshots before and after entering download mode, then pass explicit targetId to flash_update.",
        ids.join(", ")
    );
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!(
            "FLASH_AMBIGUOUS_DEVICE: multiple flashable devices detected for DUT '{dut_id}' ({})",
            ids.join(", ")
        ),
        Some(serde_json::json!({
            "kind": "precondition",
            "code": "FLASH_AMBIGUOUS_DEVICE",
            "dutId": dut_id,
            "action": "flash_update",
            "presetId": preset_id,
            "driver": driver_id,
            "ambiguous": true,
            "devices": resolution.devices,
            "candidates": resolution.candidates,
            "hint": hint,
        })),
    )
}

fn flash_target_not_found_error(
    dut_id: &str,
    preset_id: Option<&str>,
    driver_id: &str,
    requested_target: &str,
    resolution: &duthub_flash::FlashTargetResolution,
) -> rmcp::ErrorData {
    let hint = format!(
        "Requested targetId '{requested_target}' is not currently present as a flashable device. Call flash_list to inspect available devices and retry; the DUT was NOT locked."
    );
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!(
            "FLASH_TARGET_NOT_FOUND: target '{requested_target}' not found or excluded for DUT '{dut_id}'"
        ),
        Some(serde_json::json!({
            "kind": "precondition",
            "code": "FLASH_TARGET_NOT_FOUND",
            "dutId": dut_id,
            "action": "flash_update",
            "presetId": preset_id,
            "driver": driver_id,
            "requestedTargetId": requested_target,
            "devices": resolution.devices,
            "candidates": resolution.candidates,
            "hint": hint,
        })),
    )
}

fn control_exec_err(action: &str, info: Option<&DutInfo>, message: &str) -> rmcp::ErrorData {
    if message.starts_with("LeaseRequired/") {
        return state_err(message);
    }
    let configured = configured_channel_names_brief(info.and_then(|d| d.relay.as_ref()));
    if message.contains("Power relay channel is not configured") {
        return relay_missing_channel_error(action, "power", message, &configured);
    }
    if message.contains("Reset relay channel is not configured") {
        return relay_missing_channel_error(action, "reset", message, &configured);
    }
    if message.contains("Power-key relay channel is not configured") {
        return relay_missing_channel_error(action, "powerKey", message, &configured);
    }
    if message.contains("Download relay channel is not configured") {
        return relay_missing_channel_error(action, "download", message, &configured);
    }
    if message.contains("Custom relay key") && message.contains("not bound") {
        return relay_missing_channel_error(action, "customKey", message, &configured);
    }
    if message.contains("No usable control unit is bound")
        || message.contains("Relay serial node is not configured")
        || message.contains("SNMP PDU address is not configured")
    {
        return relay_missing_channel_error(action, "relay", message, &configured);
    }
    state_err(message)
}

/// Error code of a DUT folder whose owner marker names another DUT.
const DUT_DIR_OWNED_BY_ANOTHER: &str = "DUT_DIR_OWNED_BY_ANOTHER";

/// Capture-op failure: the `code` is the `MEDIA_*` contract from the design
/// (`docs/design/CAPTURE_STREAM_BACKENDS.md` §5.7). It never degrades into an empty
/// success response.
fn media_op_error(code: &str, message: &str) -> rmcp::ErrorData {
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!("{code}: {message}"),
        Some(serde_json::json!({ "kind": "media_op", "code": code })),
    )
}

/// `note` stays metadata: control characters are stripped and the length is
/// capped before the value leaves the MCP layer. It is not audited and never
/// becomes a file name.
fn sanitize_media_note(note: Option<String>) -> Option<String> {
    note.map(|note| {
        note.chars()
            .filter(|ch| !ch.is_control())
            .take(MEDIA_NOTE_MAX_CHARS)
            .collect()
    })
}

/// JSON for a finished media file. Snapshot and recording artifacts have
/// different shapes: `firstPath`/`rotated`/`durationSecs` only exist for a
/// recording, `width`/`height` only for a snapshot (omitted, never guessed,
/// when the PNG header could not be parsed).
fn media_artifact_json(dut_id: &str, artifact: MediaArtifact) -> serde_json::Value {
    let MediaArtifact {
        path,
        first_path,
        rotated,
        bytes,
        width,
        height,
        duration_secs,
        note,
        source,
    } = artifact;
    let mut object = serde_json::Map::new();
    if let Some(file_name) = std::path::Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
    {
        object.insert("fileId".to_owned(), file_name.into());
        object.insert(
            "resourceUri".to_owned(),
            format!("duthub://dut/{dut_id}/files/{file_name}").into(),
        );
    }
    object.insert("path".to_owned(), path.into());
    if let Some(first_path) = first_path {
        object.insert("firstPath".to_owned(), first_path.into());
        object.insert("rotated".to_owned(), rotated.into());
        if let Some(duration_secs) = duration_secs {
            object.insert("durationSecs".to_owned(), duration_secs.into());
        }
    } else {
        if let Some(width) = width {
            object.insert("width".to_owned(), width.into());
        }
        if let Some(height) = height {
            object.insert("height".to_owned(), height.into());
        }
    }
    object.insert("bytes".to_owned(), bytes.into());
    if let Some(note) = note {
        object.insert("note".to_owned(), note.into());
    }
    if let Some(source) = source {
        object.insert("source".to_owned(), source.into());
    }
    serde_json::Value::Object(object)
}

/// JSON for `recordStart`: the id the caller must pass back to `recordStop`.
fn media_recording_json(recording: RecordingHandle) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("recordingId".to_owned(), recording.recording_id.into());
    object.insert("source".to_owned(), recording.source.into());
    object.insert("firstPath".to_owned(), recording.first_path.into());
    if let Some(note) = recording.note {
        object.insert("note".to_owned(), note.into());
    }
    object.insert("startedAtMs".to_owned(), recording.started_at_ms.into());
    serde_json::Value::Object(object)
}

/// Server core with the host-supplied live or snapshot state.
/// Stdio uses the local administrator context.
/// Its snapshot implementation rejects writes.
#[derive(Clone)]
pub struct McpServerCore {
    pub(crate) workflows: Arc<workflows::Workflows>,
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    /// Address advertised in the generated skill for this listener.
    listener_endpoint: Option<SocketAddr>,
    /// Scope bound to this listener (`Domain` for root/custom domains, `Dut` for single-DUT endpoints).
    listener_scope: EndpointScope,
    /// Direct local-IPC `stdio` mode: resolves missing HTTP request parts to
    /// `Principal::LocalAdmin` while keeping `access` active for leases, audit,
    /// and strict non-root scope enforcement. HTTP listeners always keep `false`.
    direct_stdio: bool,
    /// Evidence-only server (A2A): tool calls outside [`EVIDENCE_TOOL_NAMES`]
    /// are rejected even when they are otherwise plan-safe reads.
    evidence_scope: bool,
    /// Host UI bridge for `notify_user`. `None` (stdio snapshot, evidence
    /// server, desktop-issued Agent session listeners) hides the tool from
    /// `tools/list` and keeps it out of the dispatch table, so the visible
    /// surface equals the usable surface.
    notifier: Option<Arc<dyn UserNotifier>>,
    /// Whole-file `resources/read` size limit in bytes (default 4 MiB,
    /// configurable via `agentAccess.maxBinaryResourceBytes`, hard-capped
    /// server-side). Large files should use the streaming HTTP download route.
    max_binary_resource_bytes: u64,
    adb_discovery: Arc<tokio::sync::Semaphore>,
    lease_waits: Arc<tokio::sync::Semaphore>,
    write_receipts: Arc<Mutex<HashMap<WriteReceiptKey, WriteReceipt>>>,
}

impl std::fmt::Debug for McpServerCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerCore")
            .field("has_access", &self.access.is_some())
            .field("listener_endpoint", &self.listener_endpoint)
            .field("listener_scope", &self.listener_scope)
            .field("direct_stdio", &self.direct_stdio)
            .field("evidence_scope", &self.evidence_scope)
            .field("has_notifier", &self.notifier.is_some())
            .finish_non_exhaustive()
    }
}

impl McpServerCore {
    pub fn new(state: Arc<dyn McpState>, access: Option<Arc<AccessContext>>) -> Self {
        Self {
            state,
            access,
            workflows: Arc::default(),
            listener_endpoint: None,
            listener_scope: EndpointScope::root_domain(),
            direct_stdio: false,
            evidence_scope: false,
            notifier: None,
            max_binary_resource_bytes: DEFAULT_MAX_BINARY_RESOURCE_BYTES,
            adb_discovery: Arc::new(tokio::sync::Semaphore::new(1)),
            lease_waits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_LEASE_WAITS)),
            write_receipts: Arc::default(),
        }
    }

    /// Evidence-only server for the A2A surface: no auth context (in-process
    /// peer), bound to one DUT, and restricted to [`EVIDENCE_TOOL_NAMES`].
    pub fn for_evidence(state: Arc<dyn McpState>, dut_id: &str) -> Self {
        let mut server = Self::new(state, None);
        server.listener_scope = EndpointScope::dut(dut_id);
        server.evidence_scope = true;
        server
    }

    /// Scoped direct-IPC `stdio` server attached over the daemon's local pipe/socket.
    ///
    /// Keeps `access` attached so control leases, manual takeover, and audit
    /// events are shared with HTTP listeners and the GUI while strictly enforcing
    /// `scope` (DUT isolation, custom-domain action caps, and ADB serial filtering).
    #[must_use]
    pub fn for_direct_stdio(
        state: Arc<dyn McpState>,
        access: Option<Arc<AccessContext>>,
        scope: EndpointScope,
        notifier: Option<Arc<dyn UserNotifier>>,
        max_binary_resource_bytes: u64,
    ) -> Self {
        Self::new(state, access)
            .with_listener_scope(scope)
            .with_direct_stdio(true)
            .with_user_notifier(notifier)
            .with_max_binary_resource_bytes(max_binary_resource_bytes)
    }

    fn with_direct_stdio(mut self, direct_stdio: bool) -> Self {
        self.direct_stdio = direct_stdio;
        self
    }

    pub(crate) fn is_direct_stdio(&self) -> bool {
        self.direct_stdio
    }

    fn listener_scope_allows_action(&self, action: DutAction) -> bool {
        match &self.listener_scope {
            EndpointScope::Dut { .. } => DutAction::DEDICATED_ENDPOINT_ACTIONS.contains(&action),
            EndpointScope::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID => true,
            EndpointScope::Domain { domain_id } => self
                .state
                .domain_topology()
                .effective_actions(domain_id)
                .contains(&action),
        }
    }

    pub(crate) fn with_listener_endpoint(mut self, endpoint: Option<SocketAddr>) -> Self {
        self.listener_endpoint = endpoint;
        self
    }

    pub(crate) fn with_listener_scope(mut self, scope: EndpointScope) -> Self {
        self.listener_scope = scope;
        self
    }

    fn listener_in_scope_for_dut(&self, dut_id: &str) -> bool {
        match &self.listener_scope {
            EndpointScope::Dut { dut_id: bound } => bound == dut_id,
            EndpointScope::Domain { domain_id } => {
                let topo = self.state.domain_topology();
                domain_id != ISOLATED_DOMAIN_ID
                    && !topo.is_dut_isolated(dut_id)
                    && (domain_id == ROOT_DOMAIN_ID || topo.domain_contains_dut(domain_id, dut_id))
            }
        }
    }

    fn listener_in_scope_for_domain(&self, domain_id: &str, write: bool) -> bool {
        if domain_id == ISOLATED_DOMAIN_ID {
            return false;
        }
        let topology = self.state.domain_topology();
        match &self.listener_scope {
            EndpointScope::Domain { domain_id: bound } => {
                bound == ROOT_DOMAIN_ID
                    || if write {
                        topology.is_ancestor_or_self(bound, domain_id)
                    } else {
                        topology.is_ancestor_or_self(bound, domain_id)
                            || topology.is_ancestor_or_self(domain_id, bound)
                    }
            }
            EndpointScope::Dut { dut_id } => {
                !write
                    && topology
                        .ancestors_of_dut(dut_id)
                        .iter()
                        .any(|ancestor| ancestor == domain_id)
            }
        }
    }

    /// Attach (or clear) the host notifier for `notify_user`.
    ///
    /// Only user-configured MCP listeners pass `Some`; every desktop-issued
    /// Agent session listener keeps `None`, so those Agents cannot reach the
    /// tool at all.
    #[must_use]
    pub fn with_user_notifier(mut self, notifier: Option<Arc<dyn UserNotifier>>) -> Self {
        self.notifier = notifier;
        self
    }

    /// Configure the whole-file `resources/read` size limit. `0` restores the
    /// default; values beyond `MAX_BINARY_RESOURCE_BYTES_CAP` are clamped
    /// because whole-file reads accumulate the file in memory.
    #[must_use]
    pub fn with_max_binary_resource_bytes(mut self, limit: u64) -> Self {
        self.max_binary_resource_bytes = if limit == 0 {
            DEFAULT_MAX_BINARY_RESOURCE_BYTES
        } else {
            limit.min(MAX_BINARY_RESOURCE_BYTES_CAP)
        };
        self
    }

    fn attach_dut_status_serial_telemetry(
        &self,
        payload: &mut serde_json::Value,
        dut_id: &str,
        configured_baud: u32,
    ) {
        let Some(serial) = payload
            .get_mut("serial")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return;
        };
        serial.insert(
            "configuredBaud".to_owned(),
            serde_json::json!(configured_baud),
        );
        if let Some(active_baud) = self.state.serial_active_baud(dut_id) {
            serial.insert("activeBaud".to_owned(), serde_json::json!(active_baud));
            if let Some(garbled) = self.state.serial_garble_stats(dut_id) {
                if garbled.level == duthub_core::ipc::GarbleLevel::Garbled {
                    let alt = suggest_baud_alternative(active_baud);
                    serial.insert(
                        "baudHint".to_owned(),
                        serde_json::json!(format!(
                            "Garbled serial output detected at {active_baud} baud (disk logging paused to protect storage). Try temporary leased override serial_set_baud(dutId=\"{dut_id}\", baud={alt})."
                        )),
                    );
                }
                serial.insert("garbled".to_owned(), serde_json::json!(garbled));
            }
        }
        if let Some(override_info) = self.state.serial_baud_override(dut_id) {
            serial.insert("baudOverride".to_owned(), serde_json::json!(override_info));
        }
        if let Some(ctx) = self.state.serial_terminal_context(dut_id) {
            serial.insert("terminalContext".to_owned(), serde_json::json!(ctx));
        }
        serial.insert(
            "agentHighlightMode".to_owned(),
            serde_json::json!(self.state.agent_highlight_mode(dut_id).as_label()),
        );
    }

    fn attach_serial_read_telemetry(&self, payload: &mut serde_json::Value, dut_id: &str) {
        let garbled = self.state.serial_garble_stats(dut_id);
        let override_info = self.state.serial_baud_override(dut_id);
        let has_garble_signal = garbled
            .as_ref()
            .is_some_and(|g| g.level != duthub_core::ipc::GarbleLevel::Clean || g.log_guard_paused);
        if has_garble_signal || override_info.is_some() {
            let active_baud = self.state.serial_active_baud(dut_id);
            if let Some(baud) = active_baud {
                payload["activeBaud"] = serde_json::json!(baud);
            }
            if let Some(ov) = override_info {
                payload["baudOverride"] = serde_json::json!(ov);
            }
            if let Some(g) = garbled {
                if g.level == duthub_core::ipc::GarbleLevel::Garbled {
                    let current = active_baud.unwrap_or(115_200);
                    let alt = suggest_baud_alternative(current);
                    payload["hint"] = serde_json::json!(format!(
                        "Garbled serial output detected at {current} baud; disk logging is paused by the garble guard. Try serial_set_baud(dutId=\"{dut_id}\", baud={alt}) to apply a temporary TTL-leased override without modifying duts.json."
                    ));
                }
                payload["garbled"] = serde_json::json!(g);
            }
        }
    }

    /// Resolve the authenticated principal from `RequestContext` for Resource /
    /// Prompt handlers (same fail-closed rule as `CurrentPrincipal` on tools).
    fn resolve_principal(
        &self,
        context: &rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<Principal, rmcp::ErrorData> {
        if let Some(principal) = principal_in_context(context) {
            return Ok(principal);
        }
        if self.direct_stdio {
            return Ok(Principal::LocalAdmin);
        }
        if self.has_access() {
            return Err(unauthorized_error("", "read"));
        }
        Ok(Principal::LocalAdmin)
    }

    fn authorized_duts(&self, principal: &Principal) -> Vec<crate::state::DutSummary> {
        self.state
            .list_duts()
            .into_iter()
            .filter(|dut| {
                self.listener_in_scope_for_dut(&dut.dut_id)
                    && self.access.as_ref().is_none_or(|access| {
                        access
                            .auth
                            .authorize(principal, &dut.dut_id, DutAction::Read)
                            .is_ok()
                    })
            })
            .collect()
    }

    /// Whether this server carries an auth context (HTTP listener).
    pub(crate) fn has_access(&self) -> bool {
        self.access.is_some()
    }

    /// Static route table for this instance. `list_tools`, `get_tool` and
    /// `call_tool` all read it, so a listener without a notifier can neither
    /// list nor dispatch `notify_user`.
    fn routes(&self) -> &'static ToolRouter<McpServerCore> {
        if self.notifier.is_some() {
            &PLAN_ROUTER_WITH_NOTIFY
        } else {
            &PLAN_ROUTER
        }
    }

    fn require_adb_shell(&self) -> Result<(), rmcp::ErrorData> {
        if self.state.supports_adb_shell() {
            return Ok(());
        }
        Err(rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            "ADB Shell 经此运行时不可用。请使用桌面 DUT 的 ADB/HDC Shell。",
            Some(serde_json::json!({ "kind": "capability", "code": "TOOL_UNAVAILABLE" })),
        ))
    }

    fn readable_dut_ids(&self, principal: &Principal) -> Option<std::collections::HashSet<String>> {
        if let EndpointScope::Dut { dut_id: bound } = &self.listener_scope {
            let mut set = std::collections::HashSet::new();
            if self.has_grant(principal, bound, DutAction::Read) {
                set.insert(bound.clone());
            }
            return Some(set);
        }
        if matches!(&self.listener_scope, EndpointScope::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID)
            && (matches!(principal, Principal::LocalAdmin) || self.access.is_none())
        {
            return None;
        }
        Some(
            self.state
                .list_duts()
                .into_iter()
                .filter(|dut| {
                    self.listener_in_scope_for_dut(&dut.dut_id)
                        && self.has_grant(principal, &dut.dut_id, DutAction::Read)
                })
                .map(|dut| dut.dut_id)
                .collect(),
        )
    }

    fn readable_domain_ids(
        &self,
        principal: &Principal,
    ) -> Option<std::collections::HashSet<String>> {
        if matches!(&self.listener_scope, EndpointScope::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID)
            && (matches!(principal, Principal::LocalAdmin) || self.access.is_none())
        {
            return None;
        }
        let topology = self.state.domain_topology();
        Some(
            topology
                .all_domain_ids()
                .iter()
                .filter(|dom_id| {
                    self.listener_in_scope_for_domain(dom_id, false)
                        && self.access.as_ref().is_none_or(|access| {
                            access
                                .auth
                                .authorize_domain(principal, dom_id, DutAction::Read)
                                .is_ok()
                        })
                })
                .cloned()
                .collect(),
        )
    }

    fn workspace_root_policy(&self) -> duthub_core::workspace_fs::WorkspaceRootPolicy {
        match &self.listener_scope {
            EndpointScope::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID => {
                duthub_core::workspace_fs::WorkspaceRootPolicy::RootDomain
            }
            EndpointScope::Domain { .. } => {
                duthub_core::workspace_fs::WorkspaceRootPolicy::DomainScoped
            }
            EndpointScope::Dut { .. } => duthub_core::workspace_fs::WorkspaceRootPolicy::DutScoped,
        }
    }

    fn workspace_url_paths(&self, canonical: &str) -> (String, Option<String>) {
        let encoded = encode_virtual_url_path(canonical);
        let download_path = format!("/workspace/files/{encoded}");
        let download_url = ((!self.direct_stdio && self.has_access())
            || self.listener_endpoint.is_some())
        .then(|| {
            let base = self.listener_endpoint.map_or_else(
                || "http://127.0.0.1:8797".to_owned(),
                |ep| format!("http://{ep}"),
            );
            format!("{base}{download_path}")
        });
        (download_path, download_url)
    }

    fn readable_adb_serials(
        &self,
        principal: &Principal,
    ) -> Option<std::collections::HashSet<String>> {
        let access = self.access.as_ref()?;
        if matches!(principal, Principal::LocalAdmin) && self.listener_scope.is_root_domain() {
            return None;
        }
        Some(
            self.state
                .list_duts()
                .iter()
                .filter(|dut| {
                    self.listener_in_scope_for_dut(&dut.dut_id)
                        && (matches!(principal, Principal::LocalAdmin)
                            || access
                                .auth
                                .authorize(principal, &dut.dut_id, DutAction::Read)
                                .is_ok())
                })
                .filter_map(|dut| {
                    self.state
                        .dut_info(&dut.dut_id)?
                        .adb_serial
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                })
                .collect(),
        )
    }

    fn all_bound_adb_serials(&self) -> std::collections::HashSet<String> {
        self.state
            .list_duts()
            .into_iter()
            .filter_map(|dut| {
                self.state
                    .dut_info(&dut.dut_id)?
                    .adb_serial
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .collect()
    }

    fn adb_exec_err(&self, dut_id: &str, message: &str) -> rmcp::ErrorData {
        if message.starts_with("LeaseRequired/") {
            return state_err(message);
        }
        let bound_serial = self
            .state
            .dut_info(dut_id)
            .and_then(|d| d.adb_serial)
            .unwrap_or_default();
        if message.contains("no bound ADB serial configured") {
            return rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                format!("ADB_NOT_BOUND: {message}"),
                Some(serde_json::json!({
                    "kind": "adb",
                    "code": "ADB_NOT_BOUND",
                    "hint": "No ADB serial is bound to this DUT. Ask the operator via notify_user to bind an ADB serial, or fall back to serial_exec.",
                })),
            );
        }
        if message.starts_with("bound ADB device ") && message.contains("is not connected") {
            let host_has_unbound = message.contains("host has unbound ADB device");
            let hint = if host_has_unbound {
                "The bound ADB serial is not connected, while unbound ADB device(s) exist on the host (possible serial mismatch or cable swap). Do not retry-loop adb_exec; notify the operator via notify_user to verify or rebind the DUT ADB serial, and fall back to serial_exec."
            } else {
                "The bound ADB device is not connected (powered off, USB disconnected, or in Loader/MaskROM mode). Do not retry-loop adb_exec; check serial_read / flash_list or notify the operator, and fall back to serial_exec."
            };
            return rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                format!("ADB_DEVICE_OFFLINE: {message}"),
                Some(serde_json::json!({
                    "kind": "adb",
                    "code": "ADB_DEVICE_OFFLINE",
                    "boundSerial": bound_serial,
                    "hostHasUnboundAdbDevices": host_has_unbound,
                    "hint": hint,
                })),
            );
        }
        if message.starts_with("bound ADB device ") && message.contains("is not ready") {
            return rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                format!("ADB_DEVICE_NOT_READY: {message}"),
                Some(serde_json::json!({
                    "kind": "adb",
                    "code": "ADB_DEVICE_NOT_READY",
                    "boundSerial": bound_serial,
                    "hint": "The bound ADB device is attached but not in 'device' or 'recovery' state (for example unauthorized or offline). Notify the operator or fall back to serial_exec.",
                })),
            );
        }
        state_err(message)
    }

    /// The local administrator context has full grants.
    /// Authenticated credentials require the requested DUT grant. Record denials in the audit log.
    fn authorize(
        &self,
        principal: &Principal,
        dut_id: &str,
        action: DutAction,
    ) -> Result<(), rmcp::ErrorData> {
        if !self.listener_in_scope_for_dut(dut_id) || !self.listener_scope_allows_action(action) {
            return Err(unauthorized_error(dut_id, action.as_str()));
        }
        let Some(access) = &self.access else {
            return Ok(());
        };
        if matches!(principal, Principal::LocalAdmin) {
            return Ok(());
        }
        if access.auth.authorize(principal, dut_id, action).is_ok() {
            return Ok(());
        }
        access.audit.record(
            "grant.deny",
            principal.audit_identity().map(|(n, _)| n),
            principal.audit_identity().map(|(_, c)| c),
            Some(dut_id),
            duthub_core::audit::AuditOutcome::Denied,
            Some(&format!("{} not granted", action.as_str())),
        );
        Err(unauthorized_error(dut_id, action.as_str()))
    }

    fn has_domain_grant(&self, principal: &Principal, domain_id: &str, action: DutAction) -> bool {
        let write = action != DutAction::Read;
        if !self.listener_in_scope_for_domain(domain_id, write)
            || !self.listener_scope_allows_action(action)
        {
            return false;
        }
        let Some(access) = &self.access else {
            return true;
        };
        if matches!(principal, Principal::LocalAdmin) {
            return true;
        }
        access
            .auth
            .authorize_domain(principal, domain_id, action)
            .is_ok()
    }

    fn authorize_domain(
        &self,
        principal: &Principal,
        domain_id: &str,
        action: DutAction,
    ) -> Result<(), rmcp::ErrorData> {
        if self.has_domain_grant(principal, domain_id, action) {
            return Ok(());
        }
        let subject = format!("domain:{domain_id}");
        if let Some(access) = &self.access {
            access.audit.record(
                "grant.deny",
                principal.audit_identity().map(|(a, _)| a),
                principal.audit_identity().map(|(_, c)| c),
                Some(&subject),
                duthub_core::audit::AuditOutcome::Denied,
                Some(&format!("{} not granted", action.as_str())),
            );
        }
        Err(unauthorized_error(&subject, action.as_str()))
    }

    fn has_grant(&self, principal: &Principal, dut_id: &str, action: DutAction) -> bool {
        if !self.listener_in_scope_for_dut(dut_id) || !self.listener_scope_allows_action(action) {
            return false;
        }
        self.access
            .as_ref()
            .is_none_or(|access| access.auth.authorize(principal, dut_id, action).is_ok())
    }

    /// Verify the read grant for the selected DUT.
    fn authorize_read(&self, principal: &Principal, dut_id: &str) -> Result<(), rmcp::ErrorData> {
        if dut_id.trim().is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                "dutId 不能为空",
                Some(serde_json::json!({ "code": "DUT_ID_REQUIRED" })),
            ));
        }
        self.authorize(principal, dut_id, DutAction::Read)
    }

    /// Capture authorization for `media_streams` with an `op`: taking a frame or
    /// recording spawns capture work, writes into the DUT folder and consumes
    /// quota, so `Read` alone must not unlock it. The query branch keeps using
    /// [`Self::authorize_read`]; the listener-bound cross-DUT check comes for
    /// free from [`Self::authorize`].
    fn authorize_capture(
        &self,
        principal: &Principal,
        dut_id: &str,
    ) -> Result<(), rmcp::ErrorData> {
        if dut_id.trim().is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                "dutId 不能为空",
                Some(serde_json::json!({ "code": "DUT_ID_REQUIRED" })),
            ));
        }
        self.authorize(principal, dut_id, DutAction::Capture)
    }

    /// The original `media_streams` response (no `op`). Kept as its own method
    /// so the status query keeps producing exactly today's shape.
    fn media_streams_status(
        &self,
        principal: &Principal,
        dut_id: &str,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(principal, dut_id)?;
        let streams = self.state.media_streams(dut_id);
        let captures = self
            .state
            .dut_info(dut_id)
            .map_or_default(|info| info.captures);
        let status = if streams.is_empty() {
            match self.state.has_media_binding(dut_id) {
                Some(true) => "bound_not_started",
                Some(false) => "not_bound",
                None => {
                    let mut body = serde_json::json!({ "streams": streams });
                    if !captures.is_empty() {
                        body["captures"] = serde_json::json!(captures);
                    }
                    return Ok(Json(body));
                }
            }
        } else {
            "streaming"
        };
        let mut body = serde_json::json!({ "streams": streams, "status": status });
        if !captures.is_empty() {
            body["captures"] = serde_json::json!(captures);
        }
        Ok(Json(body))
    }

    /// Authorize DUT-scoped log and artifact reads.
    ///
    /// Both generic and DUT-bound listeners enforce per-DUT `DutAction::Read`
    /// grants so credentials only access logs and files of DUTs they were
    /// explicitly authorized to read.
    fn authorize_scoped_read(
        &self,
        principal: &Principal,
        dut_id: &str,
    ) -> Result<(), rmcp::ErrorData> {
        self.authorize(principal, dut_id, DutAction::Read)
    }

    /// Return the default DUT for a single-DUT dedicated endpoint.
    fn scoped_dut<'a>(&'a self, requested: Option<&'a str>) -> Option<&'a str> {
        requested.or_else(|| self.listener_scope.as_dut_id())
    }

    /// Ask the host to raise the folder-ownership decision for an ownership
    /// conflict. Any other folder error leaves nothing to raise.
    fn raise_dut_dir_decision(&self, error: &std::io::Error, dut_id: &str) {
        let Some(conflict) = error.get_ref().and_then(|inner| {
            inner.downcast_ref::<duthub_core::dut_artifacts::DirOwnedByAnother>()
        }) else {
            return;
        };
        self.state
            .report_dut_dir_orphan(dut_id, &conflict.directory, &conflict.owner);
    }

    /// Map a failed DUT-folder access onto a coded error. An ownership conflict
    /// names the folder and its recorded owner, and asks the host to raise the
    /// operator decision, so a folder left by a removed DUT is resolved by a
    /// person instead of being retried by the Agent.
    fn dut_dir_error(&self, error: &std::io::Error, dut_id: &str) -> rmcp::ErrorData {
        let Some(conflict) = error.get_ref().and_then(|inner| {
            inner.downcast_ref::<duthub_core::dut_artifacts::DirOwnedByAnother>()
        }) else {
            return state_err(&error.to_string());
        };
        let human_notified =
            self.state
                .report_dut_dir_orphan(dut_id, &conflict.directory, &conflict.owner);
        rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            format!("{DUT_DIR_OWNED_BY_ANOTHER}: {conflict}"),
            Some(serde_json::json!({
                "kind": "dut_dir",
                "code": DUT_DIR_OWNED_BY_ANOTHER,
                "dutId": dut_id,
                "directory": &conflict.directory,
                "ownerDutId": &conflict.owner,
                "humanNotified": human_notified,
                "suggestedAction": "Do not retry. Ask the operator to decide the folder ownership in the desktop alert, or to rename the DUT that owns the folder.",
            })),
        )
    }

    /// Listing tools require read access for at least one DUT or domain.
    fn authorize_any_read(&self, principal: &Principal) -> Result<(), rmcp::ErrorData> {
        if let EndpointScope::Dut { dut_id: bound } = &self.listener_scope {
            return self.authorize(principal, bound, DutAction::Read);
        }
        let Some(access) = &self.access else {
            return Ok(());
        };
        if matches!(principal, Principal::LocalAdmin) {
            return Ok(());
        }
        let Principal::Agent { credential_id, .. } = principal else {
            return Ok(());
        };
        if access.auth.has_any_read(principal) {
            Ok(())
        } else {
            access.audit.record(
                "grant.deny",
                principal.audit_identity().map(|(n, _)| n),
                Some(credential_id.as_str()),
                None,
                duthub_core::audit::AuditOutcome::Denied,
                Some("no read grant"),
            );
            Err(unauthorized_error("*", "read"))
        }
    }

    /// Acquisition requires at least one write grant for the DUT.
    fn authorize_any_write(
        &self,
        principal: &Principal,
        dut_id: &str,
    ) -> Result<(), rmcp::ErrorData> {
        const ANY_WRITE: &str = "any-write";
        if !self.listener_in_scope_for_dut(dut_id) {
            return Err(unauthorized_error(dut_id, ANY_WRITE));
        }
        let write_actions = [
            DutAction::SerialWrite,
            DutAction::Adb,
            DutAction::Relay,
            DutAction::Power,
            DutAction::Reset,
            DutAction::Flash,
            DutAction::Probe,
            DutAction::Hid,
        ];
        if !write_actions
            .iter()
            .copied()
            .any(|action| self.listener_scope_allows_action(action))
        {
            return Err(unauthorized_error(dut_id, ANY_WRITE));
        }
        let Some(access) = &self.access else {
            return Ok(());
        };
        if matches!(principal, Principal::LocalAdmin) {
            return Ok(());
        }
        for action in write_actions {
            if access.auth.authorize(principal, dut_id, action).is_ok() {
                return Ok(());
            }
        }
        access.audit.record(
            "grant.deny",
            principal.audit_identity().map(|(n, _)| n),
            principal.audit_identity().map(|(_, c)| c),
            Some(dut_id),
            duthub_core::audit::AuditOutcome::Denied,
            Some("acquire requires any write grant"),
        );
        Err(unauthorized_error(dut_id, ANY_WRITE))
    }

    /// Check the credential's lease ownership and generation to build the write context.
    /// The actor rechecks it when queuing and executing the write.
    /// With authentication enabled, clients must acquire a lease first.
    /// Unauthenticated compatibility paths may omit the lease.
    /// A supplied lease is still validated and GUI takeover remains effective.
    fn lease_identity(
        &self,
        principal: &Principal,
        dut_id: &str,
        lease_id: Option<&str>,
    ) -> Result<WriteIdentity, rmcp::ErrorData> {
        let Some(access) = &self.access else {
            return Ok(WriteIdentity::agent(None, None));
        };
        let credential_id = match principal {
            Principal::Agent { credential_id, .. } => credential_id.clone(),
            Principal::LocalAdmin => "local-admin".to_string(),
        };
        match lease_id {
            Some(lease_id) => {
                let generation = access
                    .lease
                    .validate_agent_lease(dut_id, lease_id, &credential_id)
                    .map_err(|err| {
                        access.audit.record(
                            "write.deny",
                            principal.audit_identity().map(|(n, _)| n),
                            Some(credential_id.as_str()),
                            Some(dut_id),
                            duthub_core::audit::AuditOutcome::Denied,
                            Some(&format!("lease 复核拒绝：{}", err.message())),
                        );
                        lease_error(&err)
                    })?;
                Ok(WriteIdentity::agent(
                    Some(lease_id.to_string()),
                    Some(generation),
                ))
            }
            None if access.auth.enabled() => {
                Err(lease_error(&duthub_core::lease::LeaseError::LeaseRequired))
            }
            None => Ok(WriteIdentity::agent(None, None)),
        }
    }

    /// Verify that an Agent owns the lease before renewal or release.
    fn ensure_holder_owned(
        &self,
        principal: &Principal,
        dut_id: &str,
        lease_id: &str,
    ) -> Result<(), rmcp::ErrorData> {
        let Some(access) = &self.access else {
            return Ok(());
        };
        let credential_id = match principal {
            Principal::Agent { credential_id, .. } => Some(credential_id.as_str()),
            Principal::LocalAdmin if self.direct_stdio => Some("local-admin"),
            Principal::LocalAdmin => None,
        };
        if let Some(credential_id) = credential_id {
            access
                .lease
                .validate_agent_lease(dut_id, lease_id, credential_id)
                .map_err(|err| lease_error(&err))?;
        }
        Ok(())
    }

    /// Derive a unified machine-readable DUT state and deterministic next-action hint
    /// for Agent preflight routing (`ready`, `busy_gui`, `busy_agent`, `flashing`,
    /// `manual_takeover`, `disconnected`).
    fn derive_dut_state(
        &self,
        source: &str,
        control: Option<&crate::state::ControlStatusDto>,
    ) -> (&'static str, String) {
        if self
            .access
            .as_ref()
            .is_some_and(|access| access.lease.manual_control())
        {
            return (
                "manual_takeover",
                "Manual takeover is active in duthub. Read-only inspection still works; wait for the human operator to disable Manual Takeover before writing or controlling hardware.".into(),
            );
        }
        if let Some(ctrl) = control
            && ctrl.state == "protected"
        {
            let op = ctrl
                .protected_op
                .as_deref()
                .unwrap_or("protected operation");
            return (
                "flashing",
                format!(
                    "DUT is in protected state ({op}). Avoid control writes; monitor via serial_read or dut_status until it returns to ready."
                ),
            );
        }
        if source == "idle" {
            return (
                "disconnected",
                "Serial session is not open. Read saved logs via log_segments or call notify_user to ask the operator to open the serial port.".into(),
            );
        }
        if let Some(ctrl) = control
            && ctrl.state == "held"
        {
            let holder = ctrl.holder.as_deref().unwrap_or("unknown");
            if holder.eq_ignore_ascii_case("gui") || holder.contains("GUI") {
                if ctrl.temporary {
                    return (
                        "busy_gui",
                        "A temporary desktop hardware control action is in progress and will release automatically; pass waitMs to queue.".into(),
                    );
                }
                return (
                    "busy_gui",
                    "Desktop GUI operator explicitly holds control. Do not retry-loop writes; call notify_user to ask the operator to release control in duthub.".into(),
                );
            }
            let session = ctrl
                .session_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(holder);
            let occupied = ctrl.occupied_secs.unwrap_or(0);
            return (
                "busy_agent",
                format!(
                    "Held by Agent session '{session}' (occupied {occupied}s, queue={}). Use waitMs to queue politely or notify_user if stuck.",
                    ctrl.queue_len
                ),
            );
        }
        (
            "ready",
            "DUT is ready for serial_read, serial_exec, adb_exec, and dut_control.".into(),
        )
    }

    /// Return the clean rendered terminal screen text for a DUT, preferring the live
    /// VT100 emulator snapshot and falling back to ANSI-stripped recent serial output.
    fn render_dut_screen(&self, dut_id: &str, max_tail_lines: Option<usize>) -> Option<String> {
        let raw = if let Some(screen) = self.state.serial_screen(dut_id) {
            screen
        } else {
            let result = self.state.serial_read(dut_id, 0, usize::MAX)?;
            let start = result.lines.len().saturating_sub(150);
            let mut stripper = crate::keys::AnsiStreamStripper::new();
            for line in &result.lines[..start] {
                if !line.is_tx {
                    stripper.feed_discard(&line.text);
                }
            }
            let mut cleaned = String::new();
            for line in &result.lines[start..] {
                if line.is_tx {
                    cleaned.push_str(&line.text);
                } else {
                    cleaned.push_str(&stripper.push(&line.text));
                }
            }
            crate::keys::collapse_cr_overwrites(&cleaned)
        };
        Some(match max_tail_lines {
            Some(max_lines) => tail_text_lines(&raw, max_lines),
            None => raw,
        })
    }

    /// Build a human-intervention desktop notice when an Agent fails to obtain
    /// DUT usage rights (lease busy, manual takeover, protected op, inspection,
    /// or missing action grant), and enrich the MCP error data with the exact
    /// holder, reason, wait duration, and notification outcome.
    fn attach_blocked_notice(
        &self,
        mut err: rmcp::ErrorData,
        principal: &Principal,
        dut_id: &str,
        action_label: &str,
        waited_ms: u64,
        notify_on_blocked: Option<bool>,
    ) -> rmcp::ErrorData {
        let requester = match principal {
            Principal::Agent { agent_name, .. } => agent_name.as_str(),
            Principal::LocalAdmin => "local-admin",
        };
        let credential_id = match principal {
            Principal::Agent { credential_id, .. } => Some(credential_id.clone()),
            Principal::LocalAdmin => None,
        };
        let dut_label = self
            .state
            .dut_info(dut_id)
            .map_or_else(|| dut_id.to_owned(), |info| info.name);

        let code = err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("ACCESS_BLOCKED")
            .to_owned();

        let status = self.access.as_ref().map(|a| a.lease.status(dut_id));
        let manual = self
            .access
            .as_ref()
            .is_some_and(|a| a.lease.manual_control());

        let self_recoverable_code = matches!(
            code.as_str(),
            "LEASE_UNKNOWN"
                | "LEASE_EXPIRED"
                | "LEASE_REQUIRED"
                | "NOT_HOLDER"
                | "STALE_GENERATION"
                | "QUEUED_AHEAD"
        );
        let (requires_human, notice_kind) = match (code.as_str(), manual, status.as_ref()) {
            ("UNAUTHORIZED", _, _) => (
                true,
                crate::i18n::BlockedNoticeKind::Unauthorized {
                    requester,
                    action: action_label,
                    dut: &dut_label,
                },
            ),
            (_, true, _) => (
                true,
                crate::i18n::BlockedNoticeKind::ManualTakeover {
                    requester,
                    action: action_label,
                    dut: &dut_label,
                },
            ),
            // Normal protected operations (such as active firmware flashing) do not need
            // a human-intervention popup — return clear status so the Agent waits or
            // uploads a different image concurrently.
            (_, false, Some(st)) if st.phase == duthub_core::lease::LeasePhase::Protected => (
                false,
                crate::i18n::BlockedNoticeKind::Protected {
                    requester,
                    action: action_label,
                    dut: &dut_label,
                    op: st.protected_op.as_deref().unwrap_or("critical operation"),
                },
            ),
            // Agent-recoverable lease errors (stale/expired/missing leaseId) do not warrant
            // interrupting the desktop operator; the Agent can simply call `acquire_lease`.
            _ if self_recoverable_code => (
                false,
                crate::i18n::BlockedNoticeKind::Generic {
                    requester,
                    action: action_label,
                    dut: &dut_label,
                    error_msg: &err.message,
                },
            ),
            (_, false, Some(st)) if st.phase == duthub_core::lease::LeasePhase::Held => {
                let holder = st.holder.as_deref().unwrap_or("another holder");
                if st.temporary {
                    (
                        false,
                        crate::i18n::BlockedNoticeKind::Generic {
                            requester,
                            action: action_label,
                            dut: &dut_label,
                            error_msg: &err.message,
                        },
                    )
                } else if holder.starts_with("GUI") {
                    (
                        true,
                        crate::i18n::BlockedNoticeKind::GuiHeld {
                            requester,
                            action: action_label,
                            dut: &dut_label,
                        },
                    )
                } else {
                    (
                        true,
                        crate::i18n::BlockedNoticeKind::MultiAgent {
                            requester,
                            action: action_label,
                            dut: &dut_label,
                            holder,
                            waited_ms,
                            queue_len: st.queue_len,
                        },
                    )
                }
            }
            _ => (
                false,
                crate::i18n::BlockedNoticeKind::Generic {
                    requester,
                    action: action_label,
                    dut: &dut_label,
                    error_msg: &err.message,
                },
            ),
        };
        let (title, reason, suggested_action) = self.state.blocked_notice_texts(notice_kind);

        let should_notify = requires_human && notify_on_blocked.unwrap_or(true);
        let notify_outcome = if should_notify && let Some(notifier) = &self.notifier {
            let req = NotifyRequest {
                dut_id: Some(dut_id.to_owned()),
                title: Some(sanitize_notify_text(title, TITLE_MAX_CHARS)),
                message: sanitize_notify_text(&reason, MESSAGE_MAX_CHARS),
                level: NotifyLevel::Warning,
                credential_id,
            };
            Some(notifier.notify(&req))
        } else {
            None
        };

        let mut data = match err.data.take() {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        data.insert("dutId".into(), serde_json::json!(dut_id));
        data.insert("action".into(), serde_json::json!(action_label));
        data.insert("requester".into(), serde_json::json!(requester));
        data.insert("waitedMs".into(), serde_json::json!(waited_ms));
        data.insert("reason".into(), serde_json::json!(reason));
        data.insert(
            "suggestedAction".into(),
            serde_json::json!(suggested_action),
        );
        if let Some(st) = status {
            if let Some(holder) = st.holder {
                data.insert("holder".into(), serde_json::json!(holder));
            }
            if let Some(session_name) = st.session_name {
                data.insert("sessionName".into(), serde_json::json!(session_name));
            }
            if let Some(acquired_at) = st.acquired_at_unix_ms {
                data.insert("acquiredAtUnixMs".into(), serde_json::json!(acquired_at));
            }
            if let Some(occupied_secs) = st.occupied_secs {
                data.insert("occupiedSecs".into(), serde_json::json!(occupied_secs));
            }
            if let Some(remaining_secs) = st.remaining_secs {
                data.insert("remainingSecs".into(), serde_json::json!(remaining_secs));
            }
            if st.temporary {
                data.insert("temporary".into(), serde_json::json!(true));
            }
            data.insert("queueLen".into(), serde_json::json!(st.queue_len));
            if let Some(op) = st.protected_op {
                data.insert("protectedOp".into(), serde_json::json!(op));
            }
        }
        data.insert("manualControl".into(), serde_json::json!(manual));
        data.insert(
            "humanNotified".into(),
            serde_json::json!(matches!(notify_outcome, Some(NotifyOutcome::Queued))),
        );
        if let Some(outcome) = notify_outcome {
            data.insert("notifyOutcome".into(), serde_json::json!(outcome.as_str()));
        }
        err.data = Some(serde_json::Value::Object(data));
        err
    }

    /// Acquire or validate an exclusive DUT control lease for a write/control/ADB
    /// operation, supporting fair FIFO queuing across concurrent Agents and
    /// automatic human-intervention alerts when access is blocked.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper aggregating lease options from MCP tool arguments"
    )]
    async fn acquire_or_use_lease(
        &self,
        principal: &Principal,
        dut_id: &str,
        action_label: &str,
        explicit_lease_id: Option<&str>,
        session_name: Option<&str>,
        wait_ms: Option<u64>,
        notify_on_blocked: Option<bool>,
    ) -> Result<(WriteIdentity, Option<ScopedLeaseGuard>, u64), rmcp::ErrorData> {
        let Some(access) = &self.access else {
            return Ok((WriteIdentity::agent(None, None), None, 0));
        };
        if let Some(lease_id) = explicit_lease_id.map(str::trim).filter(|s| !s.is_empty()) {
            let identity = self
                .lease_identity(principal, dut_id, Some(lease_id))
                .map_err(|err| {
                    self.attach_blocked_notice(
                        err,
                        principal,
                        dut_id,
                        action_label,
                        0,
                        notify_on_blocked,
                    )
                })?;
            return Ok((identity, None, 0));
        }

        let holder = holder_for(principal);
        let registered_session = if let Some(raw) = session_name {
            duthub_core::lease::validate_session_name(raw).map_err(|msg| {
                rmcp::ErrorData::invalid_params(
                    msg,
                    Some(serde_json::json!({ "code": "INVALID_SESSION_NAME" })),
                )
            })?
        } else {
            let requester = match principal {
                Principal::Agent { agent_name, .. } => agent_name.as_str(),
                Principal::LocalAdmin => "local-admin",
            };
            format!("{requester}/{action_label}")
        };
        let status = access.lease.status(dut_id);
        let persistent_gui_held = status.phase == duthub_core::lease::LeasePhase::Held
            && !status.temporary
            && status
                .holder
                .as_deref()
                .is_some_and(|h| h.starts_with("GUI"));
        let blocked_for_human = access.lease.manual_control()
            || status.phase == duthub_core::lease::LeasePhase::Protected
            || persistent_gui_held;

        let effective_wait_ms = if blocked_for_human {
            0
        } else {
            wait_ms
                .unwrap_or(DEFAULT_SCOPED_LEASE_WAIT_MS)
                .min(MAX_SCOPED_LEASE_WAIT_MS)
        };

        let started = Instant::now();
        let grant_result = if effective_wait_ms == 0 {
            self.state
                .dut_acquire_control_with_session(dut_id, holder, &registered_session, 0)
        } else {
            let Ok(permit) = self.lease_waits.clone().try_acquire_owned() else {
                let err = rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "LeaseRequired/DUT_BUSY: lease wait queue is full; retry later",
                    Some(serde_json::json!({ "kind": "lease", "code": "DUT_BUSY" })),
                );
                return Err(self.attach_blocked_notice(
                    err,
                    principal,
                    dut_id,
                    action_label,
                    0,
                    notify_on_blocked,
                ));
            };
            let state = self.state.clone();
            let dut = dut_id.to_owned();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                state.dut_acquire_control_with_session(
                    &dut,
                    holder,
                    &registered_session,
                    effective_wait_ms,
                )
            })
            .await
            .map_err(|_| state_err("Lease wait worker failed"))?
        };
        let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let grant = grant_result.map_err(|msg| {
            self.attach_blocked_notice(
                state_err(&msg),
                principal,
                dut_id,
                action_label,
                waited_ms,
                notify_on_blocked,
            )
        })?;

        let identity = WriteIdentity::agent(Some(grant.lease_id.clone()), Some(grant.generation));
        if let Principal::Agent { credential_id, .. } = principal
            && let Err(err) =
                access
                    .lease
                    .validate_agent_lease(dut_id, &grant.lease_id, credential_id)
        {
            let _ = self.state.dut_release_control(dut_id, &grant.lease_id);
            return Err(self.attach_blocked_notice(
                lease_error(&err),
                principal,
                dut_id,
                action_label,
                waited_ms,
                notify_on_blocked,
            ));
        }
        let guard = ScopedLeaseGuard {
            state: self.state.clone(),
            dut_id: dut_id.to_owned(),
            lease_id: grant.lease_id,
        };
        Ok((identity, Some(guard), waited_ms))
    }
}

struct ScopedLeaseGuard {
    state: Arc<dyn McpState>,
    dut_id: String,
    lease_id: String,
}

impl Drop for ScopedLeaseGuard {
    fn drop(&mut self) {
        let _ = self.state.dut_release_control(&self.dut_id, &self.lease_id);
    }
}

#[tool_router]
impl McpServerCore {
    #[tool(
        description = "查询视频流状态，或带 op 执行截屏/录屏（参数均 camelCase）。示例：① 查状态 {\"dutId\":\"<id>\"}；② 截屏 {\"dutId\":\"<id>\",\"op\":{\"kind\":\"snapshot\"}}（返回 fileId 与 resourceUri，可直接 resources/read 读 PNG）；③ 录屏 {\"dutId\":\"<id>\",\"op\":{\"kind\":\"recordStart\"}} → 停止 {\"dutId\":\"<id>\",\"op\":{\"kind\":\"recordStop\",\"recordingId\":1}}。op 需该 DUT 的 capture 授权。",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn media_streams(
        &self,
        Parameters(args): Parameters<MediaStreamsArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let Some(op) = args.op else {
            return self.media_streams_status(&principal.0, &args.dut_id);
        };
        // Only the op branch needs Capture; the query above still needs Read.
        // Route the denial through the shared blocked-notice path so a refused
        // op explains itself and reaches the operator like every other tool.
        self.authorize_capture(&principal.0, &args.dut_id)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    "media_streams(op)",
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let dut_id = args.dut_id;
        let (request_op, source, timeout) = match op {
            MediaOpArgs::Snapshot { source, note } => (
                MediaOp::Snapshot {
                    note: sanitize_media_note(note),
                },
                source,
                MEDIA_SNAPSHOT_TIMEOUT,
            ),
            MediaOpArgs::RecordStart { source, note } => (
                MediaOp::RecordStart {
                    note: sanitize_media_note(note),
                },
                source,
                MEDIA_RECORD_START_TIMEOUT,
            ),
            MediaOpArgs::RecordStop { recording_id } => (
                MediaOp::RecordStop { recording_id },
                None,
                MEDIA_RECORD_STOP_TIMEOUT,
            ),
        };
        // The desktop drains this queue on its own 50ms tick and answers via the
        // oneshot. Never block a runtime worker (the HTTP listener has two):
        // awaiting the receiver under `timeout` is the only waiting allowed.
        let Some(receiver) = self.state.media_op(dut_id.clone(), source, request_op) else {
            return Err(media_op_error(
                "MEDIA_CAPTURE_UNAVAILABLE",
                "当前状态源没有采集能力（桌面端未运行）",
            ));
        };
        let reply = match tokio::time::timeout(timeout, receiver).await {
            Err(_) => {
                return Err(media_op_error(
                    "MEDIA_OP_TIMEOUT",
                    "请求超时，桌面端未在规定时间内应答",
                ));
            }
            // The workbench is gone: the reply sender was dropped.
            Ok(Err(_)) => {
                return Err(media_op_error(
                    "MEDIA_OP_DROPPED",
                    "请求未被桌面端处理（工作台已退出或未取走请求）",
                ));
            }
            Ok(Ok(reply)) => reply,
        };
        match reply {
            MediaOpReply::Artifact(artifact) => Ok(Json(serde_json::json!({
                "artifact": media_artifact_json(&dut_id, artifact),
            }))),
            MediaOpReply::Recording(recording) => Ok(Json(serde_json::json!({
                "recording": media_recording_json(recording),
            }))),
            MediaOpReply::Err(error) => Err(media_op_error(error.code, &error.message)),
        }
    }

    #[tool(
        description = "列出当前凭据有权读取的 DUT、机读状态（dutState + nextActionHint）、串口摘要、已配置的继电器控制能力及当前串口占用信息（只读，不含凭据）",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_list(
        &self,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let duts: Vec<serde_json::Value> = self
            .state
            .list_duts()
            .into_iter()
            .filter(|dut| {
                self.listener_in_scope_for_dut(&dut.dut_id)
                    && self.access.as_ref().is_none_or(|access| {
                        access
                            .auth
                            .authorize(&principal.0, &dut.dut_id, DutAction::Read)
                            .is_ok()
                    })
            })
            .map(|d| {
                let mut value = serde_json::to_value(&d).unwrap_or(serde_json::Value::Null);
                if let Some(info) = self.state.dut_info(&d.dut_id) {
                    if let Some(relay) = info.relay {
                        value["relayCapabilities"] = serde_json::json!(relay.capabilities);
                        value["relayChannels"] = serde_json::json!(relay.channels);
                        if !relay.keys.is_empty() {
                            value["relayKeys"] = serde_json::json!(relay.keys);
                        }
                    }
                    if !info.captures.is_empty() {
                        value["captures"] = serde_json::json!(info.captures);
                    }
                }
                let control_status = self.state.dut_control_status(&d.dut_id).ok();
                let (dut_state, next_action_hint) =
                    self.derive_dut_state(&d.source, control_status.as_ref());
                value["dutState"] = serde_json::json!(dut_state);
                value["nextActionHint"] = serde_json::json!(next_action_hint);
                if let Some(control_status) = control_status {
                    value["controlStatus"] =
                        serde_json::to_value(control_status).unwrap_or(serde_json::Value::Null);
                }
                value
            })
            .collect();
        Ok(Json(serde_json::json!({ "duts": duts })))
    }

    #[tool(
        description = "获取单个 DUT 的完整只读状态：返回机读 dutState 与 nextActionHint、串口与会话、已配置继电器板卡与功能通道/自定义按键（power/reset/powerKey/download/keys）、采集设备（captures）、实时通道状态、客观能力/硬件事实（capabilities/hardware/flashPresets）、控制租约与心跳状态。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn dut_status(
        &self,
        Parameters(args): Parameters<DutInfoArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let Some(info) = self.state.dut_info(&args.dut_id) else {
            return Err(rmcp::ErrorData::invalid_params(
                format!("DUT 未找到: {}（会话未打开）", args.dut_id),
                None,
            ));
        };
        let session_id = (info.source != "idle").then(|| format!("sess-{}", info.dut_id));
        let has_reset = info
            .relay
            .as_ref()
            .is_some_and(|relay| relay.channels.reset.is_some());
        let has_power = info
            .relay
            .as_ref()
            .is_some_and(|relay| relay.channels.power.is_some() || relay.power_outlet.is_some());
        let has_power_key = info
            .relay
            .as_ref()
            .is_some_and(|relay| relay.channels.power_key.is_some());
        let has_download = info
            .relay
            .as_ref()
            .is_some_and(|relay| relay.channels.download.is_some());
        let has_adb = info
            .adb_serial
            .as_deref()
            .is_some_and(|serial| !serial.trim().is_empty());
        let can_trigger_reboot = has_reset || has_power;
        let can_enter_download = has_download && can_trigger_reboot;
        let channel_states = if info.relay.is_some() {
            let state = self.state.clone();
            let dut_id = args.dut_id.clone();
            let probe = tokio::time::timeout(
                Duration::from_millis(1_500),
                tokio::task::spawn_blocking(move || state.relay_status(&dut_id)),
            )
            .await;
            probe
                .ok()
                .and_then(std::result::Result::ok)
                .and_then(std::result::Result::ok)
                .map(|channels| {
                    channels
                        .into_iter()
                        .map(|(channel, on)| serde_json::json!({ "channel": channel, "on": on }))
                        .collect::<Vec<_>>()
                })
        } else {
            None
        };
        let control_dto = self.state.dut_control_status(&args.dut_id).ok();
        let (dut_state, next_action_hint) =
            self.derive_dut_state(&info.source, control_dto.as_ref());
        let control = control_dto
            .as_ref()
            .and_then(|status| serde_json::to_value(status).ok());
        let heartbeat = self
            .state
            .heartbeat_get(&args.dut_id)
            .ok()
            .and_then(|hb| serde_json::to_value(hb).ok());
        let can_action =
            |action: DutAction| -> bool { self.has_grant(&principal.0, &args.dut_id, action) };
        let can_flash = can_action(DutAction::Flash);
        let grants = serde_json::json!({
            "read": can_action(DutAction::Read),
            "serialWrite": can_action(DutAction::SerialWrite),
            "adb": can_action(DutAction::Adb),
            "relay": can_action(DutAction::Relay),
            "power": can_action(DutAction::Power),
            "reset": can_action(DutAction::Reset),
            "flash": can_flash,
            "capture": can_action(DutAction::Capture),
            "upload": can_flash,
        });
        let capabilities = serde_json::json!({
            "read": can_action(DutAction::Read),
            "serialWrite": can_action(DutAction::SerialWrite),
            "adb": can_action(DutAction::Adb) && has_adb,
            "relay": can_action(DutAction::Relay) && info.relay.is_some(),
            "power": can_action(DutAction::Power) && has_power,
            "powerKey": can_action(DutAction::Power) && has_power_key,
            "reset": can_action(DutAction::Reset) && has_reset,
            "enterDownload": can_action(DutAction::Relay) && can_enter_download,
            "flash": can_flash,
            "capture": can_action(DutAction::Capture),
            "upload": can_flash,
        });
        let flash_presets = self.state.flash_presets();
        let base_url = self.listener_endpoint.map_or_else(
            || "http://127.0.0.1:8797".into(),
            |ep| format!("http://{ep}"),
        );
        let dut_id_ref = &args.dut_id;
        let transfer = serde_json::json!({
            "protocols": ["http-put-stream", "tus-1.0.0"],
            "putUrlTemplate": format!("{base_url}/dut/{dut_id_ref}/image/<filename>"),
            "tusEndpoint": format!("{base_url}/dut/{dut_id_ref}/transfer"),
            "downloadUrlTemplate": format!("{base_url}/dut/{dut_id_ref}/files/<fileId>"),
            "allowedExtensions": [".img", ".bin", ".iso"],
            "maxBytes": crate::http_transfer::MAX_IMAGE_UPLOAD_BYTES,
            "canUpload": can_flash,
            "canDownload": can_action(DutAction::Read),
            "concurrentWithFlash": true,
            "clients": ["curl", "ztus"],
        });
        let logs_export = serde_json::json!({
            "tool": "log_export",
            "downloadUrl": format!("{base_url}/dut/{dut_id_ref}/logs/export"),
            "gzipDownloadUrl": format!("{base_url}/dut/{dut_id_ref}/logs/export?format=gzip"),
        });
        let active_flash_file = control_dto.as_ref().and_then(|c| c.protected_file.clone());
        let mut payload = serde_json::to_value(&info).unwrap_or(serde_json::Value::Null);
        self.attach_dut_status_serial_telemetry(&mut payload, &args.dut_id, info.serial.baud);
        payload["dutState"] = serde_json::json!(dut_state);
        payload["nextActionHint"] = serde_json::json!(next_action_hint);
        payload["session_id"] = serde_json::json!(session_id);
        payload["session_open"] = serde_json::json!(session_id.is_some());
        payload["sessionEpoch"] = serde_json::json!(self.state.session_epoch(&args.dut_id));
        if let Some(active_file) = active_flash_file {
            payload["activeFlashFile"] = serde_json::json!(active_file);
        }
        payload["capabilities"] = capabilities;
        payload["grants"] = grants;
        payload["hardware"] = serde_json::json!({
            "hasRelay": info.relay.is_some(),
            "hasPowerChannel": has_power,
            "hasPowerKeyChannel": has_power_key,
            "hasResetChannel": has_reset,
            "hasDownloadChannel": has_download,
            "adbBound": has_adb,
            "boundAdbSerial": info.adb_serial,
        });
        payload["flashPresets"] = serde_json::json!(flash_presets);
        payload["transfer"] = transfer;
        payload["logsExport"] = logs_export;
        payload["relayChannelStates"] =
            channel_states.map_or(serde_json::Value::Null, serde_json::Value::Array);
        payload["control"] = control.unwrap_or(serde_json::Value::Null);
        payload["heartbeat"] = heartbeat.unwrap_or(serde_json::Value::Null);
        Ok(Json(payload))
    }

    #[tool(
        description = "读取 DUT 实时串口数据或干净的 VT100 渲染屏快照。支持游标续读（sinceSeq + limit）、尾部取数（tail=1..=400）、渲染屏模式（mode=\"screen\"）以及只读阻塞等待（waitFor / waitRegex + timeoutMs）。关闭会话的历史请使用 log_segments。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn serial_read(
        &self,
        Parameters(args): Parameters<SerialReadArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        const MAX_WAIT_PATTERN_CHARS: usize = 256;

        self.authorize_read(&principal.0, &args.dut_id)?;
        let mode = match args
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None | Some("stream") => "stream",
            Some("screen") => "screen",
            Some(other) => {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "unsupported serial_read mode '{other}'; expected 'stream' or 'screen'"
                    ),
                    None,
                ));
            }
        };

        let wait_for = args
            .wait_for
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(pat) = wait_for.as_deref()
            && pat.chars().count() > MAX_WAIT_PATTERN_CHARS
        {
            return Err(rmcp::ErrorData::invalid_params(
                format!("waitFor exceeds {MAX_WAIT_PATTERN_CHARS} chars"),
                None,
            ));
        }
        let wait_regex = match args.wait_regex.as_deref().filter(|s| !s.is_empty()) {
            Some(pat) => Some(compile_bounded_regex(pat, "waitRegex")?),
            None => None,
        };

        // Screen-only snapshot mode (no wait pattern).
        if mode == "screen" && wait_for.is_none() && wait_regex.is_none() {
            let Some(probe) = self.state.serial_read(&args.dut_id, 0, 1) else {
                return Err(rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "DUT 会话未打开。已保存的历史请查 log_segments。",
                    Some(serde_json::json!({ "kind": "session", "code": "SESSION_NOT_OPEN" })),
                ));
            };
            let latest_seq = self
                .state
                .serial_read(&args.dut_id, 0, usize::MAX)
                .map_or(probe.last_seq, |r| r.last_seq);
            let screen = self
                .render_dut_screen(&args.dut_id, args.tail.map(|t| t.clamp(1, 400)))
                .unwrap_or_default();
            return Ok(Json(serde_json::json!({
                "dut_id": args.dut_id,
                "session_id": probe.session_id,
                "sessionEpoch": self.state.session_epoch(&args.dut_id),
                "last_seq": latest_seq,
                "mode": "screen",
                "screen": screen,
                "resourceUri": format!("duthub://dut/{}/serial/screen", args.dut_id),
            })));
        }

        // Read-only wait mode (`waitFor` and/or `waitRegex`), cursor-safe with `sinceSeq`.
        if wait_for.is_some() || wait_regex.is_some() {
            let limit = args.limit.clamp(1, 400);
            let timeout_ms = args.timeout_ms.unwrap_or(5_000).clamp(100, 30_000);
            let started = Instant::now();
            let deadline = started + Duration::from_millis(timeout_ms);
            let mut cursor = args.since_seq;
            let mut session_id;
            let mut collected: Vec<crate::state::LogLineDto> = Vec::new();
            let mut raw_no_osc_buf = String::new();
            let mut clean_buf = String::new();
            let mut matched_by = "timeout";

            let mut wait_stripper = crate::keys::AnsiStreamStripper::new();
            let mut osc_stripper = crate::keys::AnsiStreamStripper::new_osc_only();
            if cursor > 0
                && let Some(full) = self.state.serial_read(&args.dut_id, 0, usize::MAX)
            {
                for line in &full.lines {
                    if line.seq <= cursor && !line.is_tx {
                        wait_stripper.feed_discard(&line.text);
                        osc_stripper.feed_discard(&line.text);
                    }
                }
            }
            loop {
                let page_limit = if cursor == 0 { usize::MAX } else { 400 };
                let Some(page) = self.state.serial_read(&args.dut_id, cursor, page_limit) else {
                    return Err(rmcp::ErrorData::new(
                        rmcp::model::ErrorCode(-32000),
                        "DUT 会话未打开。已保存的历史请查 log_segments。",
                        Some(serde_json::json!({ "kind": "session", "code": "SESSION_NOT_OPEN" })),
                    ));
                };
                session_id = page.session_id;
                cursor = page.last_seq;
                for mut line in page.lines {
                    // This side's own `[TX]` annotation stays in `lines` but never
                    // satisfies a wait pattern: the caller may have just sent it.
                    if !line.is_tx {
                        let no_osc = osc_stripper.push(&line.text);
                        let clean_piece = wait_stripper.push(&line.text);
                        if raw_no_osc_buf.len() < 128 * 1024 {
                            raw_no_osc_buf.push_str(&no_osc);
                        }
                        if clean_buf.len() < 128 * 1024 {
                            clean_buf.push_str(&clean_piece);
                        }
                        line.text = clean_piece;
                    }
                    collected.push(line);
                }
                if collected.len() > limit {
                    let drop_n = collected.len() - limit;
                    collected.drain(..drop_n);
                }
                let cleaned = crate::keys::collapse_cr_overwrites(&clean_buf);
                if let Some(pat) = wait_for.as_deref()
                    && (raw_no_osc_buf.contains(pat) || cleaned.contains(pat))
                {
                    matched_by = "waitFor";
                    break;
                }
                if let Some(re) = wait_regex.as_ref()
                    && matches_serial_regex(re, &raw_no_osc_buf, &cleaned, "waitRegex")?
                {
                    matched_by = "waitRegex";
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            let matched = matched_by != "timeout";
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut payload = serde_json::json!({
                "dut_id": args.dut_id,
                "session_id": session_id,
                "sessionEpoch": self.state.session_epoch(&args.dut_id),
                "last_seq": cursor,
                "lines": collected,
                "cursorReset": cursor < args.since_seq,
                "mode": mode,
                "matched": matched,
                "matchedBy": matched_by,
                "elapsedMs": elapsed_ms,
            });
            if mode == "screen" || !matched {
                payload["screen"] = serde_json::json!(
                    self.render_dut_screen(&args.dut_id, Some(40))
                        .unwrap_or_default()
                );
            }
            self.attach_serial_read_telemetry(&mut payload, &args.dut_id);
            return Ok(Json(payload));
        }

        if let Some(tail) = args.tail {
            let tail = tail.clamp(1, 400);
            return match self.state.serial_read(&args.dut_id, 0, usize::MAX) {
                Some(mut result) => {
                    clean_log_lines(&mut result.lines);
                    let start = result.lines.len().saturating_sub(tail);
                    result.lines.drain(..start);
                    let mut payload =
                        serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
                    payload["sessionEpoch"] =
                        serde_json::json!(self.state.session_epoch(&args.dut_id));
                    payload["cursorReset"] = serde_json::json!(false);
                    self.attach_serial_read_telemetry(&mut payload, &args.dut_id);
                    Ok(Json(payload))
                }
                None => Err(rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "DUT 会话未打开。已保存的历史请查 log_segments。",
                    Some(serde_json::json!({ "kind": "session", "code": "SESSION_NOT_OPEN" })),
                )),
            };
        }
        let limit = args.limit.clamp(1, 400);
        match self.state.serial_read(&args.dut_id, args.since_seq, limit) {
            Some(mut result) => {
                let mut stripper = crate::keys::AnsiStreamStripper::new();
                if args.since_seq > 0
                    && let Some(full) = self.state.serial_read(&args.dut_id, 0, usize::MAX)
                {
                    for line in &full.lines {
                        if line.seq <= args.since_seq && !line.is_tx {
                            stripper.feed_discard(&line.text);
                        }
                    }
                }
                clean_log_lines_with(&mut result.lines, &mut stripper);
                let mut payload = serde_json::to_value(&result).unwrap_or(serde_json::Value::Null);
                payload["sessionEpoch"] = serde_json::json!(self.state.session_epoch(&args.dut_id));
                payload["cursorReset"] = serde_json::json!(result.last_seq < args.since_seq);
                self.attach_serial_read_telemetry(&mut payload, &args.dut_id);
                Ok(Json(payload))
            }
            None => Err(rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                "DUT 会话未打开。已保存的历史请查 log_segments。",
                Some(serde_json::json!({ "kind": "session", "code": "SESSION_NOT_OPEN" })),
            )),
        }
    }

    #[tool(
        description = "列出 DUT 已落盘的串口日志段，包含已关闭的会话。按 offset 分页，返回下一页游标。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn log_segments(
        &self,
        Parameters(args): Parameters<LogSegmentsArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_scoped_read(&principal.0, &args.dut_id)?;
        let dir = self
            .state
            .log_archive_dir()
            .ok_or_else(|| state_err("Log archive unavailable"))?;
        let artifact_root = self.state.dut_artifact_root();
        let roots = duthub_core::log_archive::resolve_roots(&dir, artifact_root.as_deref());
        let limit = args.limit.clamp(1, 200);
        let mut segments =
            duthub_core::log_archive::list(&roots, &args.dut_id, args.offset, limit + 1);
        let next_offset = (segments.len() > limit).then(|| args.offset.saturating_add(limit));
        segments.truncate(limit);
        let segments: Vec<serde_json::Value> = segments
            .into_iter()
            .map(|seg| {
                let mut val = serde_json::to_value(&seg).unwrap_or(serde_json::Value::Null);
                val["resourceUri"] =
                    serde_json::json!(format!("duthub://dut/{}/logs/{}", args.dut_id, seg.id));
                val
            })
            .collect();
        Ok(Json(
            serde_json::json!({ "segments": segments, "nextOffset": next_offset }),
        ))
    }

    #[tool(
        description = "读取已落盘的 DUT 日志段。segmentId 来自 log_segments，offset 使用上次返回的 nextOffset。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn log_segment_read(
        &self,
        Parameters(args): Parameters<LogSegmentReadArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_scoped_read(&principal.0, &args.dut_id)?;
        let dir = self
            .state
            .log_archive_dir()
            .ok_or_else(|| state_err("Log archive unavailable"))?;
        let artifact_root = self.state.dut_artifact_root();
        let roots = duthub_core::log_archive::resolve_roots(&dir, artifact_root.as_deref());
        let mut page =
            duthub_core::log_archive::read(&roots, &args.dut_id, &args.segment_id, args.offset)
                .map_err(|err| state_err(&err.to_string()))?;
        let mut stripper = crate::keys::AnsiStreamStripper::new();
        if args.offset > 0 {
            // Bounded 1 MiB lookback guards against adversarial reads while covering huge lines.
            match duthub_core::log_archive::read_line_prefix_before(
                &roots,
                &args.dut_id,
                &args.segment_id,
                args.offset,
                1024 * 1024,
            ) {
                Ok(prefix) => stripper.feed_discard(&prefix),
                Err(err) => tracing::debug!(
                    dut_id = %args.dut_id,
                    segment_id = %args.segment_id,
                    %err,
                    "Failed to read prefix for log_segment_read stripper priming"
                ),
            }
        }
        page.text = stripper.push(&page.text);
        Ok(Json(serde_json::json!(page)))
    }

    #[tool(
        name = "log_export",
        description = "一次性导出 DUT 全部或指定范围的归档串口日志快照（固定各段快照边界、默认剥离 ANSI 高亮、返回 SHA-256 与 HTTP 单次下载链接，免去逐段分页 RPC）。小日志（<=256 KiB）直接内联返回，大日志通过 downloadUrl / gzipDownloadUrl 一步拉取。无法读取的段会被跳过并在 skippedSegments 中披露原因。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn log_export(
        &self,
        Parameters(args): Parameters<LogExportArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        const MAX_INLINE_BYTES: usize = 256 * 1024;

        self.authorize_scoped_read(&principal.0, &args.dut_id)?;
        let dir = self
            .state
            .log_archive_dir()
            .ok_or_else(|| state_err("Log archive unavailable"))?;
        let artifact_root = self.state.dut_artifact_root();
        let strip_ansi = args.strip_ansi.unwrap_or(true);
        let dut_id = args.dut_id.clone();
        let since = args.since_segment_id.clone();
        let tail = args.tail_segments;
        // Export walks the whole archive tree with blocking file I/O; keep it
        // off the async workers per the workspace concurrency convention.
        let bundle = tokio::task::spawn_blocking(move || {
            crate::http_transfer::build_snapshot_log_export(
                &dir,
                artifact_root.as_deref(),
                &dut_id,
                since.as_deref(),
                tail,
                strip_ansi,
                false,
            )
        })
        .await
        .map_err(|join| state_err(&format!("log export worker failed: {join}")))?
        .map_err(|err| state_err(&err.to_string()))?;
        let base_url = self.listener_endpoint.map_or_else(
            || "http://127.0.0.1:8797".into(),
            |ep| format!("http://{ep}"),
        );
        let mut query_parts = Vec::new();
        if let Some(since) = args
            .since_segment_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            query_parts.push(format!("sinceSegmentId={since}"));
        }
        if let Some(tail) = args.tail_segments {
            query_parts.push(format!("tailSegments={tail}"));
        }
        if !strip_ansi {
            query_parts.push("stripAnsi=false".into());
        }
        let query_suffix = if query_parts.is_empty() {
            String::new()
        } else {
            format!("?{}", query_parts.join("&"))
        };
        let gzip_suffix = if query_parts.is_empty() {
            "?format=gzip".to_owned()
        } else {
            format!("?{}&format=gzip", query_parts.join("&"))
        };
        let download_url = format!("{base_url}/dut/{}/logs/export{query_suffix}", args.dut_id);
        let gzip_url = format!("{base_url}/dut/{}/logs/export{gzip_suffix}", args.dut_id);
        let export_bytes = bundle.payload.len();
        let include_inline = args.inline.unwrap_or(export_bytes <= MAX_INLINE_BYTES)
            && export_bytes <= MAX_INLINE_BYTES;
        let mut payload = serde_json::json!({
            "ok": true,
            "dutId": args.dut_id,
            "segmentCount": bundle.segment_count,
            "totalRawBytes": bundle.total_raw_bytes,
            "exportBytes": export_bytes,
            "sha256": bundle.sha256,
            "stripAnsi": strip_ansi,
            "snapshotAtUnixMs": duthub_core::util::unix_ms(),
            "downloadUrl": download_url,
            "gzipDownloadUrl": gzip_url,
        });
        if !bundle.skipped.is_empty() {
            // Disclose segments that were requested but could not be read so a
            // partial export is never mistaken for a complete one.
            payload["skippedSegments"] = serde_json::json!(bundle.skipped.len());
            payload["skippedSegmentsDetail"] = serde_json::json!(
                bundle
                    .skipped
                    .iter()
                    .take(10)
                    .map(|skip| serde_json::json!({
                        "segmentId": skip.segment_id,
                        "reason": skip.reason,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        if include_inline {
            payload["inlineText"] = serde_json::json!(String::from_utf8_lossy(&bundle.payload));
        } else {
            payload["nextActionHint"] = serde_json::json!(
                "Export exceeds 256 KiB inline limit; fetch downloadUrl or gzipDownloadUrl in one HTTP GET with Authorization: Bearer <TOKEN> (bypassing HTTP proxy via NO_PROXY)."
            );
        }
        Ok(Json(payload))
    }

    #[tool(
        description = "读取工作目录内各 DUT 的资料目录。省略 dutId 时列出 DUT（DUT 专用端点默认到绑定 DUT），指定 dutId 时分页列出该目录内的普通文件，支持按 category（image/TEST/压力&老化/串口日志/misc/feedback）过滤。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_files(
        &self,
        Parameters(args): Parameters<DutFilesArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let limit = args.limit.clamp(1, 200);
        let category_filter = match args
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(cat) => {
                if !duthub_core::dut_artifacts::DUT_CATEGORY_DIRS.contains(&cat) {
                    return Err(rmcp::ErrorData::invalid_params(
                        format!(
                            "category must be one of: {}",
                            duthub_core::dut_artifacts::DUT_CATEGORY_DIRS.join(", ")
                        ),
                        Some(serde_json::json!({ "code": "INVALID_CATEGORY" })),
                    ));
                }
                Some(cat.to_owned())
            }
            None => None,
        };
        // Default to the listener's own DUT when the caller omits the ID.
        if let Some(dut_id) = self.scoped_dut(args.dut_id.as_deref()) {
            self.authorize_scoped_read(&principal.0, dut_id)?;
            let root = self
                .state
                .dut_artifact_root()
                .ok_or_else(|| state_err("DUT 资料目录不可用"))?;
            let dut = self
                .state
                .dut_info(dut_id)
                .ok_or_else(|| state_err("DUT 不存在"))?;
            let mut files =
                match duthub_core::dut_artifacts::list_files(&root, &dut.dut_id, &dut.name) {
                    Ok(files) => files,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(error) => return Err(self.dut_dir_error(&error, dut_id)),
                };
            if let Some(ref cat) = category_filter {
                let prefix = format!("{cat}/");
                if cat == duthub_core::dut_artifacts::IMAGE_DIR {
                    files.retain(|file| {
                        file.id.starts_with(&prefix)
                            || file.id.starts_with("images/data/")
                            || (!file.id.contains('/')
                                && duthub_core::dut_artifacts::is_allowed_image_extension(&file.id))
                    });
                } else {
                    files.retain(|file| file.id.starts_with(&prefix));
                }
            }
            let mut files: Vec<serde_json::Value> = files
                .into_iter()
                .map(|file| {
                    let top_category = file
                        .id
                        .split_once('/')
                        .and_then(|(top, _)| {
                            if top == "images" {
                                Some(duthub_core::dut_artifacts::IMAGE_DIR)
                            } else {
                                duthub_core::dut_artifacts::DUT_CATEGORY_DIRS
                                    .contains(&top)
                                    .then_some(top)
                            }
                        })
                        .or_else(|| {
                            duthub_core::dut_artifacts::is_allowed_image_extension(&file.id)
                                .then_some(duthub_core::dut_artifacts::IMAGE_DIR)
                        });
                    let mut val = serde_json::to_value(&file).unwrap_or(serde_json::Value::Null);
                    val["scope"] = serde_json::json!("dut");
                    val["resourceUri"] =
                        serde_json::json!(format!("duthub://dut/{dut_id}/files/{}", file.id));
                    if let Some(cat) = top_category {
                        val["category"] = serde_json::json!(cat);
                    }
                    val
                })
                .collect();
            let want_shared = args.include_shared.unwrap_or(true)
                && category_filter
                    .as_deref()
                    .is_none_or(|c| c == duthub_core::dut_artifacts::IMAGE_DIR);
            if want_shared {
                let topology = self.state.domain_topology();
                for dom_id in topology.ancestors_of_dut(dut_id) {
                    if !self.has_domain_grant(&principal.0, &dom_id, DutAction::Read) {
                        continue;
                    }
                    let Some(folder) = self.state.domain_folder_name(&dom_id) else {
                        continue;
                    };
                    if let Ok(entries) =
                        duthub_core::domain_artifacts::list_domain_images(&root, &dom_id, &folder)
                    {
                        for entry in entries {
                            files.push(serde_json::json!({
                                "id": entry.id,
                                "filename": entry.filename,
                                "bytes": entry.bytes,
                                "mtimeUnixMs": entry.mtime_unix_ms,
                                "sha256": entry.sha256,
                                "category": duthub_core::dut_artifacts::IMAGE_DIR,
                                "scope": "domain",
                                "domainId": entry.domain_id,
                                "domainName": entry.domain_name,
                                "resourceUri": format!(
                                    "duthub://domain/{}/image/{}",
                                    entry.domain_id, entry.filename
                                ),
                            }));
                        }
                    }
                }
            }
            let next =
                (files.len() > args.offset.saturating_add(limit)).then(|| args.offset + limit);
            let files: Vec<serde_json::Value> =
                files.into_iter().skip(args.offset).take(limit).collect();
            return Ok(Json(serde_json::json!({
                "files": files,
                "categories": duthub_core::dut_artifacts::DUT_CATEGORY_DIRS,
                "nextOffset": next,
            })));
        }
        // A general listener lists only DUTs authorized for this principal.
        self.authorize_any_read(&principal.0)?;
        let mut duts = self.authorized_duts(&principal.0);
        duts.sort_unstable_by(|left, right| left.dut_id.cmp(&right.dut_id));
        let next = (duts.len() > args.offset.saturating_add(limit)).then(|| args.offset + limit);
        let duts: Vec<_> = duts
            .into_iter()
            .skip(args.offset)
            .take(limit)
            .map(|dut| serde_json::json!({ "dutId": dut.dut_id, "name": dut.name }))
            .collect();
        Ok(Json(
            serde_json::json!({ "duts": duts, "nextOffset": next }),
        ))
    }

    #[tool(
        description = "只读获取工作目录内 DUT 文件的分块。fileId 来自 dut_files，返回 Base64 内容和续读偏移。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_file_read(
        &self,
        Parameters(args): Parameters<DutFileReadArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_scoped_read(&principal.0, &args.dut_id)?;
        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| state_err("DUT 资料目录不可用"))?;
        let dut = self
            .state
            .dut_info(&args.dut_id)
            .ok_or_else(|| state_err("DUT 不存在"))?;
        let (bytes, next, eof) = duthub_core::dut_artifacts::read_file(
            &root,
            &dut.dut_id,
            &dut.name,
            &args.file_id,
            args.offset,
        )
        .map_err(|error| self.dut_dir_error(&error, &args.dut_id))?;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(Json(
            serde_json::json!({ "base64": data, "nextOffset": next, "eof": eof }),
        ))
    }

    #[tool(
        description = "List visible cgroup-style DUT domains (including built-in 'root' for all devices), member DUTs, effective actions, and shared image upload HTTP endpoints.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "rmcp #[tool] extractor takes CurrentPrincipal by value"
    )]
    fn domain_list(
        &self,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let base_url = self.listener_endpoint.map_or_else(
            || "http://127.0.0.1:8797".to_owned(),
            |ep| format!("http://{ep}"),
        );
        let domains: Vec<serde_json::Value> = self
            .state
            .list_domains()
            .into_iter()
            .filter(|dom| self.has_domain_grant(&principal.0, &dom.domain_id, DutAction::Read))
            .map(|mut dom| {
                // Redact sibling/unrelated DUTs and child domains on ancestor summaries
                // so scoped credentials only see their own authorized subtree.
                if !matches!(principal.0, Principal::LocalAdmin) {
                    dom.direct_dut_ids
                        .retain(|dut_id| self.has_grant(&principal.0, dut_id, DutAction::Read));
                    dom.effective_dut_ids
                        .retain(|dut_id| self.has_grant(&principal.0, dut_id, DutAction::Read));
                    dom.child_domain_ids.retain(|child_id| {
                        self.has_domain_grant(&principal.0, child_id, DutAction::Read)
                    });
                }
                let mut val = serde_json::to_value(&dom).unwrap_or(serde_json::Value::Null);
                val["imageUploadUrl"] = serde_json::json!(format!(
                    "{base_url}/domain/{}/image/<filename>",
                    dom.domain_id
                ));
                val["tusUploadUrl"] =
                    serde_json::json!(format!("{base_url}/domain/{}/transfer", dom.domain_id));
                val
            })
            .collect();
        Ok(Json(serde_json::json!({
            "scope": self.listener_scope,
            "domains": domains,
        })))
    }

    #[tool(
        description = "List shared firmware images stored under a domain (and optionally its ancestor domains). Returned fileId values ('domain:<id>/image/<file>') can be passed directly to flash_update.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn domain_files(
        &self,
        Parameters(args): Parameters<DomainFilesArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let topology = self.state.domain_topology();
        let target_domain = args
            .domain_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.listener_scope.as_domain_id().map(str::to_owned))
            .or_else(|| {
                self.listener_scope
                    .as_dut_id()
                    .map(|dut| topology.dut_domain(dut).to_owned())
            })
            .unwrap_or_else(|| ROOT_DOMAIN_ID.to_owned());
        self.authorize_domain(&principal.0, &target_domain, DutAction::Read)?;
        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| state_err("Workspace root directory unavailable"))?;
        let include_ancestors = args.include_ancestors.unwrap_or(true);
        let chain: Vec<String> = if include_ancestors {
            topology.ancestors_of_domain(&target_domain).to_vec()
        } else {
            vec![target_domain.clone()]
        };
        let mut all_images = Vec::new();
        for dom_id in chain {
            if !self.has_domain_grant(&principal.0, &dom_id, DutAction::Read) {
                continue;
            }
            let Some(folder) = self.state.domain_folder_name(&dom_id) else {
                continue;
            };
            if let Ok(entries) =
                duthub_core::domain_artifacts::list_domain_images(&root, &dom_id, &folder)
            {
                for entry in entries {
                    let mut val = serde_json::to_value(&entry).unwrap_or(serde_json::Value::Null);
                    val["resourceUri"] = serde_json::json!(format!(
                        "duthub://domain/{}/image/{}",
                        entry.domain_id, entry.filename
                    ));
                    val["inherited"] = serde_json::json!(entry.domain_id != target_domain);
                    all_images.push(val);
                }
            }
        }
        let limit = args.limit.clamp(1, 200);
        let total = all_images.len();
        let next = (total > args.offset.saturating_add(limit)).then(|| args.offset + limit);
        let files: Vec<serde_json::Value> = all_images
            .into_iter()
            .skip(args.offset)
            .take(limit)
            .collect();
        Ok(Json(serde_json::json!({
            "domainId": target_domain,
            "files": files,
            "total": total,
            "nextOffset": next,
        })))
    }

    #[tool(
        description = "浏览工作目录（对 Agent 等同于根路径 `/`）下的文件与子目录。严格限制在工作目录内，自动隐藏 `.duthub`/点文件及无权访问的 DUT/域目录，并返回 HTTP 下载路径。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workspace_list(
        &self,
        Parameters(args): Parameters<WorkspaceListArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| state_err("Workspace root directory unavailable"))?;
        let allowed_duts = self.readable_dut_ids(&principal.0);
        let allowed_domains = self.readable_domain_ids(&principal.0);
        let raw_path = args.path.unwrap_or_else(|| "/".to_owned());
        let segments = duthub_core::workspace_fs::parse_virtual_path(&raw_path)
            .map_err(|err| workspace_io_err(&err))?;
        let is_root = segments.is_empty();
        let recursive = args.recursive;
        let max_depth = args.max_depth.unwrap_or(if recursive { 4 } else { 1 });
        let limit = args.limit.clamp(1, 200);
        let offset = args.offset;

        let policy = self.workspace_root_policy();
        let listed =
            tokio::task::spawn_blocking(move || {
                match duthub_core::workspace_fs::list_dir(
                    &root,
                    &raw_path,
                    recursive,
                    max_depth,
                    policy,
                    |id| allowed_duts.as_ref().is_none_or(|set| set.contains(id)),
                    |dom_id| {
                        allowed_domains
                            .as_ref()
                            .is_none_or(|set| set.contains(dom_id))
                    },
                ) {
                    Ok(res) => Ok(res),
                    Err(err) if is_root && err.kind() == std::io::ErrorKind::NotFound => {
                        Ok(("/".to_owned(), Vec::new(), false))
                    }
                    Err(err) => Err(err),
                }
            })
            .await
            .map_err(|join| state_err(&format!("workspace_list worker failed: {join}")))?
            .map_err(|err| workspace_io_err(&err))?;

        let (canonical, entries, truncated) = listed;
        let next = (entries.len() > offset.saturating_add(limit)).then(|| offset + limit);
        let entries: Vec<serde_json::Value> = entries
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|entry| {
                let mut val = serde_json::to_value(&entry).unwrap_or(serde_json::Value::Null);
                if entry.kind == duthub_core::workspace_fs::WorkspaceEntryKind::File {
                    let (download_path, download_url) = self.workspace_url_paths(&entry.path);
                    let encoded_rel = encode_virtual_url_path(&entry.path);
                    val["mimeType"] = serde_json::json!(mime_for_filename(&entry.name));
                    val["downloadPath"] = serde_json::json!(download_path);
                    if let Some(url) = download_url {
                        val["downloadUrl"] = serde_json::json!(url);
                    }
                    val["resourceUri"] =
                        serde_json::json!(format!("duthub://workspace/{encoded_rel}"));
                }
                val
            })
            .collect();

        Ok(Json(serde_json::json!({
            "root": "/",
            "path": canonical,
            "entries": entries,
            "truncated": truncated,
            "nextOffset": next,
        })))
    }

    #[tool(
        description = "按只读 UTF-8 文本分块读取工作目录（根路径 `/`）下的文本文件，返回 text、nextOffset 与 HTTP 下载地址；二进制或越界路径将被拒绝。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workspace_read_text(
        &self,
        Parameters(args): Parameters<WorkspaceReadTextArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| state_err("Workspace root directory unavailable"))?;
        let allowed_duts = self.readable_dut_ids(&principal.0);
        let allowed_domains = self.readable_domain_ids(&principal.0);
        let path = args.path;
        let offset = args.offset;
        let max_bytes = args.max_bytes;

        let policy = self.workspace_root_policy();
        let chunk = tokio::task::spawn_blocking(move || {
            duthub_core::workspace_fs::read_text_file(
                &root,
                &path,
                offset,
                max_bytes,
                policy,
                |id| allowed_duts.as_ref().is_none_or(|set| set.contains(id)),
                |dom_id| {
                    allowed_domains
                        .as_ref()
                        .is_none_or(|set| set.contains(dom_id))
                },
            )
        })
        .await
        .map_err(|join| state_err(&format!("workspace_read_text worker failed: {join}")))?
        .map_err(|err| workspace_io_err(&err))?;

        let (download_path, download_url) = self.workspace_url_paths(&chunk.path);
        let mut payload = serde_json::to_value(&chunk).unwrap_or(serde_json::Value::Null);
        payload["downloadPath"] = serde_json::json!(download_path);
        if let Some(url) = download_url {
            payload["downloadUrl"] = serde_json::json!(url);
        }
        Ok(Json(payload))
    }

    #[tool(
        description = "获取 DUT 独占控制租约（必须传 sessionName 登记会话名），记录开始占用时间 acquiredAtUnixMs 并按 expiresAtUnixMs 处理到期。忙时可设置 wait 和 deadlineMs（最多 120000）；等待超时返回 DUT_BUSY。"
    )]
    async fn dut_acquire_control(
        &self,
        Parameters(args): Parameters<AcquireControlArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let session_name =
            duthub_core::lease::validate_session_name(&args.session_name).map_err(|msg| {
                rmcp::ErrorData::invalid_params(
                    msg,
                    Some(serde_json::json!({ "code": "SESSION_NAME_REQUIRED" })),
                )
            })?;
        self.authorize_any_write(&principal.0, &args.dut_id)?;
        let holder = holder_for(&principal.0);
        let wait_ms = if args.wait { args.deadline_ms } else { 0 };
        if wait_ms > MAX_LEASE_WAIT_MS {
            return Err(rmcp::ErrorData::invalid_params(
                "deadlineMs 不能超过 120000",
                Some(serde_json::json!({ "code": "LEASE_WAIT_TOO_LONG" })),
            ));
        }
        let grant = if wait_ms == 0 {
            self.state
                .dut_acquire_control_with_session(&args.dut_id, holder, &session_name, 0)
        } else {
            let permit = self.lease_waits.clone().try_acquire_owned().map_err(|_| {
                rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "控制租约等待队列已满，请稍后重试",
                    Some(serde_json::json!({ "kind": "lease", "code": "DUT_BUSY" })),
                )
            })?;
            let state = self.state.clone();
            let dut_id = args.dut_id.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                state.dut_acquire_control_with_session(&dut_id, holder, &session_name, wait_ms)
            })
            .await
            .map_err(|_| state_err("Lease wait worker failed"))?
        }
        .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({
            "leaseId": grant.lease_id,
            "dutId": grant.dut_id,
            "generation": grant.generation,
            "expiresAtUnixMs": grant.expires_at_unix_ms,
            "acquiredAtUnixMs": grant.acquired_at_unix_ms,
            "sessionName": grant.session_name,
            "holder": grant.holder,
            "queued": wait_ms > 0,
        })))
    }

    #[tool(
        description = "续租控制租约（TTL 重置，generation 不变；持有者本人）：过期/撤销返回 LeaseRequired/LEASE_EXPIRED，Protected 返回 DUT_PROTECTED"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_renew_control(
        &self,
        Parameters(args): Parameters<LeaseIdArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_write(&principal.0, &args.dut_id)?;
        self.ensure_holder_owned(&principal.0, &args.dut_id, &args.lease_id)?;
        let grant = self
            .state
            .dut_renew_control(&args.dut_id, &args.lease_id)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({
            "leaseId": grant.lease_id,
            "dutId": grant.dut_id,
            "generation": grant.generation,
            "expiresAtUnixMs": grant.expires_at_unix_ms,
        })))
    }

    #[tool(
        description = "释放控制租约（持有者本人；Protected 中拒 → DUT_PROTECTED）：释放后其他 Agent/GUI 可立即取得控制权"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_release_control(
        &self,
        Parameters(args): Parameters<LeaseIdArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_write(&principal.0, &args.dut_id)?;
        self.ensure_holder_owned(&principal.0, &args.dut_id, &args.lease_id)?;
        self.state
            .dut_release_control(&args.dut_id, &args.lease_id)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true })))
    }

    #[tool(
        description = "只读查询 DUT 控制权。响应字段有 state、holder、remaining_secs、generation、queue_len、protected_op。"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn dut_control_status(
        &self,
        Parameters(args): Parameters<DutInfoArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let status = self
            .state
            .dut_control_status(&args.dut_id)
            .map_err(|e| state_err(&e))?;
        Ok(Json(
            serde_json::to_value(status).unwrap_or(serde_json::Value::Null),
        ))
    }

    #[tool(
        name = "serial_write",
        description = "向 DUT 串口发送数据。认证开启时需 leaseId。每个新操作传唯一 requestId，超时后五分钟内以同一个 requestId 和 text 查询或重试。queued 仅表示已入队，请通过 serial_read 核对设备输出。"
    )]
    pub fn serial_write_tool(
        &self,
        Parameters(request): Parameters<SerialWriteRequest>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let Some(id) = request.request_id else {
            return self.serial_write(Parameters(request.args), principal);
        };
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(rmcp::ErrorData::invalid_params(
                "requestId 须为 1–128 个可显示 ASCII 字符",
                None,
            ));
        }
        self.authorize(&principal.0, &request.args.dut_id, DutAction::SerialWrite)?;
        // Validate lease ownership BEFORE returning any cached write receipt
        // so a revoked or non-holding caller cannot probe/replay receipts.
        let _identity = self.lease_identity(
            &principal.0,
            &request.args.dut_id,
            request.args.lease_id.as_deref(),
        )?;
        let credential = match &principal.0 {
            Principal::Agent { credential_id, .. } => format!("agent:{credential_id}"),
            Principal::LocalAdmin => "local-admin".into(),
        };
        let key = (credential, request.args.dut_id.clone(), id.clone());
        let digest: [u8; 32] = Sha256::digest(request.args.text.as_bytes()).into();
        let mut receipts = duthub_core::util::lock_unpoisoned(&self.write_receipts);
        receipts.retain(|_, receipt| receipt.accepted_at.elapsed() < WRITE_RECEIPT_TTL);
        if let Some(receipt) = receipts.get(&key) {
            if receipt.text_digest != digest {
                return Err(rmcp::ErrorData::invalid_params(
                    "requestId 已用于不同的串口内容",
                    Some(serde_json::json!({ "code": "REQUEST_ID_CONFLICT" })),
                ));
            }
            return Ok(Json(serde_json::json!({
                "ok": true, "status": "queued", "requestId": id, "replayed": true
            })));
        }
        if receipts.len() >= WRITE_RECEIPT_LIMIT {
            return Err(rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                "串口回执容量已满，请稍后重试",
                Some(serde_json::json!({ "code": "RECEIPT_BUSY" })),
            ));
        }
        self.serial_write(Parameters(request.args), principal)?;
        receipts.insert(
            key,
            WriteReceipt {
                text_digest: digest,
                accepted_at: Instant::now(),
            },
        );
        Ok(Json(serde_json::json!({
            "ok": true, "status": "queued", "requestId": id, "replayed": false
        })))
    }

    fn format_agent_command<'a>(
        &self,
        dut_id: &str,
        text: &'a str,
    ) -> (std::borrow::Cow<'a, str>, bool) {
        match self.state.agent_highlight_mode(dut_id) {
            crate::state::AgentHighlightMode::Disabled => (std::borrow::Cow::Borrowed(text), false),
            crate::state::AgentHighlightMode::SemanticOsc(_) => {
                (std::borrow::Cow::Borrowed(text), true)
            }
            crate::state::AgentHighlightMode::Marker(marker) => {
                let wire = match duthub_core::model::append_agent_command_marker(text, &marker) {
                    std::borrow::Cow::Borrowed(_) => std::borrow::Cow::Borrowed(text),
                    std::borrow::Cow::Owned(owned) => std::borrow::Cow::Owned(owned),
                };
                (wire, false)
            }
        }
    }

    // Retain the typed direct entry point for local integrations.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches rmcp #[tool] extractor signature for direct callers"
    )]
    pub fn serial_write(
        &self,
        Parameters(args): Parameters<SerialWriteArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::SerialWrite)?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        if let Some(token) = args.approval_token.as_deref().map(str::trim) {
            let args_json = serde_json::json!({ "text": args.text }).to_string();
            if let Err(err) =
                self.state
                    .approval_validate(token, &args.dut_id, "serial.write", &args_json)
            {
                return Err(approval_error(&err));
            }
        } else if args.lease_id.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                "ApprovalRequired/Missing: 认证关闭且无租约时，先调用 approval_request 或获取控制租约。",
                Some(serde_json::json!({ "kind": "approval", "code": "MISSING" })),
            ));
        }
        let (wire_text, osc_highlight) = self.format_agent_command(&args.dut_id, &args.text);
        self.state
            .serial_write_highlighted(&args.dut_id, &wire_text, identity, osc_highlight)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true, "status": "queued" })))
    }

    #[tool(
        name = "list_com_ports",
        description = "Read-only discovery of serial/COM ports with USB metadata (vid:pid, manufacturer, product, serialNumber), non-destructive availability status (free/in_use/unknown), and DUT binding/session state. DUT-scoped credentials see only ports bound to readable DUTs.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn list_com_ports(
        &self,
        Parameters(args): Parameters<ListComPortsArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let probe_status = args.probe_status.unwrap_or(true);
        let state = self.state.clone();
        let raw_ports = tokio::task::spawn_blocking(move || state.discover_com_ports(probe_status))
            .await
            .map_err(|_| state_err("COM port discovery worker failed"))?
            .map_err(|err| state_err(&err))?;

        let scoped = !self.listener_scope.is_root_domain()
            || (self.access.is_some() && !matches!(principal.0, Principal::LocalAdmin));
        let all_duts = self.state.list_duts();
        let readable_duts = self.authorized_duts(&principal.0);
        let readable_ids: std::collections::HashSet<&str> =
            readable_duts.iter().map(|d| d.dut_id.as_str()).collect();
        let port_key = |port: &str| {
            if cfg!(windows) {
                port.trim().to_ascii_lowercase()
            } else {
                port.trim().to_owned()
            }
        };

        let mut all_bound_keys = std::collections::HashSet::new();
        let mut binding_by_key: HashMap<String, (&crate::state::DutSummary, bool)> = HashMap::new();
        for dut in &all_duts {
            let key = port_key(&dut.port);
            if key.is_empty() {
                continue;
            }
            all_bound_keys.insert(key.clone());
            let readable = readable_ids.contains(dut.dut_id.as_str());
            binding_by_key
                .entry(key)
                .and_modify(|entry| {
                    if readable && !entry.1 {
                        *entry = (dut, true);
                    }
                })
                .or_insert((dut, readable));
        }

        let host_has_unbound = raw_ports
            .iter()
            .any(|p| !all_bound_keys.contains(&port_key(&p.port)));
        let mut seen_keys = std::collections::HashSet::new();
        let mut ports = Vec::new();
        for info in raw_ports {
            let key = port_key(&info.port);
            let binding = binding_by_key.get(&key).copied();
            if scoped && !matches!(binding, Some((_, true))) {
                continue;
            }
            seen_keys.insert(key);
            let vid_pid = info.vid_pid();
            let mut item = serde_json::json!({
                "portName": info.port,
                "kind": info.kind.as_str(),
                "status": info.status.as_str(),
            });
            if let Some(desc) = info.description {
                item["description"] = serde_json::json!(desc);
            }
            if let Some(mfr) = info.manufacturer {
                item["manufacturer"] = serde_json::json!(mfr);
            }
            if let Some(product) = info.product {
                item["product"] = serde_json::json!(product);
            }
            if let Some(serial) = info.serial_number {
                item["serialNumber"] = serde_json::json!(serial);
            }
            if let Some(vp) = vid_pid {
                item["vidPid"] = serde_json::json!(vp);
            }
            if let Some((dut, true)) = binding {
                item["boundDutId"] = serde_json::json!(dut.dut_id);
                item["boundDutName"] = serde_json::json!(dut.name);
                item["sessionOpen"] = serde_json::json!(dut.source != "idle");
            }
            ports.push(item);
        }

        let mut payload = serde_json::json!({
            "count": ports.len(),
            "ports": ports,
        });
        if scoped {
            let mut bound_ports: Vec<String> = readable_duts
                .iter()
                .map(|d| d.port.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            bound_ports.sort();
            bound_ports.dedup();
            let missing = bound_ports
                .iter()
                .any(|p| !seen_keys.contains(&port_key(p)));
            if missing {
                payload["boundPorts"] = serde_json::json!(bound_ports);
                payload["hostHasUnboundPorts"] = serde_json::json!(host_has_unbound);
                payload["hint"] = serde_json::json!(if host_has_unbound {
                    "Bound serial port(s) were not detected, while unbound serial port(s) exist on the host. Notify the operator to check or rebind the DUT COM port."
                } else {
                    "Bound serial port(s) were not detected. Verify the USB-UART cable is connected."
                });
            }
        }
        Ok(Json(payload))
    }

    #[tool(
        description = "从已运行的本机 ADB 服务读取设备列表。Agent 只会看到绑定到其可读 DUT 的 ADB 序列号。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn adb_list_devices(
        &self,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_any_read(&principal.0)?;
        let allowed = self.readable_adb_serials(&principal.0);
        if allowed
            .as_ref()
            .is_some_and(std::collections::HashSet::is_empty)
        {
            return Ok(Json(serde_json::json!({
                "devices": [],
                "boundSerials": [],
                "hint": "No ADB serial is bound to any readable DUT in this scope.",
            })));
        }
        let permit = self
            .adb_discovery
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "ADB 枚举进行中",
                    Some(serde_json::json!({ "code": "DISCOVERY_BUSY" })),
                )
            })?;
        let state = self.state.clone();
        let raw_devices = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            state.discover_adb_devices()
        })
        .await
        .map_err(|_| state_err("ADB discovery worker failed"))?
        .map_err(|e| state_err(&e))?;
        let all_bound = self.all_bound_adb_serials();
        let host_has_unbound = raw_devices
            .iter()
            .any(|device| !all_bound.contains(device.serial.trim()));
        let devices: Vec<serde_json::Value> = raw_devices
            .into_iter()
            .filter(|device| {
                allowed
                    .as_ref()
                    .is_none_or(|serials| serials.contains(device.serial.trim()))
            })
            .map(|d| serde_json::to_value(d).unwrap_or(serde_json::Value::Null))
            .collect();
        if devices.is_empty() {
            let mut bound_serials: Vec<String> = match allowed {
                Some(serials) => serials.into_iter().collect(),
                None => all_bound.into_iter().collect(),
            };
            bound_serials.sort();
            let hint = if host_has_unbound {
                "Bound ADB serial(s) were not detected, while unbound ADB device(s) exist on the host. Notify the operator via notify_user to check/update the DUT ADB serial binding, and fall back to serial_exec."
            } else {
                "Bound ADB serial(s) were not detected. The board may be powered off, in Loader/MaskROM mode, or disconnected on USB. Fall back to serial_exec or notify the operator if unexpected."
            };
            return Ok(Json(serde_json::json!({
                "devices": devices,
                "boundSerials": bound_serials,
                "hostHasUnboundAdbDevices": host_has_unbound,
                "hint": hint,
            })));
        }
        Ok(Json(serde_json::json!({ "devices": devices })))
    }

    #[tool(
        description = "ADB Shell。仅在宿主已启用时可用；桌面版请使用 DUT 右侧 ADB/HDC Shell。收到 TOOL_UNAVAILABLE 时停止调用。"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn adb_shell(
        &self,
        Parameters(args): Parameters<AdbShellArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::Adb)?;
        self.require_adb_shell()?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        let args_json = serde_json::json!({ "argv": args.argv }).to_string();
        if let Err(err) = self.state.approval_validate(
            &args.approval_token,
            &args.dut_id,
            "adb.shell",
            &args_json,
        ) {
            return Err(approval_error(&err));
        }
        let result = self
            .state
            .adb_shell(&args.dut_id, &args.argv, identity)
            .map_err(|e| state_err(&e))?;
        Ok(Json(
            serde_json::to_value(result).unwrap_or(serde_json::Value::Null),
        ))
    }

    #[tool(
        description = "DUT 电源通断（控制单元动作；高危动作：审批令牌必填作二次确认，auth 开启时还需 leaseId 控制租约；PDU 仅支持 Power）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn control_power(
        &self,
        Parameters(args): Parameters<ControlPowerArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::Power)?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        // The shared device entry point verifies and consumes approval.
        // A failed lease check leaves the approval token unconsumed.
        self.state
            .control_power(&args.dut_id, args.on, &args.approval_token, identity)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true })))
    }

    #[tool(
        description = "DUT 电源按键（继电器脉冲 PWR_KEY；long_press=true 为长按强制断电；审批令牌必填二次确认，auth 开启时还需 leaseId）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn control_power_key(
        &self,
        Parameters(args): Parameters<ControlPowerKeyArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::Power)?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        self.state
            .control_power_key(
                &args.dut_id,
                args.long_press,
                &args.approval_token,
                identity,
            )
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true })))
    }

    #[tool(
        description = "DUT 复位（USB 继电器专用；审批令牌必填二次确认，auth 开启时还需 leaseId；PDU 不支持 Reset）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn control_reset(
        &self,
        Parameters(args): Parameters<ControlResetArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::Reset)?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        self.state
            .control_reset(&args.dut_id, &args.approval_token, identity)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true })))
    }

    #[tool(
        description = "继电器逐通道状态查询（只读，无需审批；返回应答 STATUS 的通道及 ON/OFF，板卡不回答 STATUS 时为空表）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn relay_status(
        &self,
        Parameters(args): Parameters<DutInfoArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let channels = self
            .state
            .relay_status(&args.dut_id)
            .map_err(|e| state_err(&e))?;
        let channels: Vec<serde_json::Value> = channels
            .into_iter()
            .map(|(channel, on)| serde_json::json!({ "channel": channel, "on": on }))
            .collect();
        Ok(Json(serde_json::json!({
            "dutId": args.dut_id,
            "channels": channels,
        })))
    }

    #[tool(
        description = "继电器单通道往返测试（ON→STATUS 确认吸合→OFF→STATUS 确认恢复；写动作：审批令牌 action=control.test 必填二次确认（参数绑定 {\"channel\": N}），auth 开启时还需 leaseId；无论断言是否通过都会恢复 OFF）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn relay_test(
        &self,
        Parameters(args): Parameters<RelayTestArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::Relay)?;
        let identity = self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        // The relay test entry point validates both the lease and approval.
        // It consumes the token only after authorization succeeds.
        let report = self
            .state
            .relay_test(&args.dut_id, args.channel, &args.approval_token, identity)
            .map_err(|e| state_err(&e))?;
        let ok = report.on_ok && report.off_ok;
        Ok(Json(serde_json::json!({
            "dutId": args.dut_id,
            "channel": args.channel,
            "ok": ok,
            "before": report.before,
            "onOk": report.on_ok,
            "offOk": report.off_ok,
            "after": report.after,
        })))
    }

    #[tool(
        description = "查询 DUT 会话心跳：当前配置（enabled/interval_secs/command/loss_threshold）+ 最近一次状态（last_ok/丢联计数/响应原文/系统信息 uptime/mem/cpu/hostname；last_ok=null 表示尚未探测）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn heartbeat_get(
        &self,
        Parameters(args): Parameters<DutInfoArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let view = self
            .state
            .heartbeat_get(&args.dut_id)
            .map_err(|e| state_err(&e))?;
        Ok(Json(
            serde_json::to_value(view).unwrap_or(serde_json::Value::Null),
        ))
    }

    #[tool(
        description = "设置 DUT 心跳命令、间隔及响应匹配；enabled=false 持续停用，pauseSecs 暂停指定秒数，0 恢复。需串口写授权，开启认证时需 leaseId。返回当前配置与最近探测状态"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn heartbeat_set(
        &self,
        Parameters(args): Parameters<HeartbeatSetArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize(&principal.0, &args.dut_id, DutAction::SerialWrite)?;
        self.lease_identity(&principal.0, &args.dut_id, args.lease_id.as_deref())?;
        if args
            .update
            .command
            .as_ref()
            .is_some_and(|command| command.trim().is_empty())
        {
            return Err(rmcp::ErrorData::invalid_params(
                "command 不能为空（如 \"uname -a\"）",
                None,
            ));
        }
        if args
            .update
            .interval_secs
            .is_some_and(|secs| !(1..=86_400).contains(&secs))
        {
            return Err(rmcp::ErrorData::invalid_params(
                "intervalSecs 必须在 1–86400 秒之间",
                None,
            ));
        }
        let view = self
            .state
            .heartbeat_set(&args.dut_id, args.update)
            .map_err(|e| state_err(&e))?;
        Ok(Json(
            serde_json::to_value(view).unwrap_or(serde_json::Value::Null),
        ))
    }

    #[tool(
        description = "向 DUT 会话日志写入 [mark] {label}。分段由 DUT 的日志模式决定，不发送串口数据。"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn log_mark(
        &self,
        Parameters(args): Parameters<DutLabelArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        self.state
            .log_mark(&args.dut_id, &args.label)
            .map_err(|e| state_err(&e))?;
        Ok(Json(serde_json::json!({ "ok": true })))
    }

    #[tool(
        description = "为已获操作者许可的动作签发一次性参数绑定令牌，五分钟有效。启用认证时，审批令牌不能代替控制租约。"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn approval_request(
        &self,
        Parameters(args): Parameters<ApprovalRequestArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        // Keep issuable approval actions aligned with the shared control entry points.
        // Control actions validate and consume their own approval parameters.
        // Channel tests use the dedicated control test action.
        let permission = match args.action.as_str() {
            "serial.write" => DutAction::SerialWrite,
            "adb.shell" => DutAction::Adb,
            "control.power" | "control.power_key" => DutAction::Power,
            "control.reset" => DutAction::Reset,
            "control.test" => DutAction::Relay,
            _ => {
                return Err(rmcp::ErrorData::invalid_params(
                    "action 只支持 serial.write、adb.shell、control.power、control.power_key、control.reset、control.test",
                    None,
                ));
            }
        };
        self.authorize(&principal.0, &args.dut_id, permission)?;
        if permission == DutAction::Adb {
            self.require_adb_shell()?;
        }
        let args_json = args.args.to_string();
        let token = self
            .state
            .approval_issue(&args.dut_id, &args.action, &args_json);
        Ok(Json(
            serde_json::to_value(token).unwrap_or(serde_json::Value::Null),
        ))
    }

    #[tool(
        description = "只读证据包：返回 DUT 会话最近日志与元数据，供客户端 LLM 分析（不下诊断结论）"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn analyze_serial(
        &self,
        Parameters(args): Parameters<DutInfoArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let Some(result) = self.state.serial_read(&args.dut_id, 0, usize::MAX) else {
            return Err(rmcp::ErrorData::invalid_params(
                format!("DUT 会话不存在: {}（会话未打开）", args.dut_id),
                None,
            ));
        };
        let start = result.lines.len().saturating_sub(150);
        Ok(Json(serde_json::json!({
            "session_id": result.session_id,
            "evidence_lines": &result.lines[start..],
            "note": "只读证据包：结论由客户端 LLM 依据证据生成，duthub 不下诊断结论"
        })))
    }

    #[tool(
        description = "读取当前监听器的 MCP 使用说明 SKILL.md，返回 Markdown 正文。",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn skill_export(
        &self,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        use std::fmt::Write as _;

        // HTTP credentials without grants cannot export the skill. Stdio local access still works.
        self.authorize_any_read(&principal.0)?;
        let locale = self.state.locale();
        let mut markdown =
            crate::skill::skill_for_endpoint_localized(self.listener_endpoint, locale);
        if let Some(bound) = self.listener_scope.as_dut_id() {
            let granted: Vec<&'static str> = DutAction::DEDICATED_ENDPOINT_ACTIONS
                .iter()
                .copied()
                .filter(|action| self.has_grant(&principal.0, bound, *action))
                .map(DutAction::as_str)
                .collect();
            let note = if granted.len() == 1 && granted[0] == "read" {
                crate::i18n::skill_bound_dut_readonly(locale, bound)
            } else {
                crate::i18n::skill_bound_dut_grants(locale, bound, &granted)
            };
            let _ = writeln!(markdown, "{note}");
        } else if let Some(domain_id) = self.listener_scope.as_domain_id() {
            let granted: Vec<&'static str> = DutAction::ALL_DOMAIN_ACTIONS
                .iter()
                .copied()
                .filter(|action| self.has_domain_grant(&principal.0, domain_id, *action))
                .map(DutAction::as_str)
                .collect();
            let note = if granted.len() == 1 && granted[0] == "read" {
                crate::i18n::skill_bound_domain_readonly(locale, domain_id)
            } else {
                crate::i18n::skill_bound_domain_grants(locale, domain_id, &granted)
            };
            let _ = writeln!(markdown, "{note}");
        }
        Ok(Json(serde_json::json!({
            "ok": true,
            "locale": locale.code(),
            "markdown": markdown
        })))
    }

    /// Raise a notice in the duthub UI. This is not a device action: it needs
    /// no approval token and no lease. It is available in Plan mode because it
    /// cannot change the DUT — but it does surface UI, so the host throttles
    /// and suppresses it like any other alert.
    #[tool(
        name = "notify_user",
        description = "向 duthub 用户界面发送一条通知。不触设备、不写串口、无需审批。message 必填（去控制字符后 ≤200 字符），title 可选（≤48 字符），level 取 info|warning|error（其他值报 invalid_params），dutId 可选。返回 outcome=queued|throttled|suppressed|disabled、queued 布尔值、uiConnected（是否已有桌面端连接）及 hint：queued 仅表示已进入待呈现队列，若返回 throttled(dedup) 说明首条通知仍在待确认队列中，请勿重复重发。",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn notify_user(
        &self,
        Parameters(args): Parameters<NotifyUserArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        // Validate parameters before authorization so a malformed call never
        // reaches the host. An unknown level is rejected, never downgraded.
        let level = match args.level.as_deref() {
            None => NotifyLevel::Info,
            Some(raw) => NotifyLevel::parse(raw).ok_or_else(|| {
                rmcp::ErrorData::invalid_params(
                    "level 只支持 info、warning、error",
                    Some(serde_json::json!({ "code": "INVALID_LEVEL" })),
                )
            })?,
        };
        let message = sanitize_notify_text(&args.message, MESSAGE_MAX_CHARS);
        if message.is_empty() {
            return Err(rmcp::ErrorData::invalid_params(
                "message 不能为空",
                Some(serde_json::json!({ "code": "MESSAGE_REQUIRED" })),
            ));
        }
        let title = args
            .title
            .as_deref()
            .map(|title| sanitize_notify_text(title, TITLE_MAX_CHARS))
            .filter(|title| !title.is_empty());

        // Authorization follows the explicit target DUT, falling back to the
        // listener binding. `authorize_scoped_read` is not enough here: on a
        // generic listener it degrades to any-read and would not check an
        // explicit `dutId`, letting a token for DUT A label a notice as DUT B.
        let target_dut = self.scoped_dut(args.dut_id.as_deref()).map(str::to_owned);
        match target_dut.as_deref() {
            Some(dut_id) => self.authorize_read(&principal.0, dut_id)?,
            None => self.authorize_any_read(&principal.0)?,
        }

        let Some(notifier) = self.notifier.clone() else {
            // Unreachable through `tools/list`/`call_tool`: a listener without
            // a notifier does not expose this route. Kept as an honest answer
            // for direct callers.
            return Ok(Json(notify_response(NotifyOutcome::Disabled, None)));
        };
        let credential_id = match &principal.0 {
            Principal::Agent { credential_id, .. } => Some(credential_id.clone()),
            Principal::LocalAdmin => None,
        };
        let ui_connected = notifier.ui_connected();
        let outcome = notifier.notify(&NotifyRequest {
            message,
            title,
            level,
            dut_id: target_dut,
            credential_id,
        });
        Ok(Json(notify_response(outcome, ui_connected)))
    }

    #[tool(
        name = "agent_feedback",
        description = "记录 Agent 使用反馈到 feedback 目录（仅用户配置监听器开放，参数 camelCase）。提交前先调用 dut_files(category=\"feedback\") 检查避免重复刷屏；一件事一条。category 取 bug | usability | missing_feature | performance | doc | other；severity 取 low | medium | high；title 1–120 字符；detail 1–8192 字符，建议按四段编写：①目标与前置状态(dutState/capabilities)、②实测调用与原始错误码、③阻塞影响、④最小可行建议（严禁包含 Token 或宿主机敏感路径）。DUT 目录不可写时改存工作区 feedback 目录，返回以 stored=\"workspace\" 与 warning 标明。",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "required by rmcp #[tool] extractor signature"
    )]
    fn agent_feedback(
        &self,
        Parameters(args): Parameters<AgentFeedbackArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        const CATEGORIES: &[&str] = &[
            "bug",
            "usability",
            "missing_feature",
            "performance",
            "doc",
            "other",
        ];
        const SEVERITIES: &[&str] = &["low", "medium", "high"];
        let category = args.category.trim().to_ascii_lowercase();
        if !CATEGORIES.contains(&category.as_str()) {
            return Err(rmcp::ErrorData::invalid_params(
                "category must be one of: bug, usability, missing_feature, performance, doc, other",
                Some(serde_json::json!({ "code": "INVALID_FEEDBACK_CATEGORY" })),
            ));
        }
        let severity = match args.severity.as_deref() {
            None => "medium".to_owned(),
            Some(raw) => {
                let s = raw.trim().to_ascii_lowercase();
                if !SEVERITIES.contains(&s.as_str()) {
                    return Err(rmcp::ErrorData::invalid_params(
                        "severity must be one of: low, medium, high",
                        Some(serde_json::json!({ "code": "INVALID_FEEDBACK_SEVERITY" })),
                    ));
                }
                s
            }
        };
        let title = args.title.trim();
        if title.is_empty() || title.chars().count() > 120 || title.chars().any(char::is_control) {
            return Err(rmcp::ErrorData::invalid_params(
                "title must be 1..=120 non-control characters",
                Some(serde_json::json!({ "code": "INVALID_FEEDBACK_TITLE" })),
            ));
        }
        let detail = args.detail.trim();
        if detail.is_empty() || detail.chars().count() > 8192 {
            return Err(rmcp::ErrorData::invalid_params(
                "detail must be 1..=8192 characters",
                Some(serde_json::json!({ "code": "INVALID_FEEDBACK_DETAIL" })),
            ));
        }
        let tool_name = args
            .tool_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(truncate_audit_field);
        let session_name = match args.session_name.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(
                duthub_core::lease::validate_session_name(raw).map_err(|msg| {
                    rmcp::ErrorData::invalid_params(
                        msg,
                        Some(serde_json::json!({ "code": "INVALID_SESSION_NAME" })),
                    )
                })?,
            ),
            _ => None,
        };

        let target_dut = self.scoped_dut(args.dut_id.as_deref()).map(str::to_owned);
        if let Some(dut_id) = target_dut.as_deref() {
            self.authorize_scoped_read(&principal.0, dut_id)?;
        } else {
            self.authorize_any_read(&principal.0)?;
        }

        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| state_err("DUT 资料目录不可用"))?;
        let now_ms = duthub_core::audit::unix_ms();
        let author = match &principal.0 {
            Principal::Agent { agent_name, .. } => agent_name.as_str(),
            Principal::LocalAdmin => "local-admin",
        };
        let slug: String = title
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
            .take(32)
            .collect();
        let seq = FEEDBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let filename = if slug.is_empty() {
            format!("feedback-{now_ms}-{seq:04}.md")
        } else {
            format!("feedback-{now_ms}-{slug}-{seq:04}.md")
        };
        let mut md = String::new();
        md.push_str("---\n");
        let _ = std::fmt::Write::write_fmt(&mut md, format_args!("timestampUnixMs: {now_ms}\n"));
        let _ = std::fmt::Write::write_fmt(&mut md, format_args!("category: {category}\n"));
        let _ = std::fmt::Write::write_fmt(&mut md, format_args!("severity: {severity}\n"));
        let _ = std::fmt::Write::write_fmt(
            &mut md,
            format_args!("author: {}\n", truncate_audit_field(author)),
        );
        if let Some(dut_id) = &target_dut {
            let _ = std::fmt::Write::write_fmt(
                &mut md,
                format_args!("dutId: {}\n", truncate_audit_field(dut_id)),
            );
        }
        if let Some(tool) = &tool_name {
            let _ = std::fmt::Write::write_fmt(&mut md, format_args!("toolName: {tool}\n"));
        }
        if let Some(session) = &session_name {
            let _ = std::fmt::Write::write_fmt(&mut md, format_args!("sessionName: {session}\n"));
        }
        md.push_str("---\n\n");
        let _ = std::fmt::Write::write_fmt(&mut md, format_args!("# {title}\n\n{detail}\n"));

        let (file_id, resource_uri, fallback_warning) = if let Some(dut_id) = &target_dut {
            let dut = self
                .state
                .dut_info(dut_id)
                .ok_or_else(|| state_err("DUT 不存在"))?;
            match duthub_core::dut_artifacts::write_feedback_file(
                &root,
                &dut.dut_id,
                &dut.name,
                &filename,
                md.as_bytes(),
            ) {
                Ok((file_id, _)) => {
                    let uri = format!("duthub://dut/{dut_id}/files/{file_id}");
                    (file_id, Some(uri), None)
                }
                Err(error) => {
                    // The DUT folder is unusable, for example while its ownership
                    // is undecided. Keep the feedback in the workspace folder
                    // rather than losing it, and say so in the response.
                    let (file_id, _) = duthub_core::dut_artifacts::write_global_feedback_file(
                        &root,
                        &filename,
                        md.as_bytes(),
                    )
                    .map_err(|fallback| {
                        let mut primary = self.dut_dir_error(&error, dut_id);
                        primary.message = format!(
                            "{}; storing it in the workspace feedback folder failed as well: {fallback}",
                            primary.message
                        )
                        .into();
                        primary
                    })?;
                    self.raise_dut_dir_decision(&error, dut_id);
                    let warning = format!(
                        "The DUT folder could not be written ({error}); the feedback was stored in the workspace feedback folder, which dut_files does not list."
                    );
                    (file_id, None, Some(warning))
                }
            }
        } else {
            let (file_id, _) = duthub_core::dut_artifacts::write_global_feedback_file(
                &root,
                &filename,
                md.as_bytes(),
            )
            .map_err(|error| state_err(&error.to_string()))?;
            (file_id, None, None)
        };

        let mut response = serde_json::json!({
            "ok": true,
            "dutId": target_dut,
            "category": category,
            "severity": severity,
            "fileId": file_id,
            "resourceUri": resource_uri,
            "timestampUnixMs": now_ms,
        });
        if let Some(warning) = fallback_warning {
            response["stored"] = serde_json::json!("workspace");
            response["warning"] = serde_json::json!(warning);
        }
        Ok(Json(response))
    }

    #[tool(
        name = "dut_control",
        description = "统一原子硬件控制与多 Agent 租约仲裁（仅用户配置监听器开放，参数 camelCase）：action 支持 power_on | power_off | power_cycle | reset | power_key_short | power_key_long | enter_download | custom_key | relay_test | acquire_lease | renew_lease | release_lease。其中 custom_key 需传 keyId（见 dut_status.relay.keys）。烧录设备查询请用只读工具 flash_list，镜像烧录请用独立工具 flash_update。多 Agent 并发时自动 FIFO 排队（waitMs 默认 5000ms），跨步独占可先 acquire_lease 再传 leaseId；无法获取使用权时默认向桌面发人工干预提醒并附带具体原因（notifyOnBlocked=false 可静默）。",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn dut_control(
        &self,
        Parameters(args): Parameters<DutControlArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let action_label = format!("dut_control({})", args.action);
        if args.action == "acquire_lease" {
            let raw_session = args.session_name.as_deref().unwrap_or_default();
            let session_name =
                duthub_core::lease::validate_session_name(raw_session).map_err(|msg| {
                    rmcp::ErrorData::invalid_params(
                        format!("{msg} (sessionName is required for action=acquire_lease)"),
                        Some(serde_json::json!({ "code": "SESSION_NAME_REQUIRED" })),
                    )
                })?;
            self.authorize_any_write(&principal.0, &args.dut_id)
                .map_err(|err| {
                    self.attach_blocked_notice(
                        err,
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        0,
                        args.notify_on_blocked,
                    )
                })?;
            let holder = holder_for(&principal.0);
            let wait_ms = args
                .wait_ms
                .unwrap_or(DEFAULT_SCOPED_LEASE_WAIT_MS)
                .min(MAX_LEASE_WAIT_MS);
            let started = Instant::now();
            let grant_result = if wait_ms == 0 {
                self.state
                    .dut_acquire_control_with_session(&args.dut_id, holder, &session_name, 0)
            } else {
                let Ok(permit) = self.lease_waits.clone().try_acquire_owned() else {
                    let err = rmcp::ErrorData::new(
                        rmcp::model::ErrorCode(-32000),
                        "LeaseRequired/DUT_BUSY: lease wait queue is full; retry later",
                        Some(serde_json::json!({ "kind": "lease", "code": "DUT_BUSY" })),
                    );
                    return Err(self.attach_blocked_notice(
                        err,
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        0,
                        args.notify_on_blocked,
                    ));
                };
                let state = self.state.clone();
                let dut = args.dut_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    state.dut_acquire_control_with_session(&dut, holder, &session_name, wait_ms)
                })
                .await
                .map_err(|_| state_err("Lease wait worker failed"))?
            };
            let waited_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let grant = grant_result.map_err(|msg| {
                self.attach_blocked_notice(
                    state_err(&msg),
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    waited_ms,
                    args.notify_on_blocked,
                )
            })?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": grant.dut_id,
                "action": "acquire_lease",
                "leaseId": grant.lease_id,
                "generation": grant.generation,
                "expiresAtUnixMs": grant.expires_at_unix_ms,
                "acquiredAtUnixMs": grant.acquired_at_unix_ms,
                "sessionName": grant.session_name,
                "holder": grant.holder,
                "waitedMs": waited_ms,
            })));
        }
        if args.action == "renew_lease" {
            self.authorize_any_write(&principal.0, &args.dut_id)
                .map_err(|err| {
                    self.attach_blocked_notice(
                        err,
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        0,
                        args.notify_on_blocked,
                    )
                })?;
            let Some(lease_id) = args
                .lease_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(rmcp::ErrorData::invalid_params(
                    "leaseId is required for action=renew_lease",
                    None,
                ));
            };
            self.ensure_holder_owned(&principal.0, &args.dut_id, lease_id)
                .map_err(|err| {
                    self.attach_blocked_notice(
                        err,
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        0,
                        args.notify_on_blocked,
                    )
                })?;
            let grant = self
                .state
                .dut_renew_control(&args.dut_id, lease_id)
                .map_err(|msg| {
                    self.attach_blocked_notice(
                        state_err(&msg),
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        0,
                        args.notify_on_blocked,
                    )
                })?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": grant.dut_id,
                "action": "renew_lease",
                "leaseId": grant.lease_id,
                "generation": grant.generation,
                "expiresAtUnixMs": grant.expires_at_unix_ms,
                "acquiredAtUnixMs": grant.acquired_at_unix_ms,
                "sessionName": grant.session_name,
                "holder": grant.holder,
            })));
        }
        if args.action == "release_lease" {
            self.authorize_any_write(&principal.0, &args.dut_id)?;
            let Some(lease_id) = args
                .lease_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(rmcp::ErrorData::invalid_params(
                    "leaseId is required for action=release_lease",
                    None,
                ));
            };
            self.ensure_holder_owned(&principal.0, &args.dut_id, lease_id)?;
            self.state
                .dut_release_control(&args.dut_id, lease_id)
                .map_err(|e| state_err(&e))?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": args.dut_id,
                "action": "release_lease",
                "released": true,
            })));
        }

        let required_permission = match args.action.as_str() {
            "power_on" | "power_off" | "power_cycle" | "power_key_short" | "power_key_long" => {
                DutAction::Power
            }
            "reset" => DutAction::Reset,
            "enter_download" | "custom_key" | "relay_test" => DutAction::Relay,
            _ => {
                return Err(rmcp::ErrorData::invalid_params(
                    "action must be one of: power_on, power_off, power_cycle, reset, power_key_short, power_key_long, enter_download, custom_key, relay_test, acquire_lease, renew_lease, release_lease",
                    Some(serde_json::json!({ "code": "INVALID_ACTION" })),
                ));
            }
        };
        self.authorize(&principal.0, &args.dut_id, required_permission)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let (identity, _lease_guard, waited_ms) = self
            .acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                &action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?;
        let dut_info = self.state.dut_info(&args.dut_id);
        if let Some(err) = relay_config_err(&args.action, args.key_id.as_deref(), dut_info.as_ref())
        {
            return Err(err);
        }
        let state = self.state.clone();
        let dut_id = args.dut_id.clone();
        let action = args.action.clone();
        let hold_ms = args.hold_ms.unwrap_or(1_500).clamp(200, 10_000);
        let off_ms = args.off_ms.unwrap_or(1_500).clamp(200, 10_000);
        let channel = args.channel;
        let key_id = args.key_id.clone();

        let result = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, ControlExecErr> {
            match action.as_str() {
                "power_on" => {
                    let args_json = serde_json::json!({ "on": true }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power", &args_json);
                    state.control_power(&dut_id, true, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "waitedMs": waited_ms }))
                }
                "power_off" => {
                    let args_json = serde_json::json!({ "on": false }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power", &args_json);
                    state.control_power(&dut_id, false, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "waitedMs": waited_ms }))
                }
                "power_cycle" => {
                    let args_json = serde_json::json!({ "offMs": off_ms }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power_cycle", &args_json);
                    state.control_power_cycle(&dut_id, off_ms, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "offMs": off_ms, "waitedMs": waited_ms }))
                }
                "reset" => {
                    let tok = state.approval_issue(&dut_id, "control.reset", "{}");
                    state.control_reset(&dut_id, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "waitedMs": waited_ms }))
                }
                "power_key_short" => {
                    let args_json = serde_json::json!({ "long_press": false }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power_key", &args_json);
                    state.control_power_key(&dut_id, false, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "waitedMs": waited_ms }))
                }
                "power_key_long" => {
                    let args_json = serde_json::json!({ "long_press": true }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power_key", &args_json);
                    state.control_power_key(&dut_id, true, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "waitedMs": waited_ms }))
                }
                "enter_download" => {
                    let args_json = serde_json::json!({ "holdMs": hold_ms }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.enter_download", &args_json);
                    state.control_enter_download(&dut_id, hold_ms, &tok.token, identity)?;
                    Ok(serde_json::json!({
                        "ok": true,
                        "dutId": dut_id,
                        "action": action,
                        "holdMs": hold_ms,
                        "waitedMs": waited_ms
                    }))
                }
                "custom_key" => {
                    let Some(key_id) = key_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                        return Err("keyId is required for action=custom_key".into());
                    };
                    let args_json = serde_json::json!({ "keyId": key_id, "holdMs": hold_ms }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.custom_key", &args_json);
                    state.control_custom_key(&dut_id, key_id, hold_ms, &tok.token, identity)?;
                    Ok(serde_json::json!({ "ok": true, "dutId": dut_id, "action": action, "keyId": key_id, "holdMs": hold_ms, "waitedMs": waited_ms }))
                }
                "relay_test" => {
                    let Some(ch) = channel.filter(|ch| *ch > 0) else {
                        return Err("channel (>= 1) is required for action=relay_test".into());
                    };
                    let args_json = serde_json::json!({ "channel": ch }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.test", &args_json);
                    let report = state.relay_test(&dut_id, ch, &tok.token, identity)?;
                    let ok = report.on_ok && report.off_ok;
                    Ok(serde_json::json!({
                        "ok": ok,
                        "dutId": dut_id,
                        "action": action,
                        "channel": ch,
                        "before": report.before,
                        "onOk": report.on_ok,
                        "offOk": report.off_ok,
                        "after": report.after,
                        "waitedMs": waited_ms,
                    }))
                }
                _ => Err("unsupported action".into()),
            }
        })
        .await
        .map_err(|_| state_err("Control worker failed"))?
        .map_err(|err| match err {
            ControlExecErr::Rpc(rpc) => *rpc,
            ControlExecErr::Msg(msg) => control_exec_err(&args.action, dut_info.as_ref(), &msg),
        })?;

        Ok(Json(result))
    }

    #[tool(
        name = "flash_list",
        description = "Read-only, stateless query of connected flashing devices using the selected (or DUT-bound) FlashDriver adapter. Returns inDownload, driver, socVendor, targetId (when unambiguous), ambiguous, devices, and candidates. Compare snapshots before and after entering download mode to disambiguate multi-board benches.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn flash_list(
        &self,
        Parameters(args): Parameters<FlashListArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        self.authorize_read(&principal.0, &args.dut_id)?;
        let state = self.state.clone();
        let dut_id = args.dut_id.clone();
        let preset_id = args.preset_id.clone();
        let (out, preset, resolution) = tokio::task::spawn_blocking(move || {
            let preset = state
                .flash_preset_config(Some(&dut_id), preset_id.as_deref())
                .unwrap_or_else(duthub_core::model::FlashToolPreset::builtin_rockchip_upgrade_tool);
            let out = state.flash_list_for_dut(&dut_id, preset_id.as_deref())?;
            let driver = duthub_flash::driver_for(preset.driver).map_err(|e| e.to_string())?;
            let devices = driver.parse_devices(&out.stdout, &out.stderr);
            let resolution = duthub_flash::select_flash_target(devices, None);
            Ok::<_, String>((out, preset, resolution))
        })
        .await
        .map_err(|_| state_err("Flash list worker failed"))?
        .map_err(|err| state_err(&err))?;
        let spec = duthub_flash::driver_for(preset.driver)
            .map_err(|e| state_err(&e.to_string()))?
            .spec();
        let excluded: Vec<_> = resolution.devices.iter().filter(|d| !d.flashable).collect();
        Ok(Json(serde_json::json!({
            "ok": out.exit_code == Some(0),
            "dutId": args.dut_id,
            "presetId": preset.id,
            "driver": spec.kind.id(),
            "socVendor": spec.soc_vendor,
            "inDownload": resolution.in_download,
            "targetId": resolution.target_id,
            "selectionSource": resolution.selection_source,
            "ambiguous": resolution.ambiguous,
            "devices": resolution.devices,
            "candidates": resolution.candidates,
            "excluded": excluded,
            "exitCode": out.exit_code,
            "stdout": out.stdout,
            "stderr": out.stderr,
            "elapsedMs": out.elapsed_ms,
        })))
    }

    #[tool(
        name = "flash_update",
        description = "Flash a staged firmware image (DUT private 'image/<name>', shared ancestor 'domain:<domainId>/image/<name>', or bare '<name>' resolved nearest-first) to the DUT using its configured FlashDriver adapter. Runs a stateless flash_list preflight before entering Protected state; fails closed on zero, ambiguous, or unmatched targets without locking the DUT.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn flash_update(
        &self,
        Parameters(args): Parameters<FlashUpdateArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let action_label = "flash_update".to_owned();
        self.authorize(&principal.0, &args.dut_id, DutAction::Flash)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let (identity, _lease_guard, waited_ms) = self
            .acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                &action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?;
        let dut_info = self.state.dut_info(&args.dut_id);
        let state = self.state.clone();
        let access = self.access.clone();
        let dut_id = args.dut_id.clone();
        let file_id = args.file_id.clone();
        let preset_id = args.preset_id.clone();
        let target_id = args.target_id.clone();
        let had_explicit_lease = args
            .lease_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        let result = tokio::task::spawn_blocking(move || -> Result<serde_json::Value, ControlExecErr> {
            let fid = file_id.trim();
            if fid.is_empty() {
                return Err("INVALID_FILE_ID: fileId is required for flash_update. Call dut_files(category=\"image\") or domain_files() and pass e.g. \"image/update.img\", \"update.img\", or \"domain:<domainId>/image/update.img\".".into());
            }
            let parsed_ref = match duthub_core::domain_artifacts::parse_image_ref(fid) {
                Ok(parsed) => parsed,
                Err(err) => {
                    return Err(ControlExecErr::Msg(format!("INVALID_FILE_ID: {err}")));
                }
            };
            let topology = state.domain_topology();
            // Check active upload races BEFORE image existence lookup so an in-flight
            // staging upload reports UPLOAD_IN_PROGRESS instead of IMAGE_NOT_FOUND.
            let pre_busy = access.as_ref().is_some_and(|ctx| match parsed_ref {
                duthub_core::domain_artifacts::ImageRef::DomainExplicit {
                    domain_id,
                    filename,
                } => ctx.is_domain_upload_active(domain_id, filename),
                duthub_core::domain_artifacts::ImageRef::DutPrivate(filename) => {
                    ctx.is_upload_active(&dut_id, filename)
                }
                duthub_core::domain_artifacts::ImageRef::Bare(filename) => {
                    ctx.is_upload_active(&dut_id, filename)
                        || topology
                            .ancestors_of_dut(&dut_id)
                            .iter()
                            .any(|dom_id| ctx.is_domain_upload_active(dom_id, filename))
                }
            });
            if pre_busy {
                return Err(ControlExecErr::Msg(format!(
                    "UPLOAD_IN_PROGRESS: '{fid}' is currently being uploaded; wait for the upload to complete before flashing it."
                )));
            }
            // Pre-check private or inherited shared image BEFORE entering Protected state.
            let mut resolved_scope: Option<duthub_core::domain_artifacts::ResolvedImage> = None;
            if let (Some(root), Some(dut)) = (state.dut_artifact_root(), state.dut_info(&dut_id)) {
                match duthub_core::domain_artifacts::resolve_dut_or_inherited_image(
                    &root,
                    &dut.dut_id,
                    &dut.name,
                    &topology,
                    fid,
                ) {
                    Ok(resolved) => {
                        let upload_busy =
                            access.as_ref().is_some_and(|ctx| match &resolved.scope {
                                duthub_core::domain_artifacts::ImageSourceScope::Dut(id) => {
                                    ctx.is_upload_active(id, &resolved.basename)
                                }
                                duthub_core::domain_artifacts::ImageSourceScope::Domain {
                                    domain_id,
                                    ..
                                } => ctx.is_domain_upload_active(domain_id, &resolved.basename),
                            });
                        if upload_busy {
                            return Err(ControlExecErr::Msg(format!(
                                "UPLOAD_IN_PROGRESS: '{}' is currently being uploaded; wait for the upload to complete before flashing it.",
                                resolved.canonical_file_id
                            )));
                        }
                        resolved_scope = Some(resolved);
                    }
                    Err(duthub_core::domain_artifacts::ResolveImageError::DomainUnauthorized {
                        domain_id,
                        dut_id: target_dut,
                    }) => {
                        return Err(ControlExecErr::Msg(format!(
                            "DOMAIN_IMAGE_UNAUTHORIZED: domain '{domain_id}' is not an ancestor of DUT '{target_dut}'."
                        )));
                    }
                    Err(err) => {
                        let mut available: Vec<String> = duthub_core::dut_artifacts::list_files(
                            &root, &dut.dut_id, &dut.name,
                        )
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|f| {
                            f.id.starts_with("image/")
                                || f.id.starts_with("images/data/")
                                || (!f.id.contains('/')
                                    && duthub_core::dut_artifacts::is_allowed_image_extension(&f.id))
                        })
                        .map(|f| f.id)
                        .collect();
                        for dom_id in topology.ancestors_of_dut(&dut_id) {
                            if let Some(folder) = state.domain_folder_name(&dom_id)
                                && let Ok(imgs) = duthub_core::domain_artifacts::list_domain_images(
                                    &root, &dom_id, &folder,
                                )
                            {
                                available.extend(imgs.into_iter().map(|img| img.id));
                            }
                        }
                        let list_hint = if available.is_empty() {
                            "no images staged; upload via PUT /dut/<dutId>/image/<file> or PUT /domain/<domainId>/image/<file>".to_owned()
                        } else {
                            format!("available images: [{}]", available.join(", "))
                        };
                        return Err(ControlExecErr::Msg(format!(
                            "IMAGE_NOT_FOUND: {err} ({list_hint})."
                        )));
                    }
                }
            } else {
                let target_basename = fid.rsplit(['/', '\\']).next().unwrap_or(fid);
                if access
                    .as_ref()
                    .is_some_and(|ctx| ctx.is_upload_active(&dut_id, target_basename))
                {
                    return Err(ControlExecErr::Msg(format!(
                        "UPLOAD_IN_PROGRESS: '{fid}' is currently being uploaded; wait for the upload to complete before flashing it."
                    )));
                }
            }
            let presets = state.flash_presets();
            let resolved_preset = preset_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    presets
                        .iter()
                        .find(|p| p.is_default)
                        .or_else(|| presets.first())
                        .map(|p| p.id.clone())
                });
            let preset_cfg = state
                .flash_preset_config(Some(&dut_id), preset_id.as_deref())
                .unwrap_or_else(duthub_core::model::FlashToolPreset::builtin_rockchip_upgrade_tool);
            let driver = duthub_flash::driver_for(preset_cfg.driver)
                .map_err(|e| ControlExecErr::Msg(e.to_string()))?;
            let driver_id = driver.spec().kind.id();
            // Stateless preflight BEFORE entering Protected state so missing, excluded, or
            // ambiguous targets fail closed without holding Protected exclusion.
            let preflight = state
                .flash_list_for_dut(&dut_id, preset_id.as_deref())
                .map_err(|err| {
                    ControlExecErr::Rpc(Box::new(rmcp::ErrorData::new(
                        rmcp::model::ErrorCode(-32000),
                        format!(
                            "FLASH_PREFLIGHT_FAILED: flash_list failed before entering protected flash: {err}"
                        ),
                        Some(serde_json::json!({
                            "kind": "precondition",
                            "code": "FLASH_PREFLIGHT_FAILED",
                            "dutId": dut_id,
                            "action": "flash_update",
                            "presetId": resolved_preset,
                            "driver": driver_id,
                            "hint": "Verify flash preset configuration and executable path before retrying; the DUT was NOT locked.",
                        })),
                    )))
                })?;
            let explicit_target = target_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let devices = driver.parse_devices(&preflight.stdout, &preflight.stderr);
            let resolution = duthub_flash::select_flash_target(devices, explicit_target);
            if let Some(req) = explicit_target
                && resolution.selected.is_none()
            {
                return Err(ControlExecErr::Rpc(Box::new(flash_target_not_found_error(
                    &dut_id,
                    resolved_preset.as_deref(),
                    driver_id,
                    req,
                    &resolution,
                ))));
            }
            if resolution.ambiguous {
                return Err(ControlExecErr::Rpc(Box::new(flash_ambiguous_device_error(
                    &dut_id,
                    resolved_preset.as_deref(),
                    driver_id,
                    &resolution,
                ))));
            }
            if resolution.selected.is_none() {
                return Err(ControlExecErr::Rpc(Box::new(flash_not_in_download_error(
                    &dut_id,
                    resolved_preset.as_deref(),
                    driver_id,
                    dut_info.as_ref(),
                    &preflight,
                    &resolution,
                ))));
            }
            // Re-check active uploads immediately before entering Protected to close
            // the TOCTOU window during flash_list_for_dut preflight.
            let post_busy = access.as_ref().is_some_and(|ctx| {
                if let Some(resolved) = resolved_scope.as_ref() {
                    match &resolved.scope {
                        duthub_core::domain_artifacts::ImageSourceScope::Dut(id) => {
                            ctx.is_upload_active(id, &resolved.basename)
                        }
                        duthub_core::domain_artifacts::ImageSourceScope::Domain {
                            domain_id,
                            ..
                        } => ctx.is_domain_upload_active(domain_id, &resolved.basename),
                    }
                } else {
                    match parsed_ref {
                        duthub_core::domain_artifacts::ImageRef::DomainExplicit {
                            domain_id,
                            filename,
                        } => ctx.is_domain_upload_active(domain_id, filename),
                        duthub_core::domain_artifacts::ImageRef::DutPrivate(filename) => {
                            ctx.is_upload_active(&dut_id, filename)
                        }
                        duthub_core::domain_artifacts::ImageRef::Bare(filename) => {
                            ctx.is_upload_active(&dut_id, filename)
                                || topology
                                    .ancestors_of_dut(&dut_id)
                                    .iter()
                                    .any(|dom_id| ctx.is_domain_upload_active(dom_id, filename))
                        }
                    }
                }
            });
            if post_busy {
                return Err(ControlExecErr::Msg(format!(
                    "UPLOAD_IN_PROGRESS: '{fid}' started uploading during preflight; wait for the upload to complete before flashing it."
                )));
            }
            let selected_target = resolution.target_id.clone();
            let target_basename = fid.rsplit(['/', '\\']).next().unwrap_or(fid);
            let protected = if let Some(ctx) = &access {
                ctx.lease
                    .enter_protected_with_file(
                        &dut_id,
                        &format!("flash_update {fid}"),
                        Some(target_basename),
                    )
                    .map_err(|err| {
                        ControlExecErr::Rpc(Box::new(rmcp::ErrorData::new(
                            rmcp::model::ErrorCode(-32000),
                            format!("LEASE_ERROR: cannot enter protected flash state: {err}"),
                            Some(serde_json::json!({
                                "kind": "lease",
                                "code": "LEASE_ERROR",
                                "dutId": dut_id,
                                "action": "flash_update",
                                "hint": "Re-acquire a valid lease before retrying flash_update.",
                            })),
                        )))
                    })?;
                true
            } else {
                false
            };
            let protected_guard = ProtectedFlashGuard {
                lease: protected
                    .then(|| access.as_ref().map(|ctx| ctx.lease.as_ref()))
                    .flatten(),
                dut_id: &dut_id,
            };
            let outcome = state.flash_update_target(
                &dut_id,
                fid,
                preset_id.as_deref(),
                selected_target.as_deref(),
                identity,
            );
            drop(protected_guard);
            let out = outcome?;
            let ok = out.exit_code == Some(0);
            let lease_released = protected && had_explicit_lease;
            Ok(serde_json::json!({
                "ok": ok,
                "dutId": dut_id,
                "fileId": fid,
                "presetId": resolved_preset,
                "driver": driver_id,
                "targetId": selected_target,
                "selectionSource": resolution.selection_source,
                "exitCode": out.exit_code,
                "elapsedMs": out.elapsed_ms,
                "stdout": out.stdout,
                "stderr": out.stderr,
                "waitedMs": waited_ms,
                "leaseReleasedAfterProtected": lease_released,
                "nextActionHint": if !ok {
                    "Flash failed (protected state released; DUT is ready). Inspect exitCode, stdout, stderr, and serial_read / flash_list to decide whether to retry, switch image, or call notify_user."
                } else if lease_released {
                    "The exclusive lease was released when protected flash ended. Verify boot via serial_read / adb_exec; if the board remains in download mode, acquire a lease and use dut_control(action=\"reset\"|\"power_cycle\") as appropriate."
                } else {
                    "Verify boot via serial_read / adb_exec; if the board remains in download mode, use dut_control(action=\"reset\"|\"power_cycle\") as appropriate, then release_lease."
                },
            }))
        })
        .await
        .map_err(|_| state_err("Flash update worker failed"))?
        .map_err(|err| match err {
            ControlExecErr::Rpc(rpc) => *rpc,
            ControlExecErr::Msg(msg) => state_err(&msg),
        })?;

        Ok(Json(result))
    }

    #[tool(
        name = "adb_exec",
        description = "通过绑定 DUT 的 ADB 序列号在目标开发板上调试（仅用户配置监听器且具 adb 权限，参数 camelCase）。op 支持 shell | reboot | reboot_loader | logcat | push | pull。示例：① {\"dutId\":\"<id>\",\"op\":\"shell\",\"command\":\"uname -a\"}；② {\"dutId\":\"<id>\",\"op\":\"reboot_loader\"}（直接切入引导/下载模式）；③ {\"dutId\":\"<id>\",\"op\":\"pull\",\"remotePath\":\"/proc/cmdline\",\"fileId\":\"cmdline.txt\"}（文件严格限定在 DUT 目录内，返回 resourceUri）。绝不执行宿主机命令。",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn adb_exec(
        &self,
        Parameters(args): Parameters<AdbExecArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        const MAX_CMD_BYTES: usize = 2048;
        if !matches!(
            args.op.as_str(),
            "shell" | "reboot" | "reboot_loader" | "logcat" | "push" | "pull"
        ) {
            return Err(rmcp::ErrorData::invalid_params(
                "op must be one of: shell, reboot, reboot_loader, logcat, push, pull",
                Some(serde_json::json!({ "code": "INVALID_OP" })),
            ));
        }
        if args.op == "shell" {
            let cmd = args.command.as_deref().map_or_default(str::trim);
            if cmd.is_empty() || cmd.len() > MAX_CMD_BYTES {
                return Err(rmcp::ErrorData::invalid_params(
                    "command (1..=2048 bytes) is required when op == \"shell\"",
                    None,
                ));
            }
        }
        if matches!(args.op.as_str(), "push" | "pull") {
            let fid = args.file_id.as_deref().map_or_default(str::trim);
            let remote = args.remote_path.as_deref().map_or_default(str::trim);
            if fid.is_empty() || remote.is_empty() {
                return Err(rmcp::ErrorData::invalid_params(
                    "fileId and remotePath are required for push/pull",
                    None,
                ));
            }
        }
        let action_label = format!("adb_exec({})", args.op);
        self.authorize(&principal.0, &args.dut_id, DutAction::Adb)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let is_read_only = matches!(args.op.as_str(), "logcat" | "pull");
        let (identity, _lease_guard, waited_ms) = if is_read_only {
            (WriteIdentity::agent(None, None), None, 0)
        } else {
            self.acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                &action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?
        };
        let timeout_ms = args.timeout_ms.unwrap_or(15_000).clamp(500, 30_000);
        let state = self.state.clone();
        let dut_id = args.dut_id.clone();
        let op = args.op.clone();
        let command = args.command.clone();
        let file_id = args.file_id.clone();
        let remote_path = args.remote_path.clone();

        let out = tokio::task::spawn_blocking(move || {
            state.adb_exec(
                &dut_id,
                &op,
                command.as_deref(),
                file_id.as_deref(),
                remote_path.as_deref(),
                timeout_ms,
                identity,
            )
        })
        .await
        .map_err(|_| state_err("ADB worker failed"))?
        .map_err(|err| self.adb_exec_err(&args.dut_id, &err))?;

        let mut payload = serde_json::json!({
            "ok": out.exit_code == Some(0),
            "dutId": args.dut_id,
            "op": args.op,
            "exitCode": out.exit_code,
            "elapsedMs": out.elapsed_ms,
            "waitedMs": waited_ms,
            "stdout": out.stdout,
            "stderr": out.stderr,
        });
        if args.op == "pull"
            && out.exit_code == Some(0)
            && let Some(fid) = args
                .file_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            payload["fileId"] = serde_json::json!(fid);
            payload["resourceUri"] =
                serde_json::json!(format!("duthub://dut/{}/files/{fid}", args.dut_id));
        }
        Ok(Json(payload))
    }

    #[tool(
        name = "serial_exec",
        description = "Send commands or validated logical keys to a DUT serial console, add `[mark]` log boundaries, run prompt-aware interactions (`waitForPrompt`, `promptRegex`, `autoPage`, `raw`, `wake`, `commandTag`, sequential `commands` batching under one lease) with early interactive `subPrompt` return and `--More--` auto-pagination, or run reboot+repeat-keys boot interception (`reboot`: soft|reset|powerCycle|download). Matches device output only (`[TX] ` echoes are ignored). Returns `matchedBy`, `matchedPrompt`, `subPrompt`, `bytesObserved`, `stalled`, `durationMs`, and `screenTail` on timeout/stall.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn serial_exec(
        &self,
        Parameters(args): Parameters<SerialExecArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        const MAX_SERIAL_PAYLOAD_BYTES: usize = 4096;
        const MAX_PATTERN_CHARS: usize = 256;
        const MAX_CAPTURED_BYTES: usize = 64 * 1024;

        let reboot = args.reboot;
        if reboot == Some(RebootTrigger::Soft)
            && args
                .reboot_command
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            && args.text.as_deref().is_some_and(|s| !s.is_empty())
        {
            return Err(rmcp::ErrorData::invalid_params(
                "specify either rebootCommand or text for reboot: \"soft\", not both",
                Some(serde_json::json!({ "code": "INVALID_REBOOT" })),
            ));
        }

        let batch_commands = args.commands.as_deref().filter(|cmds| !cmds.is_empty());
        if let Some(cmds) = batch_commands {
            if cmds.len() > crate::prompt::MAX_BATCH_COMMANDS {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "commands exceeds maximum of {} entries",
                        crate::prompt::MAX_BATCH_COMMANDS
                    ),
                    None,
                ));
            }
            if reboot.is_some() || args.wait_for.is_some() || args.text.is_some() {
                return Err(rmcp::ErrorData::invalid_params(
                    "commands cannot be combined with text, waitFor, or reboot",
                    None,
                ));
            }
            for cmd in cmds {
                if cmd.len() > MAX_SERIAL_PAYLOAD_BYTES {
                    return Err(rmcp::ErrorData::invalid_params(
                        format!("command exceeds {MAX_SERIAL_PAYLOAD_BYTES} bytes"),
                        None,
                    ));
                }
            }
        }

        let prompt_mode = args.wait_for_prompt
            || args
                .prompt_regex
                .as_deref()
                .is_some_and(|pat| !pat.is_empty())
            || batch_commands.is_some();
        let prompt_re = if prompt_mode {
            let pat = args
                .prompt_regex
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::prompt::DEFAULT_PROMPT_PATTERN);
            Some(compile_bounded_regex(pat, "promptRegex")?)
        } else {
            None
        };
        let auto_page = args.auto_page.unwrap_or(true);

        let encoded_keys = match args.keys.as_deref() {
            Some(keys) if !keys.is_empty() => {
                Some(crate::keys::encode_logical_keys(keys).map_err(|msg| {
                    rmcp::ErrorData::invalid_params(
                        msg,
                        Some(serde_json::json!({ "code": "INVALID_KEY" })),
                    )
                })?)
            }
            _ => None,
        };
        let keys_sent_count = args.keys.as_ref().map_or(0, Vec::len);

        let needs_write = args.text.is_some()
            || batch_commands.is_some()
            || args.wake
            || encoded_keys.is_some()
            || args.send.is_some()
            || args.then_send.is_some()
            || args.wait_for.is_some();
        let needs_mark_only = args.mark_label.is_some()
            && !needs_write
            && reboot.is_none()
            && args.command_tag.is_none();

        if needs_mark_only {
            self.authorize_read(&principal.0, &args.dut_id)?;
            let label = args.mark_label.as_deref().unwrap_or_default().trim();
            if label.is_empty() {
                return Err(rmcp::ErrorData::invalid_params(
                    "markLabel cannot be empty",
                    None,
                ));
            }
            self.state
                .log_mark(&args.dut_id, label)
                .map_err(|e| state_err(&e))?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": args.dut_id,
                "marked": label,
            })));
        }

        // A reboot or commandTag toggle on its own is a complete call.
        if !needs_write && reboot.is_none() && args.command_tag.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                "provide at least one of text, commands, wake, keys, waitFor, send, reboot, markLabel, or commandTag",
                None,
            ));
        }

        for (field, payload) in [
            ("text", args.text.as_deref()),
            ("send", args.send.as_deref()),
            ("thenSend", args.then_send.as_deref()),
        ] {
            if let Some(p) = payload
                && p.len() > MAX_SERIAL_PAYLOAD_BYTES
            {
                return Err(rmcp::ErrorData::invalid_params(
                    format!("{field} exceeds {MAX_SERIAL_PAYLOAD_BYTES} bytes"),
                    None,
                ));
            }
        }
        for (field, pat) in [
            ("waitFor", args.wait_for.as_deref()),
            ("expect", args.expect.as_deref()),
        ] {
            if let Some(p) = pat
                && p.chars().count() > MAX_PATTERN_CHARS
            {
                return Err(rmcp::ErrorData::invalid_params(
                    format!("{field} exceeds {MAX_PATTERN_CHARS} chars"),
                    None,
                ));
            }
        }
        let expect_regex = match args.expect_regex.as_deref().filter(|s| !s.is_empty()) {
            Some(pat) => Some(compile_bounded_regex(pat, "expectRegex")?),
            None => None,
        };

        let action_label = reboot.map_or("serial_exec", RebootTrigger::notice_action);
        self.authorize(&principal.0, &args.dut_id, DutAction::SerialWrite)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        // A hardware reboot needs the grant of the channel it drives; the
        // soft reboot is just another serial write.
        if let Some(grant) = reboot.and_then(RebootTrigger::extra_grant) {
            self.authorize(&principal.0, &args.dut_id, grant)
                .map_err(|err| {
                    self.attach_blocked_notice(
                        err,
                        &principal.0,
                        &args.dut_id,
                        action_label,
                        0,
                        args.notify_on_blocked,
                    )
                })?;
        }

        if let Some(req_id) = args.request_id.as_deref() {
            if req_id.is_empty()
                || req_id.len() > 128
                || !req_id.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err(rmcp::ErrorData::invalid_params(
                    "requestId must be 1..=128 printable ASCII characters",
                    None,
                ));
            }
            let credential = match &principal.0 {
                Principal::Agent { credential_id, .. } => format!("agent:{credential_id}"),
                Principal::LocalAdmin => "local-admin".into(),
            };
            let key = (credential, args.dut_id.clone(), req_id.to_owned());
            let fingerprint_src = format!(
                "{:?}|{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
                reboot,
                args.off_ms,
                args.hold_ms,
                args.reboot_command.as_deref().unwrap_or_default(),
                args.text.as_deref().unwrap_or_default(),
                args.keys,
                args.keys_repeat_ms,
                args.wait_for,
                args.send,
                args.then_send,
                args.command_tag
            );
            let digest: [u8; 32] = Sha256::digest(fingerprint_src.as_bytes()).into();
            let mut receipts = duthub_core::util::lock_unpoisoned(&self.write_receipts);
            receipts.retain(|_, receipt| receipt.accepted_at.elapsed() < WRITE_RECEIPT_TTL);
            if let Some(receipt) = receipts.get(&key) {
                if receipt.text_digest != digest {
                    return Err(rmcp::ErrorData::invalid_params(
                        "requestId was already used with a different serial payload",
                        Some(serde_json::json!({ "code": "REQUEST_ID_CONFLICT" })),
                    ));
                }
                return Ok(Json(serde_json::json!({
                    "ok": true,
                    "dutId": args.dut_id,
                    "status": "queued",
                    "requestId": req_id,
                    "replayed": true,
                })));
            }
            if receipts.len() >= WRITE_RECEIPT_LIMIT {
                return Err(rmcp::ErrorData::new(
                    rmcp::model::ErrorCode(-32000),
                    "Serial receipt cache full; retry later",
                    Some(serde_json::json!({ "code": "RECEIPT_BUSY" })),
                ));
            }
            receipts.insert(
                key,
                WriteReceipt {
                    text_digest: digest,
                    accepted_at: Instant::now(),
                },
            );
        }

        if let Some(label) = args
            .mark_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.state
                .log_mark(&args.dut_id, label)
                .map_err(|e| state_err(&e))?;
        }

        let (identity, _lease_guard, waited_ms) = self
            .acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?;
        if let Some(enabled) = args.command_tag {
            self.state
                .set_highlight_agent_commands(&args.dut_id, enabled)
                .map_err(|e| state_err(&e))?;
            if !needs_write && reboot.is_none() {
                return Ok(Json(serde_json::json!({
                    "ok": true,
                    "dutId": args.dut_id,
                    "commandTag": enabled,
                    "waitedMs": waited_ms,
                })));
            }
        }
        let timeout_ms = args.timeout_ms.unwrap_or(5_000).clamp(200, 30_000);
        let settle_window = args
            .settle_ms
            .map(|ms| Duration::from_millis(ms.clamp(200, 5_000)));
        let stall_threshold =
            Duration::from_millis(args.stall_timeout_ms.unwrap_or(3_000).clamp(200, 30_000));
        let exec_started = Instant::now();
        let deadline = exec_started + Duration::from_millis(timeout_ms);

        // Sequential multi-command execution under one acquired lease.
        if let Some(cmds) = batch_commands {
            let compiled_prompt = prompt_re.as_ref().expect("prompt_re compiled for commands");
            let mut batch_stripper = crate::keys::AnsiStreamStripper::new();
            let mut cursor = match self.state.serial_read(&args.dut_id, 0, usize::MAX) {
                Some(res) => {
                    for line in &res.lines {
                        if !line.is_tx {
                            batch_stripper.feed_discard(&line.text);
                        }
                    }
                    res.last_seq
                }
                None => 0,
            };
            let mut results = Vec::with_capacity(cmds.len());
            for cmd in cmds {
                let cmd_started = Instant::now();
                let cmd_deadline = Instant::now() + Duration::from_millis(timeout_ms);
                let echoed_cmd = if args.raw {
                    self.state
                        .serial_write_raw(&args.dut_id, cmd.as_bytes(), identity.clone())
                        .map_err(|e| state_err(&e))?;
                    std::borrow::Cow::Borrowed(cmd.as_str())
                } else {
                    let (wire_cmd, osc_highlight) = self.format_agent_command(&args.dut_id, cmd);
                    self.state
                        .serial_write_highlighted(
                            &args.dut_id,
                            &wire_cmd,
                            identity.clone(),
                            osc_highlight,
                        )
                        .map_err(|e| state_err(&e))?;
                    wire_cmd
                };
                let outcome = self
                    .poll_until_prompt(
                        &args.dut_id,
                        &identity,
                        &mut cursor,
                        &mut batch_stripper,
                        &echoed_cmd,
                        compiled_prompt,
                        auto_page,
                        cmd_deadline,
                        MAX_CAPTURED_BYTES,
                    )
                    .await?;
                let stop_early =
                    outcome.timed_out || outcome.sub_prompt.is_some() || outcome.truncated;
                let cmd_duration_ms =
                    u64::try_from(cmd_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                results.push(serde_json::json!({
                    "command": cmd,
                    "output": outcome.output,
                    "matchedPrompt": outcome.matched_prompt,
                    "subPrompt": outcome.sub_prompt,
                    "matchedBy": outcome.matched_by,
                    "timedOut": outcome.timed_out,
                    "truncated": outcome.truncated,
                    "pagesAdvanced": outcome.pages_advanced,
                    "durationMs": cmd_duration_ms,
                }));
                if stop_early {
                    break;
                }
            }
            let total_duration_ms =
                u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let mut batch_resp = serde_json::json!({
                "ok": true,
                "dutId": args.dut_id,
                "waitedMs": waited_ms,
                "durationMs": total_duration_ms,
                "completedCount": results.len(),
                "totalCount": cmds.len(),
                "results": results,
                "lastSeq": cursor,
            });
            if let Some(enabled) = args.command_tag {
                batch_resp["commandTag"] = serde_json::json!(enabled);
            }
            return Ok(Json(batch_resp));
        }

        // Bookmark the current sequence AND prime stateful ANSI/OSC strippers BEFORE
        // waking, resetting, or writing so mid-OSC 3008 sequences opened before `cursor`
        // never leak into wait/expect matching or returned output.
        let mut ansi_stripper = crate::keys::AnsiStreamStripper::new();
        let mut osc_stripper = crate::keys::AnsiStreamStripper::new_osc_only();
        let mut cursor = match self.state.serial_read(&args.dut_id, 0, usize::MAX) {
            Some(res) => {
                for line in &res.lines {
                    if !line.is_tx {
                        ansi_stripper.feed_discard(&line.text);
                        osc_stripper.feed_discard(&line.text);
                    }
                }
                res.last_seq
            }
            None => 0,
        };

        // Optional idle-console wake CR before waiting for a prompt/banner.
        let mut payload_dispatched = false;
        if args.wake {
            self.state
                .serial_write_raw(&args.dut_id, b"\r", identity.clone())
                .map_err(|e| state_err(&e))?;
            payload_dispatched = true;
        }
        let mut captured = String::new();
        // The serial stream also carries `[TX] ` annotations of what this side
        // wrote. They confirm a send but are not device output: matching on
        // them would let the agent's own `rockusb 0 mmc 0` satisfy
        // `expect: "rockusb"`, and counting them would hide a silent device.
        // `captured` keeps ANSI-stripped output; `device_no_osc` and `device_clean`
        // hold stripped device-only bytes for wait/expect matching without re-scanning.
        let mut device_no_osc = String::new();
        let mut device_clean = String::new();
        let append = |buffer: &mut String, text: &str| {
            if buffer.len() < MAX_CAPTURED_BYTES {
                let remaining = MAX_CAPTURED_BYTES - buffer.len();
                if text.len() <= remaining {
                    buffer.push_str(text);
                } else {
                    let mut cut = remaining;
                    while cut > 0 && !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    buffer.push_str(&text[..cut]);
                }
            }
        };
        let append_chunks = |state: &Arc<dyn McpState>,
                             dut_id: &str,
                             cursor: &mut u64,
                             ansi_st: &mut crate::keys::AnsiStreamStripper,
                             osc_st: &mut crate::keys::AnsiStreamStripper,
                             captured: &mut String,
                             dev_no_osc: &mut String,
                             dev_clean: &mut String|
         -> usize {
            let mut added_bytes = 0usize;
            if let Some(page) = state.serial_read(dut_id, *cursor, 400) {
                *cursor = page.last_seq;
                for line in page.lines {
                    if line.is_tx {
                        append(captured, &line.text);
                        continue;
                    }
                    added_bytes += line.text.len();
                    let no_osc = osc_st.push(&line.text);
                    let clean = ansi_st.push(&line.text);
                    append(captured, &clean);
                    append(dev_no_osc, &no_osc);
                    append(dev_clean, &clean);
                }
            }
            added_bytes
        };

        // Restart the board the way the caller asked. A hardware trigger
        // returns once the relay has acted, a soft trigger once the command
        // is queued; either way the boot loader's "hit any key" window can be
        // zero seconds long, so the first key must follow immediately.
        let mut reset_triggered = false;
        let mut reboot_triggered: Option<&'static str> = None;
        let mut soft_reboot_sent = false;
        let mut dispatched_cmd: Option<String> = None;
        match reboot {
            Some(RebootTrigger::Reset) => {
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let id_clone = identity.clone();
                tokio::task::spawn_blocking(move || {
                    let tok = state.approval_issue(&dut_id, "control.reset", "{}");
                    state.control_reset(&dut_id, &tok.token, id_clone)
                })
                .await
                .map_err(|_| state_err("Reset worker failed"))?
                .map_err(|e| state_err(&e))?;
                reset_triggered = true;
                reboot_triggered = Some("reset");
            }
            Some(RebootTrigger::PowerCycle) => {
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let id_clone = identity.clone();
                let off_ms = args.off_ms.unwrap_or(1_500).clamp(200, 10_000);
                tokio::task::spawn_blocking(move || {
                    let args_json = serde_json::json!({ "offMs": off_ms }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.power_cycle", &args_json);
                    state.control_power_cycle(&dut_id, off_ms, &tok.token, id_clone)
                })
                .await
                .map_err(|_| state_err("Power cycle worker failed"))?
                .map_err(|e| state_err(&e))?;
                reboot_triggered = Some("powerCycle");
            }
            Some(trigger @ RebootTrigger::Download) => {
                // Hold the download strap channel through a reset and release afterwards.
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let id_clone = identity.clone();
                let hold_ms = args.hold_ms.unwrap_or(1_500).clamp(200, 10_000);
                tokio::task::spawn_blocking(move || {
                    let args_json = serde_json::json!({ "holdMs": hold_ms }).to_string();
                    let tok = state.approval_issue(&dut_id, "control.enter_download", &args_json);
                    state.control_enter_download(&dut_id, hold_ms, &tok.token, id_clone)
                })
                .await
                .map_err(|_| state_err("Boot-strap worker failed"))?
                .map_err(|e| state_err(&e))?;
                reboot_triggered = Some(trigger.as_str());
            }
            Some(RebootTrigger::Soft) => {
                let command = args
                    .reboot_command
                    .clone()
                    .or_else(|| args.text.clone())
                    .unwrap_or_else(|| "reboot\r".to_owned());
                let (wire_cmd, osc_highlight) = self.format_agent_command(&args.dut_id, &command);
                self.state
                    .serial_write_highlighted(
                        &args.dut_id,
                        &wire_cmd,
                        identity.clone(),
                        osc_highlight,
                    )
                    .map_err(|e| state_err(&e))?;
                dispatched_cmd = Some(wire_cmd.into_owned());
                soft_reboot_sent = true;
                reboot_triggered = Some("soft");
                // The command already went out, so a board that stays silent
                // after it must be reported as stalled.
                payload_dispatched = true;
            }
            None => {}
        }

        // Keep pressing the key every 100 ms until the device shows the
        // prompt or the repeat budget runs out. Only a restart followed by
        // repeated keys makes sense: without a trigger the key is sent once.
        let mut keys_repeated = 0u32;
        let repeat_keys = encoded_keys.is_some() && reboot.is_some();
        let mut repeat_deadline: Option<Instant> = None;
        let mut next_key_at: Option<Instant> = None;
        if repeat_keys {
            let budget =
                Duration::from_millis(args.keys_repeat_ms.unwrap_or(3_000).clamp(500, 10_000));
            let now = Instant::now();
            repeat_deadline = Some(now + budget);
            if let Some(raw_keys) = encoded_keys.as_ref() {
                self.state
                    .serial_write_raw(&args.dut_id, raw_keys, identity.clone())
                    .map_err(|e| state_err(&e))?;
                keys_repeated += 1;
                next_key_at = Some(now + Duration::from_millis(100));
            }
        }

        let mut wait_matched = false;
        // Repeated keys already reached the board before any wait.
        payload_dispatched |= repeat_keys;
        if let Some(wait_for) = args.wait_for.as_deref().filter(|s| !s.is_empty()) {
            loop {
                let _ = append_chunks(
                    &self.state,
                    &args.dut_id,
                    &mut cursor,
                    &mut ansi_stripper,
                    &mut osc_stripper,
                    &mut captured,
                    &mut device_no_osc,
                    &mut device_clean,
                );
                if device_no_osc.contains(wait_for) {
                    wait_matched = true;
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                if let (Some(raw_keys), Some(until), Some(next_at)) =
                    (encoded_keys.as_ref(), repeat_deadline, next_key_at)
                    && now >= next_at
                    && now < until
                {
                    self.state
                        .serial_write_raw(&args.dut_id, raw_keys, identity.clone())
                        .map_err(|e| state_err(&e))?;
                    keys_repeated += 1;
                    next_key_at = Some(now + Duration::from_millis(100));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if wait_matched {
                if !repeat_keys && let Some(ref raw_keys) = encoded_keys {
                    self.state
                        .serial_write_raw(&args.dut_id, raw_keys, identity.clone())
                        .map_err(|e| state_err(&e))?;
                    payload_dispatched = true;
                }
                if args.send.is_some() || encoded_keys.is_none() {
                    let payload = args.send.as_deref().unwrap_or("\r");
                    let interactive_wait = crate::prompt::subprompt_re()
                        .is_match(wait_for)
                        .unwrap_or(false);
                    let (wire_payload, osc_highlight) = if interactive_wait {
                        (std::borrow::Cow::Borrowed(payload), false)
                    } else {
                        self.format_agent_command(&args.dut_id, payload)
                    };
                    self.state
                        .serial_write_highlighted(
                            &args.dut_id,
                            &wire_payload,
                            identity.clone(),
                            osc_highlight,
                        )
                        .map_err(|e| state_err(&e))?;
                    if args.send.is_some() {
                        dispatched_cmd = Some(wire_payload.into_owned());
                    }
                    payload_dispatched = true;
                }
            }
        } else {
            if repeat_keys
                && let Some(raw_keys) = encoded_keys.as_ref()
                && let Some(until) = repeat_deadline
            {
                let repeat_end = until.min(deadline);
                loop {
                    let now = Instant::now();
                    if now >= repeat_end {
                        break;
                    }
                    let wake = next_key_at.map_or(repeat_end, |at| at.min(repeat_end));
                    if now < wake {
                        tokio::time::sleep(wake.saturating_duration_since(now)).await;
                    }
                    let send_now = Instant::now();
                    if send_now >= repeat_end {
                        break;
                    }
                    if next_key_at.is_some_and(|at| send_now >= at) {
                        self.state
                            .serial_write_raw(&args.dut_id, raw_keys, identity.clone())
                            .map_err(|e| state_err(&e))?;
                        keys_repeated += 1;
                        next_key_at = Some(send_now + Duration::from_millis(100));
                    }
                }
                payload_dispatched = true;
            }
            if let Some(payload) = args
                .text
                .as_deref()
                .filter(|_| !soft_reboot_sent)
                .or(args.send.as_deref())
            {
                if args.raw {
                    self.state
                        .serial_write_raw(&args.dut_id, payload.as_bytes(), identity.clone())
                        .map_err(|e| state_err(&e))?;
                    dispatched_cmd = Some(payload.to_owned());
                } else {
                    let (wire_payload, osc_highlight) =
                        self.format_agent_command(&args.dut_id, payload);
                    self.state
                        .serial_write_highlighted(
                            &args.dut_id,
                            &wire_payload,
                            identity.clone(),
                            osc_highlight,
                        )
                        .map_err(|e| state_err(&e))?;
                    dispatched_cmd = Some(wire_payload.into_owned());
                }
                payload_dispatched = true;
            }
            if !repeat_keys && let Some(ref raw_keys) = encoded_keys {
                self.state
                    .serial_write_raw(&args.dut_id, raw_keys, identity.clone())
                    .map_err(|e| state_err(&e))?;
                payload_dispatched = true;
            }
        }

        if let Some(then_cmd) = args.then_send.as_deref().filter(|s| !s.is_empty())
            && (args.wait_for.is_none() || wait_matched)
        {
            let settle =
                Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now()));
            if !settle.is_zero() {
                tokio::time::sleep(settle).await;
            }
            let (wire_then, osc_highlight) = self.format_agent_command(&args.dut_id, then_cmd);
            self.state
                .serial_write_highlighted(&args.dut_id, &wire_then, identity.clone(), osc_highlight)
                .map_err(|e| state_err(&e))?;
            payload_dispatched = true;
        }

        let post_send_at = Instant::now();
        let mut bytes_observed: usize = 0;
        let mut last_rx_at: Option<Instant> = None;
        let mut expect_matched = false;
        let mut matched_by = "immediate";
        let mut matched_prompt: Option<String> = None;
        let mut sub_prompt: Option<String> = None;
        let mut truncated = false;
        let mut pages_advanced: u32 = 0;
        let mut prompt_cleaned_output: Option<String> = None;

        let expect_lit = args.expect.as_deref().filter(|s| !s.is_empty());
        let has_wait_condition =
            expect_lit.is_some() || expect_regex.is_some() || settle_window.is_some();

        if let Some(compiled_prompt) = prompt_re.as_ref()
            && !has_wait_condition
        {
            let echoed_cmd = dispatched_cmd
                .as_deref()
                .or(args.text.as_deref())
                .or(args.send.as_deref())
                .unwrap_or_default();
            let outcome = self
                .poll_until_prompt(
                    &args.dut_id,
                    &identity,
                    &mut cursor,
                    &mut ansi_stripper,
                    echoed_cmd,
                    compiled_prompt,
                    auto_page,
                    deadline,
                    MAX_CAPTURED_BYTES,
                )
                .await?;
            bytes_observed = outcome.bytes_observed;
            matched_by = outcome.matched_by;
            expect_matched = outcome.matched_prompt.is_some();
            matched_prompt = outcome.matched_prompt;
            sub_prompt = outcome.sub_prompt;
            truncated = outcome.truncated;
            pages_advanced = outcome.pages_advanced;
            prompt_cleaned_output = Some(outcome.output);
        } else if has_wait_condition {
            matched_by = "timeout";
            loop {
                let added = append_chunks(
                    &self.state,
                    &args.dut_id,
                    &mut cursor,
                    &mut ansi_stripper,
                    &mut osc_stripper,
                    &mut captured,
                    &mut device_no_osc,
                    &mut device_clean,
                );
                if added > 0 {
                    bytes_observed = bytes_observed.saturating_add(added);
                    last_rx_at = Some(Instant::now());
                }
                let cleaned = crate::keys::collapse_cr_overwrites(&device_clean);
                if let Some(expect) = expect_lit
                    && (device_no_osc.contains(expect) || cleaned.contains(expect))
                {
                    expect_matched = true;
                    matched_by = "expect";
                    break;
                }
                if let Some(re) = expect_regex.as_ref()
                    && matches_serial_regex(re, &device_no_osc, &cleaned, "expectRegex")?
                {
                    expect_matched = true;
                    matched_by = "expectRegex";
                    break;
                }
                if let Some(settle) = settle_window
                    && bytes_observed > 0
                    && last_rx_at.is_some_and(|last| last.elapsed() >= settle)
                {
                    expect_matched = true;
                    matched_by = "settled";
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        } else {
            let brief =
                Duration::from_millis(150).min(deadline.saturating_duration_since(Instant::now()));
            if !brief.is_zero() {
                tokio::time::sleep(brief).await;
            }
            bytes_observed = append_chunks(
                &self.state,
                &args.dut_id,
                &mut cursor,
                &mut ansi_stripper,
                &mut osc_stripper,
                &mut captured,
                &mut device_no_osc,
                &mut device_clean,
            );
        }

        let stalled = payload_dispatched
            && (has_wait_condition || prompt_re.is_some())
            && bytes_observed == 0
            && post_send_at.elapsed() >= stall_threshold;

        let duration_ms = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let clean_output = prompt_cleaned_output.unwrap_or(captured);
        let mut response = serde_json::json!({
            "ok": true,
            "dutId": args.dut_id,
            "resetTriggered": reset_triggered,
            "waitMatched": wait_matched,
            "expectMatched": expect_matched,
            "matchedBy": matched_by,
            "bytesObserved": bytes_observed,
            "stalled": stalled,
            "waitedMs": waited_ms,
            "durationMs": duration_ms,
            "output": clean_output,
            "lastSeq": cursor,
        });
        if let Some(prompt) = matched_prompt {
            response["matchedPrompt"] = serde_json::json!(prompt);
        }
        if let Some(sub) = sub_prompt {
            response["subPrompt"] = serde_json::json!(sub);
            response["hint"] = serde_json::json!(
                "Interactive sub-prompt detected; reply with `serial_exec(text=..., raw=false)` or `raw=true` without re-sending the previous command."
            );
        }
        if truncated {
            response["truncated"] = serde_json::json!(true);
        }
        if pages_advanced > 0 {
            response["pagesAdvanced"] = serde_json::json!(pages_advanced);
        }
        if keys_sent_count > 0 {
            response["keysSent"] = serde_json::json!(keys_sent_count);
        }
        if let Some(trigger) = reboot_triggered {
            response["rebootTriggered"] = serde_json::json!(trigger);
        }
        if keys_repeated > 0 {
            response["keysRepeated"] = serde_json::json!(keys_repeated);
        }
        if let Some(enabled) = args.command_tag {
            response["commandTag"] = serde_json::json!(enabled);
        }
        if matched_by == "timeout" || stalled {
            response["screenTail"] = serde_json::json!(
                self.render_dut_screen(&args.dut_id, Some(30))
                    .unwrap_or_default()
            );
        }
        Ok(Json(response))
    }

    #[tool(
        description = "Temporarily override a DUT's live serial baud rate with a TTL lease (never modifies human-configured `duts.json`). Sends zero TX bytes so U-Boot autoboot is not interrupted. Auto-reverts on TTL expiry, `revert: true`, bound explicit `leaseId` release/expiry, Manual Takeover, human baud edits, or session close. Pass `verifyMs` (default 300, max 3000) to passively confirm readability; auto-reverts if garbled when `revertOnGarble` is true.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn serial_set_baud(
        &self,
        Parameters(args): Parameters<SerialSetBaudArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        if args.revert && args.baud.is_some() {
            return Err(rmcp::ErrorData::invalid_params(
                "specify either baud or revert: true, not both",
                Some(serde_json::json!({ "code": "INVALID_BAUD" })),
            ));
        }
        if !args.revert && args.baud.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                "provide baud or set revert: true",
                Some(serde_json::json!({ "code": "INVALID_BAUD" })),
            ));
        }
        if let Some(baud) = args.baud
            && !duthub_core::model::is_valid_serial_baud(baud)
        {
            return Err(rmcp::ErrorData::invalid_params(
                format!(
                    "baud {baud} is outside supported range {}..={}",
                    duthub_core::model::MIN_SERIAL_BAUD,
                    duthub_core::model::MAX_SERIAL_BAUD
                ),
                Some(serde_json::json!({ "code": "INVALID_BAUD" })),
            ));
        }

        self.authorize(&principal.0, &args.dut_id, DutAction::SerialWrite)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    SERIAL_SET_BAUD_TOOL_NAME,
                    0,
                    args.notify_on_blocked,
                )
            })?;

        let (_identity, _lease_guard, waited_ms) = self
            .acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                SERIAL_SET_BAUD_TOOL_NAME,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?;

        if args.revert {
            let state = self.state.clone();
            let dut_id = args.dut_id.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                state.serial_revert_baud(&dut_id, "agent_revert")
            })
            .await
            .map_err(|e| state_err(&format!("baud revert task failed: {e}")))?
            .map_err(|e| map_baud_override_err(&e))?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": args.dut_id,
                "previousBaud": outcome.previous_baud,
                "baud": outcome.baud,
                "configuredBaud": outcome.configured_baud,
                "reverted": true,
                "temporary": false,
                "appliedLive": outcome.applied_live,
                "persisted": false,
                "waitedMs": waited_ms,
            })));
        }

        let target_baud = args.baud.expect("validated non-none baud");
        let ttl_secs = args
            .ttl_secs
            .unwrap_or(duthub_core::model::DEFAULT_BAUD_OVERRIDE_TTL_SECS)
            .clamp(
                duthub_core::model::MIN_BAUD_OVERRIDE_TTL_SECS,
                duthub_core::model::MAX_BAUD_OVERRIDE_TTL_SECS,
            );
        let verify_ms = args
            .verify_ms
            .unwrap_or(duthub_core::model::DEFAULT_BAUD_VERIFY_MS)
            .min(duthub_core::model::MAX_BAUD_VERIFY_MS);
        let revert_on_garble = args.revert_on_garble.unwrap_or(true);
        let reason = args.reason.as_deref().and_then(|raw| {
            let cleaned: String = raw
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
                .trim()
                .to_owned();
            (!cleaned.is_empty()).then_some(cleaned)
        });
        let holder = match &principal.0 {
            Principal::Agent { credential_id, .. } => Some(format!("agent:{credential_id}")),
            Principal::LocalAdmin => Some("local-admin".into()),
        };
        // Only bind auto-revert to an explicit caller-owned multi-step lease.
        let bound_lease = if let Some(explicit_id) = args.lease_id.as_deref() {
            let generation = self
                .state
                .dut_control_status(&args.dut_id)
                .map_or(0, |s| s.generation);
            Some((explicit_id.to_owned(), generation))
        } else {
            None
        };

        let prev_override = self.state.serial_baud_override(&args.dut_id);
        let cursor_before = self
            .state
            .serial_read(&args.dut_id, 0, usize::MAX)
            .map_or(0, |res| res.last_seq);

        let outcome = {
            let state = self.state.clone();
            let dut_id = args.dut_id.clone();
            let req = crate::state::BaudOverrideRequest {
                baud: target_baud,
                ttl_secs,
                holder,
                reason,
                bound_lease,
            };
            tokio::task::spawn_blocking(move || state.serial_override_baud(&dut_id, req))
                .await
                .map_err(|e| state_err(&format!("baud override task failed: {e}")))?
                .map_err(|e| map_baud_override_err(&e))?
        };

        let mut cursor = cursor_before;
        let mut observed = String::new();
        let mut bytes_observed = 0usize;
        if verify_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(verify_ms);
            loop {
                if let Some(page) = self.state.serial_read(&args.dut_id, cursor, 200) {
                    cursor = page.last_seq;
                    for line in page.lines {
                        if line.is_tx {
                            continue;
                        }
                        bytes_observed = bytes_observed.saturating_add(line.text.len());
                        if observed.len() < 4096 {
                            let remain = 4096 - observed.len();
                            let take = line.text.len().min(remain);
                            let mut cut = take;
                            while cut > 0 && !line.text.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            observed.push_str(&line.text[..cut]);
                        }
                    }
                }
                if self
                    .state
                    .serial_garble_stats(&args.dut_id)
                    .is_some_and(|g| g.level == duthub_core::ipc::GarbleLevel::Garbled)
                    || Instant::now() >= deadline
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        let garbled = self.state.serial_garble_stats(&args.dut_id);
        if verify_ms > 0
            && revert_on_garble
            && garbled
                .as_ref()
                .is_some_and(|g| g.level == duthub_core::ipc::GarbleLevel::Garbled)
        {
            let reverted_to = if let Some(prev) = prev_override {
                let now_ms = duthub_core::audit::unix_ms();
                let remain_secs = prev
                    .expires_at_unix_ms
                    .saturating_sub(now_ms)
                    .saturating_div(1000)
                    .max(duthub_core::model::MIN_BAUD_OVERRIDE_TTL_SECS);
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let prev_baud = prev.baud;
                let req = crate::state::BaudOverrideRequest {
                    baud: prev.baud,
                    ttl_secs: remain_secs,
                    holder: prev.holder,
                    reason: prev.reason,
                    bound_lease: None,
                };
                let _ =
                    tokio::task::spawn_blocking(move || state.serial_override_baud(&dut_id, req))
                        .await;
                prev_baud
            } else {
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    state.serial_revert_baud(&dut_id, "verify_garbled")
                })
                .await;
                outcome.configured_baud
            };
            return Err(rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32000),
                format!(
                    "BAUD_VERIFY_GARBLED: garbled serial output detected at {target_baud} baud; automatically reverted to {reverted_to}"
                ),
                Some(serde_json::json!({
                    "kind": "baud",
                    "code": "BAUD_VERIFY_GARBLED",
                    "dutId": args.dut_id,
                    "attemptedBaud": target_baud,
                    "revertedTo": reverted_to,
                    "bytesObserved": bytes_observed,
                    "garbled": garbled,
                    "hint": "Try another common baud rate (for example 115200, 921600, or 1500000) or confirm hardware wiring.",
                })),
            ));
        }

        let sample = (!observed.trim().is_empty()).then(|| {
            crate::keys::strip_ansi_escapes(&observed)
                .trim()
                .chars()
                .take(240)
                .collect::<String>()
        });
        let temporary = outcome.baud != outcome.configured_baud;
        Ok(Json(serde_json::json!({
            "ok": true,
            "dutId": args.dut_id,
            "previousBaud": outcome.previous_baud,
            "baud": outcome.baud,
            "configuredBaud": outcome.configured_baud,
            "temporary": temporary,
            "persisted": false,
            "ttlSecs": temporary.then_some(ttl_secs),
            "expiresAtUnixMs": outcome.baud_override.as_ref().map(|ov| ov.expires_at_unix_ms),
            "verifiedMs": verify_ms,
            "bytesObserved": bytes_observed,
            "sample": sample,
            "garbled": garbled,
            "waitedMs": waited_ms,
        })))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "prompt polling helper tracks DUT target, lease identity, cursor, regex, paging, deadline, and byte cap"
    )]
    async fn poll_until_prompt(
        &self,
        dut_id: &str,
        identity: &WriteIdentity,
        cursor: &mut u64,
        stripper: &mut crate::keys::AnsiStreamStripper,
        command: &str,
        prompt_re: &fancy_regex::Regex,
        auto_page: bool,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<PromptPollOutcome, rmcp::ErrorData> {
        let mut accumulated = String::new();
        let mut page_buf = String::new();
        let mut bytes_observed = 0usize;
        let mut pages_advanced = 0u32;

        loop {
            if let Some(page) = self.state.serial_read(dut_id, *cursor, 400) {
                *cursor = page.last_seq;
                for line in page.lines {
                    if line.is_tx {
                        continue;
                    }
                    bytes_observed = bytes_observed.saturating_add(line.text.len());
                    // Strip incrementally so mid-OSC state survives pre-cursor and pager clears.
                    page_buf.push_str(&stripper.push(&line.text));
                }
            }

            if accumulated.len().saturating_add(page_buf.len()) > max_bytes {
                accumulated.push_str(&page_buf);
                let mut cut = max_bytes.min(accumulated.len());
                while cut > 0 && !accumulated.is_char_boundary(cut) {
                    cut -= 1;
                }
                accumulated.truncate(cut);
                return Ok(PromptPollOutcome {
                    output: crate::prompt::clean_command_output(&accumulated, command, false),
                    matched_prompt: None,
                    sub_prompt: None,
                    matched_by: "truncated",
                    timed_out: false,
                    truncated: true,
                    bytes_observed,
                    pages_advanced,
                });
            }

            let cleaned_page = crate::prompt::normalize_console_text(&page_buf);
            let tail = crate::prompt::tail_line(&cleaned_page);
            if !tail.trim().is_empty() {
                if let Ok(Some(hit)) = prompt_re.find(tail) {
                    let matched = hit.as_str().trim().to_owned();
                    accumulated.push_str(&page_buf);
                    return Ok(PromptPollOutcome {
                        output: crate::prompt::clean_command_output(&accumulated, command, true),
                        matched_prompt: Some(matched),
                        sub_prompt: None,
                        matched_by: "prompt",
                        timed_out: false,
                        truncated: false,
                        bytes_observed,
                        pages_advanced,
                    });
                }
                if let Ok(Some(sub_hit)) = crate::prompt::subprompt_re().find(tail) {
                    let sub_text = sub_hit.as_str().trim().to_owned();
                    if crate::prompt::is_pager(&sub_text)
                        && auto_page
                        && pages_advanced < crate::prompt::MAX_AUTO_PAGES
                    {
                        accumulated.push_str(&crate::prompt::strip_pager(&page_buf));
                        page_buf.clear();
                        pages_advanced += 1;
                        self.state
                            .serial_write_raw(dut_id, b" ", identity.clone())
                            .map_err(|e| state_err(&e))?;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    accumulated.push_str(&page_buf);
                    return Ok(PromptPollOutcome {
                        output: crate::prompt::clean_command_output(&accumulated, command, false),
                        matched_prompt: None,
                        sub_prompt: Some(sub_text),
                        matched_by: "subPrompt",
                        timed_out: false,
                        truncated: false,
                        bytes_observed,
                        pages_advanced,
                    });
                }
            }

            if Instant::now() >= deadline {
                accumulated.push_str(&page_buf);
                return Ok(PromptPollOutcome {
                    output: crate::prompt::clean_command_output(&accumulated, command, false),
                    matched_prompt: None,
                    sub_prompt: None,
                    matched_by: "timeout",
                    timed_out: true,
                    truncated: false,
                    bytes_observed,
                    pages_advanced,
                });
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tool(
        name = "dut_node",
        description = "Inspect a DUT's aggregated hardware topology (UART, relay channels/keys with descriptions, ADB, capture devices with descriptions, OpenOCD probe, HID) or run a declarative compound board recipe (reboot, reboot_into_download) by stable dutId without manually tracking COM ports or relay channels.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn dut_node(
        &self,
        Parameters(args): Parameters<DutNodeArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        match args.action.trim() {
            "describe" => {
                self.authorize_read(&principal.0, &args.dut_id)?;
                let summary = self
                    .state
                    .node_describe(&args.dut_id)
                    .map_err(|msg| state_err(&msg))?;
                Ok(Json(serde_json::json!({
                    "ok": true,
                    "node": summary,
                })))
            }
            "run" => {
                let raw_recipe = args.recipe.as_deref().unwrap_or_default();
                let Some(recipe) = duthub_core::node::NodeRecipe::parse(raw_recipe) else {
                    return Err(rmcp::ErrorData::invalid_params(
                        "recipe must be one of: reboot, reboot_into_download",
                        Some(serde_json::json!({ "code": "INVALID_RECIPE" })),
                    ));
                };
                let action_label = format!("dut_node(run:{})", recipe.as_str());
                self.authorize_read(&principal.0, &args.dut_id)
                    .map_err(|err| {
                        self.attach_blocked_notice(
                            err,
                            &principal.0,
                            &args.dut_id,
                            &action_label,
                            0,
                            args.notify_on_blocked,
                        )
                    })?;
                let planned_steps = self
                    .state
                    .node_plan_recipe(&args.dut_id, recipe)
                    .map_err(|msg| state_err(&msg))?;
                for required in duthub_core::node::required_actions(&planned_steps) {
                    self.authorize(&principal.0, &args.dut_id, required)
                        .map_err(|err| {
                            self.attach_blocked_notice(
                                err,
                                &principal.0,
                                &args.dut_id,
                                &action_label,
                                0,
                                args.notify_on_blocked,
                            )
                        })?;
                }
                let (identity, _lease_guard, waited_ms) = self
                    .acquire_or_use_lease(
                        &principal.0,
                        &args.dut_id,
                        &action_label,
                        args.lease_id.as_deref(),
                        args.session_name.as_deref(),
                        args.wait_ms,
                        args.notify_on_blocked,
                    )
                    .await?;
                let state = self.state.clone();
                let dut_id = args.dut_id.clone();
                let hold_ms = args.hold_ms.unwrap_or(1_500).clamp(200, 10_000);
                let off_ms = args.off_ms.unwrap_or(1_500).clamp(200, 10_000);
                let executed = tokio::task::spawn_blocking(move || {
                    state.node_run_recipe(&dut_id, recipe, hold_ms, off_ms, identity)
                })
                .await
                .map_err(|_| state_err("dut_node recipe worker failed"))?
                .map_err(|msg| state_err(&msg))?;
                Ok(Json(serde_json::json!({
                    "ok": true,
                    "dutId": args.dut_id,
                    "recipe": recipe.as_str(),
                    "steps": executed,
                    "waitedMs": waited_ms,
                })))
            }
            _ => Err(rmcp::ErrorData::invalid_params(
                "action must be one of: describe, run",
                Some(serde_json::json!({ "code": "INVALID_ACTION" })),
            )),
        }
    }

    #[tool(
        name = "openocd",
        description = "Control the DUT's bound OpenOCD SWD/JTAG debug probe over Tcl RPC: status (read-only), halt, resume, reset, reset_halt, flash_write, mdw, mww, regs.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn openocd(
        &self,
        Parameters(args): Parameters<OpenOcdArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let op = args.op.trim();
        let valid_op = matches!(
            op,
            "status"
                | "halt"
                | "resume"
                | "reset"
                | "reset_halt"
                | "flash_write"
                | "mdw"
                | "mww"
                | "regs"
        );
        if !valid_op {
            return Err(rmcp::ErrorData::invalid_params(
                "op must be one of: status, halt, resume, reset, reset_halt, flash_write, mdw, mww, regs",
                Some(serde_json::json!({ "code": "INVALID_OP" })),
            ));
        }
        let action_label = format!("openocd({op})");
        if op == "status" {
            self.authorize_read(&principal.0, &args.dut_id)?;
            let state = self.state.clone();
            let dut_id = args.dut_id.clone();
            let out = tokio::task::spawn_blocking(move || {
                state.openocd_exec(
                    &dut_id,
                    "status",
                    None,
                    None,
                    None,
                    None,
                    WriteIdentity::agent(None, None),
                )
            })
            .await
            .map_err(|_| state_err("openocd worker failed"))?
            .map_err(|msg| state_err(&msg))?;
            return Ok(Json(serde_json::json!({
                "ok": true,
                "dutId": args.dut_id,
                "op": out.op,
                "output": out.output,
                "elapsedMs": out.elapsed_ms,
            })));
        }
        if op == "flash_write"
            && args
                .file_id
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            return Err(rmcp::ErrorData::invalid_params(
                "fileId is required for op=flash_write",
                Some(serde_json::json!({ "code": "FILE_ID_REQUIRED" })),
            ));
        }
        if matches!(op, "mdw" | "mww") && args.address.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                "address is required for mdw/mww",
                Some(serde_json::json!({ "code": "ADDRESS_REQUIRED" })),
            ));
        }
        if op == "mww" && args.value.is_none() {
            return Err(rmcp::ErrorData::invalid_params(
                "value is required for mww",
                Some(serde_json::json!({ "code": "VALUE_REQUIRED" })),
            ));
        }
        self.authorize(&principal.0, &args.dut_id, DutAction::Probe)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let is_read_only = matches!(args.op.as_str(), "logcat" | "pull");
        let (identity, _lease_guard, waited_ms) = if is_read_only {
            (WriteIdentity::agent(None, None), None, 0)
        } else {
            self.acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                &action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?
        };
        let state = self.state.clone();
        let dut_id = args.dut_id.clone();
        let op_owned = op.to_owned();
        let file_id = args.file_id.clone();
        let address = args.address;
        let value = args.value;
        let count = args.count.map(|c| c.clamp(1, 256));
        let out = tokio::task::spawn_blocking(move || {
            state.openocd_exec(
                &dut_id,
                &op_owned,
                file_id.as_deref(),
                address,
                value,
                count,
                identity,
            )
        })
        .await
        .map_err(|_| state_err("openocd worker failed"))?
        .map_err(|msg| state_err(&msg))?;
        Ok(Json(serde_json::json!({
            "ok": true,
            "dutId": args.dut_id,
            "op": out.op,
            "output": out.output,
            "elapsedMs": out.elapsed_ms,
            "waitedMs": waited_ms,
        })))
    }

    #[tool(
        name = "hid",
        description = "Inject USB HID keyboard or mouse input into the DUT's bound HID injector: key_tap, key_chord, type_text, mouse_move, mouse_click.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn hid(
        &self,
        Parameters(args): Parameters<HidArgs>,
        principal: CurrentPrincipal,
    ) -> Result<Json<serde_json::Value>, rmcp::ErrorData> {
        let op = args.op.trim();
        let valid_op = matches!(
            op,
            "key_tap" | "key_chord" | "type_text" | "mouse_move" | "mouse_click"
        );
        if !valid_op {
            return Err(rmcp::ErrorData::invalid_params(
                "op must be one of: key_tap, key_chord, type_text, mouse_move, mouse_click",
                Some(serde_json::json!({ "code": "INVALID_OP" })),
            ));
        }
        if matches!(op, "key_tap" | "type_text")
            && args
                .text
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            return Err(rmcp::ErrorData::invalid_params(
                "text is required for key_tap and type_text",
                Some(serde_json::json!({ "code": "TEXT_REQUIRED" })),
            ));
        }
        if op == "key_chord" && args.keys.as_ref().is_none_or(Vec::is_empty) {
            return Err(rmcp::ErrorData::invalid_params(
                "keys is required for key_chord",
                Some(serde_json::json!({ "code": "KEYS_REQUIRED" })),
            ));
        }
        let action_label = format!("hid({op})");
        self.authorize(&principal.0, &args.dut_id, DutAction::Hid)
            .map_err(|err| {
                self.attach_blocked_notice(
                    err,
                    &principal.0,
                    &args.dut_id,
                    &action_label,
                    0,
                    args.notify_on_blocked,
                )
            })?;
        let is_read_only = matches!(args.op.as_str(), "logcat" | "pull");
        let (identity, _lease_guard, waited_ms) = if is_read_only {
            (WriteIdentity::agent(None, None), None, 0)
        } else {
            self.acquire_or_use_lease(
                &principal.0,
                &args.dut_id,
                &action_label,
                args.lease_id.as_deref(),
                args.session_name.as_deref(),
                args.wait_ms,
                args.notify_on_blocked,
            )
            .await?
        };
        let state = self.state.clone();
        let dut_id = args.dut_id.clone();
        let op_owned = op.to_owned();
        let text = args.text.clone();
        let keys = args.keys.clone();
        let dx = args.dx;
        let dy = args.dy;
        let buttons = args.buttons;
        let out = tokio::task::spawn_blocking(move || {
            state.hid_exec(
                &dut_id,
                &op_owned,
                text.as_deref(),
                keys.as_deref(),
                dx,
                dy,
                buttons,
                identity,
            )
        })
        .await
        .map_err(|_| state_err("hid worker failed"))?
        .map_err(|msg| state_err(&msg))?;
        Ok(Json(serde_json::json!({
            "ok": true,
            "dutId": args.dut_id,
            "op": out.op,
            "reportsSent": out.reports_sent,
            "waitedMs": waited_ms,
        })))
    }
}

static FEEDBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn matches_serial_regex(
    re: &fancy_regex::Regex,
    raw: &str,
    clean: &str,
    field: &str,
) -> Result<bool, rmcp::ErrorData> {
    let raw_no_osc = crate::keys::strip_osc_sequences(raw);
    re.is_match(&raw_no_osc)
        .and_then(|matched| {
            if matched {
                Ok(true)
            } else {
                re.is_match(clean)
            }
        })
        .map_err(|err| {
            rmcp::ErrorData::invalid_params(
                format!("{field} match failed: {err}"),
                Some(serde_json::json!({ "code": "INVALID_REGEX" })),
            )
        })
}

fn compile_bounded_regex(
    pattern: &str,
    field: &str,
) -> Result<fancy_regex::Regex, rmcp::ErrorData> {
    const MAX_REGEX_CHARS: usize = 256;
    if pattern.chars().count() > MAX_REGEX_CHARS {
        return Err(rmcp::ErrorData::invalid_params(
            format!("{field} exceeds {MAX_REGEX_CHARS} chars"),
            Some(serde_json::json!({ "code": "INVALID_REGEX" })),
        ));
    }
    fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(100_000)
        .delegate_size_limit(256 * 1024)
        .delegate_dfa_size_limit(256 * 1024)
        .build()
        .map_err(|err| {
            rmcp::ErrorData::invalid_params(
                format!("invalid {field} regex: {err}"),
                Some(serde_json::json!({ "code": "INVALID_REGEX" })),
            )
        })
}

fn clean_log_lines_with(
    lines: &mut [crate::state::LogLineDto],
    stripper: &mut crate::keys::AnsiStreamStripper,
) {
    for line in lines {
        if line.is_tx {
            continue;
        }
        line.text = stripper.push(&line.text);
    }
}

fn clean_log_lines(lines: &mut [crate::state::LogLineDto]) {
    let mut stripper = crate::keys::AnsiStreamStripper::new();
    clean_log_lines_with(lines, &mut stripper);
}

fn tail_text_lines(text: &str, max_lines: usize) -> String {
    if max_lines == 0 || text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Wire shape of the `notify_user` response. `queued` is derived from the
/// outcome; `reason` only exists for throttled results, `uiConnected` is
/// attached when the host tracks subscribers, and `hint` explains non-obvious states.
fn notify_response(outcome: NotifyOutcome, ui_connected: Option<bool>) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "outcome": outcome.as_str(),
        "queued": matches!(outcome, NotifyOutcome::Queued),
        "source": AGENT_NOTICE_SOURCE,
    });
    if let Some(connected) = ui_connected {
        payload["uiConnected"] = serde_json::json!(connected);
    }
    if let NotifyOutcome::Throttled(reason) = outcome {
        payload["reason"] = serde_json::json!(reason.as_str());
    }
    let hint = match (outcome, ui_connected) {
        (NotifyOutcome::Queued, Some(false)) => Some(
            "Alert queued in AlertCenter, but no desktop UI client is currently connected to display it.",
        ),
        (NotifyOutcome::Throttled(ThrottleReason::Dedup), _) => Some(
            "A matching alert is already pending operator attention for this DUT. Do not retry notify_user; wait for the operator or continue read-only investigation.",
        ),
        (NotifyOutcome::Throttled(ThrottleReason::Rate), _) => {
            Some("Notification rate limit reached. Wait before sending another alert.")
        }
        (NotifyOutcome::Throttled(ThrottleReason::Capacity), _) => Some(
            "Pending alert queue is full for this source. Wait for the operator to acknowledge existing alerts.",
        ),
        _ => None,
    };
    if let Some(hint) = hint {
        payload["hint"] = serde_json::json!(hint);
    }
    payload
}

/// The 17 read-only Plan tools exposed by every authenticated duthub MCP listener.
pub const PLAN_TOOL_NAMES: &[&str] = &[
    "dut_list",
    "dut_status",
    "domain_list",
    "domain_files",
    "list_com_ports",
    "flash_list",
    "serial_read",
    "log_segments",
    "log_segment_read",
    "log_export",
    "dut_files",
    "dut_file_read",
    "workspace_list",
    "workspace_read_text",
    "media_streams",
    "adb_list_devices",
    "skill_export",
];

pub(crate) fn plan_tool_allowed(name: &str) -> bool {
    PLAN_TOOL_NAMES.contains(&name)
}

pub(crate) fn plan_mode_error() -> rmcp::ErrorData {
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        "PLAN_MODE_ONLY: 当前只允许读取诊断证据和生成计划。",
        Some(serde_json::json!({ "kind": "execution_policy", "code": "PLAN_MODE_ONLY" })),
    )
}

/// Tools exposed on the A2A evidence surface ([`McpServerCore::for_evidence`]).
///
/// These are the read-only diagnostic tools: DUT discovery/status, serial
/// evidence and archived log segments. File browsing, media stream URLs, ADB
/// discovery, skill export and every interactive/control tool stay off this surface.
pub const EVIDENCE_TOOL_NAMES: [&str; 5] = [
    "dut_list",
    "dut_status",
    "serial_read",
    "log_segments",
    "log_segment_read",
];

fn evidence_scope_error(tool: &str) -> rmcp::ErrorData {
    rmcp::ErrorData::new(
        rmcp::model::ErrorCode(-32000),
        format!("EVIDENCE_SCOPE_ONLY: 证据端不开放工具 {tool}"),
        Some(serde_json::json!({ "kind": "execution_policy", "code": "EVIDENCE_SCOPE_ONLY" })),
    )
}

/// Clamp an attacker-controlled tool/DUT identifier before it enters an audit
/// line. Control characters are stripped so a crafted `dutId` cannot forge
/// extra audit fields or break JSONL framing.
#[must_use]
pub fn truncate_audit_field(value: &str) -> String {
    const MAX_CHARS: usize = 64;
    let mut out = String::new();
    let mut visible = 0usize;
    for ch in value.chars().filter(|ch| !ch.is_control()) {
        visible += 1;
        if visible <= MAX_CHARS {
            out.push(ch);
        }
    }
    if visible > MAX_CHARS {
        out.push_str("...");
    }
    out
}

/// Read the principal injected into the tool request by the server.
fn principal_in_context(
    context: &rmcp::service::RequestContext<rmcp::RoleServer>,
) -> Option<Principal> {
    context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<Principal>().cloned())
        .or_else(|| context.extensions.get::<Principal>().cloned())
}

/// Identify policy denials for the tool audit result.
fn tool_call_denied(error: &rmcp::ErrorData) -> bool {
    let kind = error
        .data
        .as_ref()
        .and_then(|data| data.get("kind"))
        .and_then(serde_json::Value::as_str);
    matches!(
        kind,
        Some("authorization" | "lease" | "approval" | "execution_policy")
    ) || error.message.starts_with("LeaseRequired/")
        || error.message.starts_with("ApprovalRequired/")
        || error.message.contains("PLAN_MODE_ONLY")
        || error.message.contains("UNAUTHORIZED")
}

/// Summarize results using counts or lengths without including content.
fn summarize_tool_result(result: &rmcp::model::CallToolResult) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(serde_json::Value::Object(map)) = &result.structured_content {
        for (key, value) in map.iter().take(8) {
            match value {
                serde_json::Value::Array(items) => parts.push(format!("{key}={}", items.len())),
                serde_json::Value::String(text) => {
                    parts.push(format!("{key}.len={}", text.chars().count()));
                }
                serde_json::Value::Bool(flag) if key == "commandTag" => {
                    parts.push(format!("{key}={flag}"));
                }
                _ => {}
            }
        }
    }
    let content_bytes: usize = result
        .content
        .iter()
        .map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => text.text.len(),
            _ => 0,
        })
        .sum();
    parts.push(format!("content_bytes={content_bytes}"));
    parts.join(" ")
}

fn audit_tool_result(result: &Result<CallToolResponse, rmcp::ErrorData>) -> (AuditOutcome, String) {
    match result {
        Ok(CallToolResponse::Complete(result)) => {
            if result.is_error == Some(true) {
                (
                    AuditOutcome::Error,
                    format!("is_error=true {}", summarize_tool_result(result)),
                )
            } else {
                (AuditOutcome::Ok, summarize_tool_result(result))
            }
        }
        Ok(_) => (AuditOutcome::Ok, "result=intermediate".into()),
        Err(error) => {
            let mut message: String = error.message.chars().take(160).collect();
            message = message.replace(['\r', '\n'], " ");
            (
                if tool_call_denied(error) {
                    AuditOutcome::Denied
                } else {
                    AuditOutcome::Error
                },
                format!("error={message}"),
            )
        }
    }
}

/// Default Plan surface: the 17 streamlined tools every authenticated listener exposes.
static PLAN_ROUTER: LazyLock<ToolRouter<McpServerCore>> = LazyLock::new(|| {
    let mut router = McpServerCore::tool_router();
    for tool in router.list_all() {
        if !plan_tool_allowed(&tool.name) {
            router.remove_route(&tool.name);
        }
    }
    router
});

/// User-configured listener surface: the 17 Plan tools plus the 10
/// `USER_EXTRA_TOOL_NAMES` interactive/control tools (27 total). Desktop-issued
/// Agent sessions, stdio snapshots and A2A endpoints never attach a notifier
/// and therefore only see the 17 Plan tools (or 5 evidence tools for A2A).
static PLAN_ROUTER_WITH_NOTIFY: LazyLock<ToolRouter<McpServerCore>> = LazyLock::new(|| {
    let mut router = McpServerCore::tool_router();
    for tool in router.list_all() {
        if !plan_tool_allowed(&tool.name) && !USER_EXTRA_TOOL_NAMES.contains(&tool.name.as_ref()) {
            router.remove_route(&tool.name);
        }
    }
    router
});

#[tool_handler(router = PLAN_ROUTER)]
impl ServerHandler for McpServerCore {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn get_task(
        &self,
        request: rmcp::model::GetTaskParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::GetTaskResult, rmcp::ErrorData> {
        let manager = self.manager(&request.task_id, &context)?;
        Ok(rmcp::model::GetTaskResult::new(
            manager.get_task(&request.task_id)?,
        ))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn update_task(
        &self,
        request: rmcp::model::UpdateTaskParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let manager = self.manager(&request.task_id, &context)?;
        manager.update_task(&request.task_id, request.input_responses)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn cancel_task(
        &self,
        request: rmcp::model::CancelTaskParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let manager = self.manager(&request.task_id, &context)?;
        manager.cancel_task(&request.task_id)
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn list_skills(
        &self,
        _: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, rmcp::ErrorData> {
        self.authorize_any_read(&self.resolve_principal(&context)?)?;
        let files = crate::skill::published_files(self.listener_endpoint, self.state.locale());
        Ok(rmcp::model::ListSkillsResult::with_all_items(vec![
            crate::skill::manifest(&files)?,
        ]))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, rmcp::ErrorData> {
        self.authorize_any_read(&self.resolve_principal(&context)?)?;
        if request.uri != crate::skill::ENTRY_URI {
            return Err(rmcp::ErrorData::invalid_params("Unknown skill", None));
        }
        let files = crate::skill::published_files(self.listener_endpoint, self.state.locale());
        Ok(rmcp::model::GetSkillResult::new(crate::skill::manifest(
            &files,
        )?))
    }

    /// Static route table for this instance: `PLAN_ROUTER_WITH_NOTIFY` when a
    /// notifier is attached, `PLAN_ROUTER` otherwise.
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let mut tools: Vec<_> = if self.evidence_scope {
            self.routes()
                .list_all()
                .into_iter()
                .filter(|tool| EVIDENCE_TOOL_NAMES.contains(&tool.name.as_ref()))
                .collect()
        } else {
            self.routes().list_all()
        };
        tools.extend(
            [workflows::LOG, workflows::FIRMWARE]
                .into_iter()
                .filter_map(|name| self.negotiated_tool(name, &context)),
        );
        let mut result = rmcp::model::ListToolsResult::with_all_items(tools);
        result.ttl_ms = supports_cache_hints.then_some(0);
        result.cache_scope = supports_cache_hints.then_some(rmcp::model::CacheScope::Public);
        Ok(result)
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        if self.evidence_scope && !EVIDENCE_TOOL_NAMES.contains(&name) {
            return None;
        }
        self.workflow_tool(name)
            .or_else(|| self.routes().get(name).cloned())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let started = Instant::now();
        let tool_name = request.name.to_string();
        let request_bytes = request
            .arguments
            .as_ref()
            .and_then(|args| serde_json::to_vec(args).ok())
            .map_or(0, |buf| buf.len());
        let dut_id = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("dutId"))
            .and_then(serde_json::Value::as_str)
            .map(truncate_audit_field);
        let principal = principal_in_context(&context);
        let audit = self.access.clone();
        let router = self.routes();
        let result = if self.evidence_scope && !EVIDENCE_TOOL_NAMES.contains(&tool_name.as_str()) {
            Err(evidence_scope_error(&tool_name))
        } else if self.workflow_enabled(&tool_name) {
            self.prepare_workflow(request, &context).await
        } else if router.has_route(&tool_name) {
            router
                .call(ToolCallContext::new(self, request, context))
                .await
        } else {
            Err(plan_mode_error())
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (outcome, summary) = audit_tool_result(&result);
        let response_bytes = match &result {
            Ok(CallToolResponse::Complete(resp)) => serde_json::to_vec(resp).map_or(0, |v| v.len()),
            Ok(_) => 0,
            Err(err) => serde_json::to_vec(err).map_or(0, |v| v.len()),
        };
        let error_code = result
            .as_ref()
            .err()
            .and_then(|err| err.data.as_ref())
            .and_then(|data| data.get("code"))
            .and_then(serde_json::Value::as_str);
        let tool_for_audit = truncate_audit_field(&tool_name);
        tracing::info!(
            target: "duthub_mcp::call",
            tool = %tool_for_audit,
            dut_id = dut_id.as_deref().unwrap_or("-"),
            duration_ms,
            request_bytes,
            response_bytes,
            outcome = outcome.as_str(),
            error_code = error_code.unwrap_or("-"),
            "mcp tool call"
        );
        if let Some(access) = audit {
            let identity = principal.as_ref().and_then(Principal::audit_identity);
            let (agent, credential_id) = match identity {
                Some((agent, credential_id)) => (Some(agent), Some(credential_id)),
                None => (None, None),
            };
            let detail = match dut_id.as_deref() {
                Some(dut) => {
                    format!("tool={tool_for_audit} dut={dut} duration_ms={duration_ms} {summary}")
                }
                None => format!("tool={tool_for_audit} duration_ms={duration_ms} {summary}"),
            };
            access.audit.record(
                "tool.call",
                agent,
                credential_id,
                dut_id.as_deref(),
                outcome,
                Some(&detail),
            );
        }
        result
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListResourcesResult, rmcp::ErrorData> {
        let principal = self.resolve_principal(&context)?;
        self.authorize_any_read(&principal)?;
        let mut resources: Vec<rmcp::model::Resource> =
            crate::skill::published_files(self.listener_endpoint, self.state.locale())
                .into_iter()
                .map(|(uri, _)| {
                    let name = if uri == crate::skill::ENTRY_URI {
                        "duthub".to_owned()
                    } else {
                        uri.strip_prefix("skill://").unwrap_or(&uri).to_owned()
                    };
                    rmcp::model::Resource::new(uri, name).with_mime_type("text/markdown")
                })
                .collect();
        for dut in self.authorized_duts(&principal) {
            resources.push(
                rmcp::model::Resource::new(
                    format!("duthub://dut/{}/serial/tail", dut.dut_id),
                    format!("{} serial tail", dut.name),
                )
                .with_description("Newest 150 lines of live serial output (read-only)")
                .with_mime_type("text/plain"),
            );
            resources.push(
                rmcp::model::Resource::new(
                    format!("duthub://dut/{}/serial/screen", dut.dut_id),
                    format!("{} serial screen", dut.name),
                )
                .with_description("Rendered VT100 terminal screen text (ANSI-free, read-only)")
                .with_mime_type("text/plain"),
            );
            if let Some(root) = self.state.dut_artifact_root()
                && let Ok(files) =
                    duthub_core::dut_artifacts::list_files(&root, &dut.dut_id, &dut.name)
            {
                for file in files.into_iter().take(20) {
                    let mime = mime_for_filename(&file.id);
                    resources.push(
                        rmcp::model::Resource::new(
                            format!("duthub://dut/{}/files/{}", dut.dut_id, file.id),
                            format!("{}/{}", dut.name, file.id),
                        )
                        .with_description("Archived DUT artifact inside duthub work directory")
                        .with_mime_type(mime)
                        .with_size(file.bytes),
                    );
                }
            }
        }
        Ok(rmcp::model::ListResourcesResult::with_all_items(resources))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn list_resource_templates(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListResourceTemplatesResult, rmcp::ErrorData> {
        let templates = vec![
            rmcp::model::ResourceTemplate::new(
                "duthub://dut/{dutId}/serial/tail",
                "DUT Live Serial Tail",
            )
            .with_description("Read the newest 150 chunks of live serial output for a DUT.")
            .with_mime_type("text/plain"),
            rmcp::model::ResourceTemplate::new(
                "duthub://dut/{dutId}/serial/screen",
                "DUT Rendered Terminal Screen",
            )
            .with_description("Read the rendered VT100 terminal screen as clean ANSI-free text.")
            .with_mime_type("text/plain"),
            rmcp::model::ResourceTemplate::new(
                "duthub://dut/{dutId}/logs/{segmentId}",
                "DUT Serial Log Segment",
            )
            .with_description("Read an archived serial log segment (up to 256 KiB; use log_segment_read for larger segments).")
            .with_mime_type("text/plain"),
            rmcp::model::ResourceTemplate::new(
                "duthub://dut/{dutId}/files/{fileId}",
                "DUT Artifact File (Screenshot / Log / Capture)",
            )
            .with_description("Read a screenshot PNG or artifact strictly inside the DUT folder (up to 4 MiB; use dut_file_read for larger files).")
            .with_mime_type("application/octet-stream"),
            rmcp::model::ResourceTemplate::new(
                "duthub://domain/{domainId}/image/{filename}",
                "Domain Shared Firmware Image",
            )
            .with_description("Read metadata or small shared image files inside a domain (prefer GET /domain/{domainId}/image/{filename} for large binaries).")
            .with_mime_type("application/octet-stream"),
            rmcp::model::ResourceTemplate::new(
                "duthub://workspace/{path}",
                "Workspace Virtual Root File",
            )
            .with_description("Read a text or binary file strictly inside the workspace virtual root '/' (use workspace_read_text or HTTP /workspace/files/{path} for large files).")
            .with_mime_type("application/octet-stream"),
        ];
        Ok(rmcp::model::ListResourceTemplatesResult::with_all_items(
            templates,
        ))
    }

    async fn read_resource(
        &self,
        request: rmcp::model::ReadResourceRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ReadResourceResponse, rmcp::ErrorData> {
        let principal = self.resolve_principal(&context)?;
        self.read_resource_for_principal(principal, request.uri)
            .await
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn list_prompts(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListPromptsResult, rmcp::ErrorData> {
        let dut_arg = rmcp::model::PromptArgument::new("dutId")
            .with_description("Target DUT ID from dut_list (optional; omit to discover first)")
            .with_required(false);
        let prompts = vec![
            rmcp::model::Prompt::new(
                "enter_flash_mode",
                Some(
                    "Guide the Agent to inspect relay bindings and put a DUT into Download/Loader mode in one shot.",
                ),
                Some(vec![
                    dut_arg.clone(),
                    rmcp::model::PromptArgument::new("mode")
                        .with_description(
                            "Target flash mode: download | loader (default: download)",
                        )
                        .with_required(false),
                ]),
            ),
            rmcp::model::Prompt::new(
                "capture_and_diagnose",
                Some(
                    "Guide the Agent to collect serial tail, segmented logs, screenshot PNG resource, and optional screen recording.",
                ),
                Some(vec![dut_arg.clone()]),
            ),
            rmcp::model::Prompt::new(
                "read_dut_evidence",
                Some(
                    "Read-only diagnostic checklist: inspect DUT status, serial logs, files, and report findings.",
                ),
                Some(vec![dut_arg]),
            ),
        ];
        Ok(rmcp::model::ListPromptsResult::with_all_items(prompts))
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "required by rmcp ServerHandler trait signature"
    )]
    async fn get_prompt(
        &self,
        request: rmcp::model::GetPromptRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, rmcp::ErrorData> {
        let dut = request
            .arguments
            .as_ref()
            .and_then(|m| m.get("dutId"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<dutId>");
        let mode = request
            .arguments
            .as_ref()
            .and_then(|m| m.get("mode"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("loader");
        let (description, text) = match request.name.as_str() {
            "enter_flash_mode" => (
                "Complete 7-step safe workflow for uploading, flashing, and verifying a DUT image",
                format!(
                    "Follow this 7-step sequence (all JSON keys are camelCase):\n\
1. Preflight: call `dut_list` if `dutId` is unknown, then `dut_status` `{{\"dutId\":\"{dut}\"}}` to inspect `dutState`, `capabilities` (`flash`, `enterDownload`, `adb`, `reset`, `power`), `hardware`, `flashPresets`, and `transfer`.\n\
2. Stage image: call `dut_files` `{{\"dutId\":\"{dut}\",\"category\":\"image\"}}` or `domain_files`. If absent, upload using `dut_status.transfer` (requires `flash` grant): `curl -T <local.img> <putUrl> -H 'Authorization: Bearer <TOKEN>' -H 'X-Content-SHA256: <sha256>'` (or tus 1.0.0), then re-check `dut_files(category=\"image\")`.\n\
3. Acquire exclusive lease: call `dut_control` `{{\"dutId\":\"{dut}\",\"action\":\"acquire_lease\",\"sessionName\":\"flash-{mode}\",\"waitMs\":15000}}` and save `leaseId`.\n\
4. Enter download mode (Agent-owned policy based on factual `dut_status.capabilities` and `hardware`; on multi-board benches, snapshot `flash_list` before and after entry to identify the newly appeared `targetId`):\n\
   - If `capabilities.enterDownload == true`: `dut_control` `{{\"dutId\":\"{dut}\",\"action\":\"enter_download\",\"leaseId\":\"<leaseId>\"}}`.\n\
   - If `capabilities.adb == true` AND `adb_list_devices` lists this DUT's serial as `device`: `adb_exec` `{{\"dutId\":\"{dut}\",\"op\":\"reboot_loader\",\"leaseId\":\"<leaseId>\"}}`.\n\
   - Otherwise via serial (e.g. `serial_exec` with `reboot: \"reset\"` + bootloader interrupt keys, or shell command on a running board).\n\
5. Confirm target in download mode: call read-only `flash_list` `{{\"dutId\":\"{dut}\"}}` and verify `inDownload == true` (note `targetId` when multiple flashable devices exist).\n\
6. Flash image (set MCP HTTP timeout >= 300s): call `flash_update` `{{\"dutId\":\"{dut}\",\"fileId\":\"image/<image.img>\",\"presetId\":\"<optional-from-flashPresets>\",\"targetId\":\"<optional-targetId>\",\"leaseId\":\"<leaseId>\"}}`. If `leaseReleasedAfterProtected == true`, re-acquire a lease for follow-up control actions.\n\
7. Verify boot & release lease: wait on boot logs via `serial_read` (or trigger `dut_control(action=\"reset\"|\"power_cycle\")` only if the board stays in download mode), confirm version via `adb_exec(op=\"shell\", command=\"uname -a\")`, and always finish with `dut_control` `{{\"dutId\":\"{dut}\",\"action\":\"release_lease\",\"leaseId\":\"<leaseId>\"}}`.\n\
Never attempt to access host paths outside duthub's DUT directory or execute Windows host commands."
                ),
            ),
            "capture_and_diagnose" => (
                "Collect serial evidence, screenshot PNG resource, and optional recording",
                format!(
                    "Follow this exact sequence (camelCase arguments):\n\
1. `dut_status` `{{\"dutId\":\"{dut}\"}}` to inspect serial, relay, heartbeat, and capabilities.\n\
2. Read live serial via `duthub://dut/{dut}/serial/tail` (or `serial_read` `{{\"dutId\":\"{dut}\",\"tail\":150}}`).\n\
3. Mark a log boundary if needed: `serial_exec` `{{\"dutId\":\"{dut}\",\"markLabel\":\"diag-checkpoint\"}}`, then read segments via `log_segments` `{{\"dutId\":\"{dut}\"}}`.\n\
4. Capture a screenshot: `media_streams` `{{\"dutId\":\"{dut}\",\"op\":{{\"kind\":\"snapshot\"}}}}`, then read the returned `artifact.resourceUri` directly via `resources/read` to inspect the PNG.\n\
5. For screen recording: `media_streams` `{{\"dutId\":\"{dut}\",\"op\":{{\"kind\":\"recordStart\"}}}}`, perform actions, then pair with `{{\"dutId\":\"{dut}\",\"op\":{{\"kind\":\"recordStop\",\"recordingId\":<id>}}}}`.\n\
6. Notify the user on desktop if attention is needed: `notify_user` `{{\"dutId\":\"{dut}\",\"title\":\"...\",\"message\":\"...\",\"level\":\"warning\"}}`."
                ),
            ),
            "read_dut_evidence" => (
                "Read-only DUT evidence collection",
                format!(
                    "Collect evidence strictly via duthub MCP (all keys camelCase):\n\
1. `dut_list` → `dut_status` `{{\"dutId\":\"{dut}\"}}`\n\
2. Live logs: resource `duthub://dut/{dut}/serial/tail` or `serial_read` `{{\"dutId\":\"{dut}\",\"tail\":150}}`\n\
3. Archived segments: `log_segments` `{{\"dutId\":\"{dut}\"}}` → read `resourceUri` or `log_segment_read`\n\
4. Files/screenshots: `dut_files` `{{\"dutId\":\"{dut}\"}}` → read `resourceUri` (<=4 MiB) or `dut_file_read`."
                ),
            ),
            other => {
                return Err(rmcp::ErrorData::invalid_params(
                    format!("Unknown prompt: {other}"),
                    None,
                ));
            }
        };
        Ok(rmcp::model::GetPromptResponse::Complete(
            rmcp::model::GetPromptResult::new(vec![rmcp::model::PromptMessage::new_text(
                rmcp::model::Role::User,
                text,
            )])
            .with_description(description),
        ))
    }

    fn get_info(&self) -> InitializeResult {
        let notify_scope = crate::i18n::notify_user_scope_note(self.state.locale());
        let mut capabilities = rmcp::model::ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .enable_tasks()
            .enable_skills()
            .build();
        let extensions = capabilities.extensions.get_or_insert_with(Default::default);
        if self.files_enabled() {
            extensions.insert(
                workflows::FILES.into(),
                serde_json::Map::from_iter([("upload".into(), serde_json::json!({}))]),
            );
        }
        InitializeResult::new(capabilities)
        .with_server_info(Implementation::new("duthub", env!("CARGO_PKG_VERSION")))
        .with_instructions(format!(
            "duthub MCP for remote Linux & local Agents (all JSON arguments use camelCase: dutId, sinceSeq, markLabel, waitForPrompt, fileId, remotePath). Do NOT assume local filesystem access to the Windows host — read all logs, screenshots, recordings, and DUT files strictly via MCP Tools or duthub:// Resources.\n\
SKILL & REFERENCES: If no local duthub skill is installed, call `skill_export` or read MCP resources `skill://duthub/SKILL.md`, `skill://duthub/references/tools-and-errors.md`, `skill://duthub/references/recipes.md`, and `skill://duthub/references/hooks.md` for full workflows and error recovery.\n\
QUICK RECIPES (one-shot, zero guessing):\n\
1. Discover & inspect: `domain_list` -> `dut_list` -> `dut_status` {{\"dutId\":\"<id>\"}} (check `dutState`, `capabilities` [effective = grant && hardware configured, including `enterDownload`], `grants`, `hardware`, `flashPresets`, `transfer`, `logsExport`, `relay.channels`, `adbSerial`). Use `domain_files` {{\"domainId\":\"<domainId>\",\"includeAncestors\":true}} to list shared firmware images across a domain and its ancestors.\n\
2. Live/archived serial, bulk logs & screenshots (Tools OR Resources; ANSI highlight codes stripped automatically):\n\
   - Live tail: resource `duthub://dut/{{dutId}}/serial/tail` OR `serial_read` {{\"dutId\":\"<id>\",\"tail\":100}} (track `sessionEpoch` to detect restarts).\n\
   - Bulk logs: `log_export` {{\"dutId\":\"<id>\"}} (inline if <=256 KiB, or single HTTP GET on `downloadUrl`/`gzipDownloadUrl` with SHA-256); per-segment pagination via `log_segments` + `log_segment_read`. Always save Agent-side downloaded logs and transfer logs under `.duthub/logs/<dutId>/` in your workspace (never repo root or `/tmp`).\n\
   - Screenshot/Recording: `media_streams` {{\"dutId\":\"<id>\",\"op\":{{\"kind\":\"snapshot\"}}}} (read returned PNG via `artifact.resourceUri`) or `recordStart`/`recordStop`.\n\
   - Streaming file download: fetch staged images, recordings, screenshots, or any `dut_files` entry via HTTP `GET /dut/{{dutId}}/files/{{fileId}}` (Bearer, supports single-range `Range`, returns `X-Content-SHA256`, percent-encode non-ASCII segments).\n\
   - Workspace virtual `/` files: treat `workDir` strictly as root `/`; call `workspace_list` (`{{\"path\":\"/\"}}`), `workspace_read_text` (`{{\"path\":\"/...\"}}`), or HTTP `GET /workspace/files/<path>` (Bearer). Dot-entries and out-of-root paths are forbidden.\n\
3. Upload images, control board, ADB debug & flash (user-configured listeners with matching DUT grants):\n\
   - Image upload (requires `flash` grant): stream `.img`/`.bin`/`.iso` per-DUT via `PUT /dut/{{dutId}}/image/{{filename}}` (or tus 1.0.0 `/dut/{{dutId}}/transfer`), or shared across a domain tree via `PUT /domain/{{domainId}}/image/{{filename}}` (or tus 1.0.0 `/domain/{{domainId}}/transfer`; downloadable by self and descendants via `GET /domain/{{domainId}}/image/{{filename}}`). Verify via `dut_files` {{\"dutId\":\"<id>\",\"category\":\"image\"}} (includes inherited shared images when `includeShared:true`) or `domain_files`. Uploading a different filename is allowed concurrently while flashing; uploading the same `activeFlashFile` returns `409 FILE_IN_USE` (per-DUT) or `409 IMAGE_IN_USE` (domain shared).\n\
   - Hardware control: `dut_control` {{\"dutId\":\"<id>\",\"action\":\"reset\"|\"power_cycle\"|\"enter_download\"|\"custom_key\"}} (check `dut_status.capabilities` and `relay.keys` first; missing channels fail immediately with `RELAY_CHANNEL_NOT_CONFIGURED` listing `configuredChannels`).\n\
   - Multi-Agent arbitration: concurrent calls auto-queue in FIFO order (`waitMs`, default 5000ms). For multi-step atomic flows (enter download mode -> flash -> verify), acquire a session lease via `dut_control` {{\"dutId\":\"<id>\",\"action\":\"acquire_lease\",\"sessionName\":\"...\",\"waitMs\":15000}}, pass `leaseId` to each step, and finish with `release_lease`. If access cannot be acquired (manual takeover, GUI holding control, another Agent busy, protected flash, or missing grant), duthub automatically raises a desktop human-intervention alert explaining why and returns `humanNotified`/`reason`/`holder` in error data (set `notifyOnBlocked: false` to probe silently).\n\
   - Only `reset` wired: `serial_exec` {{\"dutId\":\"<id>\",\"reboot\":\"reset\",\"waitFor\":\"Hit any key\",\"send\":\"\\r\",\"thenSend\":\"<board-command>\\r\",\"timeoutMs\":15000}} or Linux `{{\"dutId\":\"<id>\",\"text\":\"reboot loader\\r\"}}`.\n\
   - ADB debugging: `adb_exec` {{\"dutId\":\"<id>\",\"op\":\"shell\"|\"reboot\"|\"reboot_loader\"|\"logcat\"|\"push\"|\"pull\"}} (`push`/`pull` strictly fenced inside the DUT folder). On `ADB_DEVICE_OFFLINE` (or empty `adb_list_devices` with `hostHasUnboundAdbDevices: true`), do not retry-loop: notify operator via `notify_user` and fall back to `serial_exec`.\n\
   - Flashing: check `dut_files(category=\"image\")` or `domain_files` (upload first if absent) -> `acquire_lease` -> enter download mode -> confirm via read-only `flash_list` (`inDownload`, `targetId`) -> `flash_update` (`fileId`: `image/<name>`, `domain:<domainId>/image/<name>`, or bare `<name>` resolved nearest-first; optional `presetId` from `dut_status.flashPresets` and explicit `targetId` on multi-board hosts) -> verify boot (or reset via `dut_control` if needed) -> `release_lease`.\n\
4. Alert desktop user & structured feedback: `notify_user` {{\"message\":\"...\",\"title\":\"...\",\"level\":\"info|warning|error\",\"dutId\":\"<id>\"}}{notify_scope} (check `uiConnected` and stop retrying when `throttled`/`dedup`); `agent_feedback` (check `dut_files(category=\"feedback\")` first to avoid duplicates; one concise 4-part entry per issue, never include secrets or host paths).\n\
SECURITY: File access is strictly confined inside duthub's work directory; host OS commands and out-of-root paths are forbidden."
        ))
    }
}

impl McpServerCore {
    async fn read_resource_for_principal(
        &self,
        principal: Principal,
        uri: String,
    ) -> Result<rmcp::model::ReadResourceResponse, rmcp::ErrorData> {
        // Whole-file binary reads use the configurable `max_binary_resource_bytes`
        // field (default 4 MiB); text resources keep their fixed 256 KiB budget.
        const MAX_TEXT_RESOURCE_BYTES: usize = 256 * 1024;
        if uri.starts_with("duthub://evidence/") {
            return self.read_export(&uri, &principal).await;
        }
        if uri.starts_with("skill://") {
            self.authorize_any_read(&principal)?;
            let (_, text) =
                crate::skill::published_files(self.listener_endpoint, self.state.locale())
                    .into_iter()
                    .find(|(name, _)| name == &uri)
                    .ok_or_else(|| {
                        rmcp::ErrorData::resource_not_found("Unknown skill resource", None)
                    })?;
            return Ok(rmcp::model::ReadResourceResult::new(vec![
                rmcp::model::ResourceContents::text(text, uri).with_mime_type("text/markdown"),
            ])
            .into());
        }
        if let Some(rest) = uri.strip_prefix("duthub://domain/") {
            let Some((raw_domain_id, sub)) = rest.split_once('/') else {
                return Err(rmcp::ErrorData::invalid_params(
                    "Expected duthub://domain/{domainId}/image/{filename}",
                    None,
                ));
            };
            let Some(raw_filename) = sub.strip_prefix("image/") else {
                return Err(rmcp::ErrorData::invalid_params(
                    "Expected duthub://domain/{domainId}/image/{filename}",
                    None,
                ));
            };
            let domain_id = decode_virtual_url_path(raw_domain_id)
                .map_err(|err| rmcp::ErrorData::invalid_params(err.to_string(), None))?;
            let filename = decode_virtual_url_path(raw_filename)
                .map_err(|err| rmcp::ErrorData::invalid_params(err.to_string(), None))?;
            self.authorize_domain(&principal, &domain_id, DutAction::Read)?;
            let root = self
                .state
                .dut_artifact_root()
                .ok_or_else(|| state_err("Workspace root directory unavailable"))?;
            let folder = self
                .state
                .domain_folder_name(&domain_id)
                .ok_or_else(|| rmcp::ErrorData::resource_not_found("Unknown domain", None))?;
            let domain_owned = domain_id.clone();
            let filename_owned = filename.clone();
            let max_bin = usize::try_from(self.max_binary_resource_bytes).unwrap_or(usize::MAX);
            let (mut file, size, _) = tokio::task::spawn_blocking(move || {
                duthub_core::domain_artifacts::open_domain_image_for_read(
                    &root,
                    &domain_owned,
                    &folder,
                    &filename_owned,
                )
            })
            .await
            .map_err(|join| state_err(&format!("domain resource worker failed: {join}")))?
            .map_err(|err| workspace_io_err(&err))?;
            if usize::try_from(size).unwrap_or(usize::MAX) > max_bin {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "Domain image exceeds {max_bin}-byte resource limit; use GET /domain/{domain_id}/image/{filename}"
                    ),
                    Some(serde_json::json!({ "code": "RESOURCE_TOO_LARGE" })),
                ));
            }
            let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                use std::io::Read as _;
                let mut buf = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
                std::io::Read::take(
                    &mut file,
                    u64::try_from(max_bin).unwrap_or(u64::MAX).saturating_add(1),
                )
                .read_to_end(&mut buf)?;
                Ok(buf)
            })
            .await
            .map_err(|join| state_err(&format!("domain resource read failed: {join}")))?
            .map_err(|err| workspace_io_err(&err))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![
                    rmcp::model::ResourceContents::blob(b64, uri)
                        .with_mime_type("application/octet-stream"),
                ]),
            ));
        }
        if let Some(rel) = uri.strip_prefix("duthub://workspace/") {
            self.authorize_any_read(&principal)?;
            let root = self
                .state
                .dut_artifact_root()
                .ok_or_else(|| state_err("Workspace root directory unavailable"))?;
            let allowed_duts = self.readable_dut_ids(&principal);
            let allowed_domains = self.readable_domain_ids(&principal);
            let policy = self.workspace_root_policy();
            let decoded_rel = decode_virtual_url_path(rel).map_err(|err| workspace_io_err(&err))?;
            let max_bin = usize::try_from(self.max_binary_resource_bytes).unwrap_or(usize::MAX);
            let (mut file, canonical, size, _) = tokio::task::spawn_blocking(move || {
                duthub_core::workspace_fs::open_file(
                    &root,
                    &decoded_rel,
                    policy,
                    |id| allowed_duts.as_ref().is_none_or(|set| set.contains(id)),
                    |dom_id| {
                        allowed_domains
                            .as_ref()
                            .is_none_or(|set| set.contains(dom_id))
                    },
                )
            })
            .await
            .map_err(|join| state_err(&format!("workspace resource worker failed: {join}")))?
            .map_err(|err| workspace_io_err(&err))?;

            let mime = mime_for_filename(&canonical);
            let is_text = mime.starts_with("text/") || mime == "application/json";
            let limit = if is_text {
                MAX_TEXT_RESOURCE_BYTES
            } else {
                max_bin
            };
            if usize::try_from(size).unwrap_or(usize::MAX) > limit {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "Workspace file exceeds {limit}-byte resource limit; use workspace_read_text or GET /workspace/files/..."
                    ),
                    Some(serde_json::json!({ "code": "RESOURCE_TOO_LARGE" })),
                ));
            }
            let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                use std::io::Read as _;
                let mut buf = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
                std::io::Read::take(
                    &mut file,
                    u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1),
                )
                .read_to_end(&mut buf)?;
                Ok(buf)
            })
            .await
            .map_err(|join| state_err(&format!("workspace resource read failed: {join}")))?
            .map_err(|err| workspace_io_err(&err))?;
            if bytes.len() > limit {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "Workspace file exceeds {limit}-byte resource limit; use workspace_read_text or GET /workspace/files/..."
                    ),
                    Some(serde_json::json!({ "code": "RESOURCE_TOO_LARGE" })),
                ));
            }

            let resource = if is_text {
                match String::from_utf8(bytes) {
                    Ok(text) => rmcp::model::ResourceContents::text(text, uri).with_mime_type(mime),
                    Err(err) => {
                        let b64 =
                            base64::engine::general_purpose::STANDARD.encode(err.into_bytes());
                        rmcp::model::ResourceContents::blob(b64, uri)
                            .with_mime_type("application/octet-stream")
                    }
                }
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                rmcp::model::ResourceContents::blob(b64, uri).with_mime_type(mime)
            };
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![resource]),
            ));
        }
        let Some(rest) = uri.strip_prefix("duthub://dut/") else {
            return Err(rmcp::ErrorData::invalid_params(
                "URI must start with duthub://dut/{dutId}/... or duthub://workspace/{path}",
                None,
            ));
        };
        let Some((dut_id, subpath)) = rest.split_once('/') else {
            return Err(rmcp::ErrorData::invalid_params(
                "Invalid duthub resource URI; expected duthub://dut/{dutId}/(serial/tail|serial/screen|logs/{segmentId}|files/{fileId})",
                None,
            ));
        };
        if dut_id.is_empty() || dut_id.contains("..") || dut_id.contains('\\') {
            return Err(rmcp::ErrorData::invalid_params(
                "Invalid dutId in resource URI",
                None,
            ));
        }
        if subpath == "serial/screen" {
            self.authorize_read(&principal, dut_id)?;
            let Some(mut text) = self.render_dut_screen(dut_id, None) else {
                return Err(rmcp::ErrorData::invalid_params(
                    "DUT session is not open; read archived logs via duthub://dut/{dutId}/logs/{segmentId}",
                    None,
                ));
            };
            if text.len() > MAX_TEXT_RESOURCE_BYTES {
                let mut cut = MAX_TEXT_RESOURCE_BYTES;
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
            }
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![rmcp::model::ResourceContents::text(
                    text, uri,
                )]),
            ));
        }
        if subpath == "serial/tail" {
            self.authorize_read(&principal, dut_id)?;
            let Some(result) = self.state.serial_read(dut_id, 0, usize::MAX) else {
                return Err(rmcp::ErrorData::invalid_params(
                    "DUT session is not open; read archived logs via duthub://dut/{dutId}/logs/{segmentId}",
                    None,
                ));
            };
            let start = result.lines.len().saturating_sub(150);
            let mut text = String::new();
            let mut stripper = crate::keys::AnsiStreamStripper::new();
            for line in &result.lines[..start] {
                if !line.is_tx {
                    stripper.feed_discard(&line.text);
                }
            }
            for line in &result.lines[start..] {
                let clean = if line.is_tx {
                    line.text.clone()
                } else {
                    stripper.push(&line.text)
                };
                if text.len() + clean.len() > MAX_TEXT_RESOURCE_BYTES {
                    break;
                }
                text.push_str(&clean);
            }
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![rmcp::model::ResourceContents::text(
                    text, uri,
                )]),
            ));
        }
        if let Some(segment_id) = subpath.strip_prefix("logs/") {
            self.authorize_scoped_read(&principal, dut_id)?;
            let dir = self
                .state
                .log_archive_dir()
                .ok_or_else(|| state_err("Log archive unavailable"))?;
            let artifact_root = self.state.dut_artifact_root();
            let roots = duthub_core::log_archive::resolve_roots(&dir, artifact_root.as_deref());
            let mut out = String::new();
            let mut offset = 0u64;
            let mut stripper = crate::keys::AnsiStreamStripper::new();
            loop {
                let page = duthub_core::log_archive::read(&roots, dut_id, segment_id, offset)
                    .map_err(|err| state_err(&err.to_string()))?;
                let clean_page = stripper.push(&page.text);
                if !clean_page.is_empty() {
                    let remaining = MAX_TEXT_RESOURCE_BYTES.saturating_sub(out.len());
                    if clean_page.len() <= remaining {
                        out.push_str(&clean_page);
                    } else {
                        let mut cut = remaining;
                        while cut > 0 && !clean_page.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        out.push_str(&clean_page[..cut]);
                        break;
                    }
                }
                if page.eof || page.next_offset <= offset || out.len() >= MAX_TEXT_RESOURCE_BYTES {
                    break;
                }
                offset = page.next_offset;
            }
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![rmcp::model::ResourceContents::text(
                    out, uri,
                )]),
            ));
        }
        if let Some(file_id) = subpath.strip_prefix("files/") {
            self.authorize_scoped_read(&principal, dut_id)?;
            let root = self
                .state
                .dut_artifact_root()
                .ok_or_else(|| state_err("DUT artifact directory unavailable"))?;
            let dut = self
                .state
                .dut_info(dut_id)
                .ok_or_else(|| state_err("DUT not found"))?;
            let mut all = Vec::new();
            let mut offset = 0u64;
            let limit_bytes = usize::try_from(self.max_binary_resource_bytes).unwrap_or(usize::MAX);
            loop {
                let (chunk, next, eof) = duthub_core::dut_artifacts::read_file(
                    &root,
                    &dut.dut_id,
                    &dut.name,
                    file_id,
                    offset,
                )
                .map_err(|error| self.dut_dir_error(&error, dut_id))?;
                if all.len() + chunk.len() > limit_bytes {
                    return Err(rmcp::ErrorData::invalid_params(
                        format!(
                            "File exceeds {limit_bytes}-byte resource limit; use dut_file_read                              with offset pagination or GET /dut/{{dutId}}/files/{{fileId}}                              for streaming download"
                        ),
                        Some(serde_json::json!({ "code": "RESOURCE_TOO_LARGE" })),
                    ));
                }
                all.extend_from_slice(&chunk);
                if eof || next <= offset {
                    break;
                }
                offset = next;
            }
            let mime = mime_for_filename(file_id);
            let resource = if mime.starts_with("text/") || mime == "application/json" {
                let text = String::from_utf8_lossy(&all).into_owned();
                rmcp::model::ResourceContents::text(text, uri).with_mime_type(mime)
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&all);
                rmcp::model::ResourceContents::blob(b64, uri).with_mime_type(mime)
            };
            return Ok(rmcp::model::ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![resource]),
            ));
        }
        Err(rmcp::ErrorData::invalid_params(
            "Unknown duthub resource path; use serial/tail, logs/{segmentId}, or files/{fileId}",
            None,
        ))
    }
}

pub(crate) fn mime_for_filename(name: &str) -> &'static str {
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("ts") => "video/mp2t",
        Some("mp4") => "video/mp4",
        Some("json") => "application/json",
        Some(
            "log" | "txt" | "md" | "csv" | "yaml" | "yml" | "toml" | "ini" | "conf" | "sh" | "py"
            | "rs" | "c" | "h",
        ) => "text/plain",
        _ => "application/octet-stream",
    }
}

fn encode_virtual_url_path(canonical: &str) -> String {
    use std::fmt::Write as _;

    canonical
        .strip_prefix('/')
        .unwrap_or(canonical)
        .split('/')
        .map(|segment| {
            let mut out = String::with_capacity(segment.len());
            for byte in segment.bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~') {
                    out.push(char::from(byte));
                } else {
                    let _ = write!(out, "%{byte:02X}");
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn decode_virtual_url_path(raw: &str) -> std::io::Result<String> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid percent-encoding in workspace resource URI",
        )
    };
    let mut decoded_segments = Vec::new();
    for segment in raw.split('/') {
        let bytes = segment.as_bytes();
        let mut buf = Vec::with_capacity(bytes.len());
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'%' {
                if idx + 2 >= bytes.len() {
                    return Err(invalid());
                }
                let hex = std::str::from_utf8(&bytes[idx + 1..idx + 3]).map_err(|_| invalid())?;
                let val = u8::from_str_radix(hex, 16).map_err(|_| invalid())?;
                buf.push(val);
                idx += 3;
            } else {
                buf.push(bytes[idx]);
                idx += 1;
            }
        }
        let seg = String::from_utf8(buf).map_err(|_| invalid())?;
        if seg.contains(['/', '\\', '\0']) {
            return Err(invalid());
        }
        decoded_segments.push(seg);
    }
    Ok(decoded_segments.join("/"))
}

fn workspace_io_err(error: &std::io::Error) -> rmcp::ErrorData {
    match error.kind() {
        std::io::ErrorKind::InvalidInput => rmcp::ErrorData::invalid_params(
            "Invalid virtual workspace path inside '/' (dot-entries, traversal, backslashes, and host paths are rejected)",
            Some(serde_json::json!({ "code": "INVALID_WORKSPACE_PATH" })),
        ),
        std::io::ErrorKind::PermissionDenied => rmcp::ErrorData::invalid_params(
            "Workspace path access denied (not authorized or restricted file type)",
            Some(serde_json::json!({ "kind": "authorization", "code": "UNAUTHORIZED" })),
        ),
        std::io::ErrorKind::NotFound => rmcp::ErrorData::invalid_params(
            "Workspace path not found inside '/'",
            Some(serde_json::json!({ "code": "NOT_FOUND" })),
        ),
        std::io::ErrorKind::InvalidData => rmcp::ErrorData::invalid_params(
            error.to_string(),
            Some(serde_json::json!({ "code": "BINARY_OR_NON_UTF8" })),
        ),
        _ => state_err("Workspace filesystem operation failed"),
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::snapshot::SnapshotState;
    use duthub_core::agent_access::{
        AgentAccessRuntime, AgentAccessSettings, AgentCredential, EndpointScope,
    };
    use duthub_core::audit::AuditSink;
    use duthub_core::domain::{DomainTopology, DutDomain};
    use duthub_core::lease::ControlLeaseManager;
    use duthub_core::model::{
        AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig, HidConfig,
        McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
    };

    fn test_topology() -> DomainTopology {
        let dut = |id: &str, domain_id: Option<&str>| DutConfig {
            id: id.into(),
            name: id.into(),
            domain_id: domain_id.map(str::to_owned),
            serial: SerialConfig::default(),
            adb: AdbConfig::default(),
            relay: RelayConfig::Disabled,
            mcp: McpConfig::default_http(),
            a2a: DutA2aConfig::default(),
            flash: FlashConfig::default(),
            media: DutMediaConfig::default(),
            heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig::default(),
        };
        DomainTopology::from_duts(&DutsFile {
            version: 1,
            hosts: Vec::new(),
            relay_boards: Vec::new(),
            alerts_by_dut: std::collections::BTreeMap::new(),
            disabled_mcp_duts: std::collections::BTreeSet::new(),
            mcp_loopback_only_duts: std::collections::BTreeSet::new(),
            domains: vec![DutDomain {
                id: "dom-a".into(),
                name: "DomainA".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            }],
            disabled_mcp_domains: std::collections::BTreeSet::new(),
            mcp_loopback_only_domains: std::collections::BTreeSet::new(),
            duts: vec![dut("dut-a", Some("dom-a")), dut("dut-b", None)],
        })
    }

    #[test]
    fn list_and_approval_are_limited_to_granted_duts_and_actions() {
        let snapshot =
            std::env::temp_dir().join(format!("duthub-mcp-scope-{}.json", std::process::id()));
        std::fs::write(&snapshot, r#"{"version":1,"tsUnixMs":0,"duts":[
             {"dutId":"dut-a","name":"Allowed","source":"idle","serial":{"host":"local","port":"COM30","baud":115200,"format":"8N1"},"adbSerial":"visible-device","lines":[]},
             {"dutId":"dut-b","name":"Other","source":"idle","serial":{"host":"local","port":"COM31","baud":115200,"format":"8N1"},"adbSerial":"other-device","lines":[]}
        ]}"#).unwrap();
        let state = Arc::new(SnapshotState::load(&snapshot));
        std::fs::remove_file(&snapshot).unwrap();
        let audit = AuditSink::memory();
        let access = AccessContext::new(
            AgentAccessRuntime::from_settings_and_topology(
                AgentAccessSettings {
                    enabled: true,
                    agents: vec![AgentCredential {
                        listener_id: None,
                        id: "fixture".into(),
                        scope: EndpointScope::domain("dom-a"),
                        agent_name: "fixture".into(),
                        token: "test-only".into(),
                        enabled: true,
                        action_filter: Some(vec![
                            DutAction::Read,
                            DutAction::SerialWrite,
                            DutAction::Adb,
                        ]),
                    }],
                    ..AgentAccessSettings::default()
                },
                test_topology(),
            ),
            Arc::new(ControlLeaseManager::new(None)),
            audit,
        );
        let server = McpServerCore::new(state, Some(Arc::new(access)));
        let principal = Principal::Agent {
            agent_name: "fixture".into(),
            credential_id: "fixture".into(),
        };
        let Json(list) = server
            .dut_list(CurrentPrincipal(principal.clone()))
            .unwrap();
        let authorized = list["duts"].as_array().unwrap();
        assert_eq!(authorized.len(), 1);
        assert_eq!(authorized[0]["dut_id"], "dut-a");
        assert_eq!(
            server.readable_adb_serials(&principal),
            Some(["visible-device".to_owned()].into_iter().collect())
        );
        let Json(all) = server
            .dut_list(CurrentPrincipal(Principal::LocalAdmin))
            .unwrap();
        assert_eq!(all["duts"].as_array().unwrap().len(), 2);

        let request = |dut: &str, action: &str| {
            server.approval_request(
                Parameters(ApprovalRequestArgs {
                    dut_id: dut.into(),
                    action: action.into(),
                    args: serde_json::json!({}),
                }),
                CurrentPrincipal(principal.clone()),
            )
        };
        assert!(request("dut-a", "serial.write").is_ok());
        assert!(request("dut-a", "control.power").is_err());
        assert!(request("dut-b", "serial.write").is_err());
        let unavailable = request("dut-a", "adb.shell").err().unwrap();
        assert_eq!(unavailable.data.unwrap()["code"], "TOOL_UNAVAILABLE");
    }

    #[tokio::test]
    async fn dut_bound_listener_reads_only_its_dut() {
        let snapshot = std::env::temp_dir().join(format!(
            "duthub-mcp-bound-{}-{:?}.json",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&snapshot, r#"{"version":1,"tsUnixMs":0,"duts":[
             {"dutId":"dut-a","name":"Bound","source":"idle","serial":{"host":"local","port":"COM30","baud":115200,"format":"8N1"},"adbSerial":"bound-device","lines":[]},
             {"dutId":"dut-b","name":"Other","source":"idle","serial":{"host":"local","port":"COM31","baud":115200,"format":"8N1"},"adbSerial":"other-device","lines":[]}
        ]}"#).unwrap();
        let state = Arc::new(SnapshotState::load(&snapshot));
        std::fs::remove_file(&snapshot).unwrap();
        let access = AccessContext::new(
            AgentAccessRuntime::from_settings_and_topology(
                AgentAccessSettings {
                    enabled: true,
                    agents: vec![AgentCredential {
                        listener_id: Some("dut-a-mcp".into()),
                        id: "fixture".into(),
                        scope: EndpointScope::dut("dut-a"),
                        agent_name: "fixture".into(),
                        token: "test-only".into(),
                        enabled: true,
                        action_filter: Some(vec![DutAction::Read]),
                    }],
                    ..AgentAccessSettings::default()
                },
                test_topology(),
            ),
            Arc::new(ControlLeaseManager::new(None)),
            AuditSink::memory(),
        );
        let server = McpServerCore::new(state, Some(Arc::new(access)))
            .with_listener_scope(EndpointScope::dut("dut-a"));
        let principal = Principal::Agent {
            agent_name: "fixture".into(),
            credential_id: "fixture".into(),
        };

        let Json(list) = server
            .dut_list(CurrentPrincipal(principal.clone()))
            .unwrap();
        let duts = list["duts"].as_array().unwrap();
        assert_eq!(duts.len(), 1);
        assert_eq!(duts[0]["dut_id"], "dut-a");

        let other_info = server
            .dut_status(
                Parameters(DutInfoArgs {
                    dut_id: "dut-b".into(),
                }),
                CurrentPrincipal(principal.clone()),
            )
            .await
            .err()
            .expect("cross-DUT status must be rejected");
        assert!(
            other_info.message.contains("UNAUTHORIZED"),
            "{other_info:?}"
        );

        let other_logs = server
            .log_segments(
                Parameters(LogSegmentsArgs {
                    dut_id: "dut-b".into(),
                    offset: 0,
                    limit: 10,
                }),
                CurrentPrincipal(principal.clone()),
            )
            .err()
            .expect("cross-DUT logs must be rejected");
        assert!(
            other_logs.message.contains("UNAUTHORIZED"),
            "{other_logs:?}"
        );

        let other_files = server
            .dut_files(
                Parameters(DutFilesArgs {
                    dut_id: Some("dut-b".into()),
                    category: None,
                    include_shared: None,
                    offset: 0,
                    limit: 10,
                }),
                CurrentPrincipal(principal.clone()),
            )
            .err()
            .expect("cross-DUT files must be rejected");
        assert!(
            other_files.message.contains("UNAUTHORIZED"),
            "{other_files:?}"
        );

        assert_eq!(server.scoped_dut(None), Some("dut-a"));
        assert_eq!(server.scoped_dut(Some("dut-b")), Some("dut-b"));
    }

    fn overlay_access() -> Arc<AccessContext> {
        let auth = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings::default(),
            test_topology(),
        );
        auth.set_session_listener(
            duthub_core::agent_access::AgentListener {
                id: "session-a".into(),
                port: 0,
                scope: EndpointScope::domain("dom-a"),
            },
            AgentCredential {
                listener_id: Some("session-a".into()),
                id: "cred-session".into(),
                scope: EndpointScope::domain("dom-a"),
                agent_name: "session-agent".into(),
                token: duthub_core::agent_access::generate_token(),
                enabled: true,
                action_filter: Some(vec![DutAction::Read]),
            },
        )
        .unwrap();
        Arc::new(AccessContext::new(
            auth,
            Arc::new(ControlLeaseManager::new(None)),
            AuditSink::memory(),
        ))
    }

    /// A read grant in the runtime overlay satisfies the read check.
    #[test]
    fn any_read_uses_merged_overlay_grants() {
        let server = McpServerCore::new(Arc::new(SnapshotState::empty()), Some(overlay_access()));
        let session = Principal::Agent {
            agent_name: "session-agent".into(),
            credential_id: "cred-session".into(),
        };
        server
            .authorize_any_read(&session)
            .expect("overlay read grant must satisfy any-read");
        let unknown = Principal::Agent {
            agent_name: "unknown".into(),
            credential_id: "cred-unknown".into(),
        };
        let error = server
            .authorize_any_read(&unknown)
            .expect_err("unknown credential must be rejected");
        assert!(error.message.contains("UNAUTHORIZED"), "{error:?}");
        server
            .authorize_any_read(&Principal::LocalAdmin)
            .expect("LocalAdmin must be unrestricted");
    }

    /// Stdio local access and an authenticated read grant allow skill export. A zero-grant credential is refused.
    #[test]
    fn skill_export_requires_any_read_grant_but_allows_local_admin() {
        let state = Arc::new(SnapshotState::empty());
        let stdio = McpServerCore::new(state.clone(), None);
        let Json(data) = stdio
            .skill_export(CurrentPrincipal(Principal::LocalAdmin))
            .expect("stdio LocalAdmin can read SKILL.md");
        assert_eq!(data["ok"], serde_json::json!(true));

        let zero_grant_auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            agents: vec![AgentCredential {
                listener_id: None,
                id: "cred-none".into(),
                scope: EndpointScope::root_domain(),
                agent_name: "no-grant".into(),
                token: duthub_core::agent_access::generate_token(),
                enabled: true,
                action_filter: Some(Vec::new()),
            }],
            ..Default::default()
        });
        let zero_grant = McpServerCore::new(
            state.clone(),
            Some(Arc::new(AccessContext::new(
                zero_grant_auth,
                Arc::new(ControlLeaseManager::new(None)),
                AuditSink::memory(),
            ))),
        );
        let Err(denied) = zero_grant.skill_export(CurrentPrincipal(Principal::Agent {
            agent_name: "no-grant".into(),
            credential_id: "cred-none".into(),
        })) else {
            panic!("Reject skill_export when no grants are present");
        };
        assert!(denied.message.contains("UNAUTHORIZED"), "{denied:?}");

        let granted = McpServerCore::new(state, Some(overlay_access()));
        granted
            .skill_export(CurrentPrincipal(Principal::Agent {
                agent_name: "session-agent".into(),
                credential_id: "cred-session".into(),
            }))
            .expect("overlay read grant can read SKILL.md");
    }

    /// The audit summary contains sizes and counts without result content.
    #[test]
    fn tool_call_summary_counts_but_does_not_leak_content() {
        use rmcp::model::{CallToolResult, ContentBlock, TextContent};

        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(serde_json::json!({
            "lines": [{"text": "secret body"}, {"text": "more"}],
            "session_id": "sess-secret"
        }));
        result.content = vec![ContentBlock::Text(TextContent::new("secret body"))];
        let summary = summarize_tool_result(&result);
        assert!(summary.contains("lines=2"), "{summary}");
        assert!(summary.contains("content_bytes=11"), "{summary}");
        assert!(!summary.contains("secret"), "{summary}");
    }

    /// Server instructions advertise MCP skill discovery and streaming file downloads.
    #[test]
    fn initialize_instructions_advertise_skill_and_file_download() {
        let state = Arc::new(SnapshotState::empty());
        let server = McpServerCore::new(state, None);
        let instructions = server
            .get_info()
            .instructions
            .expect("instructions must be present");
        assert!(instructions.contains("skill_export"), "{instructions}");
        assert!(
            instructions.contains("skill://duthub/SKILL.md"),
            "{instructions}"
        );
        assert!(
            instructions.contains("skill://duthub/references/tools-and-errors.md"),
            "{instructions}"
        );
        assert!(
            instructions.contains("skill://duthub/references/recipes.md"),
            "{instructions}"
        );
        assert!(
            instructions.contains("skill://duthub/references/hooks.md"),
            "{instructions}"
        );
        assert!(
            instructions.contains("GET /dut/{dutId}/files/{fileId}"),
            "{instructions}"
        );
    }
}

#[cfg(test)]
mod serial_regex_tests {
    use super::{compile_bounded_regex, matches_serial_regex};

    #[test]
    fn matches_raw_and_clean_serial_data_with_backreferences() {
        let pattern = compile_bounded_regex(r"(?<=id:)(\d+)-\1\b", "waitRegex").unwrap();
        for (raw, clean) in [("id:12-12", ""), ("id:\x1b[31m12-12", "id:12-12")] {
            assert!(matches_serial_regex(&pattern, raw, clean, "waitRegex").unwrap());
        }
        assert!(!matches_serial_regex(&pattern, "id:12-13", "", "expectRegex").unwrap());
        assert!(compile_bounded_regex(&"a".repeat(257), "waitRegex").is_err());
    }

    #[test]
    fn backtrack_limit_is_an_error() {
        let re = fancy_regex::RegexBuilder::new(r"(x+x+)+(?>y)")
            .backtrack_limit(1)
            .build()
            .unwrap();
        assert!(matches_serial_regex(&re, "xxxxxxxxxxy", "", "expectRegex").is_err());
    }
}

#[cfg(test)]
mod flash_preflight_tests {
    #[test]
    fn rockchip_driver_classifies_download_mode() {
        let driver =
            duthub_flash::driver_for(duthub_core::model::FlashDriverKind::RockchipUpgradeTool)
                .unwrap();
        let loader = duthub_flash::select_flash_target(
            driver.parse_devices(
                "DevNo=1\tVid=0x2207,Pid=0x350e,LocationID=101\tMode=Loader\n",
                "",
            ),
            None,
        );
        assert!(loader.in_download);
        let maskrom = duthub_flash::select_flash_target(
            driver.parse_devices("List of rockusb connected(1)\nMode=MASKROM\n", ""),
            None,
        );
        assert!(maskrom.in_download);
        let empty = duthub_flash::select_flash_target(
            driver.parse_devices("List of rockusb connected(0)\r\n", ""),
            None,
        );
        assert!(!empty.in_download);
    }
}

#[cfg(test)]
mod osc3008_telemetry_and_log_clean_tests {
    use super::*;
    use crate::state::{
        AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DutInfo, DutSummary, LogLineDto,
        LogReadResult, McpState, ProcessResultDto,
    };
    use duthub_core::ipc::{TerminalContextFrame, TerminalContextSnapshot};

    struct ContextStubState {
        ctx: Option<TerminalContextSnapshot>,
    }

    impl McpState for ContextStubState {
        fn list_duts(&self) -> Vec<DutSummary> {
            Vec::new()
        }

        fn dut_info(&self, _dut_id: &str) -> Option<DutInfo> {
            None
        }

        fn serial_read(
            &self,
            _dut_id: &str,
            _since_seq: u64,
            _limit: usize,
        ) -> Option<LogReadResult> {
            None
        }

        fn serial_write(
            &self,
            _dut_id: &str,
            _text: &str,
            _writer: duthub_core::lease::WriteIdentity,
        ) -> Result<(), String> {
            Err("unsupported in test".into())
        }

        fn serial_terminal_context(&self, _dut_id: &str) -> Option<TerminalContextSnapshot> {
            self.ctx.clone()
        }

        fn adb_list(&self) -> Vec<AdbDeviceDto> {
            Vec::new()
        }

        fn adb_shell(
            &self,
            _dut_id: &str,
            _argv: &[String],
            _writer: duthub_core::lease::WriteIdentity,
        ) -> Result<ProcessResultDto, String> {
            Err("unsupported in test".into())
        }

        fn control_power(
            &self,
            _dut_id: &str,
            _on: bool,
            _approval_token: &str,
            _writer: duthub_core::lease::WriteIdentity,
        ) -> Result<(), String> {
            Err("unsupported in test".into())
        }

        fn control_reset(
            &self,
            _dut_id: &str,
            _approval_token: &str,
            _writer: duthub_core::lease::WriteIdentity,
        ) -> Result<(), String> {
            Err("unsupported in test".into())
        }

        fn control_power_key(
            &self,
            _dut_id: &str,
            _long_press: bool,
            _approval_token: &str,
            _writer: duthub_core::lease::WriteIdentity,
        ) -> Result<(), String> {
            Err("unsupported in test".into())
        }

        fn approval_issue(
            &self,
            dut_id: &str,
            action: &str,
            _args_json: &str,
        ) -> ApprovalIssueResult {
            ApprovalIssueResult {
                token: String::new(),
                dut_id: dut_id.to_owned(),
                action: action.to_owned(),
                expires_in_secs: 0,
            }
        }

        fn approval_validate(
            &self,
            _token: &str,
            _dut_id: &str,
            _action: &str,
            _args_json: &str,
        ) -> Result<(), ApprovalErr> {
            Err(ApprovalErr {
                kind: duthub_core::ApprovalError::Unknown,
            })
        }
    }

    fn make_test_server(ctx: Option<TerminalContextSnapshot>) -> McpServerCore {
        let state = Arc::new(ContextStubState { ctx });
        let audit = duthub_core::audit::AuditSink::memory();
        let access = AccessContext::new(
            duthub_core::agent_access::AgentAccessRuntime::from_settings_and_topology(
                duthub_core::agent_access::AgentAccessSettings::default(),
                duthub_core::domain::DomainTopology::default(),
            ),
            Arc::new(duthub_core::ControlLeaseManager::new(None)),
            audit,
        );
        McpServerCore::new(state, Some(Arc::new(access)))
    }

    #[test]
    fn ut_dut_status_serial_telemetry_includes_or_omits_terminal_context() {
        let with_ctx = make_test_server(Some(TerminalContextSnapshot {
            kind: Some("shell".into()),
            user: Some("root".into()),
            hostname: Some("debian13".into()),
            cwd: Some("/root".into()),
            boot_id: Some("boot-1234".into()),
            depth: 1,
            stack: vec![TerminalContextFrame {
                id: "s1".into(),
                kind: Some("shell".into()),
                user: Some("root".into()),
                hostname: Some("debian13".into()),
                cwd: Some("/root".into()),
                boot_id: Some("boot-1234".into()),
                ..TerminalContextFrame::default()
            }],
            ..TerminalContextSnapshot::default()
        }));
        let mut payload = serde_json::json!({ "serial": {} });
        with_ctx.attach_dut_status_serial_telemetry(&mut payload, "dut-a", 115_200);
        assert_eq!(
            payload["serial"]["terminalContext"]["hostname"],
            serde_json::json!("debian13")
        );
        assert_eq!(
            payload["serial"]["terminalContext"]["bootId"],
            serde_json::json!("boot-1234")
        );
        assert_eq!(
            payload["serial"]["agentHighlightMode"],
            serde_json::json!("disabled")
        );

        let without_ctx = make_test_server(None);
        let mut empty_payload = serde_json::json!({ "serial": {} });
        without_ctx.attach_dut_status_serial_telemetry(&mut empty_payload, "dut-a", 115_200);
        assert!(empty_payload["serial"].get("terminalContext").is_none());
        assert_eq!(
            empty_payload["serial"]["agentHighlightMode"],
            serde_json::json!("disabled")
        );
    }

    #[test]
    fn ut_clean_log_lines_strips_split_osc3008_and_spoofed_prefixes() {
        let mut lines = vec![
            LogLineDto {
                seq: 1,
                text: "pre\x1b]3008;start=1;".into(),
                is_tx: false,
            },
            LogLineDto {
                seq: 2,
                text: "[TX] echo hi".into(),
                is_tx: true,
            },
            LogLineDto {
                seq: 3,
                text: "[TX] \x1b]3008;cmdline=secret\x07spoof".into(),
                is_tx: false,
            },
            LogLineDto {
                seq: 4,
                text: "[mark] \x1b]3008;cmdline=secret\x07".into(),
                is_tx: false,
            },
            LogLineDto {
                seq: 5,
                text: "type=shell;cwd=/tmp\x1b\\post".into(),
                is_tx: false,
            },
        ];
        // Line 3's BEL closes line 1's open OSC so `spoof` is plain text (no leaked `cmdline=`),
        // line 4's spoofed `[mark] ` prefix is still stripped, and line 5's `ESC \` is stripped.
        clean_log_lines(&mut lines);
        assert_eq!(lines[0].text, "pre");
        assert_eq!(lines[1].text, "[TX] echo hi");
        assert_eq!(lines[2].text, "spoof");
        assert_eq!(lines[3].text, "[mark] ");
        assert_eq!(lines[4].text, "type=shell;cwd=/tmppost");

        let mut spoof_only = vec![
            LogLineDto {
                seq: 1,
                text: "[TX] \x1b]3008;cmdline=secret\x07ok".into(),
                is_tx: false,
            },
            LogLineDto {
                seq: 2,
                text: "[mark] \x1b]3008;cmdline=secret\x07m".into(),
                is_tx: false,
            },
        ];
        clean_log_lines(&mut spoof_only);
        assert_eq!(spoof_only[0].text, "[TX] ok");
        assert_eq!(spoof_only[1].text, "[mark] m");
    }

    #[test]
    fn ut_format_agent_command_respects_three_tier_highlight_mode() {
        struct ModeStubState {
            mode: crate::state::AgentHighlightMode,
        }

        impl McpState for ModeStubState {
            fn list_duts(&self) -> Vec<DutSummary> {
                Vec::new()
            }
            fn dut_info(&self, _dut_id: &str) -> Option<DutInfo> {
                None
            }
            fn serial_read(
                &self,
                _dut_id: &str,
                _since_seq: u64,
                _limit: usize,
            ) -> Option<LogReadResult> {
                None
            }
            fn serial_write(
                &self,
                _dut_id: &str,
                _text: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn agent_highlight_mode(&self, _dut_id: &str) -> crate::state::AgentHighlightMode {
                self.mode.clone()
            }
            fn adb_list(&self) -> Vec<AdbDeviceDto> {
                Vec::new()
            }
            fn adb_shell(
                &self,
                _dut_id: &str,
                _argv: &[String],
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<ProcessResultDto, String> {
                Err("unsupported".into())
            }
            fn control_power(
                &self,
                _dut_id: &str,
                _on: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_reset(
                &self,
                _dut_id: &str,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_power_key(
                &self,
                _dut_id: &str,
                _long_press: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn approval_issue(
                &self,
                dut_id: &str,
                action: &str,
                _args_json: &str,
            ) -> ApprovalIssueResult {
                ApprovalIssueResult {
                    token: String::new(),
                    dut_id: dut_id.to_owned(),
                    action: action.to_owned(),
                    expires_in_secs: 0,
                }
            }
            fn approval_validate(
                &self,
                token: &str,
                _dut_id: &str,
                _action: &str,
                _args_json: &str,
            ) -> Result<(), ApprovalErr> {
                if token == "tok-ok" {
                    Ok(())
                } else {
                    Err(ApprovalErr {
                        kind: duthub_core::ApprovalError::Unknown,
                    })
                }
            }
        }

        let make = |mode: crate::state::AgentHighlightMode| {
            let state = Arc::new(ModeStubState { mode });
            let access = AccessContext::new(
                duthub_core::agent_access::AgentAccessRuntime::from_settings_and_topology(
                    duthub_core::agent_access::AgentAccessSettings::default(),
                    duthub_core::domain::DomainTopology::default(),
                ),
                Arc::new(duthub_core::ControlLeaseManager::new(None)),
                duthub_core::audit::AuditSink::memory(),
            );
            McpServerCore::new(state, Some(Arc::new(access)))
        };

        let osc = make(crate::state::AgentHighlightMode::SemanticOsc(
            crate::state::SemanticHighlightProtocol::Osc3008,
        ));
        assert_eq!(
            osc.format_agent_command("dut-a", "uname -a"),
            (std::borrow::Cow::Borrowed("uname -a"), true)
        );
        let mut st = serde_json::json!({ "serial": {} });
        osc.attach_dut_status_serial_telemetry(&mut st, "dut-a", 115_200);
        assert_eq!(
            st["serial"]["agentHighlightMode"],
            serde_json::json!("osc3008")
        );

        let osc133 = make(crate::state::AgentHighlightMode::SemanticOsc(
            crate::state::SemanticHighlightProtocol::Osc133,
        ));
        assert_eq!(
            osc133.format_agent_command("dut-a", "uname -a"),
            (std::borrow::Cow::Borrowed("uname -a"), true)
        );
        let mut st133 = serde_json::json!({ "serial": {} });
        osc133.attach_dut_status_serial_telemetry(&mut st133, "dut-a", 115_200);
        assert_eq!(
            st133["serial"]["agentHighlightMode"],
            serde_json::json!("osc133")
        );

        let marker = make(crate::state::AgentHighlightMode::Marker("# [agent]".into()));
        let (wire, osc_flag) = marker.format_agent_command("dut-a", "uname -a");
        assert_eq!(wire, "uname -a # [agent]");
        assert!(!osc_flag);
        let mut st_marker = serde_json::json!({ "serial": {} });
        marker.attach_dut_status_serial_telemetry(&mut st_marker, "dut-a", 115_200);
        assert_eq!(
            st_marker["serial"]["agentHighlightMode"],
            serde_json::json!("marker")
        );

        let off = make(crate::state::AgentHighlightMode::Disabled);
        assert_eq!(
            off.format_agent_command("dut-a", "uname -a"),
            (std::borrow::Cow::Borrowed("uname -a"), false)
        );
        let mut st_off = serde_json::json!({ "serial": {} });
        off.attach_dut_status_serial_telemetry(&mut st_off, "dut-a", 115_200);
        assert_eq!(
            st_off["serial"]["agentHighlightMode"],
            serde_json::json!("disabled")
        );
    }

    #[tokio::test]
    async fn ut_handlers_enforce_highlight_routing_split_osc_stripping_and_wait_oracle_isolation() {
        use std::path::PathBuf;
        use std::sync::Mutex;

        struct RecordingState {
            mode: crate::state::AgentHighlightMode,
            lines: Vec<LogLineDto>,
            writes: Arc<Mutex<Vec<(String, bool)>>>,
            archive_dir: PathBuf,
            artifact_root: PathBuf,
        }

        impl McpState for RecordingState {
            fn list_duts(&self) -> Vec<DutSummary> {
                vec![DutSummary {
                    dut_id: "dut-a".into(),
                    name: "BoardA".into(),
                    source: "device".into(),
                    port: "COM1".into(),
                    baud: 115_200,
                    domain_id: "root".into(),
                    domain_path: "/".into(),
                }]
            }
            fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
                (dut_id == "dut-a").then(|| DutInfo {
                    dut_id: "dut-a".into(),
                    name: "BoardA".into(),
                    source: "device".into(),
                    domain_id: "root".into(),
                    domain_path: "/".into(),
                    serial: crate::state::SerialBindInfo::default(),
                    adb_serial: None,
                    relay: None,
                    captures: Vec::new(),
                    mcp_label: None,
                    session_lines: Some(self.lines.len() as u64),
                })
            }
            fn serial_read(
                &self,
                dut_id: &str,
                since_seq: u64,
                limit: usize,
            ) -> Option<LogReadResult> {
                if dut_id != "dut-a" {
                    return None;
                }
                let lines: Vec<LogLineDto> = self
                    .lines
                    .iter()
                    .filter(|l| l.seq > since_seq)
                    .take(limit)
                    .cloned()
                    .collect();
                let last_seq = self.lines.last().map_or(since_seq, |l| l.seq);
                Some(LogReadResult {
                    dut_id: "dut-a".into(),
                    session_id: Some("sess-a".into()),
                    last_seq,
                    lines,
                })
            }
            fn serial_write(
                &self,
                _dut_id: &str,
                text: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                duthub_core::util::lock_unpoisoned(&self.writes).push((text.to_owned(), false));
                Ok(())
            }
            fn serial_write_raw(
                &self,
                _dut_id: &str,
                bytes: &[u8],
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                duthub_core::util::lock_unpoisoned(&self.writes)
                    .push((String::from_utf8_lossy(bytes).into_owned(), false));
                Ok(())
            }
            fn serial_write_highlighted(
                &self,
                _dut_id: &str,
                text: &str,
                _writer: duthub_core::lease::WriteIdentity,
                osc_highlight: bool,
            ) -> Result<(), String> {
                duthub_core::util::lock_unpoisoned(&self.writes)
                    .push((text.to_owned(), osc_highlight));
                Ok(())
            }
            fn agent_highlight_mode(&self, _dut_id: &str) -> crate::state::AgentHighlightMode {
                self.mode.clone()
            }
            fn log_archive_dir(&self) -> Option<PathBuf> {
                Some(self.archive_dir.clone())
            }
            fn dut_artifact_root(&self) -> Option<PathBuf> {
                Some(self.artifact_root.clone())
            }
            fn adb_list(&self) -> Vec<AdbDeviceDto> {
                Vec::new()
            }
            fn adb_shell(
                &self,
                _dut_id: &str,
                _argv: &[String],
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<ProcessResultDto, String> {
                Err("unsupported".into())
            }
            fn control_power(
                &self,
                _dut_id: &str,
                _on: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_reset(
                &self,
                _dut_id: &str,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_power_key(
                &self,
                _dut_id: &str,
                _long_press: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn approval_issue(
                &self,
                dut_id: &str,
                action: &str,
                _args_json: &str,
            ) -> ApprovalIssueResult {
                ApprovalIssueResult {
                    token: String::new(),
                    dut_id: dut_id.into(),
                    action: action.into(),
                    expires_in_secs: 0,
                }
            }
            fn approval_validate(
                &self,
                token: &str,
                _dut_id: &str,
                _action: &str,
                _args_json: &str,
            ) -> Result<(), ApprovalErr> {
                if token == "tok-ok" {
                    Ok(())
                } else {
                    Err(ApprovalErr {
                        kind: duthub_core::ApprovalError::Unknown,
                    })
                }
            }
        }

        struct LiveSplitState {
            mode: crate::state::AgentHighlightMode,
            reads: std::sync::atomic::AtomicUsize,
            writes: Arc<Mutex<Vec<(String, bool)>>>,
        }
        impl McpState for LiveSplitState {
            fn list_duts(&self) -> Vec<DutSummary> {
                Vec::new()
            }
            fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
                (dut_id == "dut-live").then(|| DutInfo {
                    dut_id: "dut-live".into(),
                    name: "Live".into(),
                    source: "device".into(),
                    domain_id: "root".into(),
                    domain_path: "/".into(),
                    serial: crate::state::SerialBindInfo::default(),
                    adb_serial: None,
                    relay: None,
                    captures: Vec::new(),
                    mcp_label: None,
                    session_lines: Some(1),
                })
            }
            fn serial_read(
                &self,
                _dut_id: &str,
                since_seq: u64,
                _limit: usize,
            ) -> Option<LogReadResult> {
                let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let mut lines = Vec::new();
                if since_seq == 0 {
                    lines.push(LogLineDto {
                        seq: 1,
                        text: "pre\x1b]3008;start=1;cmdline=hid".into(),
                        is_tx: false,
                    });
                } else if n >= 1 && since_seq == 1 {
                    lines.push(LogLineDto {
                        seq: 2,
                        text: "den_secret\x07Password: ".into(),
                        is_tx: false,
                    });
                }
                let last_seq = lines.last().map_or(since_seq, |l| l.seq);
                Some(LogReadResult {
                    dut_id: "dut-live".into(),
                    session_id: Some("sess-live".into()),
                    last_seq,
                    lines,
                })
            }
            fn serial_write(
                &self,
                _dut_id: &str,
                text: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                duthub_core::util::lock_unpoisoned(&self.writes).push((text.to_owned(), false));
                Ok(())
            }
            fn serial_write_highlighted(
                &self,
                _dut_id: &str,
                text: &str,
                _writer: duthub_core::lease::WriteIdentity,
                osc_highlight: bool,
            ) -> Result<(), String> {
                duthub_core::util::lock_unpoisoned(&self.writes)
                    .push((text.to_owned(), osc_highlight));
                Ok(())
            }
            fn agent_highlight_mode(&self, _dut_id: &str) -> crate::state::AgentHighlightMode {
                self.mode.clone()
            }
            fn adb_list(&self) -> Vec<AdbDeviceDto> {
                Vec::new()
            }
            fn adb_shell(
                &self,
                _dut_id: &str,
                _argv: &[String],
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<ProcessResultDto, String> {
                Err("unsupported".into())
            }
            fn control_power(
                &self,
                _dut_id: &str,
                _on: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_reset(
                &self,
                _dut_id: &str,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn control_power_key(
                &self,
                _dut_id: &str,
                _long_press: bool,
                _approval_token: &str,
                _writer: duthub_core::lease::WriteIdentity,
            ) -> Result<(), String> {
                Err("unsupported".into())
            }
            fn approval_issue(
                &self,
                dut_id: &str,
                action: &str,
                _args_json: &str,
            ) -> ApprovalIssueResult {
                ApprovalIssueResult {
                    token: String::new(),
                    dut_id: dut_id.into(),
                    action: action.into(),
                    expires_in_secs: 0,
                }
            }
            fn approval_validate(
                &self,
                _token: &str,
                _dut_id: &str,
                _action: &str,
                _args_json: &str,
            ) -> Result<(), ApprovalErr> {
                Err(ApprovalErr {
                    kind: duthub_core::ApprovalError::Unknown,
                })
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let archive_dir = tmp.path().join(".duthub").join("data");
        std::fs::create_dir_all(&archive_dir).unwrap();
        let target =
            duthub_core::dut_artifacts::open_archive(tmp.path(), "dut-a", "BoardA").unwrap();
        // Build a >64 KiB log segment whose OSC 3008 sequence straddles byte 65_536.
        let fname = "BoardA-001_20260918_114520.txt";
        let seg_id = format!(
            "dut/BoardA/{}/{fname}",
            duthub_core::dut_artifacts::SERIAL_LOGS_DIR
        );
        let pad_len = 65_536 - "intro\n\x1b]3008;start=1;cmdline=sec".len();
        let mut seg_body = Vec::with_capacity(66_000);
        seg_body.extend_from_slice(&vec![b'a'; pad_len]);
        seg_body[5] = b'\n';
        seg_body.extend_from_slice(b"\x1b]3008;start=1;cmdline=secret_split\x07after\n");
        let mut f = duthub_core::dut_artifacts::create_new(&target, fname).unwrap();
        std::io::Write::write_all(&mut f, &seg_body).unwrap();
        drop(f);

        // Build >150 lines where line 10 starts an OSC 3008 sequence closed on line 11.
        let mut lines = Vec::new();
        for seq in 1..=160u64 {
            let text = match seq {
                5 => "head\x1b]3008;start=s0;cmdline=secret_tok\x07end\n".into(),
                _ => format!("row-{seq}\n"),
            };
            lines.push(LogLineDto {
                seq,
                text,
                is_tx: false,
            });
        }
        // Make sure split spans the 150-line cutoff (index 10 = seq 11 out of 160).
        lines[9].text = "open\x1b]3008;start=cut;cmdline=sec".into();
        lines[10].text = "ret_cut\x1b\\visible\n".into();
        lines.push(LogLineDto {
            seq: 161,
            text: "[TX] \x1b]3008;cmdline=spoof\x07clean\n".into(),
            is_tx: false,
        });
        let writes = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(RecordingState {
            mode: crate::state::AgentHighlightMode::SemanticOsc(
                crate::state::SemanticHighlightProtocol::Osc3008,
            ),
            lines: lines.clone(),
            writes: Arc::clone(&writes),
            archive_dir: archive_dir.clone(),
            artifact_root: tmp.path().to_path_buf(),
        });
        let server = McpServerCore::new(state, None);

        // 1. Handler-level serial_write routes through serial_write_highlighted with osc_highlight = true.
        server
            .serial_write(
                Parameters(SerialWriteArgs {
                    dut_id: "dut-a".into(),
                    text: "uname -a".into(),
                    approval_token: Some("tok-ok".into()),
                    lease_id: None,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .expect("serial_write ok");
        assert_eq!(
            duthub_core::util::lock_unpoisoned(&writes).as_slice(),
            &[("uname -a".to_owned(), true)]
        );

        // 2. serial_read(since_seq=10) primes stripper so line 11 never leaks OSC tail.
        let since_res = server
            .serial_read(
                Parameters(SerialReadArgs {
                    dut_id: "dut-a".into(),
                    since_seq: 10,
                    limit: 5,
                    tail: None,
                    mode: None,
                    wait_for: None,
                    wait_regex: None,
                    timeout_ms: None,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(since_res.0["lines"][0]["text"], "visible\n");

        // 3. serial_read(waitFor="secret_tok") and cross-since_seq waitFor="ret_cut" must NOT match.
        let wait_res = server
            .serial_read(
                Parameters(SerialReadArgs {
                    dut_id: "dut-a".into(),
                    since_seq: 0,
                    limit: 20,
                    tail: None,
                    mode: None,
                    wait_for: Some("secret_tok".into()),
                    wait_regex: None,
                    timeout_ms: Some(100),
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(wait_res.0["matched"], serde_json::json!(false));

        let wait_split_res = server
            .serial_read(
                Parameters(SerialReadArgs {
                    dut_id: "dut-a".into(),
                    since_seq: 10,
                    limit: 20,
                    tail: None,
                    mode: None,
                    wait_for: Some("ret_cut".into()),
                    wait_regex: None,
                    timeout_ms: Some(100),
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(wait_split_res.0["matched"], serde_json::json!(false));

        // 4. serial/tail resource primes stripper across the 150-line cutoff and strips spoofed `[TX]`.
        let tail_res = server
            .read_resource_for_principal(
                Principal::LocalAdmin,
                "duthub://dut/dut-a/serial/tail".into(),
            )
            .await
            .unwrap();
        let rmcp::model::ReadResourceResponse::Complete(tail_complete) = tail_res else {
            panic!("expected Complete resource response for serial/tail");
        };
        let tail_json = serde_json::to_value(tail_complete).unwrap().to_string();
        assert!(!tail_json.contains("ret_cut"), "{tail_json}");
        assert!(!tail_json.contains("spoof"), "{tail_json}");
        assert!(tail_json.contains("[TX] clean"), "{tail_json}");

        // 5. log_segment_read(offset > 0 mid-OSC) and logs/{segmentId} across 64 KiB page boundary.
        let mid_offset = 65_536u64;
        let page = server
            .log_segment_read(
                Parameters(LogSegmentReadArgs {
                    dut_id: "dut-a".into(),
                    segment_id: seg_id.clone(),
                    offset: mid_offset,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .unwrap();
        assert_eq!(page.0["text"], "after\n");

        let log_res = server
            .read_resource_for_principal(
                Principal::LocalAdmin,
                format!("duthub://dut/dut-a/logs/{seg_id}"),
            )
            .await
            .unwrap();
        let rmcp::model::ReadResourceResponse::Complete(log_complete) = log_res else {
            panic!("expected Complete resource response for logs/");
        };
        let log_json = serde_json::to_value(log_complete).unwrap().to_string();
        assert!(!log_json.contains("secret_split"), "{log_json}");
        assert!(log_json.contains("after"), "{log_json}");

        // 6. serial_exec handler routing under Marker mode, raw=true, and expect/expectRegex oracle isolation.
        let marker_writes = Arc::new(Mutex::new(Vec::new()));
        let marker_state = Arc::new(RecordingState {
            mode: crate::state::AgentHighlightMode::Marker("# [agent]".into()),
            lines,
            writes: Arc::clone(&marker_writes),
            archive_dir,
            artifact_root: tmp.path().to_path_buf(),
        });
        let marker_server = McpServerCore::new(marker_state, None);
        let exec_res = marker_server
            .serial_exec(
                Parameters(SerialExecArgs {
                    dut_id: "dut-a".into(),
                    text: Some("id".into()),
                    commands: None,
                    raw: false,
                    wake: false,
                    wait_for_prompt: false,
                    prompt_regex: None,
                    auto_page: None,
                    keys: None,
                    reboot: None,
                    reboot_command: None,
                    off_ms: None,
                    hold_ms: None,
                    keys_repeat_ms: None,
                    wait_for: None,
                    send: None,
                    then_send: None,
                    expect: Some("secret_tok".into()),
                    expect_regex: Some("secret_.*".into()),
                    settle_ms: None,
                    stall_timeout_ms: None,
                    mark_label: None,
                    timeout_ms: Some(200),
                    request_id: None,
                    lease_id: None,
                    session_name: None,
                    wait_ms: None,
                    notify_on_blocked: None,
                    command_tag: None,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(exec_res.0["matchedBy"], serde_json::json!("timeout"));
        assert_eq!(
            duthub_core::util::lock_unpoisoned(&marker_writes).as_slice(),
            &[("id # [agent]".to_owned(), false)]
        );
        duthub_core::util::lock_unpoisoned(&marker_writes).clear();
        let _ = marker_server
            .serial_exec(
                Parameters(SerialExecArgs {
                    dut_id: "dut-a".into(),
                    text: Some("rawcmd\r".into()),
                    commands: None,
                    raw: true,
                    wake: false,
                    wait_for_prompt: false,
                    prompt_regex: None,
                    auto_page: None,
                    keys: None,
                    reboot: None,
                    reboot_command: None,
                    off_ms: None,
                    hold_ms: None,
                    keys_repeat_ms: None,
                    wait_for: None,
                    send: None,
                    then_send: None,
                    expect: None,
                    expect_regex: None,
                    settle_ms: None,
                    stall_timeout_ms: None,
                    mark_label: None,
                    timeout_ms: Some(200),
                    request_id: None,
                    lease_id: None,
                    session_name: None,
                    wait_ms: None,
                    notify_on_blocked: None,
                    command_tag: None,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(
            duthub_core::util::lock_unpoisoned(&marker_writes).as_slice(),
            &[("rawcmd\r".to_owned(), false)]
        );

        // 7. Interactive sub-prompt waitFor sends clean reply with osc_highlight = false,
        // and pre-cursor split OSC 3008 never leaks into waitFor/expect/output.
        let live_writes = Arc::new(Mutex::new(Vec::new()));
        let live_server = McpServerCore::new(
            Arc::new(LiveSplitState {
                mode: crate::state::AgentHighlightMode::SemanticOsc(
                    crate::state::SemanticHighlightProtocol::Osc3008,
                ),
                reads: std::sync::atomic::AtomicUsize::new(0),
                writes: Arc::clone(&live_writes),
            }),
            None,
        );
        let live_res = live_server
            .serial_exec(
                Parameters(SerialExecArgs {
                    dut_id: "dut-live".into(),
                    text: None,
                    commands: None,
                    raw: false,
                    wake: false,
                    wait_for_prompt: false,
                    prompt_regex: None,
                    auto_page: None,
                    keys: None,
                    reboot: None,
                    reboot_command: None,
                    off_ms: None,
                    hold_ms: None,
                    keys_repeat_ms: None,
                    wait_for: Some("Password:".into()),
                    send: Some("s3cr3t\r".into()),
                    then_send: None,
                    expect: Some("den_secret".into()),
                    expect_regex: None,
                    settle_ms: None,
                    stall_timeout_ms: None,
                    mark_label: None,
                    timeout_ms: Some(300),
                    request_id: None,
                    lease_id: None,
                    session_name: None,
                    wait_ms: None,
                    notify_on_blocked: None,
                    command_tag: None,
                }),
                CurrentPrincipal(Principal::LocalAdmin),
            )
            .await
            .unwrap();
        assert_eq!(live_res.0["waitMatched"], serde_json::json!(true));
        assert_eq!(live_res.0["expectMatched"], serde_json::json!(false));
        assert!(
            !live_res.0["output"]
                .as_str()
                .unwrap_or("")
                .contains("den_secret"),
            "pre-cursor split OSC tail leaked into serial_exec output: {}",
            live_res.0
        );
        assert_eq!(
            duthub_core::util::lock_unpoisoned(&live_writes).as_slice(),
            &[("s3cr3t\r".to_owned(), false)]
        );
    }
}
