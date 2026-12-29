//! IPC connection handler and RPC method dispatcher bridging `duthub-proto`
//! frames to [`duthub_headless::DaemonCore`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use duthub_core::agent_access::EndpointScope;
use duthub_core::agent_config::{AgentBindingsFile, AgentsFile};
use duthub_core::alerts::AlertSource;
use duthub_core::domain::{DomainTopology, DutDomain, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID};
use duthub_core::lease::WriteIdentity;
use duthub_core::model::{AlertSettings, DutConfig, DutsFile, SettingsFile};
use duthub_core::node::NodeRecipe;
use duthub_core::util::lock_unpoisoned;
use duthub_headless::{
    BootLearnError, ConfigError, ConfigKind, DaemonCore, DaemonEvent, McpState, SerialLogOptions,
    SessionKind, TakeoverDirError, boot_learning, core::resolve_relay_channel,
};
use duthub_ipc::FrameStream;
use duthub_proto::dto::{
    AgentSessionSummaryDto, BaudSwitchOutcomeDto, DaemonStatusDto, DomainDetailDto, DomainImageDto,
    DomainMcpStatusDto, ExportedClientConfigDto, HeartbeatStatusDto, HostRuntimeInfoDto,
    LeaseStatusDto, McpListenerStatusDto, McpStatusDto, MediaDeviceChoicesDto, MediaFrameDto,
    MediaStreamStatusDto, PortInfoDto, ProcessResultDto, SandboxStatusDto, SerialChunkDto,
    SessionSummaryDto, ToolStatusDto, TranscriptEntryDto, UsbDeviceDto, VideoModesDto,
    a2a_client_config, mcp_client_config, mcp_client_url, mcp_http_url_for_host, mcp_server_name,
    mcp_stdio_args, mcp_stdio_config,
};
use duthub_proto::{
    ClientFrame, ErrorCode, IPC_PROTO_VERSION, IpcError, Method, ServerEvent, ServerFrame,
};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use zeroize::Zeroizing;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_REQUESTS: usize = 64;

/// Shared counters and shutdown trigger passed to every accepted IPC connection.
pub struct ServerContext {
    pub core: Arc<DaemonCore>,
    pub token: Zeroizing<String>,
    pub connected_clients: Arc<AtomicUsize>,
    pub next_client_id: Arc<AtomicU64>,
    pub shutdown_tx: watch::Sender<bool>,
}

impl std::fmt::Debug for ServerContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerContext")
            .field_with("token", |fmt| fmt.write_str("[REDACTED]"))
            .field(
                "connected_clients",
                &self.connected_clients.load(Ordering::Relaxed),
            )
            .field(
                "next_client_id",
                &self.next_client_id.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl ServerContext {
    #[must_use]
    pub fn new(core: Arc<DaemonCore>, token: String, shutdown_tx: watch::Sender<bool>) -> Self {
        Self {
            core,
            token: Zeroizing::new(token),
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
            lan_ip: self.core.preferred_lan_ipv4().map(|ip| ip.to_string()),
            workdir: Some(self.core.artifact_root().display().to_string()),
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
        let teardown =
            { lock_unpoisoned(self.core.media()).release_client_monitors(self.client_id) };
        drop(teardown);
        self.connected.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serve a single authenticated IPC connection over any bidirectional async stream.
pub async fn serve_connection<S>(ctx: Arc<ServerContext>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut framed = FrameStream::new(stream);
    let (hello, client_features) =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.read_client_frame()).await {
            Ok(Ok(Some(ClientFrame::Hello {
                token, features, ..
            }))) => (token, features),
            Ok(Ok(Some(_))) => {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        0,
                        IpcError::unauthorized("first IPC frame must be hello"),
                    ))
                    .await;
                return;
            }
            Ok(Ok(None)) => return,
            Ok(Err(err)) => {
                let _ = framed.write_server_frame(&ServerFrame::err(0, err)).await;
                return;
            }
            Err(_) => {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        0,
                        IpcError::unauthorized("IPC hello handshake timed out"),
                    ))
                    .await;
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
        features: vec![
            "media_v1".into(),
            "dut_node_v1".into(),
            "mcp_stdio_v1".into(),
        ],
        host: Some(ctx.host_info()),
        pending_alerts,
    };
    if framed.write_server_frame(&reply).await.is_err() {
        return;
    }

    if client_features.iter().any(|f| f == "mcp_stdio_v1") {
        // Upgrade this authenticated local IPC stream directly into a scoped
        // MCP stdio session without spawning `event_task` or `writer_task`.
        serve_mcp_stdio_attach(ctx, framed).await;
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

    let request_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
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
                // Dispatch raw serial keystrokes inline in exact client frame order so
                // rapid typing never gets delayed or reordered by `spawn_blocking`.
                if matches!(method, Method::SessionWrite) {
                    let frame = match handle_session_write(&ctx.core, &params) {
                        Ok(value) => ServerFrame::ok(id, value),
                        Err(error) => ServerFrame::err(id, error),
                    };
                    if out_tx.send(frame).await.is_err() {
                        break;
                    }
                    continue;
                }
                let Ok(permit) = request_permits.clone().acquire_owned().await else {
                    break;
                };
                let ctx_clone = ctx.clone();
                let out_clone = out_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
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

async fn serve_mcp_stdio_attach<S>(ctx: Arc<ServerContext>, mut framed: FrameStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (id, params) =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.read_client_frame()).await {
            Ok(Ok(Some(ClientFrame::Request {
                id,
                method: Method::McpStdioAttach,
                params,
                ..
            }))) => (id, params),
            Ok(Ok(Some(_))) => {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        0,
                        IpcError::invalid_params("expected mcp.stdio_attach request"),
                    ))
                    .await;
                return;
            }
            Ok(Ok(None)) => return,
            Ok(Err(err)) => {
                let _ = framed.write_server_frame(&ServerFrame::err(0, err)).await;
                return;
            }
            Err(_) => {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        0,
                        IpcError::invalid_params("mcp.stdio_attach timed out"),
                    ))
                    .await;
                return;
            }
        };

    let dut_id = params
        .get("dutId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let domain_id = params
        .get("domainId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let duts = ctx.core.config().duts();
    let scope = match (dut_id, domain_id) {
        (Some(_), Some(_)) => {
            let _ = framed
                .write_server_frame(&ServerFrame::err(
                    id,
                    IpcError::invalid_params("specify either dutId or domainId, not both"),
                ))
                .await;
            return;
        }
        (Some(target), None) => {
            if !duts.duts.iter().any(|d| d.id == target) {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        id,
                        IpcError::not_found(format!("DUT not found: {target}")),
                    ))
                    .await;
                return;
            }
            if duts.disabled_mcp_duts.contains(target) {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        id,
                        IpcError::new(
                            ErrorCode::Conflict,
                            format!("DUT MCP endpoint is disabled: {target}"),
                        ),
                    ))
                    .await;
                return;
            }
            EndpointScope::dut(target)
        }
        (None, Some(target)) if target != ROOT_DOMAIN_ID => {
            if !duts.domains.iter().any(|d| d.id == target) {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        id,
                        IpcError::not_found(format!("domain not found: {target}")),
                    ))
                    .await;
                return;
            }
            if duts.disabled_mcp_domains.contains(target) {
                let _ = framed
                    .write_server_frame(&ServerFrame::err(
                        id,
                        IpcError::new(
                            ErrorCode::Conflict,
                            format!("domain MCP endpoint is disabled: {target}"),
                        ),
                    ))
                    .await;
                return;
            }
            EndpointScope::domain(target)
        }
        (None, Some(_) | None) => EndpointScope::root_domain(),
    };

    if framed
        .write_server_frame(&ServerFrame::ok(id, json!({ "ok": true })))
        .await
        .is_err()
    {
        return;
    }

    let (reader, writer) = framed.into_parts();
    let server = ctx.core.build_stdio_mcp_server(scope);
    if let Err(err) = duthub_headless::serve_stdio_mcp_on_io(server, reader, writer).await {
        tracing::debug!(%err, "direct MCP stdio session ended with error");
    }
}

fn stdio_launch_info(core: &DaemonCore) -> (Option<String>, Option<String>) {
    let exe = std::env::current_exe().ok();
    let stdio_command = exe.as_ref().map(|p| p.display().to_string());
    let default_cfg = exe
        .as_ref()
        .and_then(|p| p.parent())
        .map(|parent| parent.join(".duthub"));
    let cfg_dir = core.config().config_dir();
    let stdio_config_dir =
        (default_cfg.as_deref() != Some(cfg_dir)).then(|| cfg_dir.display().to_string());
    (stdio_command, stdio_config_dir)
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
            domain_id,
            status,
            detail,
        } => ServerEvent::Agent {
            domain_id,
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
        DaemonEvent::ToolDownloadBytes {
            tool_id,
            bytes_received,
            bytes_total,
        } => ServerEvent::ToolDownloadBytes {
            tool_id,
            bytes_received,
            bytes_total,
        },
        DaemonEvent::UsbShellScreen { dut_id, screen } => {
            ServerEvent::UsbShellScreen { dut_id, screen }
        }
        DaemonEvent::AgentTranscript { domain_id, entries } => ServerEvent::AgentTranscript {
            domain_id,
            entries: entries
                .into_iter()
                .map(|e| TranscriptEntryDto {
                    kind: e.kind,
                    text: e.text,
                    at_unix_ms: e.at_unix_ms,
                })
                .collect(),
        },
        DaemonEvent::LeaseChanged { lease } => ServerEvent::LeaseChanged {
            lease: lease_view_to_dto(lease),
        },
        DaemonEvent::DaemonStopping | _ => ServerEvent::DaemonStopping,
    }
}

fn lease_view_to_dto(view: duthub_headless::ops::LeaseView) -> LeaseStatusDto {
    LeaseStatusDto {
        dut_id: view.dut_id,
        phase: view.phase,
        holder: view.holder,
        session_name: view.session_name,
        manual_control: view.manual_control,
        occupied_secs: view.occupied_secs,
        remaining_secs: view.remaining_secs,
        generation: view.generation,
        queue_len: view.queue_len,
        protected_op: view.protected_op,
        temporary: view.temporary,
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

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, IpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(IpcError::invalid_params(format!(
            "param '{key}' must be a string or null"
        ))),
    }
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, IpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            IpcError::invalid_params(format!("param '{key}' must be a u64 or null"))
        }),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, IpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(IpcError::invalid_params(format!(
            "param '{key}' must be a boolean or null"
        ))),
    }
}

fn opt_port(params: &Value, key: &str) -> Result<Option<u16>, IpcError> {
    let Some(raw) = opt_u64(params, key)? else {
        return Ok(None);
    };
    u16::try_from(raw)
        .map(Some)
        .map_err(|_| IpcError::invalid_params(format!("invalid port for '{key}'")))
}

fn parse_session_write_bytes(array: &[Value]) -> Result<Vec<u8>, IpcError> {
    let mut bytes = Vec::with_capacity(array.len());
    for item in array {
        let Some(val) = item.as_u64().and_then(|b| u8::try_from(b).ok()) else {
            return Err(IpcError::invalid_params(
                "bytes array elements must be integers in 0..=255",
            ));
        };
        bytes.push(val);
    }
    Ok(bytes)
}

fn handle_session_write(core: &DaemonCore, params: &Value) -> Result<Value, IpcError> {
    let dut_id = req_str(params, "dutId")?;
    if let Some(array) = params.get("bytes").and_then(Value::as_array) {
        let bytes = parse_session_write_bytes(array)?;
        core.device()
            .write_bytes(dut_id, WriteIdentity::gui(), &bytes)
            .map_err(|err| IpcError::new(ErrorCode::Denied, err.to_string()))?;
    } else if params.get("bytes").is_some() {
        return Err(IpcError::invalid_params("'bytes' must be an array of u8"));
    } else if let Some(text) = params.get("text").and_then(Value::as_str) {
        core.device()
            .write_line(dut_id, WriteIdentity::gui(), text)
            .map_err(|err| IpcError::new(ErrorCode::Denied, err.to_string()))?;
    } else {
        return Err(IpcError::invalid_params("expected 'text' or 'bytes'"));
    }
    Ok(json!({ "ok": true }))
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
            let probe_status = params
                .get("probeStatus")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let core = core.clone();
            let ports: Vec<PortInfoDto> = tokio::task::spawn_blocking(move || {
                core.device()
                    .list_ports_with_status(probe_status)
                    .into_iter()
                    .map(|p| {
                        let vid_pid = p.vid_pid();
                        PortInfoDto {
                            port_name: p.port,
                            kind: Some(p.kind.as_str().to_owned()),
                            description: p.description,
                            manufacturer: p.manufacturer,
                            product: p.product,
                            usb_vid: p.usb_vid,
                            usb_pid: p.usb_pid,
                            vid_pid,
                            serial_number: p.serial_number,
                            status: Some(p.status.as_str().to_owned()),
                        }
                    })
                    .collect()
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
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
                    let baud = core
                        .device()
                        .active_baud(&s.dut_id)
                        .unwrap_or_else(|| dut.map_or(115_200, |d| d.serial.baud));
                    SessionSummaryDto {
                        session_id: s.session_id,
                        dut_id: s.dut_id.clone(),
                        kind: "serial".into(),
                        source: source.to_owned(),
                        port: s.port,
                        baud,
                        baud_override: core.active_baud_override_info(&s.dut_id),
                    }
                })
                .collect();
            Ok(json!({ "sessions": sessions }))
        }
        Method::SessionOpen => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let duts = core.config().duts();
            let dut = duts.duts.iter().find(|d| d.id == dut_id).cloned();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| dut.as_ref().map(|d| d.name.clone()))
                .unwrap_or_else(|| dut_id.clone());
            let port = params
                .get("port")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| dut.as_ref().map(|d| d.serial.port.clone()))
                .unwrap_or_else(|| "DEMO".to_owned());
            let baud = params
                .get("baud")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .or_else(|| dut.as_ref().map(|d| d.serial.baud))
                .unwrap_or(115_200);
            let demo = params.get("demo").and_then(Value::as_bool).unwrap_or(false);
            let kind = if demo || port.eq_ignore_ascii_case("demo") {
                SessionKind::Demo
            } else {
                SessionKind::Real
            };
            let persist_enabled = dut
                .as_ref()
                .is_none_or(|d| !d.serial.disable_log_persistence);
            let split = persist_enabled && dut.as_ref().is_some_and(|d| d.serial.split_logs);
            let reference = dut.as_ref().and_then(|d| {
                split
                    .then(|| boot_learning::boot_reference_path(core.artifact_root(), d))
                    .flatten()
            });
            let core = core.clone();
            let dut_for_reply = dut_id.clone();
            let opened = tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + Duration::from_millis(600);
                let opened = loop {
                    match core.device().open_named_session_with_log_options_and_seq(
                        &dut_id,
                        &name,
                        &port,
                        baud,
                        kind,
                        SerialLogOptions {
                            enabled: persist_enabled,
                            split,
                            reference: reference.as_deref(),
                        },
                    ) {
                        Ok(opened) => break opened,
                        Err(duthub_core::DeviceError::Busy)
                            if core.device().is_session_closing(&dut_id)
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Err(err) => {
                            return Err(IpcError::new(ErrorCode::Io, err.to_string()));
                        }
                    }
                };
                core.refresh_mcp_snapshot();
                Ok(opened)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))??;
            Ok(json!({
                "sessionId": opened.session_id,
                "dutId": dut_for_reply,
                "seq": opened.start_seq,
            }))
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
        // `Method::SessionWrite` is dispatched inline in `serve_connection` to preserve keystroke order.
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
            let revert = params
                .get("revert")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let persist = params
                .get("persist")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let core = core.clone();
            let outcome = if revert {
                tokio::task::spawn_blocking(move || {
                    core.revert_agent_baud_override(&dut_id, "operator_revert")
                })
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            } else {
                let baud = params
                    .get("baud")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| duthub_core::model::is_valid_serial_baud(v))
                    .ok_or_else(|| {
                        IpcError::invalid_params(
                            "missing valid integer param 'baud' (1..=10000000)",
                        )
                    })?;
                tokio::task::spawn_blocking(move || core.set_dut_baud_human(&dut_id, baud, persist))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            }
            .map_err(|err| {
                if err.starts_with("INVALID_BAUD:") {
                    IpcError::invalid_params(err)
                } else {
                    IpcError::new(ErrorCode::Io, err)
                }
            })?;
            let dto = BaudSwitchOutcomeDto {
                previous_baud: outcome.previous_baud,
                baud: outcome.baud,
                configured_baud: outcome.configured_baud,
                applied_live: outcome.applied_live,
                persisted: outcome.persisted,
                baud_override: outcome.baud_override,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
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
        Method::SessionReconnect => {
            let dut_id = req_str(&params, "dutId")?;
            core.device()
                .manual_reconnect(dut_id)
                .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        Method::SessionReset => {
            let dut_id = req_str(&params, "dutId")?;
            core.device()
                .reset_terminal(dut_id)
                .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        Method::SessionHistory => {
            let dut_id = req_str(&params, "dutId")?;
            let skip = params
                .get("skip")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            let rx = core
                .device()
                .read_terminal_history(dut_id, skip)
                .map_err(|err| IpcError::new(ErrorCode::Io, err.to_string()))?;
            let page = rx
                .await
                .map_err(|e| IpcError::new(ErrorCode::Io, e.to_string()))?;
            Ok(json!({
                "dutId": dut_id,
                "screen": page.screen,
                "skip": page.skip,
                "earlier": page.earlier,
            }))
        }
        Method::HeartbeatStatus => {
            let dut_id = req_str(&params, "dutId")?;
            let view = core.heartbeat_status(dut_id);
            let dto = heartbeat_view_to_dto(dut_id, view);
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::HeartbeatProbe => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let core = core.clone();
            let view = tokio::task::spawn_blocking(move || core.heartbeat_probe(&dut_id))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
            let dut = req_str(&params, "dutId")?;
            let dto = heartbeat_view_to_dto(dut, view);
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::BootLearnStart => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let min_sim = params
                .get("minSimilarity")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok());
            let core = core.clone();
            let (path, score) =
                tokio::task::spawn_blocking(move || core.start_boot_learning(&dut_id, min_sim))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|err| match err {
                        BootLearnError::NotFound(msg) => IpcError::not_found(msg),
                        BootLearnError::Invalid(msg) => IpcError::invalid_params(msg),
                        BootLearnError::Busy(msg) => IpcError::new(
                            ErrorCode::Busy,
                            format!("Boot learning is already in progress for DUT {msg}"),
                        ),
                        BootLearnError::Failed(msg) => IpcError::new(ErrorCode::Io, msg),
                        other => IpcError::new(ErrorCode::Io, other.to_string()),
                    })?;
            Ok(json!({ "ok": true, "path": path, "similarity": score }))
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
            let core = core.clone();
            let (revisions, conflicts) =
                tokio::task::spawn_blocking(move || core.commit_duts(duts, base))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(map_config_err)?;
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
            let core = core.clone();
            let (revisions, conflicts) =
                tokio::task::spawn_blocking(move || core.upsert_dut(dut, base))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(map_config_err)?;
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
        Method::ConfigExport => {
            let settings_json = core
                .config_export_json()
                .map_err(|e| IpcError::new(ErrorCode::Internal, e))?;
            Ok(json!({ "settingsJson": settings_json }))
        }
        Method::ConfigImport => {
            let raw = req_str(&params, "settingsJson")?;
            let revisions = core.config_import_json(raw).map_err(map_config_err)?;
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
        Method::ControlEnterDownload => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let hold_ms = params
                .get("holdMs")
                .and_then(Value::as_u64)
                .unwrap_or(1_500)
                .clamp(200, 10_000);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                let tok = core.mcp_state().approval_issue(
                    &dut_id,
                    "control.enter_download",
                    &json!({"holdMs": hold_ms}).to_string(),
                );
                core.mcp_state().control_enter_download(
                    &dut_id,
                    hold_ms,
                    &tok.token,
                    WriteIdentity::gui(),
                )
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
        Method::RelayProbeBoard => {
            let board_id = params
                .get("boardId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let node = params
                .get("node")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                core.relay_probe_board(board_id.as_deref(), node.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
            Ok(json!({
                "state": outcome.state,
                "detail": outcome.detail,
                "channelOn": outcome.channel_on,
            }))
        }
        Method::RelayHoldStart => {
            let duts = core.config().duts();
            let channel_opt = params
                .get("channel")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&c| c > 0);
            let role_opt = params.get("role").and_then(Value::as_str);
            let (dut, channel) = if let Some(board_id) = params
                .get("boardId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let ch = channel_opt
                    .ok_or_else(|| IpcError::invalid_params("missing positive u8 'channel'"))?;
                let dut = core
                    .synthetic_dut_for_board(board_id.trim())
                    .map_err(IpcError::not_found)?;
                (dut, ch)
            } else {
                let dut_id = req_str(&params, "dutId")?;
                let mut dut = duts
                    .duts
                    .iter()
                    .find(|d| d.id == dut_id)
                    .cloned()
                    .ok_or_else(|| IpcError::not_found(format!("DUT not found: {dut_id}")))?;
                let ch = if let Some(c) = channel_opt {
                    c
                } else if let Some(role) = role_opt {
                    resolve_relay_channel(&dut, &duts, role).ok_or_else(|| {
                        IpcError::invalid_params(format!(
                            "DUT '{dut_id}' has no configured relay channel for role '{role}'"
                        ))
                    })?
                } else {
                    return Err(IpcError::invalid_params(
                        "missing u8 'channel' or string 'role'",
                    ));
                };
                dut.relay = duts.resolve_relay(&dut.relay);
                (dut, ch)
            };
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
            let dut_id = params
                .get("dutId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let channel = params
                .get("channel")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&c| c > 0);
            let target = match (dut_id, channel) {
                (Some(id), Some(ch)) => Some((id.to_owned(), ch)),
                (Some(id), None) => {
                    if let Some(role) = params.get("role").and_then(Value::as_str) {
                        let duts = core.config().duts();
                        let dut =
                            duts.duts.iter().find(|d| d.id == id).ok_or_else(|| {
                                IpcError::not_found(format!("DUT not found: {id}"))
                            })?;
                        let ch = resolve_relay_channel(dut, &duts, role).ok_or_else(|| {
                            IpcError::invalid_params(format!(
                                "DUT '{id}' has no configured relay channel for role '{role}'"
                            ))
                        })?;
                        Some((id.to_owned(), ch))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            core.holds()
                .stop_hold(
                    client_id,
                    target.as_ref().map(|(id, ch)| (id.as_str(), *ch)),
                )
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::FlashTestPreset => {
            let executable = req_str(&params, "executable")?.to_owned();
            let driver = match params.get("driver") {
                None | Some(Value::Null) => {
                    duthub_core::model::FlashDriverKind::RockchipUpgradeTool
                }
                Some(Value::String(raw)) if raw.trim().is_empty() => {
                    duthub_core::model::FlashDriverKind::RockchipUpgradeTool
                }
                Some(Value::String(raw)) => duthub_core::model::FlashDriverKind::from_id(raw)
                    .ok_or_else(|| {
                        IpcError::invalid_params(format!("unknown flash driver: {raw}"))
                    })?,
                Some(other) => {
                    return Err(IpcError::invalid_params(format!(
                        "flash driver must be a string, got {other}"
                    )));
                }
            };
            let core = core.clone();
            let res =
                tokio::task::spawn_blocking(move || core.flash_test_preset(driver, &executable))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(process_result_to_dto(res))
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::FlashList => {
            let preset_id = params
                .get("presetId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let draft_exe = params
                .get("executable")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let draft_driver = match params.get("driver") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) if raw.trim().is_empty() => None,
                Some(Value::String(raw)) => Some(
                    duthub_core::model::FlashDriverKind::from_id(raw).ok_or_else(|| {
                        IpcError::invalid_params(format!("unknown flash driver: {raw}"))
                    })?,
                ),
                Some(other) => {
                    return Err(IpcError::invalid_params(format!(
                        "flash driver must be a string, got {other}"
                    )));
                }
            };
            let core = core.clone();
            let res = tokio::task::spawn_blocking(move || {
                if let Some(exe) = draft_exe {
                    let driver = draft_driver
                        .unwrap_or(duthub_core::model::FlashDriverKind::RockchipUpgradeTool);
                    core.flash_list_driver(driver, &exe)
                } else {
                    core.flash_list(preset_id.as_deref())
                }
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(process_result_to_dto(res))
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::FlashUpdate => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let image_file = params
                .get("imagePath")
                .or_else(|| params.get("fileId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| IpcError::invalid_params("missing 'imagePath' or 'fileId'"))?
                .to_owned();
            let preset_id = params
                .get("presetId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let res = tokio::task::spawn_blocking(move || {
                core.flash_update(&dut_id, &image_file, preset_id.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(process_result_to_dto(res))
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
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
            let mcp = core.mcp_state().clone();
            let out = tokio::task::spawn_blocking(move || {
                mcp.openocd_exec(
                    &dut_id,
                    &op,
                    file_id.as_deref(),
                    address,
                    value,
                    count,
                    WriteIdentity::gui(),
                )
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(out).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::HidExec => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let op = req_str(&params, "op")?.to_owned();
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned);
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
            let mcp = core.mcp_state().clone();
            let out = tokio::task::spawn_blocking(move || {
                mcp.hid_exec(
                    &dut_id,
                    &op,
                    text.as_deref(),
                    keys.as_deref(),
                    dx,
                    dy,
                    buttons,
                    WriteIdentity::gui(),
                )
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            serde_json::to_value(out).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::SandboxStatus => {
            let s = core.sandbox_status();
            let dto = SandboxStatusDto {
                backend: s.backend.as_str().to_owned(),
                tier: s.tier,
                supported: s.supported,
                read_deny: s.read_deny,
                enumerate_paths: s.enumerate_paths,
                host_loopback: s.host_loopback,
                capture_denials: s.capture_denials,
                ui_isolation: s.ui_isolation,
                warnings: s.warnings,
                reason: s.reason,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::AgentSessionList => {
            let duts = core.config().duts();
            let topology = DomainTopology::from_duts(&duts);
            let mgr = lock_unpoisoned(core.agents());
            let items: Vec<AgentSessionSummaryDto> = topology
                .all_domain_ids()
                .iter()
                .filter_map(|domain_id| {
                    let view = mgr.view(domain_id)?;
                    Some(AgentSessionSummaryDto {
                        domain_id: domain_id.clone(),
                        status: format!("{:?}", view.status()),
                        transcript_len: view.transcript_snapshot().len(),
                        agent_id: mgr.launch(domain_id).map(|l| l.agent_id),
                        session_id: view.session_id(),
                    })
                })
                .collect();
            Ok(json!({ "sessions": items }))
        }
        Method::AgentSessionStart => {
            let domain_id = req_str(&params, "domainId")?;
            core.start_agent_session(domain_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true, "domainId": domain_id }))
        }
        Method::AgentSessionStop => {
            let domain_id = req_str(&params, "domainId")?;
            lock_unpoisoned(core.agents()).stop(domain_id);
            Ok(json!({ "ok": true }))
        }
        Method::AgentCancel => {
            let domain_id = req_str(&params, "domainId")?;
            core.agent_cancel(domain_id);
            Ok(json!({ "ok": true }))
        }
        Method::AgentPrompt => {
            let domain_id = req_str(&params, "domainId")?;
            let text = req_str(&params, "text")?;
            lock_unpoisoned(core.agents())
                .prompt(domain_id, text)
                .map_err(|err| IpcError::new(ErrorCode::Busy, err.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        Method::AgentTranscript => {
            let domain_id = req_str(&params, "domainId")?;
            let mgr = lock_unpoisoned(core.agents());
            let entries: Vec<TranscriptEntryDto> = mgr.view(domain_id).map_or_default(|v| {
                v.transcript_snapshot()
                    .into_iter()
                    .map(|e| TranscriptEntryDto {
                        kind: format!("{:?}", e.kind).to_ascii_lowercase(),
                        text: e.text,
                        at_unix_ms: e.at_unix_ms,
                    })
                    .collect()
            });
            Ok(json!({ "domainId": domain_id, "entries": entries }))
        }
        Method::AgentProbe => {
            let program = req_str(&params, "program")?.to_owned();
            let is_goose = params
                .get("isGoose")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let core = core.clone();
            let (version_line, sha256) =
                tokio::task::spawn_blocking(move || core.agent_probe_program(&program, is_goose))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "versionLine": version_line, "sha256": sha256 }))
        }
        Method::AgentEnvSet => {
            let agent_id = req_str(&params, "agentId")?;
            let key = req_str(&params, "key")?;
            let value = req_str(&params, "value")?;
            core.agent_env_set(agent_id, key, value)
                .map_err(IpcError::invalid_params)?;
            Ok(json!({ "ok": true }))
        }
        Method::AgentEnvDelete => {
            let agent_id = req_str(&params, "agentId")?;
            let key = req_str(&params, "key")?;
            core.agent_env_delete(agent_id, key)
                .map_err(IpcError::invalid_params)?;
            Ok(json!({ "ok": true }))
        }
        Method::ProviderTest => {
            let provider = req_str(&params, "provider")?;
            let base_url = params.get("baseUrl").and_then(Value::as_str).unwrap_or("");
            let model = params.get("model").and_then(Value::as_str).unwrap_or("");
            let api_key = params.get("apiKey").and_then(Value::as_str);
            let credential_id = params.get("credentialId").and_then(Value::as_str);
            let mode = params
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("connection");
            let outcome = core
                .provider_test(provider, base_url, model, api_key, credential_id, mode)
                .await
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({
                "ok": outcome.ok,
                "latencyMs": outcome.latency_ms,
                "reply": outcome.reply,
                "models": outcome.models,
            }))
        }
        Method::ProviderKeySet => {
            let credential_id = req_str(&params, "credentialId")?;
            let api_key = req_str(&params, "apiKey")?;
            core.provider_key_set(credential_id, api_key)
                .map_err(IpcError::invalid_params)?;
            Ok(json!({ "ok": true }))
        }
        Method::ProviderKeyDelete => {
            let credential_id = req_str(&params, "credentialId")?;
            core.provider_key_delete(credential_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::DomainList => {
            let core_clone = core.clone();
            let domains: Vec<DomainDetailDto> = tokio::task::spawn_blocking(move || {
                core_clone
                    .list_domains()
                    .into_iter()
                    .map(|d| DomainDetailDto {
                        id: d.id,
                        name: d.name,
                        parent_id: d.parent_id,
                        path: d.path,
                        depth: d.depth,
                        description: d.description,
                        is_root: d.is_root,
                        is_isolated: d.is_isolated,
                        allowed_actions: d.allowed_actions,
                        effective_actions: d.effective_actions,
                        direct_dut_ids: d.direct_dut_ids,
                        effective_dut_ids: d.effective_dut_ids,
                        child_domain_ids: d.child_domain_ids,
                        mcp: DomainMcpStatusDto {
                            enabled: d.mcp.enabled,
                            loopback_only: d.mcp.loopback_only,
                            port: d.mcp.port,
                            credential_id: d.mcp.credential_id,
                            listener_id: d.mcp.listener_id,
                            running: d.mcp.running,
                            url: d.mcp.url,
                            error: d.mcp.error,
                        },
                    })
                    .collect()
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
            Ok(json!({ "domains": domains }))
        }
        Method::DomainUpsert => {
            let domain: DutDomain = serde_json::from_value(
                params
                    .get("domain")
                    .cloned()
                    .ok_or_else(|| IpcError::invalid_params("missing 'domain'"))?,
            )
            .map_err(|e| IpcError::invalid_params(format!("invalid domain: {e}")))?;
            let base_rev = opt_u64(&params, "baseRevision")?;
            let core_clone = core.clone();
            let (revisions, saved) =
                tokio::task::spawn_blocking(move || core_clone.upsert_domain(domain, base_rev))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions, "domain": saved }))
        }
        Method::DomainDelete => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let base_rev = opt_u64(&params, "baseRevision")?;
            let core_clone = core.clone();
            let (revisions, report) =
                tokio::task::spawn_blocking(move || core_clone.delete_domain(&domain_id, base_rev))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(map_config_err)?;
            Ok(json!({
                "revisions": revisions,
                "domainId": report.domain_id,
                "reparentedTo": report.reparented_to,
                "reparentedDomains": report.reparented_domains,
                "reparentedDuts": report.reparented_duts,
            }))
        }
        Method::DomainMove => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let new_parent_id = opt_str(&params, "parentId")?.map(str::to_owned);
            let base_rev = opt_u64(&params, "baseRevision")?;
            let core_clone = core.clone();
            let revisions = tokio::task::spawn_blocking(move || {
                core_clone.move_domain(&domain_id, new_parent_id.as_deref(), base_rev)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::DomainAssignDut => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let domain_id = opt_str(&params, "domainId")?.map(str::to_owned);
            let base_rev = opt_u64(&params, "baseRevision")?;
            let core_clone = core.clone();
            let revisions = tokio::task::spawn_blocking(move || {
                core_clone.assign_dut_domain(&dut_id, domain_id.as_deref(), base_rev)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::DomainSetMcp => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let enabled = opt_bool(&params, "enabled")?;
            let loopback_only = opt_bool(&params, "loopbackOnly")?;
            let port = opt_port(&params, "port")?;
            let base_rev = opt_u64(&params, "baseRevision")?;
            let core_clone = core.clone();
            let revisions = tokio::task::spawn_blocking(move || {
                core_clone.set_domain_mcp(&domain_id, enabled, loopback_only, port, base_rev)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions }))
        }
        Method::DomainImagesList => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let include_inherited = opt_bool(&params, "includeInherited")?.unwrap_or(true);
            let core_clone = core.clone();
            let images: Vec<DomainImageDto> = tokio::task::spawn_blocking(move || {
                core_clone.list_domain_images(&domain_id, include_inherited)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?
            .into_iter()
            .map(|img| DomainImageDto {
                id: img.id,
                filename: img.filename,
                domain_id: img.domain_id,
                domain_name: img.domain_name,
                bytes: img.bytes,
                mtime_unix_ms: img.mtime_unix_ms,
                sha256: img.sha256,
                inherited: img.inherited,
            })
            .collect();
            Ok(json!({ "images": images }))
        }
        Method::DomainImageImport => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let src_path = std::path::PathBuf::from(req_str(&params, "sourcePath")?);
            let filename = opt_str(&params, "filename")?.map(str::to_owned);
            let core_clone = core.clone();
            let img = tokio::task::spawn_blocking(move || {
                core_clone.import_domain_image(&domain_id, &src_path, filename.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            let dto = DomainImageDto {
                id: img.id,
                filename: img.filename,
                domain_id: img.domain_id,
                domain_name: img.domain_name,
                bytes: img.bytes,
                mtime_unix_ms: img.mtime_unix_ms,
                sha256: img.sha256,
                inherited: img.inherited,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::DomainImageDelete => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let filename = req_str(&params, "filename")?.to_owned();
            let core_clone = core.clone();
            tokio::task::spawn_blocking(move || {
                core_clone.delete_domain_image(&domain_id, &filename)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::DomainTakeoverDir => {
            let domain_id = req_str(&params, "domainId")?.to_owned();
            let core_clone = core.clone();
            let taken =
                tokio::task::spawn_blocking(move || core_clone.takeover_domain_dir(&domain_id))
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true, "takenOver": taken }))
        }
        Method::McpStatus => {
            let settings = core.config().settings();
            let network_interfaces = core.list_network_interfaces();
            let preferred_lan =
                duthub_core::net::preferred_lan_ipv4(&network_interfaces).map(|ip| ip.to_string());
            let lan_active = settings.agent_access.lan_access && settings.agent_access.enabled;
            let advertised_host = if lan_active {
                preferred_lan.clone()
            } else {
                Some("127.0.0.1".to_owned())
            };
            let (stdio_command, stdio_config_dir) = stdio_launch_info(core);
            let handles = lock_unpoisoned(core.mcp_handles());
            let listeners = settings
                .agent_access
                .listeners
                .iter()
                .map(|l| {
                    let running = handles.listener_running(&l.id, &l.scope);
                    let error = (!running)
                        .then(|| handles.failure_for_port(l.port).map(str::to_owned))
                        .flatten();
                    McpListenerStatusDto {
                        listener_id: l.id.clone(),
                        dut_id: l.scope.as_dut_id().map(str::to_owned),
                        domain_id: l.scope.as_domain_id().map(str::to_owned),
                        port: l.port,
                        running,
                        error,
                    }
                })
                .collect();
            drop(handles);
            let status = McpStatusDto {
                enabled: settings.agent_access.enabled,
                lan_access: settings.agent_access.lan_access,
                main_port: settings.agent_access.http_port,
                advertised_host,
                lan_ip: preferred_lan,
                network_interfaces,
                stdio_command,
                stdio_config_dir,
                listeners,
            };
            serde_json::to_value(status)
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::McpStdioAttach => Err(IpcError::invalid_params(
            "mcp.stdio_attach requires the mcp_stdio_v1 hello feature",
        )),
        Method::McpExportSkill => {
            let dut_id = opt_str(&params, "dutId")?;
            let domain_id = opt_str(&params, "domainId")?;
            let skill_markdown = core.mcp_export_skill(dut_id, domain_id);
            Ok(json!({ "skillMarkdown": skill_markdown }))
        }
        Method::McpCredentialRotate => {
            let credential_id = req_str(&params, "credentialId")?;
            let (revisions, token) = core
                .mcp_credential_rotate(credential_id)
                .map_err(map_config_err)?;
            Ok(json!({ "revisions": revisions, "token": token }))
        }
        Method::McpExportConfig => {
            let dut_id = opt_str(&params, "dutId")?;
            let domain_id = opt_str(&params, "domainId")?;
            let credential_id = opt_str(&params, "credentialId")?;
            let transport = opt_str(&params, "transport")?;
            let requested_host = opt_str(&params, "host")?
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let live_lan_ip = core.preferred_lan_ipv4();
            if let Some(id) = dut_id {
                let current = core.config().settings();
                let needs_provision = match current.agent_access.listener_for_dut(id) {
                    None => true,
                    Some(listener) => {
                        listener.port == 0
                            || current
                                .agent_access
                                .credential_for_listener(&listener.id)
                                .is_none_or(|cred| cred.token.trim().is_empty())
                    }
                };
                if needs_provision {
                    let duts = core.config().duts();
                    if !duts.disabled_mcp_duts.contains(id)
                        && duts.duts.iter().any(|dut| dut.id == id)
                    {
                        let core_clone = core.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            core_clone.ensure_dut_mcp_endpoints(&duts)
                        })
                        .await
                        .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
                    }
                }
            } else if credential_id.is_none() {
                let target_dom = domain_id.unwrap_or(ROOT_DOMAIN_ID);
                if target_dom == ISOLATED_DOMAIN_ID {
                    return Err(IpcError::new(
                        ErrorCode::Conflict,
                        "isolated domain does not expose an MCP endpoint",
                    ));
                }
                let duts = core.config().duts();
                if target_dom != ROOT_DOMAIN_ID {
                    if !duts.domains.iter().any(|d| d.id == target_dom) {
                        return Err(IpcError::not_found(format!(
                            "domain not found: {target_dom}"
                        )));
                    }
                    if duts.disabled_mcp_domains.contains(target_dom) {
                        return Err(IpcError::new(
                            ErrorCode::Conflict,
                            format!("domain MCP endpoint is disabled: {target_dom}"),
                        ));
                    }
                }
                let current = core.config().settings();
                let needs_provision = if target_dom == ROOT_DOMAIN_ID {
                    current
                        .agent_access
                        .credential_for_domain(ROOT_DOMAIN_ID)
                        .is_none_or(|cred| cred.token.trim().is_empty())
                } else {
                    match current.agent_access.listener_for_domain(target_dom) {
                        None => true,
                        Some(listener) => {
                            listener.port == 0
                                || current
                                    .agent_access
                                    .credential_for_domain(target_dom)
                                    .is_none_or(|cred| cred.token.trim().is_empty())
                        }
                    }
                };
                if needs_provision {
                    let core_clone = core.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        core_clone.ensure_domain_mcp_endpoints(&duts)
                    })
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
                }
            }
            let settings = core.config().settings();
            let duts = core.config().duts();
            let lan_active = settings.agent_access.lan_access && settings.agent_access.enabled;
            let (server_name, port, token, lan_ip, scope_allows_network) =
                if let Some(dut_id) = dut_id {
                    let listener = settings.agent_access.listener_for_dut(dut_id);
                    let port = listener.map_or(settings.agent_access.http_port, |l| l.port);
                    let token = listener
                        .and_then(|l| settings.agent_access.credential_for_listener(&l.id))
                        .map_or_else(String::new, |c| c.token.clone());
                    let net_ok = settings.agent_access.lan_access
                        && !duts.mcp_loopback_only_duts.contains(dut_id);
                    let lan_ip = net_ok.then_some(live_lan_ip).flatten();
                    (mcp_server_name(dut_id), port, token, lan_ip, net_ok)
                } else if let Some(cid) = credential_id {
                    let cred = settings
                        .agent_access
                        .agents
                        .iter()
                        .find(|c| c.id == cid)
                        .ok_or_else(|| {
                            IpcError::not_found(format!("MCP credential not found: {cid}"))
                        })?;
                    let port = cred
                        .listener_id
                        .as_deref()
                        .and_then(|id| {
                            settings
                                .agent_access
                                .listeners
                                .iter()
                                .find(|l| l.id == id)
                                .map(|l| l.port)
                        })
                        .unwrap_or(settings.agent_access.http_port);
                    let (name, net_ok) = match &cred.scope {
                        EndpointScope::Dut { dut_id } => (
                            mcp_server_name(dut_id),
                            settings.agent_access.lan_access
                                && !duts.mcp_loopback_only_duts.contains(dut_id),
                        ),
                        EndpointScope::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID => {
                            ("duthub".to_owned(), lan_active)
                        }
                        EndpointScope::Domain { domain_id } => (
                            mcp_server_name(&format!("domain-{domain_id}")),
                            settings.agent_access.lan_access
                                && !duts.mcp_loopback_only_domains.contains(domain_id),
                        ),
                    };
                    (
                        name,
                        port,
                        cred.token.clone(),
                        net_ok.then_some(live_lan_ip).flatten(),
                        net_ok,
                    )
                } else {
                    let target_dom = domain_id.unwrap_or(ROOT_DOMAIN_ID);
                    if target_dom == ROOT_DOMAIN_ID {
                        let cred = settings.agent_access.credential_for_domain(ROOT_DOMAIN_ID);
                        let token = cred.map_or_else(String::new, |c| c.token.clone());
                        let lan_ip = lan_active.then_some(live_lan_ip).flatten();
                        (
                            "duthub".to_owned(),
                            settings.agent_access.http_port,
                            token,
                            lan_ip,
                            lan_active,
                        )
                    } else {
                        if !duts.domains.iter().any(|d| d.id == target_dom) {
                            return Err(IpcError::not_found(format!(
                                "domain not found: {target_dom}"
                            )));
                        }
                        if duts.disabled_mcp_domains.contains(target_dom) {
                            return Err(IpcError::new(
                                ErrorCode::Conflict,
                                format!("domain MCP endpoint is disabled: {target_dom}"),
                            ));
                        }
                        let listener = settings
                            .agent_access
                            .listener_for_domain(target_dom)
                            .ok_or_else(|| {
                                IpcError::new(
                                    ErrorCode::Conflict,
                                    format!("domain MCP listener is unavailable: {target_dom}"),
                                )
                            })?;
                        let port = listener.port;
                        if port == 0 {
                            return Err(IpcError::new(
                                ErrorCode::Conflict,
                                format!("domain MCP port is not yet bound: {target_dom}"),
                            ));
                        }
                        let token = settings
                            .agent_access
                            .credential_for_domain(target_dom)
                            .map(|c| c.token.clone())
                            .filter(|t| !t.trim().is_empty())
                            .ok_or_else(|| {
                                IpcError::new(
                                    ErrorCode::Conflict,
                                    format!("domain MCP credential is unavailable: {target_dom}"),
                                )
                            })?;
                        let net_ok = settings.agent_access.lan_access
                            && !duts.mcp_loopback_only_domains.contains(target_dom);
                        let lan_ip = net_ok.then_some(live_lan_ip).flatten();
                        (
                            mcp_server_name(&format!("domain-{target_dom}")),
                            port,
                            token,
                            lan_ip,
                            net_ok,
                        )
                    }
                };
            let dto = if transport == Some("stdio") {
                let (cmd, cfg_dir) = stdio_launch_info(core);
                let command = cmd.unwrap_or_else(|| "duthub".to_owned());
                let target_dom = if dut_id.is_none() {
                    Some(domain_id.unwrap_or(ROOT_DOMAIN_ID))
                } else {
                    None
                };
                let args = mcp_stdio_args(dut_id, target_dom, cfg_dir.as_deref());
                let config_json = mcp_stdio_config(&server_name, &command, &args);
                ExportedClientConfigDto {
                    server_name,
                    url: String::new(),
                    config_json,
                    token: String::new(),
                }
            } else {
                let url = if let Some(host) = requested_host {
                    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
                    if !is_loopback {
                        if !scope_allows_network {
                            return Err(IpcError::invalid_params(
                                "network host requested while endpoint is loopback-only",
                            ));
                        }
                        let live_match = core
                            .list_network_interfaces()
                            .iter()
                            .any(|iface| iface.ip == host);
                        let configured_match = settings
                            .agent_access
                            .allowed_hosts
                            .iter()
                            .any(|entry| entry.eq_ignore_ascii_case(host));
                        if !live_match && !configured_match {
                            return Err(IpcError::invalid_params(format!(
                                "host is not an active interface or allowedHosts entry: {host}"
                            )));
                        }
                    }
                    mcp_http_url_for_host(port, host)
                } else {
                    mcp_client_url(port, lan_ip)
                };
                let config_json = mcp_client_config(&server_name, &url, &token);
                ExportedClientConfigDto {
                    server_name,
                    url,
                    config_json,
                    token,
                }
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::A2aStatus => {
            let dut_id = req_str(&params, "dutId")?;
            let (status, detail) = core.a2a_status_summary(dut_id);
            Ok(json!({ "dutId": dut_id, "status": status, "detail": detail }))
        }
        Method::A2aGetToken => {
            let dut_id = req_str(&params, "dutId")?;
            let token = core
                .a2a_get_or_create_token(dut_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "dutId": dut_id, "token": token }))
        }
        Method::A2aRotateToken => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let token = core
                .a2a_persist_rotated_token(&dut_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            if let Some(rt) = core.a2a_inner() {
                rt.set_token(&dut_id, &token)
                    .await
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            }
            Ok(json!({ "dutId": dut_id, "token": token }))
        }
        Method::A2aExportConfig => {
            let dut_id = req_str(&params, "dutId")?;
            let duts = core.config().duts();
            let dut = duts
                .duts
                .iter()
                .find(|d| d.id == dut_id)
                .ok_or_else(|| IpcError::not_found(format!("DUT not found: {dut_id}")))?;
            let token = core
                .a2a_get_or_create_token(dut_id)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            let card_url = core.a2a_endpoint_url(dut);
            let config_json = a2a_client_config(&card_url, &token);
            Ok(json!({
                "dutId": dut_id,
                "url": card_url,
                "configJson": config_json,
            }))
        }
        Method::LeaseStatus => {
            let dut_id = req_str(&params, "dutId")?;
            let dto = lease_view_to_dto(core.lease_status(dut_id));
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::LeaseSetManualControl => {
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| IpcError::invalid_params("missing boolean 'enabled'"))?;
            core.lease_set_manual_control(enabled)
                .map_err(|msg| IpcError::new(ErrorCode::Busy, msg))?;
            Ok(json!({ "ok": true, "enabled": enabled }))
        }
        Method::LeaseForceTakeover => {
            let dut_id = req_str(&params, "dutId")?;
            let view = core
                .lease_force_takeover(dut_id)
                .map_err(|msg| IpcError::new(ErrorCode::Busy, msg))?;
            let dto = lease_view_to_dto(view);
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::LeaseReleaseGui => {
            let dut_id = req_str(&params, "dutId")?;
            core.leases()
                .release_for_holder(dut_id, &duthub_core::LeaseHolder::Gui);
            Ok(json!({ "ok": true }))
        }
        Method::MediaUrls => {
            let dut_id = req_str(&params, "dutId")?;
            let urls = core.mcp_state().media_streams(dut_id);
            Ok(json!({ "dutId": dut_id, "urls": urls }))
        }
        Method::MediaListDevices => {
            let core = core.clone();
            let (video_choices, audio_devices, raw_output) =
                tokio::task::spawn_blocking(move || core.media_list_devices())
                    .await
                    .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                    .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            let dto = MediaDeviceChoicesDto {
                video_choices,
                audio_devices,
                raw_output,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::MediaVideoModes => {
            let endpoint = req_str(&params, "endpoint")?.to_owned();
            let core = core.clone();
            let modes = tokio::task::spawn_blocking(move || core.media_video_modes(&endpoint))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            let dto = VideoModesDto {
                sizes: modes.sizes,
                rates: modes.rates,
                preferred_size: modes.preferred_size,
                preferred_rate: modes.preferred_rate,
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::MediaStart => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let url = tokio::task::spawn_blocking(move || {
                core.media_start(client_id, &dut_id, source.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true, "url": url }))
        }
        Method::MediaStop => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let core = core.clone();
            tokio::task::spawn_blocking(move || {
                core.media_stop(client_id, &dut_id, source.as_deref(), force)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::MediaStatus => {
            let streams: Vec<MediaStreamStatusDto> = core
                .media_status()
                .into_iter()
                .map(|s| MediaStreamStatusDto {
                    dut_id: s.dut_id,
                    source: s.source,
                    url: s.url,
                    ready: s.ready,
                    ended: s.ended,
                    recording: s.recording,
                    status: s.status,
                })
                .collect();
            Ok(json!({ "streams": streams }))
        }
        Method::MediaFrame => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let after_seq = params.get("afterSeq").and_then(Value::as_u64).unwrap_or(0);
            let core = core.clone();
            let maybe = tokio::task::spawn_blocking(move || {
                core.media_frame_b64(client_id, &dut_id, source.as_deref(), after_seq)
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            let dto = match maybe {
                Some((seq, width, height, jpeg_base64)) => MediaFrameDto {
                    changed: true,
                    seq,
                    width,
                    height,
                    jpeg_base64,
                },
                None => MediaFrameDto {
                    changed: false,
                    seq: after_seq,
                    width: 0,
                    height: 0,
                    jpeg_base64: String::new(),
                },
            };
            serde_json::to_value(dto).map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))
        }
        Method::MediaScreenshot => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let path = tokio::task::spawn_blocking(move || {
                core.media_screenshot(&dut_id, source.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "path": path }))
        }
        Method::MediaRecordStart => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let path = tokio::task::spawn_blocking(move || {
                core.media_record_start(&dut_id, source.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "path": path }))
        }
        Method::MediaRecordStop => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            tokio::task::spawn_blocking(move || core.media_record_stop(&dut_id, source.as_deref()))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::MediaPreviewExternal => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let core = core.clone();
            let url = tokio::task::spawn_blocking(move || {
                core.media_preview_external(&dut_id, source.as_deref())
            })
            .await
            .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "url": url }))
        }
        Method::AdbListDevices => {
            let core = core.clone();
            let devices = tokio::task::spawn_blocking(move || core.mcp_state().adb_list())
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
            Ok(json!({ "devices": devices }))
        }
        Method::UsbListDevices => {
            let core = core.clone();
            let entries = tokio::task::spawn_blocking(move || core.list_usb_devices())
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?;
            let devices: Vec<UsbDeviceDto> = entries
                .into_iter()
                .map(|d| UsbDeviceDto {
                    protocol: d.protocol,
                    serial: d.serial,
                    state: d.state,
                    model: d.model,
                })
                .collect();
            Ok(json!({ "devices": devices }))
        }
        Method::AdbScreencap => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let core = core.clone();
            let png_base64 = tokio::task::spawn_blocking(move || core.adb_screencap_b64(&dut_id))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "pngBase64": png_base64 }))
        }
        Method::UsbShellOpen => {
            let dut_id = req_str(&params, "dutId")?.to_owned();
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(24);
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(80);
            let core = core.clone();
            tokio::task::spawn_blocking(move || core.open_usb_shell(&dut_id, rows, cols))
                .await
                .map_err(|e| IpcError::new(ErrorCode::Internal, e.to_string()))?
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::UsbShellClose => {
            let dut_id = req_str(&params, "dutId")?;
            let closed = core.close_usb_shell(dut_id);
            Ok(json!({ "closed": closed }))
        }
        Method::UsbShellWrite => {
            let dut_id = req_str(&params, "dutId")?;
            let bytes: Vec<u8> = if let Some(arr) = params.get("bytes").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(|v| v.as_u64().and_then(|b| u8::try_from(b).ok()))
                    .collect()
            } else if let Some(text) = params.get("text").and_then(Value::as_str) {
                text.as_bytes().to_vec()
            } else {
                return Err(IpcError::invalid_params("expected 'bytes' or 'text'"));
            };
            core.write_usb_shell(dut_id, bytes)
                .map_err(|msg| IpcError::new(ErrorCode::Denied, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::UsbShellResize => {
            let dut_id = req_str(&params, "dutId")?;
            let rows = params
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(24);
            let cols = params
                .get("cols")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(80);
            core.resize_usb_shell(dut_id, rows, cols)
                .map_err(|msg| IpcError::new(ErrorCode::Io, msg))?;
            Ok(json!({ "ok": true }))
        }
        Method::UsbShellScreen => {
            let dut_id = req_str(&params, "dutId")?;
            match core.screen_usb_shell(dut_id) {
                Some((screen, stopped)) => {
                    Ok(json!({ "dutId": dut_id, "screen": screen, "stopped": stopped }))
                }
                None => Ok(json!({ "dutId": dut_id, "screen": null })),
            }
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
        Method::ToolsCancel => {
            let tool_id = req_str(&params, "toolId")?;
            let cancelled = core.cancel_tool_install(tool_id);
            Ok(json!({ "cancelled": cancelled, "toolId": tool_id }))
        }
        Method::AlertPending => {
            let items = lock_unpoisoned(core.alerts()).pending_items();
            Ok(json!({ "items": items }))
        }
        Method::AlertAck => {
            let id = params.get("id").and_then(Value::as_u64);
            let dut_id = params.get("dutId").and_then(Value::as_str);
            let source = params
                .get("source")
                .and_then(Value::as_str)
                .and_then(AlertSource::from_key);
            let ack_all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
            let mut center = lock_unpoisoned(core.alerts());
            if let Some(id) = id {
                let _ = center.acknowledge_id(id);
            } else if let (Some(dut), Some(src)) = (dut_id, source) {
                let _ = center.drop_source_for(dut, src);
            } else if ack_all {
                center.acknowledge_pending();
            } else {
                return Err(IpcError::invalid_params(
                    "expected 'id', ('dutId' + 'source'), or 'all: true'",
                ));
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
            let suppress = matches!(method, Method::AlertSuppress);
            core.suppress_alert_source(source, suppress)
                .map_err(map_config_err)?;
            Ok(json!({ "ok": true }))
        }
        Method::DutTakeoverDir => {
            let dut_id = req_str(&params, "dutId")?;
            match core.takeover_dut_directory(dut_id) {
                Ok(Some(previous)) => Ok(json!({
                    "dutId": dut_id,
                    "directory": previous.directory,
                    "previousOwner": previous.owner,
                })),
                Ok(None) => Ok(json!({ "dutId": dut_id })),
                Err(TakeoverDirError::DutNotFound(_)) => {
                    Err(IpcError::invalid_params(format!("unknown DUT: {dut_id}")))
                }
                Err(TakeoverDirError::Directory(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    Err(IpcError::not_found(error.to_string()))
                }
                Err(TakeoverDirError::Directory(error)) => {
                    Err(IpcError::new(ErrorCode::Conflict, error.to_string()))
                }
            }
        }
        _ => Err(IpcError::new(
            ErrorCode::Unsupported,
            format!("method {method:?} is not supported by this daemon version"),
        )),
    }
}

fn heartbeat_view_to_dto(
    dut_id: &str,
    view: duthub_headless::ops::HeartbeatView,
) -> HeartbeatStatusDto {
    let paused_remaining_secs = view.config.paused_until_unix_ms.and_then(|until| {
        let now = duthub_core::util::unix_ms();
        (until > now).then(|| (until - now) / 1000)
    });
    let status = if !view.config.enabled {
        "disabled"
    } else if paused_remaining_secs.is_some() || view.state.paused_by_lease {
        "paused"
    } else if view.state.last_ok == Some(true) {
        "ok"
    } else if view.state.loss_count > 0 {
        "lost"
    } else {
        "idle"
    };
    let detail = if view.state.last_response.is_empty() {
        None
    } else {
        Some(view.state.last_response)
    };
    HeartbeatStatusDto {
        dut_id: dut_id.to_owned(),
        enabled: view.config.enabled,
        status: status.to_owned(),
        detail,
        consecutive_failures: view.state.loss_count,
        paused_remaining_secs,
    }
}

fn process_result_to_dto(res: duthub_core::backend::ProcessResult) -> ProcessResultDto {
    ProcessResultDto {
        exit_code: res.exit_code,
        stdout: res.stdout,
        stderr: res.stderr,
        elapsed_ms: res.elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_core::keys::MemorySecretStore;
    use duthub_headless::DaemonOptions;
    use duthub_proto::ErrorCode;
    use serde_json::json;

    #[test]
    fn parse_session_write_bytes_rejects_out_of_range_and_non_integer_items() {
        let valid = json!([0, 13, 255]);
        assert_eq!(
            parse_session_write_bytes(valid.as_array().unwrap()).unwrap(),
            vec![0, 13, 255]
        );

        for bad in [json!([256]), json!([-1]), json!(["a"]), json!([1, null])] {
            let err = parse_session_write_bytes(bad.as_array().unwrap())
                .expect_err("invalid byte array element must be rejected");
            assert_eq!(err.code, ErrorCode::InvalidParams);
        }
    }

    fn test_server_context(root: &std::path::Path) -> Arc<ServerContext> {
        let config_dir = root.join(".duthub");
        let work_dir = config_dir.join("data");
        let core = DaemonCore::start(DaemonOptions {
            config_dir,
            work_dir,
            artifact_root: root.to_path_buf(),
            secrets: Arc::new(MemorySecretStore::default()),
            hid_backend: None,
            control_backend: None,
            network_provider: None,
            start_protocol_servers: false,
            start_device_watchers: false,
            demo_delay_ms: 10,
        })
        .expect("start core");
        let (shutdown_tx, _rx) = watch::channel(false);
        Arc::new(ServerContext::new(
            core,
            "test-token".to_owned(),
            shutdown_tx,
        ))
    }

    #[test]
    fn mcp_export_config_supports_default_and_specific_credential_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_server_context(tmp.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");

        // Default export without parameters returns the auto-provisioned global token.
        let default_val = rt
            .block_on(dispatch_request(
                &ctx,
                1,
                Method::McpExportConfig,
                json!({}),
            ))
            .expect("default export");
        let default_dto: ExportedClientConfigDto =
            serde_json::from_value(default_val).expect("parse default dto");
        assert_eq!(default_dto.server_name, "duthub");
        assert!(default_dto.token.starts_with("dth-"));
        assert!(default_dto.config_json.contains(&default_dto.token));

        // Create a custom domain and export its scoped config.
        let (_, dom) = ctx
            .core
            .upsert_domain(
                DutDomain {
                    id: String::new(),
                    name: "LabCustom".to_owned(),
                    parent_id: None,
                    description: String::new(),
                    allowed_actions: None,
                },
                None,
            )
            .expect("create domain");
        let dom_val = rt
            .block_on(dispatch_request(
                &ctx,
                1,
                Method::McpExportConfig,
                json!({ "domainId": dom.id }),
            ))
            .expect("domain export");
        let dom_dto: ExportedClientConfigDto =
            serde_json::from_value(dom_val).expect("parse domain dto");
        assert!(dom_dto.token.starts_with("dth-"));
        assert!(dom_dto.config_json.contains(&dom_dto.token));

        // Unknown credentialId returns NOT_FOUND.
        let err = rt
            .block_on(dispatch_request(
                &ctx,
                1,
                Method::McpExportConfig,
                json!({ "credentialId": "cred-missing" }),
            ))
            .expect_err("missing credential must fail");
        assert_eq!(err.code, ErrorCode::NotFound);

        drop(rt);
        ctx.core.shutdown();
    }

    #[test]
    fn mcp_stdio_attach_upgrades_stream_without_event_interleaving() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_server_context(tmp.path());
        let dut_a: DutConfig = serde_json::from_str(
            r#"{"id":"dut-a","name":"Alpha","serial":{"host":"local","port":"COM1"}}"#,
        )
        .expect("dut-a");
        let dut_b: DutConfig = serde_json::from_str(
            r#"{"id":"dut-b","name":"Beta","serial":{"host":"local","port":"COM2"}}"#,
        )
        .expect("dut-b");
        ctx.core
            .config()
            .update_duts_with_revision(None, |duts| {
                duts.duts.push(dut_a);
                duts.duts.push(dut_b);
                Ok(())
            })
            .expect("seed duts");
        ctx.core.refresh_mcp_snapshot();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let server_ctx = ctx.clone();
            let server_task = tokio::spawn(serve_connection(server_ctx, server_io));

            let mut framed = FrameStream::new(client_io);
            framed
                .write_client_frame(&ClientFrame::Hello {
                    v: IPC_PROTO_VERSION,
                    client: "test-mcp-stdio".into(),
                    token: "test-token".into(),
                    locale: "en-US".into(),
                    features: vec!["mcp_stdio_v1".into()],
                })
                .await
                .expect("write hello");
            match framed
                .read_server_frame()
                .await
                .expect("read hello")
                .expect("hello frame")
            {
                ServerFrame::Hello { features, .. } => {
                    assert!(features.iter().any(|f| f == "mcp_stdio_v1"));
                }
                other => panic!("unexpected hello reply: {other:?}"),
            }

            framed
                .write_client_frame(&ClientFrame::Request {
                    v: IPC_PROTO_VERSION,
                    id: 1,
                    method: Method::McpStdioAttach,
                    params: json!({ "dutId": "dut-a" }),
                })
                .await
                .expect("write attach");
            match framed
                .read_server_frame()
                .await
                .expect("read attach")
                .expect("attach frame")
            {
                ServerFrame::Response { ok: true, .. } => {}
                other => panic!("unexpected attach reply: {other:?}"),
            }

            // Trigger a config update event to verify no IPC event frame contaminates the upgraded stream.
            let _ = ctx
                .core
                .config()
                .update_duts_with_revision(None, |_| Ok(()));

            let (mut reader, mut writer) = framed.into_parts();
            let init = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1.0" }
                }
            });
            writer
                .write_all(format!("{init}\n").as_bytes())
                .await
                .expect("write init");
            writer.flush().await.expect("flush init");
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read init reply");
            assert!(line.contains("\"result\""), "unexpected init line: {line}");

            let inited = json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            });
            writer
                .write_all(format!("{inited}\n").as_bytes())
                .await
                .expect("write initialized");
            let list_call = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "dut_list", "arguments": {} }
            });
            writer
                .write_all(format!("{list_call}\n").as_bytes())
                .await
                .expect("write dut_list");
            writer.flush().await.expect("flush dut_list");

            line.clear();
            reader
                .read_line(&mut line)
                .await
                .expect("read dut_list reply");
            assert!(line.contains("dut-a"), "must include dut-a: {line}");
            assert!(!line.contains("dut-b"), "must isolate dut-b: {line}");

            drop(writer);
            drop(reader);
            let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;

            // Verify McpExportConfig supports transport="stdio" and explicit host="127.0.0.1".
            let stdio_val = dispatch_request(
                &ctx,
                2,
                Method::McpExportConfig,
                json!({ "dutId": "dut-a", "transport": "stdio" }),
            )
            .await
            .expect("stdio export");
            let stdio_dto: ExportedClientConfigDto =
                serde_json::from_value(stdio_val).expect("parse stdio dto");
            assert_eq!(stdio_dto.token, "");
            assert!(stdio_dto.config_json.contains("\"stdio\""));
            assert!(stdio_dto.config_json.contains("mcp-stdio"));

            let loop_val = dispatch_request(
                &ctx,
                2,
                Method::McpExportConfig,
                json!({ "dutId": "dut-a", "host": "127.0.0.1" }),
            )
            .await
            .expect("loopback export");
            let loop_dto: ExportedClientConfigDto =
                serde_json::from_value(loop_val).expect("parse loop dto");
            assert!(loop_dto.url.starts_with("http://127.0.0.1:"));
            assert_ne!(loop_dto.token, "");
        });

        drop(rt);
        ctx.core.shutdown();
    }
}
