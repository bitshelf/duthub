//! IPC connection handler and RPC method dispatcher bridging `duthub-proto`
//! frames to [`duthub_headless::DaemonCore`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use duthub_core::agent_config::{AgentBindingsFile, AgentsFile};
use duthub_core::alerts::AlertSource;
use duthub_core::lease::WriteIdentity;
use duthub_core::model::{AlertSettings, DutConfig, DutsFile, SettingsFile};
use duthub_core::node::NodeRecipe;
use duthub_core::util::lock_unpoisoned;
use duthub_headless::{
    ConfigError, ConfigKind, DaemonCore, DaemonEvent, McpState, SessionKind, detect_lan_ipv4,
};
use duthub_ipc::FrameStream;
use duthub_proto::dto::{
    AgentSessionSummaryDto, DaemonStatusDto, ExportedClientConfigDto, HostRuntimeInfoDto,
    McpListenerStatusDto, McpStatusDto, PortInfoDto, SerialChunkDto, SessionSummaryDto,
    ToolStatusDto, TranscriptEntryDto, mcp_client_config, mcp_client_url, mcp_server_name,
};
use duthub_proto::{
    ClientFrame, ErrorCode, IPC_PROTO_VERSION, IpcError, Method, ServerEvent, ServerFrame,
};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, watch};

/// Shared counters and shutdown trigger passed to every accepted IPC connection.
#[derive(Debug)]
pub struct ServerContext {
    pub core: Arc<DaemonCore>,
    pub token: String,
    pub connected_clients: Arc<AtomicUsize>,
    pub next_client_id: Arc<AtomicU64>,
    pub shutdown_tx: watch::Sender<bool>,
}

impl ServerContext {
    #[must_use]
    pub fn new(core: Arc<DaemonCore>, token: String, shutdown_tx: watch::Sender<bool>) -> Self {
        Self {
            core,
            token,
            connected_clients: Arc::new(AtomicUsize::new(0)),
            next_client_id: Arc::new(AtomicU64::new(1)),
            shutdown_tx,
        }
    }

    #[must_use]
    pub fn host_info(&self) -> HostRuntimeInfoDto {
        HostRuntimeInfoDto {
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            hostname: resolve_hostname(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            epoch: self.core.epoch(),
            lan_ip: detect_lan_ipv4().map(|ip| ip.to_string()),
        }
    }
}

fn resolve_hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    #[cfg(unix)]
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "localhost".to_owned()
}

fn token_matches(expected: &str, provided: &str) -> bool {
    if expected.is_empty() || expected.len() != provided.len() {
        return false;
    }
    bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
}

struct ClientGuard {
    client_id: u64,
    core: Arc<DaemonCore>,
    connected: Arc<AtomicUsize>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.core.holds().release_client(self.client_id);
        self.connected.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serve a single authenticated IPC connection over any bidirectional async stream.
pub async fn serve_connection<S>(ctx: Arc<ServerContext>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut framed = FrameStream::new(stream);
    let hello = match framed.read_client_frame().await {
        Ok(Some(ClientFrame::Hello { token, .. })) => token,
        Ok(Some(_)) => {
            let _ = framed
                .write_server_frame(&ServerFrame::err(
                    0,
                    IpcError::unauthorized("first IPC frame must be hello"),
                ))
                .await;
            return;
        }
        Ok(None) => return,
        Err(err) => {
            let _ = framed.write_server_frame(&ServerFrame::err(0, err)).await;
            return;
        }
    };

    if !token_matches(&ctx.token, &hello) {
        let _ = framed
            .write_server_frame(&ServerFrame::err(
                0,
                IpcError::unauthorized("invalid daemon IPC token"),
            ))
            .await;
        return;
    }

    let client_id = ctx.next_client_id.fetch_add(1, Ordering::Relaxed);
    ctx.connected_clients.fetch_add(1, Ordering::AcqRel);
    let _guard = ClientGuard {
        client_id,
        core: ctx.core.clone(),
        connected: ctx.connected_clients.clone(),
    };

    let pending_alerts = lock_unpoisoned(ctx.core.alerts()).pending_items();
    let reply = ServerFrame::Hello {
        v: IPC_PROTO_VERSION,
        daemon: format!("duthubd/{}", env!("CARGO_PKG_VERSION")),
        epoch: ctx.core.epoch(),
        proto: IPC_PROTO_VERSION,
        revision: ctx.core.config().revisions().overall,
        features: vec!["media_v1".into(), "dut_node_v1".into()],
        host: Some(ctx.host_info()),
        pending_alerts,
    };
    if framed.write_server_frame(&reply).await.is_err() {
        return;
    }

    let (mut reader, mut writer) = framed.split();
    let (out_tx, mut out_rx) = mpsc::channel::<ServerFrame>(512);

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if writer.write_server_frame(&frame).await.is_err() {
                break;
            }
        }
    });

    // Bridge daemon events into server-pushed frames for this connection.
    let mut events_rx = ctx.core.subscribe();
    let event_out = out_tx.clone();
    let event_task = tokio::spawn(async move {
        let mut seq = 0u64;
        loop {
            match events_rx.recv().await {
                Ok(event) => {
                    seq += 1;
                    let wire = map_daemon_event(event);
                    if event_out
                        .send(ServerFrame::Event {
                            v: IPC_PROTO_VERSION,
                            seq,
                            event: wire,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    seq += 1;
                    if event_out
                        .send(ServerFrame::Event {
                            v: IPC_PROTO_VERSION,
                            seq,
                            event: ServerEvent::Lagged { count },
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    loop {
        match reader.read_client_frame().await {
            Ok(Some(ClientFrame::Ping { id, .. })) => {
                let pong = ServerFrame::Pong {
                    v: IPC_PROTO_VERSION,
                    id,
                    epoch: ctx.core.epoch(),
                };
                if out_tx.send(pong).await.is_err() {
                    break;
                }
            }
            Ok(Some(ClientFrame::Request {
                id, method, params, ..
            })) => {
                let ctx_clone = ctx.clone();
                let out_clone = out_tx.clone();
                tokio::spawn(async move {
                    let frame = match dispatch_request(&ctx_clone, client_id, method, params).await
                    {
                        Ok(value) => ServerFrame::ok(id, value),
                        Err(error) => ServerFrame::err(id, error),
                    };
                    let _ = out_clone.send(frame).await;
                });
            }
            Ok(Some(ClientFrame::Hello { .. } | _)) => {}
            Ok(None) => break,
            Err(err) => {
                let _ = out_tx.send(ServerFrame::err(0, err)).await;
                break;
            }
        }
    }

    event_task.abort();
    drop(out_tx);
    let _ = writer_task.await;
}

fn map_daemon_event(event: DaemonEvent) -> ServerEvent {
    match event {
        DaemonEvent::Serial { envelope } => ServerEvent::Serial(envelope),
        DaemonEvent::ConfigChanged {
            config_kind,
            revisions,
        } => ServerEvent::ConfigChanged {
            config_kind: match config_kind {
                ConfigKind::Settings => "settings".into(),
                ConfigKind::Duts => "duts".into(),
                ConfigKind::Agents => "agents".into(),
                ConfigKind::Bindings => "bindings".into(),
                _ => "unknown".into(),
            },
            revision: revisions.overall,
        },
        DaemonEvent::Alert { item } => ServerEvent::Alert { item },
        DaemonEvent::AlertResolved { dut_id, source } => {
            ServerEvent::AlertResolved { dut_id, source }
        }
        DaemonEvent::Agent {
            dut_id,
            status,
            detail,
        } => ServerEvent::Agent {
            dut_id,
            status,
            detail,
        },
        DaemonEvent::ToolProgress {
            tool_id,
            ok,
            message,
        } => ServerEvent::ToolProgress {
            tool_id,
            ok,
            message,
        },
        DaemonEvent::DaemonStopping | _ => ServerEvent::DaemonStopping,
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as Result::map_err callback"
)]
fn map_config_err(err: ConfigError) -> IpcError {
    match err {
        ConfigError::Conflict { .. } => IpcError::conflict(err.to_string()),
        ConfigError::NotFound(_) => IpcError::not_found(err.to_string()),
        ConfigError::Invalid(_) => IpcError::invalid_params(err.to_string()),
        ConfigError::Io(_) | _ => IpcError::new(ErrorCode::Io, err.to_string()),
    }
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, IpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| IpcError::invalid_params(format!("missing required string param '{key}'")))
}

async fn dispatch_request(
    ctx: &Arc<ServerContext>,
    client_id: u64,
    method: Method,
    params: Value,
) -> Result<Value, IpcError> {
    let core = &ctx.core;
    match method {
        Method::DaemonPing => Ok(json!({ "epoch": core.epoch() })),
        Method::DaemonStatus => {
            let s = core.status();
            let dto = DaemonStatusDto {
                host: ctx.host_info(),
                revision: s.revision,
                active_sessions: s.active_sessions,
                active_agents: s.active_agents,
                active_recordings: s.active_recordings,
                active_holds: s.active_holds,
                scheduler_ticks: s.scheduler_ticks,
                has_active_work: s.has_active_work,
                connected_clients: ctx.connected_clients.load(Ordering::Acquire),
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::DaemonShutdown => {
            let _ = ctx.shutdown_tx.send(true);
            Ok(json!({ "stopping": true }))
        }
        Method::PortsList => {
            let ports: Vec<PortInfoDto> = core
                .device()
                .list_ports()
                .into_iter()
                .map(|p| PortInfoDto {
                    port_name: p.port,
                    description: p.description,
                    usb_vid: None,
                    usb_pid: None,
                    serial_number: None,
                })
                .collect();
            Ok(json!({ "ports": ports }))
        }
        Method::SessionList => {
            let duts = core.config().duts();
            let sessions: Vec<SessionSummaryDto> = core
                .device()
                .sessions()
                .into_iter()
                .map(|s| {
                    let dut = duts.duts.iter().find(|d| d.id == s.dut_id);
                    let source = match s.kind {
                        SessionKind::Demo => "demo",
                        SessionKind::Real => "device",
                    };
                    SessionSummaryDto {
                        session_id: s.session_id,
                        dut_id: s.dut_id,
                        kind: "serial".into(),
                        source: source.to_owned(),
                        port: s.port,
                        baud: dut.map_or(115_200, |d| d.serial.baud),
                    }
                })
                .collect();
            Ok(json!({ "sessions": sessions }))
        }
        Method::SessionOpen => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let duts = core.config().duts();
            let dut = duts.duts.iter().find(|d| d.id == dut_id);
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| dut.map(|d| d.name.as_str()))
                .unwrap_or(&dut_id)
                .to_owned();
            let port = params
                .get("port")
                .and_then(Value::as_str)
                .or_else(|| dut.map(|d| d.serial.port.as_str()))
                .unwrap_or("DEMO")
                .to_owned();
            let baud = params
                .get("baud")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .or_else(|| dut.map(|d| d.serial.baud))
                .unwrap_or(115_200);
            let demo = params.get("demo").and_then(Value::as_bool).unwrap_or(false);
            let kind = if demo || port.eq_ignore_ascii_case("demo") {
                SessionKind::Demo
            } else {
                SessionKind::Real
            };
            let core = core.clone();
            let dut_for_reply = dut_id.clone();
            let session_id = tokio::task::spawn_blocking(move || {
                let id = core
                    .device()
                    .open_named_session(&dut_id, &name, &port, baud, kind)
                    .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))?;
                core.refresh_mcp_snapshot();
                Ok::<String, IpcError>(id)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "sessionId": session_id, "dutId": dut_for_reply }))
        }
        Method::SessionClose => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                core.device()
                    .close_session(&dut_id)
                    .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))?;
                core.refresh_mcp_snapshot();
                Ok::<(), IpcError>(())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "ok": true }))
        }
        Method::SessionWrite => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let raw_bytes: Option<Vec<u8>> =
                params.get("bytes").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_u64().and_then(|b| u8::try_from(b).ok()))
                        .collect()
                });
            let text_line = if raw_bytes.is_none() {
                Some(
                    params
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| IpcError::invalid_params("expected 'text' or 'bytes'"))?
                        .to_owned(),
                )
            } else {
                None
            };
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                if let Some(bytes) = raw_bytes {
                    core.device()
                        .write_bytes(&dut_id, WriteIdentity::gui(), &bytes)
                        .map_err(|err| IpcError::new(ErrorCode::Denied, err.to_string()))
                } else if let Some(text) = text_line {
                    core.device()
                        .write_line(&dut_id, WriteIdentity::gui(), &text)
                        .map_err(|err| IpcError::new(ErrorCode::Denied, err.to_string()))
                } else {
                    Ok(())
                }
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "ok": true }))
        }
        Method::SessionResize => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(120);
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(40);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                core.device()
                    .resize_terminal(&dut_id, cols, rows)
                    .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "ok": true }))
        }
        Method::SessionSetBaud => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let baud = params
                .get("baud")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| IpcError::invalid_params("missing positive integer param 'baud'"))?;
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                core.device()
                    .set_baud(&dut_id, baud)
                    .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "ok": true }))
        }
        Method::SessionSetEnding => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let raw = req_str(&params, "ending")?;
            let ending = match raw.to_ascii_lowercase().as_str() {
                "off" | "none" => duthub_headless::LineEnding::Off,
                "lf" | "\\n" => duthub_headless::LineEnding::Lf,
                "crlf" | "\\r\\n" => duthub_headless::LineEnding::Crlf,
                other => {
                    return Err(IpcError::invalid_params(format!(
                        "unsupported line ending '{other}' (expected off, lf, or crlf)"
                    )));
                }
            };
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                core.device()
                    .set_line_ending(&dut_id, ending)
                    .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({ "ok": true }))
        }
        Method::SessionScreen => {
            let dut_id = req_str(&params, "dutId")?;
            let session_id = format!("sess-{dut_id}");
            let screen = core.mcp_state().serial_screen(dut_id).unwrap_or_default();
            let snapshot = core.device().serial_screen_snapshot(dut_id);
            let last_seq = core.device().session_last_seq(dut_id);
            let recent_chunks: Vec<SerialChunkDto> = core
                .device()
                .read_log_tail(&session_id, 200)
                .into_iter()
                .filter_map(|env| match env.event {
                    duthub_core::UiEvent::SerialChunk { text, style } => Some(SerialChunkDto {
                        seq: env.seq,
                        text,
                        style: format!("{style:?}").to_ascii_lowercase(),
                    }),
                    _ => None,
                })
                .collect();
            Ok(json!({
                "dutId": dut_id,
                "screen": screen,
                "seq": last_seq,
                "snapshot": snapshot.as_deref(),
                "recentChunks": recent_chunks,
            }))
        }
        Method::SessionLogRead => {
            let dut_id = req_str(&params, "dutId")?;
            let since_seq = params.get("sinceSeq").and_then(Value::as_u64).unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(200)
                .clamp(1, 1000);
            let page = core
                .mcp_state()
                .serial_read(dut_id, since_seq, limit)
                .ok_or_else(|| IpcError::not_found(format!("no open session for '{dut_id}'")))?;
            serde_json::to_value(page)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::ConfigGet => {
            let snap = core.config_snapshot();
            serde_json::to_value(snap)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::ConfigSaveSettings => {
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let settings: SettingsFile = serde_json::from_value(
                params
                    .get("settings")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'settings'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid settings: {e}")))?;
            let revisions = core
                .commit_settings(settings, base)
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::ConfigSaveDuts => {
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let duts: DutsFile = serde_json::from_value(
                params
                    .get("duts")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'duts'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid duts: {e}")))?;
            let (revisions, conflicts) = core.commit_duts(duts, base).map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions, "conflicts": conflicts }))
        }
        Method::ConfigUpsertDut => {
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let dut: DutConfig = serde_json::from_value(
                params
                    .get("dut")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'dut'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid dut: {e}")))?;
            let (revisions, conflicts) = core.upsert_dut(dut, base).map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions, "conflicts": conflicts }))
        }
        Method::ConfigRemoveDut => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let core = core.clone();
            let revisions = tokio::task::spawn_blocking(move || core.remove_dut(&dut_id, base))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::ConfigSetDutAlerts => {
            let dut_id = req_str(&params, "dutId")?;
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let alerts: AlertSettings = serde_json::from_value(
                params
                    .get("alerts")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'alerts'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid alerts: {e}")))?;
            let revisions = core
                .set_dut_alerts(dut_id, alerts, base)
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::ConfigSaveAgents => {
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let agents: AgentsFile = serde_json::from_value(
                params
                    .get("agents")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'agents'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid agents: {e}")))?;
            let revisions = core
                .config()
                .commit_agents(agents, base)
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::ConfigSaveBindings => {
            let base = params.get("baseRevision").and_then(Value::as_u64);
            let bindings: AgentBindingsFile = serde_json::from_value(
                params
                    .get("bindings")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'bindings'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid bindings: {e}")))?;
            let revisions = core
                .config()
                .commit_bindings(bindings, base)
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::ControlPower => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let on = params
                .get("on")
                .and_then(Value::as_bool)
                .ok_or_else(|| IpcError::invalid_params("missing boolean 'on'"))?;
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    "control.power",
                    &json!({"on": on}).to_string(),
                );
                core.mcp_state()
                    .control_power(&dut_id, on, &tok.token, WriteIdentity::gui())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::ControlReset => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let tok = core
                    .mcp_state()
                    .approval_issue(&dut_id, "control.reset", "{}");
                core.mcp_state()
                    .control_reset(&dut_id, &tok.token, WriteIdentity::gui())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::ControlPowerKey => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let long_press = params
                .get("longPress")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    "control.power_key",
                    &json!({"longPress": long_press}).to_string(),
                );
                core.mcp_state().control_power_key(
                    &dut_id,
                    long_press,
                    &tok.token,
                    WriteIdentity::gui(),
                )
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::ControlPowerCycle => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let off_ms = params
                .get("offMs")
                .and_then(Value::as_u64)
                .unwrap_or(1_500)
                .clamp(200, 10_000);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    "control.power_cycle",
                    &json!({"offMs": off_ms}).to_string(),
                );
                core.mcp_state().control_power_cycle(
                    &dut_id,
                    off_ms,
                    &tok.token,
                    WriteIdentity::gui(),
                )
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::ControlEnterMaskrom | Method::ControlEnterLoader => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let hold_ms = params
                .get("holdMs")
                .and_then(Value::as_u64)
                .unwrap_or(1_500)
                .clamp(200, 10_000);
            let is_maskrom = matches!(method, Method::ControlEnterMaskrom);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let action = if is_maskrom {
                    "control.enter_maskrom"
                } else {
                    "control.enter_loader"
                };
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    action,
                    &json!({"holdMs": hold_ms}).to_string(),
                );
                if is_maskrom {
                    core.mcp_state().control_enter_maskrom(
                        &dut_id,
                        hold_ms,
                        &tok.token,
                        WriteIdentity::gui(),
                    )
                } else {
                    core.mcp_state().control_enter_loader(
                        &dut_id,
                        hold_ms,
                        &tok.token,
                        WriteIdentity::gui(),
                    )
                }
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::RelayStatus => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let core = core.clone();
            let channels =
                tokio::task::spawn_blocking(move || core.mcp_state().relay_status(&dut_id))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "channels": channels }))
        }
        Method::RelayTest => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let channel = params
                .get("channel")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| IpcError::invalid_params("missing u8 'channel'"))?;
            let core = core.clone();
            let report = tokio::task::spawn_blocking(move || {
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    "control.test",
                    &json!({"channel": channel}).to_string(),
                );
                core.mcp_state()
                    .relay_test(&dut_id, channel, &tok.token, WriteIdentity::gui())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(report)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::RelayHoldStart => {
            let dut_id = req_str(&params, "dutId")?;
            let channel = params
                .get("channel")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| IpcError::invalid_params("missing u8 'channel'"))?;
            let duts = core.config().duts();
            let mut dut = duts
                .duts
                .iter()
                .find(|d| d.id == dut_id)
                .cloned()
                .ok_or_else(|| IpcError::not_found(format!("DUT not found: {dut_id}")))?;
            dut.relay = duts.resolve_relay(&dut.relay);
            core.holds()
                .start_hold(client_id, dut, channel)
                .map_err(|err| match err {
                    duthub_headless::HoldError::Busy { .. } => {
                        IpcError::new(ErrorCode::HoldBusy, err.to_string())
                    }
                    _ => IpcError::new(ErrorCode::Io, err.to_string()),
                })?;
            Ok(json!({ "ok": true }))
        }
        Method::RelayHoldStop => {
            core.holds()
                .stop_hold(client_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::NodeDescribe => {
            let dut_id = req_str(&params, "dutId")?;
            let summary = core.describe_node(dut_id).map_err(map_config_err)?;
            serde_json::to_value(summary)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::NodeRunRecipe => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let raw_recipe = req_str(&params, "recipe")?;
            let recipe = NodeRecipe::parse(raw_recipe).ok_or_else(|| {
                IpcError::invalid_params(format!("unknown node recipe: {raw_recipe}"))
            })?;
            let hold_ms = params
                .get("holdMs")
                .and_then(Value::as_u64)
                .unwrap_or(1_500)
                .clamp(200, 10_000);
            let off_ms = params
                .get("offMs")
                .and_then(Value::as_u64)
                .unwrap_or(1_500)
                .clamp(200, 10_000);
            let core = core.clone();
            let steps = tokio::task::spawn_blocking(move || {
                core.run_node_recipe(&dut_id, recipe, hold_ms, off_ms)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true, "steps": steps }))
        }
        Method::OpenOcdExec => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let op = req_str(&params, "op")?.to_owned();
            let file_id = params
                .get("fileId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let address = params.get("address").and_then(Value::as_u64);
            let value = params
                .get("value")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let count = params
                .get("count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let dut = core
                .config()
                .duts()
                .duts
                .into_iter()
                .find(|d| d.id == dut_id)
                .ok_or_else(|| IpcError::not_found(format!("DUT not found: {dut_id}")))?;
            let out = core
                .probes()
                .openocd_exec(&dut, &op, file_id.as_deref(), address, value, count)
                .await
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(out).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::HidExec => {
            let dut_id = req_str(&params, "dutId")?;
            let op = req_str(&params, "op")?;
            let text = params.get("text").and_then(Value::as_str);
            let keys: Option<Vec<String>> = params.get("keys").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            });
            let dx = params
                .get("dx")
                .and_then(Value::as_i64)
                .and_then(|v| i8::try_from(v).ok());
            let dy = params
                .get("dy")
                .and_then(Value::as_i64)
                .and_then(|v| i8::try_from(v).ok());
            let buttons = params
                .get("buttons")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok());
            let dut = core
                .config()
                .duts()
                .duts
                .into_iter()
                .find(|d| d.id == dut_id)
                .ok_or_else(|| IpcError::not_found(format!("DUT not found: {dut_id}")))?;
            let out = core
                .probes()
                .hid_exec(&dut, op, text, keys.as_deref(), dx, dy, buttons)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(out).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::AgentSessionList => {
            let duts = core.config().duts();
            let mgr = lock_unpoisoned(core.agents());
            let items: Vec<AgentSessionSummaryDto> = duts
                .duts
                .iter()
                .filter_map(|dut| {
                    let view = mgr.view(&dut.id)?;
                    Some(AgentSessionSummaryDto {
                        dut_id: dut.id.clone(),
                        status: format!("{:?}", view.status()),
                        transcript_len: view.transcript_snapshot().len(),
                        agent_id: mgr.launch(&dut.id).map(|l| l.agent_id),
                        session_id: view.session_id(),
                    })
                })
                .collect();
            Ok(json!({ "sessions": items }))
        }
        Method::AgentSessionStart => {
            let dut_id = req_str(&params, "dutId")?;
            core.start_agent_session(dut_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true, "dutId": dut_id }))
        }
        Method::AgentSessionStop => {
            let dut_id = req_str(&params, "dutId")?;
            lock_unpoisoned(core.agents()).stop(dut_id);
            Ok(json!({ "ok": true }))
        }
        Method::AgentPrompt => {
            let dut_id = req_str(&params, "dutId")?;
            let text = req_str(&params, "text")?;
            lock_unpoisoned(core.agents())
                .prompt(dut_id, text)
                .map_err(|err| IpcError::new(ErrorCode::Busy, err.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        Method::AgentTranscript => {
            let dut_id = req_str(&params, "dutId")?;
            let mgr = lock_unpoisoned(core.agents());
            let entries: Vec<TranscriptEntryDto> = mgr.view(dut_id).map_or_default(|v| {
                v.transcript_snapshot()
                    .into_iter()
                    .map(|e| TranscriptEntryDto {
                        kind: format!("{:?}", e.kind).to_ascii_lowercase(),
                        text: e.text,
                        at_unix_ms: e.at_unix_ms,
                    })
                    .collect()
            });
            Ok(json!({ "dutId": dut_id, "entries": entries }))
        }
        Method::McpStatus => {
            let settings = core.config().settings();
            let lan_ip = if settings.agent_access.lan_access {
                detect_lan_ipv4().map(|ip| ip.to_string())
            } else {
                Some("127.0.0.1".to_owned())
            };
            let listeners = settings
                .agent_access
                .listeners
                .iter()
                .map(|l| McpListenerStatusDto {
                    listener_id: l.id.clone(),
                    dut_id: l.dut_id.clone(),
                    port: l.port,
                    running: true,
                    error: None,
                })
                .collect();
            let status = McpStatusDto {
                enabled: settings.agent_access.enabled,
                lan_access: settings.agent_access.lan_access,
                main_port: settings.agent_access.http_port,
                advertised_host: lan_ip,
                listeners,
            };
            serde_json::to_value(status)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::McpExportConfig => {
            let settings = core.config().settings();
            let dut_id = params.get("dutId").and_then(Value::as_str);
            let lan_ip = settings
                .agent_access
                .lan_access
                .then(detect_lan_ipv4)
                .flatten();
            let (server_name, port, token) = if let Some(dut_id) = dut_id {
                let listener = settings
                    .agent_access
                    .listeners
                    .iter()
                    .find(|l| l.dut_id.as_deref() == Some(dut_id));
                let port = listener.map_or(settings.agent_access.http_port, |l| l.port);
                let token = listener
                    .and_then(|l| {
                        settings
                            .agent_access
                            .agents
                            .iter()
                            .find(|c| c.listener_id.as_deref() == Some(l.id.as_str()))
                    })
                    .map_or_else(String::new, |c| c.token.clone());
                (mcp_server_name(dut_id), port, token)
            } else {
                let token = settings
                    .agent_access
                    .agents
                    .iter()
                    .find(|c| c.listener_id.is_none() && c.enabled)
                    .map_or_else(String::new, |c| c.token.clone());
                ("duthub".to_owned(), settings.agent_access.http_port, token)
            };
            let url = mcp_client_url(port, lan_ip);
            let config_json = mcp_client_config(&server_name, &url, &token);
            let dto = ExportedClientConfigDto {
                server_name,
                url,
                config_json,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::A2aStatus => {
            let dut_id = req_str(&params, "dutId")?;
            Ok(json!({ "dutId": dut_id, "status": "ok" }))
        }
        Method::LeaseReleaseGui => {
            let dut_id = req_str(&params, "dutId")?;
            core.leases()
                .release_for_holder(dut_id, &duthub_core::LeaseHolder::Gui);
            Ok(json!({ "ok": true }))
        }
        Method::LeaseResolveInspection => {
            let dut_id = req_str(&params, "dutId")?;
            let safe = params.get("safe").and_then(Value::as_bool).unwrap_or(true);
            core.leases().resolve_inspection(dut_id, safe);
            Ok(json!({ "ok": true }))
        }
        Method::MediaUrls => {
            let dut_id = req_str(&params, "dutId")?;
            let urls = core.mcp_state().media_streams(dut_id);
            Ok(json!({ "dutId": dut_id, "urls": urls }))
        }
        Method::AdbListDevices => {
            let devices = core.mcp_state().adb_list();
            Ok(json!({ "devices": devices }))
        }
        Method::ToolsStatus => {
            let tools: Vec<ToolStatusDto> = core
                .list_tool_statuses()
                .into_iter()
                .map(|t| ToolStatusDto {
                    id: t.id,
                    name: t.name,
                    version: t.version,
                    installed: t.installed,
                    installing: t.installing,
                    bytes_received: t.bytes_received,
                    bytes_total: t.bytes_total,
                    effective_path: t.effective_path,
                })
                .collect();
            Ok(json!({ "tools": tools }))
        }
        Method::ToolsInstall => {
            let tool_id = req_str(&params, "toolId")?;
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            core.start_tool_install(tool_id, force)
                .map_err(|err| IpcError::new(ErrorCode::Busy, err))?;
            Ok(json!({ "started": true, "toolId": tool_id }))
        }
        Method::AlertPending => {
            let items = lock_unpoisoned(core.alerts()).pending_items();
            Ok(json!({ "items": items }))
        }
        Method::AlertAck => {
            let id = params.get("id").and_then(Value::as_u64);
            let mut center = lock_unpoisoned(core.alerts());
            if let Some(id) = id {
                let _ = center.acknowledge_id(id);
            } else {
                center.acknowledge_pending();
            }
            Ok(json!({ "ok": true }))
        }
        Method::AlertSuppress | Method::AlertUnsuppress => {
            let raw_source = req_str(&params, "source")?;
            let Some(source) = AlertSource::from_key(raw_source) else {
                return Err(IpcError::invalid_params(format!(
                    "unknown alert source: {raw_source}"
                )));
            };
            let mut center = lock_unpoisoned(core.alerts());
            if matches!(method, Method::AlertSuppress) {
                let _ = center.suppress(source);
            } else {
                let mut keys = center.suppressed_keys();
                keys.retain(|k| k != source.key());
                center.set_suppressed_sources(&keys);
            }
            Ok(json!({ "ok": true }))
        }
        _ => Err(IpcError::new(
            ErrorCode::Unsupported,
            format!("method {method:?} is not supported by this daemon version"),
        )),
    }
}
