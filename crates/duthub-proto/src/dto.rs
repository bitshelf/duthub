//! Pure DTOs and client config snippet generators shared between `duthubd`
//! and thin clients (`apps/desktop`, `apps/duthub-tui`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::{Deserialize, Serialize};

/// Summary of one open serial or USB-shell session on the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummaryDto {
    pub dut_id: String,
    pub session_id: String,
    pub kind: String,
    pub source: String,
    pub port: String,
    pub baud: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud_override: Option<duthub_core::ipc::BaudOverrideInfo>,
}

/// Serial port candidate enumerated on the daemon host (`ports.list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfoDto {
    pub port_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_vid: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_pid: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vid_pid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Outcome of a confirmed serial baud-rate switch or override revert (`session.set_baud`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaudSwitchOutcomeDto {
    pub previous_baud: u32,
    pub baud: u32,
    pub configured_baud: u32,
    pub applied_live: bool,
    pub persisted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud_override: Option<duthub_core::ipc::BaudOverrideInfo>,
}

/// Host metadata advertised by `duthubd` in `hello` and `daemon.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRuntimeInfoDto {
    pub os: String,
    pub arch: String,
    pub hostname: String,
    pub version: String,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
}

/// Read-only daemon runtime status (`daemon.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatusDto {
    pub host: HostRuntimeInfoDto,
    pub revision: u64,
    pub active_sessions: usize,
    pub active_agents: usize,
    pub active_recordings: bool,
    pub active_holds: usize,
    pub scheduler_ticks: u64,
    pub has_active_work: bool,
    pub connected_clients: usize,
}

/// One hosted domain Agent session summary displayed in thin clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionSummaryDto {
    pub domain_id: String,
    pub status: String,
    pub transcript_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Detailed cgroup-style domain view returned by `domain.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainDetailDto {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub path: String,
    pub depth: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub is_root: bool,
    #[serde(default)]
    pub is_isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_actions: Option<Vec<String>>,
    pub effective_actions: Vec<String>,
    pub direct_dut_ids: Vec<String>,
    pub effective_dut_ids: Vec<String>,
    pub child_domain_ids: Vec<String>,
    pub mcp: DomainMcpStatusDto,
}

/// Domain MCP endpoint metadata inside [`DomainDetailDto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainMcpStatusDto {
    pub enabled: bool,
    pub loopback_only: bool,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_id: Option<String>,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Metadata for one shared firmware image returned by `domain.images_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainImageDto {
    pub id: String,
    pub filename: String,
    pub domain_id: String,
    pub domain_name: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub inherited: bool,
}

/// One transcript entry streamed or fetched for a DUT Agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptEntryDto {
    pub kind: String,
    pub text: String,
    pub at_unix_ms: u64,
}

/// MCP server status reported by `mcp.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatusDto {
    pub enabled: bool,
    pub lan_access: bool,
    pub main_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_host: Option<String>,
    /// Detected host LAN IPv4 address, reported regardless of the listener
    /// bind mode so clients can show per-DUT endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ip: Option<String>,
    /// All usable IPv4 network interfaces currently UP on the daemon host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_interfaces: Vec<duthub_core::net::HostNetworkInterface>,
    /// Executable path on the daemon host used to launch `mcp-stdio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio_command: Option<String>,
    /// Optional `--config-dir <path>` override when the daemon uses a non-default config root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio_config_dir: Option<String>,
    pub listeners: Vec<McpListenerStatusDto>,
}

/// Per-listener status entry in [`McpStatusDto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpListenerStatusDto {
    pub listener_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dut_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_id: Option<String>,
    pub port: u16,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Exported `.mcp.json` snippet payload returned by `mcp.export_config`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedClientConfigDto {
    pub server_name: String,
    pub url: String,
    pub config_json: String,
    /// Plaintext Bearer token for the exported endpoint. `config.get` keeps
    /// tokens redacted; this explicit export endpoint is the desktop's only
    /// source for showing/copying the token.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
}

impl std::fmt::Debug for ExportedClientConfigDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedClientConfigDto")
            .field("server_name", &self.server_name)
            .field("url", &self.url)
            .field_with("config_json", |fmt| fmt.write_str("[REDACTED]"))
            .field_with("token", |fmt| fmt.write_str("[REDACTED]"))
            .finish_non_exhaustive()
    }
}

/// Endpoint URL embedded in `.mcp.json` for a DUT or main MCP listener.
///
/// Prefers the host's detected LAN IP when available so snippets copy directly
/// to remote agents and never erroneously display `127.0.0.1` when LAN access
/// is enabled. Falls back to `127.0.0.1` only when `lan_ip` is `None`.
#[must_use]
pub fn mcp_client_url(port: u16, lan_ip: Option<IpAddr>) -> String {
    let ip = lan_ip
        .filter(|addr| !addr.is_loopback() && !addr.is_unspecified())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let addr = SocketAddr::new(ip, port);
    format!("http://{addr}/mcp")
}

/// Format an MCP Streamable HTTP URL for an explicit IP or hostname.
///
/// Blank, loopback, or wildcard values fall back to `127.0.0.1`.
#[must_use]
pub fn mcp_http_url_for_host(port: u16, host: &str) -> String {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return format!("http://127.0.0.1:{port}/mcp");
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        let effective = if ip.is_unspecified() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            ip
        };
        return format!("http://{}/mcp", SocketAddr::new(effective, port));
    }
    format!("http://{trimmed}:{port}/mcp")
}

/// Build CLI arguments for the direct-IPC `duthub mcp-stdio` command.
#[must_use]
pub fn mcp_stdio_args(
    dut_id: Option<&str>,
    domain_id: Option<&str>,
    config_dir: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["mcp-stdio".to_owned()];
    if let Some(id) = dut_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--dut".to_owned());
        args.push(id.to_owned());
    } else if let Some(id) = domain_id.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--domain".to_owned());
        args.push(id.to_owned());
    } else {
        args.push("--domain".to_owned());
        args.push("root".to_owned());
    }
    if let Some(dir) = config_dir.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--config-dir".to_owned());
        args.push(dir.to_owned());
    }
    args
}

/// Generate a formatted `.mcp.json` fragment for direct local IPC `stdio` access.
#[must_use]
pub fn mcp_stdio_config(server_name: &str, command: &str, args: &[String]) -> String {
    let value = serde_json::json!({
        "mcpServers": {
            server_name: {
                "type": "stdio",
                "command": command,
                "args": args,
            },
        },
    });
    let mut text =
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{\"mcpServers\":{}}".to_owned());
    text.push('\n');
    text
}

/// Generate a formatted `.mcp.json` fragment for one MCP listener.
#[must_use]
pub fn mcp_client_config(server_name: &str, url: &str, token: &str) -> String {
    let value = serde_json::json!({
        "mcpServers": {
            server_name: {
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") },
            },
        },
    });
    let mut text =
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{\"mcpServers\":{}}".to_owned());
    text.push('\n');
    text
}

/// Generate a formatted A2A client discovery config fragment.
#[must_use]
pub fn a2a_client_config(card_url: &str, token: &str) -> String {
    let value = serde_json::json!({
        "agentCardUrl": card_url,
        "headers": { "Authorization": format!("Bearer {token}") },
    });
    let mut text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned());
    text.push('\n');
    text
}

/// One buffered serial chunk/status line returned alongside a screen snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialChunkDto {
    pub seq: u64,
    pub text: String,
    pub style: String,
}

/// Download/install status of one built-in tool reported by `tools.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatusDto {
    pub id: String,
    pub name: String,
    pub version: String,
    pub installed: bool,
    pub installing: bool,
    pub bytes_received: u64,
    pub bytes_total: Option<u64>,
    pub effective_path: Option<String>,
}

/// Stable client-config key for one DUT: `duthub-<slug>` where the slug is the
/// stable id lowercased with non-alphanumerics folded to single dashes.
#[must_use]
pub fn mcp_server_name(id: &str) -> String {
    let mut slug = String::new();
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "duthub".to_owned()
    } else {
        format!("duthub-{slug}")
    }
}

/// Factual OS containment report returned by `sandbox.status`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors duthub_sandbox::SandboxStatus capability flags verbatim"
)]
pub struct SandboxStatusDto {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub supported: bool,
    pub read_deny: bool,
    pub enumerate_paths: bool,
    pub host_loopback: bool,
    pub capture_denials: bool,
    pub ui_isolation: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 30 fps MJPEG preview frame payload returned by `media.frame`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFrameDto {
    pub changed: bool,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub jpeg_base64: String,
}

/// Status of one active capture stream (`media.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaStreamStatusDto {
    pub dut_id: String,
    pub source: String,
    pub url: String,
    pub ready: bool,
    pub ended: bool,
    pub recording: bool,
    pub status: String,
}

/// Capture video & audio devices discovered on the daemon host (`media.list_devices`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDeviceChoicesDto {
    pub video_choices: Vec<(String, String)>,
    pub audio_devices: Vec<String>,
    pub raw_output: String,
}

/// Video resolutions and framerates supported by a capture endpoint (`media.video_modes`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoModesDto {
    pub sizes: Vec<(u32, u32)>,
    pub rates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_size: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_rate: Option<String>,
}

/// Unified ADB or HDC USB debug target (`usb.list_devices`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbDeviceDto {
    pub protocol: String,
    pub serial: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Subprocess execution summary returned by `flash.*` and `adb.*` commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessResultDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub elapsed_ms: u64,
}

/// Heartbeat probe summary (`heartbeat.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatStatusDto {
    pub dut_id: String,
    pub enabled: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_remaining_secs: Option<u64>,
}

/// Control lease status summary (`lease.status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseStatusDto {
    pub dut_id: String,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub manual_control: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupied_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_secs: Option<u64>,
    pub generation: u64,
    pub queue_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_op: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary: bool,
}
