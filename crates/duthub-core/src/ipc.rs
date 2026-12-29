//! Typed UI event contract (`.specify/specs/003-ipc-mcp-contract/spec.md`).
//!
//! Event envelopes carry a monotonic sequence number and optional DUT/session
//! ownership. The serialized JSON shape is a stable contract: new fields must
//! provide defaults and tolerate unknown keys.

use serde::{Deserialize, Serialize};

use crate::backend::DutId;

/// Semantic style annotation for terminal text; the UI maps this to theme colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkStyle {
    Normal,
    Dim,
    Good,
    Prompt,
    /// Kernel error line (`panic`/`oops`/`failed`), rendered with error accent.
    Error,
    /// Segment marker line (`[mark] ...`) emitted by log segmentation.
    Mark,
}

/// Local serial driver notice printed before each open attempt, followed by
/// `<port> @ <baud>...`.
pub const SERIAL_CONNECTING_PREFIX: &str = "Connecting to ";
/// Local serial driver notice printed after the port opens successfully.
pub const SERIAL_CONNECTED_NOTICE: &str = "Connected.";
/// Local serial driver notice printed when the port cannot be opened.
pub const SERIAL_CONNECT_FAILED_PREFIX: &str = "Could not connect to ";
/// Serial disconnect reason prefix used when the port cannot be opened.
pub const SERIAL_OPEN_FAILED_REASON_PREFIX: &str = "open failed: ";

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Terminal grid row snapshot: text plus optional RGB foreground/background colors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenRow {
    pub text: String,
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    /// Whether this physical row soft-wraps into the following row.
    #[serde(default, skip_serializing_if = "is_false")]
    pub wrapped: bool,
    /// Optional character range `[start, end)` on this row attributed to an Agent command
    /// via OSC 3008 / OSC 133 semantic command boundaries (`None` on legacy targets and
    /// non-Agent rows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_span: Option<(u32, u32)>,
}

/// Garbled-byte detection level (baud-rate mismatch heuristic over the raw
/// serial byte stream). The serialized spelling is a stable contract:
/// `"clean"` / `"watch"` / `"garbled"` (pinned by a unit test below).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum GarbleLevel {
    #[default]
    Clean,
    Watch,
    Garbled,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires reference predicate"
)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Garbled-byte statistics carried by every screen snapshot. All integers:
/// `ScreenSnapshot` derives `Eq`, so no floats are allowed here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GarbledStats {
    pub level: GarbleLevel,
    /// Unexpected control bytes and invalid UTF-8 bytes per mille of the window.
    pub control_permille: u16,
    /// Number of raw bytes currently in the sliding window.
    pub window_bytes: u32,
    /// True while disk log persistence is paused by the garble log guard.
    #[serde(default, skip_serializing_if = "is_false")]
    pub log_guard_paused: bool,
    /// Raw bytes suppressed from disk logging during the current/latest garble episode.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub suppressed_log_bytes: u64,
}

/// Metadata describing an active temporary MCP Agent baud-rate override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaudOverrideInfo {
    /// Active temporary baud rate currently applied to the live serial session.
    pub baud: u32,
    /// Human-configured baseline baud rate stored in `duts.json`.
    pub configured_baud: u32,
    /// Unix timestamp (ms) when the override expires and auto-reverts.
    pub expires_at_unix_ms: u64,
    /// Optional label identifying the Agent or session holding the override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// Optional sanitized reason provided when requesting the override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One frame in the passive UAPI.15 OSC 3008 hierarchical terminal context stack.
///
/// Raw `cmdline` values are intentionally excluded so sensitive arguments are not
/// surfaced into the UI or MCP status payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalContextFrame {
    pub id: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comm: Option<String>,
}

/// Effective passive UAPI.15 OSC 3008 terminal context snapshot.
///
/// Remains `None` on targets that do not emit OSC 3008 (such as Debian 11/12,
/// Android, BusyBox/Buildroot, U-Boot, and RTOS consoles).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalContextSnapshot {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<String>,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stack: Vec<TerminalContextFrame>,
}

/// Terminal screen snapshot pushed from the terminal emulator to the UI.
/// Cursor coordinates are row index and character offset (`None` = hidden).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScreenSnapshot {
    pub rows: Vec<ScreenRow>,
    pub cursor_row: Option<u32>,
    pub cursor_char: Option<u32>,
    /// Optional non-default cursor shape requested by the device via DECSCUSR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_style: Option<crate::model::TerminalCursorStyle>,
    #[serde(default)]
    pub application_cursor: bool,
    #[serde(default)]
    pub bracketed_paste: bool,
    /// Garbled-byte statistics from the raw RX byte layer (default = Clean).
    /// Only serial sessions fill this; USB Shell snapshots keep the default
    /// and the UI must not read them as a serial baud-rate signal.
    #[serde(default)]
    pub garbled: GarbledStats,
    /// Active temporary MCP Agent baud override metadata, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baud_override: Option<BaudOverrideInfo>,
    /// Passive UAPI.15 OSC 3008 terminal context stack when emitted by the target OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_context: Option<Box<TerminalContextSnapshot>>,
}

/// Event payload streamed to the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UiEvent {
    SerialChunk {
        text: String,
        style: ChunkStyle,
    },
    /// Terminal emulator grid snapshot (UI rendering only; not written to `.log`/`serial_read`).
    SerialScreen {
        screen: std::sync::Arc<ScreenSnapshot>,
    },
    SerialDisconnected {
        reason: String,
    },
    DutUpdated {
        dut: DutId,
    },
    VersionInfo {
        version: String,
        schema: u32,
    },
    Pong {
        seq_seen: u64,
    },
}

/// Envelope wrapping a [`UiEvent`] with monotonic sequence, timestamp, and ownership.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    pub seq: u64,
    pub ts_unix_ms: u64,
    #[serde(default)]
    pub dut_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(flatten)]
    pub event: UiEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip_and_unknown_field_tolerance() {
        let env = EventEnvelope {
            seq: 1,
            ts_unix_ms: 1_700_000_000_000,
            dut_id: Some("rk3576-a".into()),
            session_id: Some("sess-1".into()),
            event: UiEvent::VersionInfo {
                version: env!("CARGO_PKG_VERSION").into(),
                schema: 1,
            },
        };
        let json = serde_json::to_string(&env).unwrap();
        let back: EventEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(env, back);

        let patched = format!(r#"{{"futureField":true,{}"#, &json[1..]);
        let tolerant: EventEnvelope = serde_json::from_str(&patched).unwrap();
        assert_eq!(env, tolerant);
    }

    #[test]
    fn screen_snapshot_garbled_contract() {
        assert_eq!(
            serde_json::to_value(GarbleLevel::Clean).unwrap(),
            serde_json::json!("clean")
        );
        assert_eq!(
            serde_json::to_value(GarbleLevel::Watch).unwrap(),
            serde_json::json!("watch")
        );
        assert_eq!(
            serde_json::to_value(GarbleLevel::Garbled).unwrap(),
            serde_json::json!("garbled")
        );

        let screen = ScreenSnapshot {
            rows: vec![ScreenRow {
                text: "abc".into(),
                fg: None,
                bg: Some(0x00_ff_00),
                wrapped: false,
                agent_span: None,
            }],
            cursor_row: Some(0),
            cursor_char: Some(3),
            cursor_style: Some(crate::model::TerminalCursorStyle::Bar),
            application_cursor: false,
            bracketed_paste: true,
            garbled: GarbledStats {
                level: GarbleLevel::Watch,
                control_permille: 42,
                window_bytes: 4096,
                log_guard_paused: false,
                suppressed_log_bytes: 0,
            },
            baud_override: None,
            terminal_context: None,
        };
        let json = serde_json::to_string(&screen).unwrap();
        let value = serde_json::to_value(&screen).unwrap();
        assert!(value["rows"][0].get("wrapped").is_none());
        assert!(value["rows"][0].get("agentSpan").is_none());
        assert!(value["garbled"].get("logGuardPaused").is_none());
        assert!(value["garbled"].get("suppressedLogBytes").is_none());
        assert!(value.get("baudOverride").is_none());
        assert!(value.get("terminalContext").is_none());
        let back: ScreenSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(screen, back);
        assert_eq!(value["garbled"]["controlPermille"], serde_json::json!(42));

        let guarded = ScreenSnapshot {
            garbled: GarbledStats {
                level: GarbleLevel::Garbled,
                control_permille: 640,
                window_bytes: 1024,
                log_guard_paused: true,
                suppressed_log_bytes: 12_345,
            },
            baud_override: Some(BaudOverrideInfo {
                baud: 1_500_000,
                configured_baud: 115_200,
                expires_at_unix_ms: 1_700_000_180_000,
                holder: Some("agent-1".into()),
                reason: Some("u-boot 1.5M".into()),
            }),
            ..ScreenSnapshot::default()
        };
        let guarded_json = serde_json::to_value(&guarded).unwrap();
        assert_eq!(
            guarded_json["garbled"]["logGuardPaused"],
            serde_json::json!(true)
        );
        assert_eq!(
            guarded_json["garbled"]["suppressedLogBytes"],
            serde_json::json!(12_345)
        );
        assert_eq!(
            guarded_json["baudOverride"]["configuredBaud"],
            serde_json::json!(115_200)
        );
        assert_eq!(
            serde_json::from_value::<ScreenSnapshot>(guarded_json).unwrap(),
            guarded
        );

        let wrapped_row = ScreenRow {
            text: "part1 ".into(),
            fg: None,
            bg: None,
            wrapped: true,
            agent_span: Some((17, 42)),
        };
        let wrapped_json = serde_json::to_value(&wrapped_row).unwrap();
        assert_eq!(wrapped_json["wrapped"], serde_json::json!(true));
        assert_eq!(wrapped_json["agentSpan"], serde_json::json!([17, 42]));
        let wrapped_back: ScreenRow = serde_json::from_value(wrapped_json).unwrap();
        assert_eq!(wrapped_back, wrapped_row);

        let legacy_row: ScreenRow =
            serde_json::from_value(serde_json::json!({"text": "old", "fg": null, "bg": null}))
                .unwrap();
        assert!(!legacy_row.wrapped);
        assert_eq!(legacy_row.agent_span, None);

        let legacy = serde_json::json!({
            "rows": [],
            "cursorRow": null,
            "cursorChar": null
        });
        let parsed: ScreenSnapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.garbled, GarbledStats::default());
        assert_eq!(parsed.garbled.level, GarbleLevel::Clean);
        assert_eq!(parsed.cursor_style, None);
        assert_eq!(parsed.terminal_context, None);

        let with_ctx = ScreenSnapshot {
            terminal_context: Some(Box::new(TerminalContextSnapshot {
                kind: Some("shell".into()),
                user: Some("root".into()),
                hostname: Some("rk3588".into()),
                cwd: Some("/var/log".into()),
                boot_id: Some("9c120000-0000-0000-0000-000000000001".into()),
                machine_id: None,
                container: None,
                vm: None,
                comm: Some("bash".into()),
                last_exit: Some("success".into()),
                depth: 1,
                stack: vec![TerminalContextFrame {
                    id: "ctx-1".into(),
                    kind: Some("shell".into()),
                    user: Some("root".into()),
                    hostname: Some("rk3588".into()),
                    cwd: Some("/var/log".into()),
                    boot_id: Some("9c120000-0000-0000-0000-000000000001".into()),
                    machine_id: None,
                    container: None,
                    vm: None,
                    comm: Some("bash".into()),
                }],
            })),
            ..ScreenSnapshot::default()
        };
        let ctx_val = serde_json::to_value(&with_ctx).unwrap();
        assert_eq!(
            ctx_val["terminalContext"]["type"],
            serde_json::json!("shell")
        );
        assert_eq!(
            ctx_val["terminalContext"]["bootId"],
            serde_json::json!("9c120000-0000-0000-0000-000000000001")
        );
        assert_eq!(
            ctx_val["terminalContext"]["lastExit"],
            serde_json::json!("success")
        );
        assert!(ctx_val["terminalContext"].get("container").is_none());
        assert_eq!(
            serde_json::from_value::<ScreenSnapshot>(ctx_val).unwrap(),
            with_ctx
        );
    }

    #[test]
    fn shared_screen_keeps_the_serial_screen_json_shape() {
        let screen = ScreenSnapshot::default();
        let value = serde_json::json!({ "event": "serial_screen", "screen": screen });
        let event: UiEvent = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), value);
    }
}
