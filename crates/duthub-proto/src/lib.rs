//! Pure transport-free wire protocol (`IPC_PROTO_VERSION = 1`) for `duthubd`
//! and its thin clients (`apps/desktop`, `apps/duthub-tui`, `duthub-remote`).
//!
//! Strictly `#![forbid(unsafe_code)]`, zero `tokio`, and zero `gpui`.

#![forbid(unsafe_code)]

pub mod dto;

use std::fmt;

use duthub_core::alerts::{AlertItem, AlertSource};
use duthub_core::ipc::EventEnvelope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Current NDJSON wire protocol version negotiated during `hello`.
pub const IPC_PROTO_VERSION: u32 = 1;

/// Maximum serialized UTF-8 byte length of a single NDJSON frame (8 MiB).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Stable English wire error codes returned in [`IpcError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[non_exhaustive]
pub enum ErrorCode {
    Unauthorized,
    ProtoMismatch,
    Conflict,
    HoldBusy,
    NotFound,
    Denied,
    Io,
    Busy,
    FrameTooLarge,
    Unsupported,
    InvalidParams,
    Internal,
}

impl ErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "UNAUTHORIZED",
            Self::ProtoMismatch => "PROTO_MISMATCH",
            Self::Conflict => "CONFLICT",
            Self::HoldBusy => "HOLD_BUSY",
            Self::NotFound => "NOT_FOUND",
            Self::Denied => "DENIED",
            Self::Io => "IO",
            Self::Busy => "BUSY",
            Self::FrameTooLarge => "FRAME_TOO_LARGE",
            Self::Unsupported => "UNSUPPORTED",
            Self::InvalidParams => "INVALID_PARAMS",
            Self::Internal => "INTERNAL",
        }
    }
}

/// Structured wire error returned by `duthubd` or codec validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{code:?}: {message}")]
#[serde(rename_all = "camelCase")]
pub struct IpcError {
    pub code: ErrorCode,
    pub message: String,
}

impl IpcError {
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
    }

    #[must_use]
    pub fn proto_mismatch(got: u32) -> Self {
        Self::new(
            ErrorCode::ProtoMismatch,
            format!("unsupported IPC protocol version {got} (expected {IPC_PROTO_VERSION})"),
        )
    }

    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    #[must_use]
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidParams, message)
    }

    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    #[must_use]
    pub fn frame_too_large(bytes: usize) -> Self {
        Self::new(
            ErrorCode::FrameTooLarge,
            format!("frame size {bytes} bytes exceeds limit of {MAX_FRAME_BYTES} bytes"),
        )
    }
}

/// Strongly-typed RPC method names supported by `duthubd`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Method {
    // Sessions & serial ports
    #[serde(rename = "session.list")]
    SessionList,
    #[serde(rename = "session.open")]
    SessionOpen,
    #[serde(rename = "session.close")]
    SessionClose,
    #[serde(rename = "session.write")]
    SessionWrite,
    #[serde(rename = "session.resize")]
    SessionResize,
    #[serde(rename = "session.set_baud")]
    SessionSetBaud,
    #[serde(rename = "session.set_ending")]
    SessionSetEnding,
    #[serde(rename = "session.reconnect")]
    SessionReconnect,
    #[serde(rename = "session.reset")]
    SessionReset,
    #[serde(rename = "session.history")]
    SessionHistory,
    #[serde(rename = "session.screen")]
    SessionScreen,
    #[serde(rename = "session.log_read")]
    SessionLogRead,
    #[serde(rename = "ports.list")]
    PortsList,
    #[serde(rename = "heartbeat.status")]
    HeartbeatStatus,
    #[serde(rename = "heartbeat.probe")]
    HeartbeatProbe,
    #[serde(rename = "boot.learn_start")]
    BootLearnStart,

    // Configuration (single-writer with base_revision)
    #[serde(rename = "config.get")]
    ConfigGet,
    #[serde(rename = "config.save_settings")]
    ConfigSaveSettings,
    #[serde(rename = "config.save_duts")]
    ConfigSaveDuts,
    #[serde(rename = "config.upsert_dut")]
    ConfigUpsertDut,
    #[serde(rename = "config.remove_dut")]
    ConfigRemoveDut,
    #[serde(rename = "config.set_dut_alerts")]
    ConfigSetDutAlerts,
    #[serde(rename = "config.save_agents")]
    ConfigSaveAgents,
    #[serde(rename = "config.save_bindings")]
    ConfigSaveBindings,
    #[serde(rename = "config.export")]
    ConfigExport,
    #[serde(rename = "config.import")]
    ConfigImport,

    // Hardware control & relay hold-to-test
    #[serde(rename = "control.power")]
    ControlPower,
    #[serde(rename = "control.reset")]
    ControlReset,
    #[serde(rename = "control.power_key")]
    ControlPowerKey,
    #[serde(rename = "control.power_cycle")]
    ControlPowerCycle,
    #[serde(rename = "control.enter_download")]
    ControlEnterDownload,
    #[serde(rename = "relay.status")]
    RelayStatus,
    #[serde(rename = "relay.test")]
    RelayTest,
    #[serde(rename = "relay.probe_board")]
    RelayProbeBoard,
    #[serde(rename = "relay.hold_start")]
    RelayHoldStart,
    #[serde(rename = "relay.hold_stop")]
    RelayHoldStop,

    // Flash tools
    #[serde(rename = "flash.test_preset")]
    FlashTestPreset,
    #[serde(rename = "flash.list")]
    FlashList,
    #[serde(rename = "flash.update")]
    FlashUpdate,
    #[serde(rename = "flash.reboot")]
    FlashReboot,

    // DutNode, OpenOCD, HID
    #[serde(rename = "node.describe")]
    NodeDescribe,
    #[serde(rename = "node.run_recipe")]
    NodeRunRecipe,
    #[serde(rename = "openocd.exec")]
    OpenOcdExec,
    #[serde(rename = "hid.exec")]
    HidExec,

    // Agent host, Sandbox & LLM Providers
    #[serde(rename = "sandbox.status")]
    SandboxStatus,
    #[serde(rename = "agent.session_list")]
    AgentSessionList,
    #[serde(rename = "agent.session_start")]
    AgentSessionStart,
    #[serde(rename = "agent.session_stop")]
    AgentSessionStop,
    #[serde(rename = "agent.cancel")]
    AgentCancel,
    #[serde(rename = "agent.prompt")]
    AgentPrompt,
    #[serde(rename = "agent.transcript")]
    AgentTranscript,
    #[serde(rename = "agent.probe")]
    AgentProbe,
    #[serde(rename = "agent.env_set")]
    AgentEnvSet,
    #[serde(rename = "agent.env_delete")]
    AgentEnvDelete,
    #[serde(rename = "provider.test")]
    ProviderTest,
    #[serde(rename = "provider.key_set")]
    ProviderKeySet,
    #[serde(rename = "provider.key_delete")]
    ProviderKeyDelete,

    // Domains (cgroup-style hierarchy)
    #[serde(rename = "domain.list")]
    DomainList,
    #[serde(rename = "domain.upsert")]
    DomainUpsert,
    #[serde(rename = "domain.delete")]
    DomainDelete,
    #[serde(rename = "domain.move")]
    DomainMove,
    #[serde(rename = "domain.assign_dut")]
    DomainAssignDut,
    #[serde(rename = "domain.set_mcp")]
    DomainSetMcp,
    #[serde(rename = "domain.images_list")]
    DomainImagesList,
    #[serde(rename = "domain.image_import")]
    DomainImageImport,
    #[serde(rename = "domain.image_delete")]
    DomainImageDelete,
    #[serde(rename = "domain.takeover_dir")]
    DomainTakeoverDir,

    // MCP & A2A
    #[serde(rename = "mcp.status")]
    McpStatus,
    #[serde(rename = "mcp.stdio_attach")]
    McpStdioAttach,
    #[serde(rename = "mcp.export_config")]
    McpExportConfig,
    #[serde(rename = "mcp.export_skill")]
    McpExportSkill,
    #[serde(rename = "mcp.credential_rotate")]
    McpCredentialRotate,
    #[serde(rename = "a2a.status")]
    A2aStatus,
    #[serde(rename = "a2a.get_token")]
    A2aGetToken,
    #[serde(rename = "a2a.rotate_token")]
    A2aRotateToken,
    #[serde(rename = "a2a.export_config")]
    A2aExportConfig,

    // Leases, Media, USB/ADB/HDC, Tools, Alerts
    #[serde(rename = "lease.status")]
    LeaseStatus,
    #[serde(rename = "lease.set_manual_control")]
    LeaseSetManualControl,
    #[serde(rename = "lease.force_takeover")]
    LeaseForceTakeover,
    #[serde(rename = "lease.release_gui")]
    LeaseReleaseGui,
    #[serde(rename = "media.urls")]
    MediaUrls,
    #[serde(rename = "media.list_devices")]
    MediaListDevices,
    #[serde(rename = "media.video_modes")]
    MediaVideoModes,
    #[serde(rename = "media.start")]
    MediaStart,
    #[serde(rename = "media.stop")]
    MediaStop,
    #[serde(rename = "media.status")]
    MediaStatus,
    #[serde(rename = "media.frame")]
    MediaFrame,
    #[serde(rename = "media.screenshot")]
    MediaScreenshot,
    #[serde(rename = "media.record_start")]
    MediaRecordStart,
    #[serde(rename = "media.record_stop")]
    MediaRecordStop,
    #[serde(rename = "media.preview_external")]
    MediaPreviewExternal,
    #[serde(rename = "adb.list_devices")]
    AdbListDevices,
    #[serde(rename = "adb.screencap")]
    AdbScreencap,
    #[serde(rename = "usb.list_devices")]
    UsbListDevices,
    #[serde(rename = "usb_shell.open")]
    UsbShellOpen,
    #[serde(rename = "usb_shell.close")]
    UsbShellClose,
    #[serde(rename = "usb_shell.write")]
    UsbShellWrite,
    #[serde(rename = "usb_shell.resize")]
    UsbShellResize,
    #[serde(rename = "usb_shell.screen")]
    UsbShellScreen,
    #[serde(rename = "tools.status")]
    ToolsStatus,
    #[serde(rename = "tools.install")]
    ToolsInstall,
    #[serde(rename = "tools.cancel")]
    ToolsCancel,
    #[serde(rename = "alert.pending")]
    AlertPending,
    #[serde(rename = "alert.ack")]
    AlertAck,
    #[serde(rename = "alert.suppress")]
    AlertSuppress,
    #[serde(rename = "alert.unsuppress")]
    AlertUnsuppress,

    // DUT artifact folder ownership
    #[serde(rename = "dut.takeover_dir")]
    DutTakeoverDir,

    // Daemon lifecycle
    #[serde(rename = "daemon.ping")]
    DaemonPing,
    #[serde(rename = "daemon.status")]
    DaemonStatus,
    #[serde(rename = "daemon.shutdown")]
    DaemonShutdown,
}

/// Frames sent from a thin client (or SSH bridge) to `duthubd`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClientFrame {
    /// Initial handshake frame authenticating the connection.
    Hello {
        v: u32,
        client: String,
        token: String,
        #[serde(default)]
        locale: String,
        #[serde(default)]
        features: Vec<String>,
    },
    /// RPC request frame correlated by client-chosen `id`.
    #[serde(rename = "req")]
    Request {
        v: u32,
        id: u64,
        method: Method,
        #[serde(default)]
        params: Value,
    },
    /// Lightweight keepalive frame.
    Ping { v: u32, id: u64 },
}

impl fmt::Debug for ClientFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello {
                v,
                client,
                token: _,
                locale,
                features,
            } => f
                .debug_struct("ClientFrame::Hello")
                .field("v", v)
                .field("client", client)
                .field_with("token", |fmt| fmt.write_str("[REDACTED]"))
                .field("locale", locale)
                .field("features", features)
                .finish(),
            Self::Request {
                v,
                id,
                method,
                params,
            } => f
                .debug_struct("ClientFrame::Request")
                .field("v", v)
                .field("id", id)
                .field("method", method)
                .field("params_is_object", &params.is_object())
                .finish(),
            Self::Ping { v, id } => f
                .debug_struct("ClientFrame::Ping")
                .field("v", v)
                .field("id", id)
                .finish(),
        }
    }
}

/// Asynchronous server-pushed events carried in [`ServerFrame::Event`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ServerEvent {
    Serial(EventEnvelope),
    ConfigChanged {
        config_kind: String,
        revision: u64,
    },
    Alert {
        item: AlertItem,
    },
    AlertResolved {
        dut_id: String,
        source: AlertSource,
    },
    Agent {
        domain_id: String,
        status: String,
        detail: String,
    },
    ToolProgress {
        tool_id: String,
        ok: bool,
        message: String,
    },
    ToolDownloadBytes {
        tool_id: String,
        bytes_received: u64,
        bytes_total: Option<u64>,
    },
    UsbShellScreen {
        dut_id: String,
        screen: duthub_core::ipc::ScreenSnapshot,
    },
    AgentTranscript {
        domain_id: String,
        entries: Vec<dto::TranscriptEntryDto>,
    },
    LeaseChanged {
        lease: dto::LeaseStatusDto,
    },
    Lagged {
        count: u64,
    },
    DaemonStopping,
}

/// Frames sent from `duthubd` to connected clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ServerFrame {
    /// Handshake response carrying daemon identity, epoch, and capabilities.
    Hello {
        v: u32,
        daemon: String,
        epoch: u64,
        proto: u32,
        revision: u64,
        #[serde(default)]
        features: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<dto::HostRuntimeInfoDto>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_alerts: Vec<AlertItem>,
    },
    /// Correlated RPC reply for a [`ClientFrame::Request`].
    #[serde(rename = "res")]
    Response {
        v: u32,
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<IpcError>,
    },
    /// Server-pushed asynchronous event with monotonic per-connection sequence.
    Event {
        v: u32,
        seq: u64,
        #[serde(flatten)]
        event: ServerEvent,
    },
    /// Reply to [`ClientFrame::Ping`].
    Pong { v: u32, id: u64, epoch: u64 },
}

impl ServerFrame {
    /// Convenience constructor for a successful RPC response.
    #[must_use]
    pub fn ok(id: u64, result: Value) -> Self {
        Self::Response {
            v: IPC_PROTO_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Convenience constructor for a failed RPC response.
    #[must_use]
    pub fn err(id: u64, error: IpcError) -> Self {
        Self::Response {
            v: IPC_PROTO_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

/// Encode one [`ClientFrame`] into a single NDJSON line (terminated by `\n`).
#[optimize(speed)]
pub fn encode_client_frame(frame: &ClientFrame) -> Result<String, IpcError> {
    let mut line = serde_json::to_string(frame)
        .map_err(|err| IpcError::new(ErrorCode::Internal, format!("encode failed: {err}")))?;
    if line.len() + 1 > MAX_FRAME_BYTES {
        return Err(IpcError::frame_too_large(line.len() + 1));
    }
    line.push('\n');
    Ok(line)
}

/// Decode one NDJSON line into a validated [`ClientFrame`].
#[optimize(speed)]
pub fn decode_client_frame(line: &str) -> Result<ClientFrame, IpcError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(IpcError::frame_too_large(line.len()));
    }
    let frame: ClientFrame = serde_json::from_str(line.trim_end_matches(['\r', '\n']))
        .map_err(|err| IpcError::invalid_params(format!("invalid client frame: {err}")))?;
    let version = match &frame {
        ClientFrame::Hello { v, .. }
        | ClientFrame::Request { v, .. }
        | ClientFrame::Ping { v, .. } => *v,
    };
    if version != IPC_PROTO_VERSION {
        return Err(IpcError::proto_mismatch(version));
    }
    Ok(frame)
}

/// Encode one [`ServerFrame`] into a single NDJSON line (terminated by `\n`).
#[optimize(speed)]
pub fn encode_server_frame(frame: &ServerFrame) -> Result<String, IpcError> {
    let mut line = serde_json::to_string(frame)
        .map_err(|err| IpcError::new(ErrorCode::Internal, format!("encode failed: {err}")))?;
    if line.len() + 1 > MAX_FRAME_BYTES {
        return Err(IpcError::frame_too_large(line.len() + 1));
    }
    line.push('\n');
    Ok(line)
}

/// Decode one NDJSON line into a validated [`ServerFrame`].
#[optimize(speed)]
pub fn decode_server_frame(line: &str) -> Result<ServerFrame, IpcError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(IpcError::frame_too_large(line.len()));
    }
    let frame: ServerFrame = serde_json::from_str(line.trim_end_matches(['\r', '\n']))
        .map_err(|err| IpcError::invalid_params(format!("invalid server frame: {err}")))?;
    let version = match &frame {
        ServerFrame::Hello { v, .. }
        | ServerFrame::Response { v, .. }
        | ServerFrame::Event { v, .. }
        | ServerFrame::Pong { v, .. } => *v,
    };
    if version != IPC_PROTO_VERSION {
        return Err(IpcError::proto_mismatch(version));
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn client_and_server_frames_roundtrip_ndjson() {
        let hello = ClientFrame::Hello {
            v: IPC_PROTO_VERSION,
            client: "duthub-desktop/0.2.0".into(),
            token: "secret-ipc-token-123".into(),
            locale: "en-US".into(),
            features: vec!["media_v1".into()],
        };
        let dbg = format!("{hello:?}");
        assert!(
            !dbg.contains("secret-ipc-token-123"),
            "Debug output must redact IPC token: {dbg}"
        );
        let wire = encode_client_frame(&hello).expect("encode hello");
        assert!(wire.ends_with('\n'));
        assert_eq!(decode_client_frame(&wire).expect("decode hello"), hello);

        let req = ClientFrame::Request {
            v: IPC_PROTO_VERSION,
            id: 42,
            method: Method::NodeDescribe,
            params: serde_json::json!({"dutId": "board-a"}),
        };
        let req_wire = encode_client_frame(&req).expect("encode req");
        assert_eq!(decode_client_frame(&req_wire).expect("decode req"), req);

        let reply = ServerFrame::ok(42, serde_json::json!({"ok": true}));
        let reply_wire = encode_server_frame(&reply).expect("encode reply");
        assert_eq!(
            decode_server_frame(&reply_wire).expect("decode reply"),
            reply
        );
    }

    #[test]
    fn rejects_protocol_mismatch_and_oversized_frames() {
        let bad_ver = r#"{"v":99,"type":"ping","id":1}"#;
        let err = decode_client_frame(bad_ver).expect_err("must reject v=99");
        assert_eq!(err.code, ErrorCode::ProtoMismatch);

        let huge = "a".repeat(MAX_FRAME_BYTES + 16);
        let err = decode_client_frame(&huge).expect_err("must reject > 1 MiB");
        assert_eq!(err.code, ErrorCode::FrameTooLarge);
    }

    #[test]
    fn mcp_client_url_prefers_lan_ip_over_loopback() {
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 127));
        assert_eq!(
            dto::mcp_client_url(8798, Some(lan)),
            "http://192.168.1.127:8798/mcp"
        );
        // Loopback/unspecified candidates fall back cleanly to 127.0.0.1.
        assert_eq!(
            dto::mcp_client_url(8798, Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED))),
            "http://127.0.0.1:8798/mcp"
        );
        assert_eq!(dto::mcp_client_url(8798, None), "http://127.0.0.1:8798/mcp");

        let snippet =
            dto::mcp_client_config("duthub-board-a", "http://192.168.1.127:8798/mcp", "dth-tok");
        assert!(snippet.contains("http://192.168.1.127:8798/mcp"));
        assert!(snippet.contains("Bearer dth-tok"));
    }

    #[test]
    fn mcp_stdio_attach_and_status_dto_backward_compatibility() {
        let req = ClientFrame::Request {
            v: IPC_PROTO_VERSION,
            id: 99,
            method: Method::McpStdioAttach,
            params: serde_json::json!({ "dutId": "board-a" }),
        };
        let wire = encode_client_frame(&req).expect("encode mcp.stdio_attach");
        assert!(wire.contains("\"mcp.stdio_attach\""), "{wire}");
        assert_eq!(decode_client_frame(&wire).expect("decode"), req);

        let legacy = r#"{"enabled":true,"lanAccess":true,"mainPort":8797,"listeners":[]}"#;
        let status: dto::McpStatusDto = serde_json::from_str(legacy).expect("legacy McpStatusDto");
        assert_eq!(
            status.network_interfaces,
            [] as [duthub_core::HostNetworkInterface; 0]
        );
        assert_eq!(status.stdio_command, None);
        assert_eq!(status.stdio_config_dir, None);

        let args = dto::mcp_stdio_args(Some("board-a"), None, Some("C:\\custom\\.duthub"));
        assert_eq!(
            args,
            vec![
                "mcp-stdio",
                "--dut",
                "board-a",
                "--config-dir",
                "C:\\custom\\.duthub"
            ]
        );
        let cfg = dto::mcp_stdio_config("duthub-board-a", "duthub.exe", &args);
        let parsed: serde_json::Value = serde_json::from_str(&cfg).expect("valid stdio json");
        assert_eq!(parsed["mcpServers"]["duthub-board-a"]["type"], "stdio");
        assert_eq!(
            parsed["mcpServers"]["duthub-board-a"]["command"],
            "duthub.exe"
        );
        assert!(
            !cfg.contains("Authorization"),
            "stdio snippet must omit token"
        );

        assert_eq!(
            dto::mcp_http_url_for_host(8798, "100.92.14.8"),
            "http://100.92.14.8:8798/mcp"
        );
        assert_eq!(
            dto::mcp_http_url_for_host(8798, "0.0.0.0"),
            "http://127.0.0.1:8798/mcp"
        );
        assert_eq!(
            dto::mcp_http_url_for_host(8798, ""),
            "http://127.0.0.1:8798/mcp"
        );
        assert_eq!(
            dto::mcp_http_url_for_host(8798, "lab-box.local"),
            "http://lab-box.local:8798/mcp"
        );
    }

    #[test]
    fn exported_config_dto_carries_token_but_debug_redacts_it() {
        let dto = dto::ExportedClientConfigDto {
            server_name: "duthub-dut-1".into(),
            url: "http://192.168.1.127:8798/mcp".into(),
            config_json: "{\"Authorization\":\"Bearer dth-secret\"}".into(),
            token: "dth-secret".into(),
        };
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["token"], serde_json::json!("dth-secret"));
        let parsed: dto::ExportedClientConfigDto = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.token, "dth-secret");

        let debug = format!("{dto:?}");
        assert!(!debug.contains("dth-secret"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
    }

    #[test]
    fn lease_changed_event_roundtrips_and_defaults_optional_ops() {
        let frame = ServerFrame::Event {
            v: IPC_PROTO_VERSION,
            seq: 7,
            event: ServerEvent::LeaseChanged {
                lease: dto::LeaseStatusDto {
                    dut_id: "dut-1".into(),
                    phase: "protected".into(),
                    holder: None,
                    session_name: None,
                    manual_control: false,
                    occupied_secs: None,
                    remaining_secs: None,
                    generation: 3,
                    queue_len: 0,
                    protected_op: Some("flash_update image/update.img".into()),
                    temporary: false,
                },
            },
        };
        let wire = encode_server_frame(&frame).expect("encode lease_changed");
        assert!(wire.contains("\"lease_changed\""), "{wire}");
        assert_eq!(decode_server_frame(&wire).expect("decode"), frame);

        let legacy_json =
            r#"{"dutId":"dut-1","phase":"free","manualControl":false,"generation":1,"queueLen":0}"#;
        let legacy: dto::LeaseStatusDto = serde_json::from_str(legacy_json).expect("legacy dto");
        assert_eq!(legacy.protected_op, None);
        assert!(!legacy.temporary);
    }
}
