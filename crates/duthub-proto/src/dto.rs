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
}

/// Serial port candidate enumerated on the daemon host (`ports.list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfoDto {
    pub port_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_vid: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_pid: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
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

/// One Agent session summary displayed in thin clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionSummaryDto {
    pub dut_id: String,
    pub status: String,
    pub transcript_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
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
    pub listeners: Vec<McpListenerStatusDto>,
}

/// Per-listener status entry in [`McpStatusDto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpListenerStatusDto {
    pub listener_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dut_id: Option<String>,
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
}

impl std::fmt::Debug for ExportedClientConfigDto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedClientConfigDto")
            .field("server_name", &self.server_name)
            .field("url", &self.url)
            .field("config_json", &"[REDACTED]")
            .finish()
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
