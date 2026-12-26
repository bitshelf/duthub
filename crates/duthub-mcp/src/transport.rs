//! MCP transports for stdio and Streamable HTTP.
//!
//! HTTP binds to loopback by default.
//! Explicit LAN mode binds all IPv4 interfaces and requires Bearer authentication.
//! HTTP requests are denied when authentication is disabled.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::response::IntoResponse;

use rmcp::model::{
    ClientJsonRpcMessage, ClientNotification, ClientRequest, ServerJsonRpcMessage, ServerResult,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::transport::{Transport, async_rw::AsyncRwTransport};
use rmcp::{serve_server, transport::io::stdio};

use duthub_core::agent_access::EndpointScope;
use duthub_core::net::{
    HostNetworkInterface, NetworkInterfaceProvider, classify_ipv4_interface, is_usable_host_ipv4,
    normalize_and_sort_interfaces, preferred_lan_ipv4,
};

use crate::auth_http::AccessContext;
use crate::notify::UserNotifier;
use crate::server::{McpServerCore, plan_mode_error, plan_tool_allowed};
use crate::state::McpState;

/// Serve stdio until the client disconnects.
/// The local stdio subprocess uses the administrator context.
pub async fn serve_stdio(
    state: Arc<dyn McpState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let server = McpServerCore::new(state, None);
    let service = serve_server(server, stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Serve a pre-configured [`McpServerCore`] over arbitrary async read/write streams.
///
/// Used by `duthubd` when upgrading an authenticated local IPC connection into a
/// scoped direct-IPC `mcp-stdio` session.
pub async fn serve_stdio_on_io<R, W>(
    server: McpServerCore,
    reader: R,
    writer: W,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = serve_server(server, AsyncRwTransport::new_server(reader, writer)).await?;
    service.waiting().await?;
    Ok(())
}

/// Forward read-only Duthub tools through the authenticated HTTP transport.
pub async fn bridge_stdio(endpoint: &str, token: String) -> Result<(), &'static str> {
    let uri: http::Uri = endpoint.parse().map_err(|_| "Invalid MCP endpoint")?;
    let authority = uri
        .authority()
        .filter(|authority| !authority.as_str().contains('@'))
        .ok_or("Invalid MCP endpoint")?;
    let host = authority.host();
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    if uri.scheme_str() != Some("https") && !(uri.scheme_str() == Some("http") && loopback) {
        return Err("MCP bridge requires HTTPS or a loopback HTTP endpoint");
    }
    if uri.query().is_some() || token.is_empty() || token.contains(char::is_whitespace) {
        return Err("Use a separate bearer token and an MCP endpoint without a query");
    }
    let config = StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token);
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| "Could not initialize the MCP HTTP client")?;
    let mut upstream = StreamableHttpClientTransport::with_client(client, config);
    let (read, write) = rmcp::transport::io::stdio_pipes();
    let mut local = AsyncRwTransport::new_server(read, write);
    loop {
        tokio::select! {
            request = local.receive() => match request {
                Some(request) => {
                    if let ClientJsonRpcMessage::Notification(message) = &request
                        && !matches!(message.notification, ClientNotification::InitializedNotification(_) | ClientNotification::CancelledNotification(_))
                    {
                        continue;
                    }
                    if let ClientJsonRpcMessage::Request(message) = &request
                        && !bridge_request_allowed(&message.request)
                    {
                        local.send(ServerJsonRpcMessage::error(plan_mode_error(), Some(message.id.clone())))
                            .await.map_err(|_| "MCP stdio output failed")?;
                        continue;
                    }
                    upstream.send(request).await.map_err(|_| "MCP upstream rejected the request")?;
                }
                None => return upstream.close().await.map_err(|_| "MCP upstream could not close"),
            },
            response = upstream.receive() => match response {
                Some(mut response) => {
                    if let ServerJsonRpcMessage::Request(message) = &response {
                        upstream.send(ClientJsonRpcMessage::error(plan_mode_error(), Some(message.id.clone())))
                            .await.map_err(|_| "MCP upstream rejected the response")?;
                        continue;
                    }
                    if let ServerJsonRpcMessage::Response(message) = &mut response
                        && let ServerResult::ListToolsResult(tools) = &mut message.result
                    {
                        tools.tools.retain(|tool| plan_tool_allowed(&tool.name));
                    }
                    local.send(response).await.map_err(|_| "MCP stdio output failed")?;
                }
                None => return Err("MCP upstream closed"),
            },
        }
    }
}

fn bridge_request_allowed(request: &ClientRequest) -> bool {
    match request {
        ClientRequest::InitializeRequest(_)
        | ClientRequest::PingRequest(_)
        | ClientRequest::DiscoverRequest(_)
        | ClientRequest::ListToolsRequest(_)
        | ClientRequest::ListResourcesRequest(_)
        | ClientRequest::ListResourceTemplatesRequest(_)
        | ClientRequest::ReadResourceRequest(_)
        | ClientRequest::ListPromptsRequest(_)
        | ClientRequest::GetPromptRequest(_) => true,
        ClientRequest::CallToolRequest(call) => plan_tool_allowed(&call.params.name),
        _ => false,
    }
}

/// Maximum accepted `/mcp` request-body size (1 MiB).
pub const MAX_MCP_REQUEST_BYTES: usize = 1024 * 1024;

/// Reject oversized `/mcp` bodies before authentication or tool dispatch.
async fn limit_mcp_request_body(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    match axum::body::to_bytes(body, MAX_MCP_REQUEST_BYTES).await {
        Ok(bytes) => {
            parts.headers.remove(axum::http::header::TRANSFER_ENCODING);
            if let Ok(length) = axum::http::HeaderValue::from_str(&bytes.len().to_string()) {
                parts
                    .headers
                    .insert(axum::http::header::CONTENT_LENGTH, length);
            }
            let reply = crate::server::workflows::UploadReply::for_headers(&parts.headers);
            parts.extensions.insert(reply.clone());
            let response = next
                .run(axum::http::Request::from_parts(parts, Body::from(bytes)))
                .await;
            reply.finish(response).await
        }
        Err(_) => (
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            [("content-type", "application/json")],
            "{\"error\":\"payload_too_large\"}",
        )
            .into_response(),
    }
}

/// Construct the Streamable HTTP router for the built-in `root` domain listener.
pub fn http_router(state: Arc<dyn McpState>, access: Option<Arc<AccessContext>>) -> axum::Router {
    http_router_for_scope(state, access, None, EndpointScope::root_domain(), None)
}

/// Construct a Streamable HTTP router bound to an explicit [`EndpointScope`].
pub fn http_router_for_scope(
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    listener_scope: EndpointScope,
    notifier: Option<Arc<dyn UserNotifier>>,
) -> axum::Router {
    http_router_for_listener(
        state,
        access,
        listener_id,
        None,
        None,
        listener_scope,
        notifier,
        None,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "listener router construction threads scope, endpoint, notifier, and live network provider together"
)]
fn http_router_for_listener(
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    bind_addr: Option<SocketAddr>,
    endpoint: Option<SocketAddr>,
    listener_scope: EndpointScope,
    notifier: Option<Arc<dyn UserNotifier>>,
    network_provider: Option<Arc<dyn NetworkInterfaceProvider>>,
) -> axum::Router {
    let configured_hosts = access
        .as_ref()
        .map_or_default(|ctx| ctx.auth.settings().allowed_hosts);
    let allowlist = DynamicHostAllowlist::for_listener(
        bind_addr,
        endpoint,
        &configured_hosts,
        network_provider,
    );
    let core = McpServerCore::new(state.clone(), access.clone())
        .with_listener_endpoint(endpoint)
        .with_listener_scope(listener_scope.clone())
        .with_user_notifier(notifier)
        .with_max_binary_resource_bytes(access.as_ref().map_or(
            duthub_core::agent_access::DEFAULT_MAX_BINARY_RESOURCE_BYTES,
            |ctx| ctx.auth.settings().max_binary_resource_bytes,
        ));
    let workflows = core.workflows.clone();
    let server_config = if allowlist.is_wildcard() {
        // Wildcard listeners enforce Host dynamically via middleware so newly
        // connected overlay/LAN adapters work without restarting listeners.
        StreamableHttpServerConfig::default()
            .disable_allowed_hosts()
            .enforce_origin_validation()
            .with_json_response(true)
    } else {
        StreamableHttpServerConfig::default()
            .with_allowed_hosts(allowlist.static_hosts_vec())
            .enforce_origin_validation()
            .with_json_response(true)
    };
    let service = StreamableHttpService::new(
        move || Ok(core.clone()),
        Arc::new(http_session_manager()),
        server_config,
    );
    let mut mcp_router = match access.clone() {
        Some(ctx) => axum::Router::new().route_service(
            "/mcp",
            crate::auth_http::AuthSvc::new((*ctx).clone(), service)
                .on_listener(listener_id.clone()),
        ),
        None => axum::Router::new().route(
            "/mcp",
            axum::routing::any(|| async { crate::auth_http::unauthorized_response() }),
        ),
    }
    .layer(axum::middleware::from_fn(limit_mcp_request_body));
    if allowlist.is_wildcard() {
        let host_guard = allowlist.clone();
        mcp_router = mcp_router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let guard = host_guard.clone();
                async move { enforce_dynamic_host_and_origin(guard, request, next).await }
            },
        ));
    }
    let transfer_state = crate::http_transfer::HttpTransferState::new(
        state,
        access,
        listener_id,
        listener_scope,
        allowlist,
    );
    crate::http_transfer::mount_transfer_routes(mcp_router, transfer_state, workflows)
}

/// Retention window for SSE events a client can replay after reconnecting
/// with `Last-Event-ID` (SEP-1699). Covers a client that abandons a POST
/// stream mid-response and resumes well after its own request timeout.
const SSE_EVENT_RETENTION: Duration = Duration::from_secs(600);

/// Total retained SSE event bytes per HTTP listener (16 MiB), sized so dozens
/// of large (~100 KiB) IO-tool responses stay replayable simultaneously.
const SSE_EVENT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Build the Streamable HTTP session manager for one listener.
///
/// Every listener gets its own bounded SSE event store so a client whose POST
/// connection dropped mid-response can recover the generated response via
/// `Last-Event-ID` resume instead of hanging until its own timeout.
pub(crate) fn http_session_manager() -> LocalSessionManager {
    LocalSessionManager::default().with_event_store(Arc::new(
        crate::sse_event_store::BoundedSseEventStore::new(SSE_EVENT_RETENTION, SSE_EVENT_MAX_BYTES),
    ))
}

/// Own a live HTTP listener.
/// Signal shutdown before joining the thread to release the port.
pub struct ListenerHandle {
    /// Address shown to clients. Wildcard binds use the detected LAN address.
    pub endpoint: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for ListenerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenerHandle")
            .field("endpoint", &self.endpoint)
            .field("active", &self.shutdown.is_some())
            .finish_non_exhaustive()
    }
}

impl ListenerHandle {
    /// Signal shutdown and wait for the service thread to exit.
    /// False means the deadline elapsed after signaling the thread.
    #[must_use]
    pub fn shutdown_and_join_with_timeout(mut self, timeout: Duration) -> bool {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        let Some(join) = self.join.take() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !join.is_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        join.join().is_ok()
    }
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        // Signal shutdown even when the owner drops the handle without joining.
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
    }
}

/// Start an HTTP service on a bound socket whose bind policy has been checked.
///
/// User-configured listeners may expose the user notification tool.
/// Desktop-initiated Agent sessions omit the notifier.
pub fn spawn_http_listener_on(
    listener: std::net::TcpListener,
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    listener_scope: EndpointScope,
    notifier: Option<Arc<dyn UserNotifier>>,
) -> Result<ListenerHandle, String> {
    spawn_http_listener_on_with_network(
        listener,
        state,
        access,
        listener_id,
        listener_scope,
        notifier,
        None,
    )
}

/// Start an HTTP service on a bound socket using an injected live host network
/// interface provider for dynamic `Host` validation and advertised endpoint lookup.
pub fn spawn_http_listener_on_with_network(
    listener: std::net::TcpListener,
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    listener_scope: EndpointScope,
    notifier: Option<Arc<dyn UserNotifier>>,
    network_provider: Option<Arc<dyn NetworkInterfaceProvider>>,
) -> Result<ListenerHandle, String> {
    let addr = listener
        .local_addr()
        .map_err(|e| format!("failed to get listener address: {e}"))?;
    let auth_enabled = access
        .as_ref()
        .is_some_and(|ctx| ctx.auth.settings().enabled);
    assert_bind_allowed(&addr, auth_enabled)?;
    let advertised = if addr.ip().is_unspecified() {
        let preferred = network_provider
            .as_ref()
            .and_then(|provider| preferred_lan_ipv4(&provider.list_interfaces()))
            .or_else(detect_lan_ipv4)
            .unwrap_or(Ipv4Addr::LOCALHOST);
        SocketAddr::new(IpAddr::V4(preferred), addr.port())
    } else {
        addr
    };
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set the listener non-blocking: {e}"))?;
    let rt = build_http_runtime()?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let join = std::thread::Builder::new()
        .name(format!("duthub-mcp-http-{}", addr.port()))
        .spawn(move || {
            let result = rt.block_on(serve_listener(
                listener,
                state,
                access,
                listener_id,
                listener_scope,
                notifier,
                advertised,
                network_provider,
                async move {
                    let _ = shutdown_rx.await;
                },
            ));
            if let Err(error) = result {
                eprintln!("[mcp] HTTP listener stopped: {error}");
            }
            rt.shutdown_timeout(Duration::from_millis(250));
        })
        .map_err(|e| format!("failed to spawn the MCP HTTP thread: {e}"))?;
    Ok(ListenerHandle {
        endpoint: advertised,
        shutdown: Some(shutdown_tx),
        join: Some(join),
    })
}

/// Bind an ephemeral loopback port and start an HTTP service.
pub fn spawn_http_listener_loopback(
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    listener_scope: EndpointScope,
) -> Result<ListenerHandle, String> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|e| format!("failed to bind the loopback port: {e}"))?;
    spawn_http_listener_on(listener, state, access, listener_id, listener_scope, None)
}

fn build_http_runtime() -> Result<tokio::runtime::Runtime, String> {
    // SSE streaming plus per-request handler tasks share one runtime per
    // listener; scale workers with the CPU instead of a fixed small pool so
    // concurrent bursts cannot starve response delivery.
    const MIN_HTTP_WORKER_THREADS: usize = 4;
    const MAX_HTTP_WORKER_THREADS: usize = 8;
    let workers = std::thread::available_parallelism()
        .map_or(MIN_HTTP_WORKER_THREADS, std::num::NonZero::get)
        .clamp(MIN_HTTP_WORKER_THREADS, MAX_HTTP_WORKER_THREADS);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start the MCP runtime: {e}"))
}

/// Tune TCP socket buffers and disable Nagle's algorithm for high-throughput
/// LAN image uploads (`curl -T` and `ztus` `h2c`) without failing on OS caps.
fn tune_tcp_stream(stream: &tokio::net::TcpStream) {
    const SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;
    let _ = stream.set_nodelay(true);
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(SOCKET_BUF_BYTES);
}

/// Share routing, authentication, and logging between the blocking and managed server entry points.
#[expect(
    clippy::too_many_arguments,
    reason = "one wiring call: server identity, transport options, endpoint and shutdown signal"
)]
async fn serve_listener(
    listener: std::net::TcpListener,
    state: Arc<dyn McpState>,
    access: Option<Arc<AccessContext>>,
    listener_id: Option<Arc<str>>,
    listener_scope: EndpointScope,
    notifier: Option<Arc<dyn UserNotifier>>,
    advertised: SocketAddr,
    network_provider: Option<Arc<dyn NetworkInterfaceProvider>>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
    use tower::ServiceExt as _;

    const HTTP1_MAX_BUF_BYTES: usize = 1024 * 1024;
    const HTTP2_STREAM_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
    const HTTP2_CONN_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
    const HTTP2_MAX_FRAME_BYTES: u32 = 1024 * 1024;

    let bind_addr = listener.local_addr().ok();
    let router = http_router_for_listener(
        state,
        access,
        listener_id,
        bind_addr,
        Some(advertised),
        listener_scope,
        notifier,
        network_provider,
    );
    let listener = tokio::net::TcpListener::from_std(listener)
        .map_err(|e| format!("failed to migrate the listener: {e}"))?;
    eprintln!(
        "[mcp] HTTP serving on {} (advertised {advertised})",
        listener.local_addr().map_or_default(|a| a.to_string())
    );

    let (close_tx, close_rx) = tokio::sync::watch::channel(false);
    let mut conns = tokio::task::JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                let _ = close_tx.send(true);
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("[mcp] accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                tune_tcp_stream(&stream);
                let io = TokioIo::new(stream);
                let svc_router = router.clone();
                let mut conn_close = close_rx.clone();
                conns.spawn(async move {
                    let mut builder = AutoConnBuilder::new(TokioExecutor::new());
                    builder.http1().max_buf_size(HTTP1_MAX_BUF_BYTES);
                    builder
                        .http2()
                        .initial_stream_window_size(HTTP2_STREAM_WINDOW_BYTES)
                        .initial_connection_window_size(HTTP2_CONN_WINDOW_BYTES)
                        .adaptive_window(true)
                        .max_frame_size(HTTP2_MAX_FRAME_BYTES);
                    let service = service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                        let router = svc_router.clone();
                        req.extensions_mut().insert(axum::extract::ConnectInfo(peer_addr));
                        async move {
                            let req = req.map(Body::new);
                            router.oneshot(req).await
                        }
                    });
                    let conn = builder.serve_connection_with_upgrades(io, service);
                    let mut conn = std::pin::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = conn_close.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(Duration::from_millis(300), conn).await;
                        }
                    }
                });
                // Reap finished connections eagerly so idle memory stays flat.
                while conns.try_join_next().is_some() {}
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

/// Allow loopback binds and require Bearer authentication for other addresses.
/// A wildcard bind requires the host to explicitly enable LAN access.
pub fn assert_bind_allowed(addr: &SocketAddr, auth_enabled: bool) -> Result<(), String> {
    if addr.ip().is_loopback() || auth_enabled {
        return Ok(());
    }
    Err(format!(
        "MCP HTTP listener {addr} requires Agent access authentication (Bearer); \
         unauthenticated endpoints may only bind loopback"
    ))
}

/// Replace an IPv4 wildcard with the detected LAN address for client display.
/// Fall back to loopback when detection fails. Preserve concrete addresses.
#[must_use]
pub fn advertised_endpoint(addr: SocketAddr) -> SocketAddr {
    if !addr.ip().is_unspecified() {
        return addr;
    }
    SocketAddr::new(
        IpAddr::V4(detect_lan_ipv4().unwrap_or(Ipv4Addr::LOCALHOST)),
        addr.port(),
    )
}

/// Reject RFC 2544 benchmarking addresses (`198.18.0.0/15`) commonly used by
/// local TUN proxies (e.g. Clash/Mihomo), which are unreachable from LAN peers.
fn is_virtual_tun_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b & 0xfe) == 18
}

fn is_usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() && !is_virtual_tun_ipv4(ip)
}

fn is_usable_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_usable_lan_ipv4(v4),
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_unicast_link_local()
                && !v6.is_multicast()
        }
    }
}

fn probe_route_ipv4(target: Ipv4Addr) -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((target, 80)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_usable_lan_ipv4(ip) => Some(ip),
        _ => None,
    }
}

const LAN_PROBE_TARGETS: [Ipv4Addr; 6] = [
    Ipv4Addr::new(192, 168, 1, 1),
    Ipv4Addr::new(192, 168, 0, 1),
    Ipv4Addr::new(8, 8, 8, 8),
    Ipv4Addr::new(10, 0, 0, 1),
    Ipv4Addr::new(172, 16, 0, 1),
    Ipv4Addr::new(100, 64, 0, 1),
];

/// Pick the best reachable LAN IPv4 address from route-probe candidates.
///
/// Typical office/home LANs on Windows sit in `192.168.0.0/16` while VPNs or
/// virtual adapters (`10.x`, `172.16-31.x`, `100.64.0.0/10`) often own the default
/// internet route to `8.8.8.8`, so `192.168.0.0/16` is preferred first.
#[must_use]
fn select_preferred_lan_ipv4(candidates: &[Ipv4Addr]) -> Option<Ipv4Addr> {
    candidates
        .iter()
        .copied()
        .find(|ip| is_usable_lan_ipv4(*ip) && ip.octets()[0] == 192 && ip.octets()[1] == 168)
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|ip| is_usable_lan_ipv4(*ip) && ip.is_private())
        })
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|ip| is_usable_lan_ipv4(*ip))
        })
}

/// Detect the host's primary reachable LAN IPv4 address via routing-table lookup
/// (UDP connect sends no packets; result is cached per process). Probes
/// `192.168.x` LAN gateways alongside `8.8.8.8` and other RFC 1918 / CGNAT
/// routes so multi-homed Windows hosts select the physical `192.168.x.x` NIC.
fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    static CACHE: OnceLock<Option<Ipv4Addr>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let candidates: Vec<Ipv4Addr> = LAN_PROBE_TARGETS
            .into_iter()
            .filter_map(probe_route_ipv4)
            .collect();
        select_preferred_lan_ipv4(&candidates)
    })
}

/// Sanitize a hostname or `host:port` entry for the `rmcp` Host header allowlist.
fn sanitize_allowed_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || matches!(ch, '/' | '?' | '#' | '@' | '*')
        })
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn push_unique_host(hosts: &mut Vec<String>, candidate: &str) {
    let Some(clean) = sanitize_allowed_host(candidate) else {
        return;
    };
    if !hosts.iter().any(|existing| existing == &clean) {
        hosts.push(clean);
    }
}

fn local_hostname() -> Option<String> {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty()
                && trimmed
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
            {
                return Some(trimmed.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Collect all usable local LAN IP addresses reachable on this host without unsafe code.
fn collect_local_lan_ips(hostname: Option<&str>) -> Vec<IpAddr> {
    let mut ips = Vec::new();
    for target in LAN_PROBE_TARGETS {
        if let Some(ip) = probe_route_ipv4(target) {
            let addr = IpAddr::V4(ip);
            if !ips.contains(&addr) {
                ips.push(addr);
            }
        }
    }
    if let Some(name) = hostname
        && let Ok(resolved) = (name, 0u16).to_socket_addrs()
    {
        for socket_addr in resolved {
            let ip = socket_addr.ip();
            if is_usable_lan_ip(ip) && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    ips
}

/// Fallback interface enumeration using UDP routing-table probes and hostname
/// resolution when no OS-specific [`NetworkInterfaceProvider`] is injected.
#[must_use]
pub fn probe_fallback_interfaces() -> Vec<HostNetworkInterface> {
    let hostname = local_hostname();
    let mut found = Vec::new();
    for addr in collect_local_lan_ips(hostname.as_deref()) {
        if let IpAddr::V4(v4) = addr
            && is_usable_host_ipv4(v4)
        {
            let (kind, provider) = classify_ipv4_interface("", "", v4, false);
            found.push(HostNetworkInterface {
                ip: v4.to_string(),
                name: String::new(),
                description: String::new(),
                kind,
                provider: provider.map(str::to_owned),
            });
        }
    }
    normalize_and_sort_interfaces(found)
}

const HOST_CACHE_TTL: Duration = Duration::from_secs(5);
const HOST_MISS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

fn normalize_authority_host(host: &str) -> String {
    host.trim_matches('[')
        .trim_matches(']')
        .to_ascii_lowercase()
}

fn parse_allowed_host_entry(allowed: &str) -> (String, Option<u16>) {
    let allowed = allowed.trim();
    if let Ok(authority) = http::uri::Authority::try_from(allowed) {
        return (
            normalize_authority_host(authority.host()),
            authority.port_u16(),
        );
    }
    (normalize_authority_host(allowed), None)
}

fn matches_host_entry(entry: &str, req_host: &str, req_port: Option<u16>) -> bool {
    let (entry_host, entry_port) = parse_allowed_host_entry(entry);
    entry_host == req_host && entry_port.is_none_or(|p| req_port == Some(p))
}

type CachedHostIps = Option<(Instant, Vec<String>)>;

/// Dynamic DNS-rebinding `Host` allowlist shared by `/mcp` and HTTP transfer routes.
///
/// Loopback listeners keep a strict static list. Wildcard (`0.0.0.0`) listeners
/// additionally accept any live host IPv4 reported by the injected
/// [`NetworkInterfaceProvider`] (or UDP route-probe fallback), refreshing on cache
/// expiry or miss so newly connected overlay/LAN adapters work without restart.
#[derive(Clone)]
pub(crate) struct DynamicHostAllowlist {
    is_wildcard: bool,
    static_hosts: Arc<[String]>,
    provider: Option<Arc<dyn NetworkInterfaceProvider>>,
    cache: Arc<Mutex<CachedHostIps>>,
}

impl std::fmt::Debug for DynamicHostAllowlist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicHostAllowlist")
            .field("is_wildcard", &self.is_wildcard)
            .field("static_hosts_count", &self.static_hosts.len())
            .field("has_provider", &self.provider.is_some())
            .finish_non_exhaustive()
    }
}

impl DynamicHostAllowlist {
    pub(crate) fn for_listener(
        bind_addr: Option<SocketAddr>,
        advertised: Option<SocketAddr>,
        configured: &[String],
        provider: Option<Arc<dyn NetworkInterfaceProvider>>,
    ) -> Self {
        let is_wildcard = bind_addr.is_some_and(|b| b.ip().is_unspecified());
        let mut hosts = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
        if let Some(bind) = bind_addr
            && !bind.ip().is_loopback()
        {
            if !bind.ip().is_unspecified() {
                push_unique_host(&mut hosts, &bind.ip().to_string());
            }
            if let Some(adv) = advertised
                && !adv.ip().is_unspecified()
            {
                push_unique_host(&mut hosts, &adv.ip().to_string());
            }
            if bind.ip().is_unspecified()
                && let Some(name) = local_hostname()
            {
                push_unique_host(&mut hosts, &name);
            }
        }
        for entry in configured {
            push_unique_host(&mut hosts, entry);
        }
        Self {
            is_wildcard,
            static_hosts: Arc::from(hosts),
            provider,
            cache: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn is_wildcard(&self) -> bool {
        self.is_wildcard
    }

    pub(crate) fn static_hosts_vec(&self) -> Vec<String> {
        self.static_hosts.to_vec()
    }

    fn fetch_live_ips(&self) -> Vec<String> {
        let interfaces = self
            .provider
            .as_ref()
            .map_or_else(probe_fallback_interfaces, |p| p.list_interfaces());
        interfaces
            .into_iter()
            .filter_map(|iface| {
                let ip = iface.ip.trim().parse::<Ipv4Addr>().ok()?;
                is_usable_host_ipv4(ip).then(|| ip.to_string())
            })
            .collect()
    }

    fn matches_live_ip(&self, req_host: &str, req_port: Option<u16>) -> bool {
        let now = Instant::now();
        let needs_refresh = {
            let guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_ref() {
                None => true,
                Some((updated, _)) => now.saturating_duration_since(*updated) >= HOST_CACHE_TTL,
            }
        };
        if needs_refresh {
            let refreshed = self.fetch_live_ips();
            let hit = refreshed
                .iter()
                .any(|ip| matches_host_entry(ip, req_host, req_port));
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some((now, refreshed));
            return hit;
        }
        let (cached_hit, allow_miss_refresh) = {
            let guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.as_ref() {
                Some((updated, ips)) => {
                    let hit = ips
                        .iter()
                        .any(|ip| matches_host_entry(ip, req_host, req_port));
                    let can_refresh =
                        now.saturating_duration_since(*updated) >= HOST_MISS_REFRESH_INTERVAL;
                    (hit, can_refresh)
                }
                None => (false, true),
            }
        };
        if cached_hit {
            return true;
        }
        if allow_miss_refresh {
            let refreshed = self.fetch_live_ips();
            let hit = refreshed
                .iter()
                .any(|ip| matches_host_entry(ip, req_host, req_port));
            let mut guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some((now, refreshed));
            return hit;
        }
        false
    }

    pub(crate) fn validate_host_header(
        &self,
        host_str: &str,
    ) -> Result<(), axum::response::Response> {
        let Ok(authority) = http::uri::Authority::try_from(host_str) else {
            return Err(crate::http_transfer::json_error(
                axum::http::StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "invalid_host_header" }),
            ));
        };
        let req_host = normalize_authority_host(authority.host());
        let req_port = authority.port_u16();
        if self
            .static_hosts
            .iter()
            .any(|entry| matches_host_entry(entry, &req_host, req_port))
        {
            return Ok(());
        }
        if self.is_wildcard && self.matches_live_ip(&req_host, req_port) {
            return Ok(());
        }
        Err(crate::http_transfer::json_error(
            axum::http::StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "host_not_allowed",
                "host": host_str,
                "hint": "Enable agentAccess.lanAccess for LAN/overlay IPs or add this authority to agentAccess.allowedHosts in .duthub/settings.json."
            }),
        ))
    }
}

async fn enforce_dynamic_host_and_origin(
    allowlist: DynamicHostAllowlist,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.headers().get(axum::http::header::ORIGIN).is_some() {
        return crate::http_transfer::json_error(
            axum::http::StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": "origin_not_allowed",
                "hint": "Omit the browser Origin header when calling duthub from CLI or Agent clients."
            }),
        );
    }
    let Some(host_str) = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| request.uri().authority().map(http::uri::Authority::as_str))
    else {
        return crate::http_transfer::json_error(
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "missing_host_header" }),
        );
    };
    if let Err(resp) = allowlist.validate_host_header(host_str) {
        return resp;
    }
    next.run(request).await
}

/// Build the `Host` header allowlist for an MCP Streamable HTTP listener.
///
/// Loopback listeners keep strict loopback defaults (`localhost`, `127.0.0.1`, `::1`).
/// Non-loopback and wildcard (`0.0.0.0` / `[::]`) listeners additionally allow the bound
/// address, advertised LAN address, detected local interface IPs, local hostname, and any
/// operator-configured `agentAccess.allowedHosts` entries. The returned list is always
/// non-empty so `rmcp`'s DNS-rebinding Host validation remains active.
#[must_use]
pub fn allowed_hosts_for_listener(
    bind_addr: Option<SocketAddr>,
    advertised: Option<SocketAddr>,
    configured: &[String],
) -> Vec<String> {
    let mut hosts = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    if let Some(bind) = bind_addr
        && !bind.ip().is_loopback()
    {
        if !bind.ip().is_unspecified() {
            push_unique_host(&mut hosts, &bind.ip().to_string());
        }
        if let Some(adv) = advertised
            && !adv.ip().is_unspecified()
        {
            push_unique_host(&mut hosts, &adv.ip().to_string());
        }
        if bind.ip().is_unspecified() {
            let hostname = local_hostname();
            for ip in collect_local_lan_ips(hostname.as_deref()) {
                push_unique_host(&mut hosts, &ip.to_string());
            }
            if let Some(name) = hostname {
                push_unique_host(&mut hosts, &name);
            }
        }
    }
    for entry in configured {
        push_unique_host(&mut hosts, entry);
    }
    hosts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_session_manager_attaches_resume_event_store() {
        use rmcp::transport::streamable_http_server::SessionManager as _;
        assert!(
            http_session_manager().event_store().is_some(),
            "every HTTP listener must let a client recover a missed POST \
             response via Last-Event-ID resume"
        );
        assert!(
            SSE_EVENT_RETENTION >= Duration::from_secs(300),
            "the resume window must outlast a client request timeout plus a \
             retry, not just rmcp's short completed-channel cache TTL"
        );
    }

    #[test]
    fn non_loopback_binding_requires_auth() {
        let loopback: SocketAddr = "127.0.0.1:8797".parse().unwrap();
        let lan: SocketAddr = "192.168.1.175:8797".parse().unwrap();
        let wildcard: SocketAddr = "0.0.0.0:8797".parse().unwrap();

        assert!(assert_bind_allowed(&loopback, false).is_ok());
        assert!(
            assert_bind_allowed(&lan, false).is_err(),
            "LAN bind must require authentication"
        );
        assert!(
            assert_bind_allowed(&wildcard, false).is_err(),
            "wildcard bind must require authentication"
        );
        assert!(assert_bind_allowed(&lan, true).is_ok());
        assert!(assert_bind_allowed(&wildcard, true).is_ok());
    }

    #[tokio::test]
    async fn mcp_rejects_request_bodies_over_one_mib() {
        use tower_service::Service as _;

        let mut service = http_router(Arc::new(crate::snapshot::SnapshotState::empty()), None)
            .into_service::<Body>();
        let oversized = Body::from(vec![b'x'; MAX_MCP_REQUEST_BYTES + 1]);
        let request = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/mcp")
            .body(oversized)
            .unwrap();
        let response = service.call(request).await.unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "oversized /mcp bodies must be rejected before authentication"
        );

        let mut service = http_router(Arc::new(crate::snapshot::SnapshotState::empty()), None)
            .into_service::<Body>();
        let request = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/mcp")
            .body(Body::from("{}"))
            .unwrap();
        let response = service.call(request).await.unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "small bodies must still reach the route"
        );
    }

    #[test]
    fn advertised_endpoint_replaces_wildcard_bind() {
        let wildcard: SocketAddr = "0.0.0.0:18797".parse().unwrap();
        let advertised = advertised_endpoint(wildcard);
        assert_eq!(advertised.port(), 18797);
        assert!(
            !advertised.ip().is_unspecified(),
            "advertised address must not be 0.0.0.0"
        );

        let loopback: SocketAddr = "127.0.0.1:18797".parse().unwrap();
        assert_eq!(advertised_endpoint(loopback), loopback);
        assert!(is_virtual_tun_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_lan_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 175)));
    }

    #[test]
    fn allowed_hosts_covers_lan_binds_and_sanitizes_configured_entries() {
        let loopback: SocketAddr = "127.0.0.1:8797".parse().unwrap();
        let loopback_hosts = allowed_hosts_for_listener(Some(loopback), Some(loopback), &[]);
        assert_eq!(loopback_hosts, vec!["localhost", "127.0.0.1", "::1"]);

        let lan: SocketAddr = "192.168.1.175:33612".parse().unwrap();
        let lan_hosts = allowed_hosts_for_listener(
            Some("0.0.0.0:33612".parse().unwrap()),
            Some(lan),
            &[
                "  LAB-BOX.local:33612 ".into(),
                "*".into(),
                "http://bad.example/mcp".into(),
                "192.168.1.175".into(),
            ],
        );
        assert!(lan_hosts.iter().any(|host| host == "127.0.0.1"));
        assert!(lan_hosts.iter().any(|host| host == "192.168.1.175"));
        assert!(lan_hosts.iter().any(|host| host == "lab-box.local:33612"));
        assert!(
            !lan_hosts
                .iter()
                .any(|host| host == "*" || host.contains('/'))
        );
        assert_eq!(
            lan_hosts
                .iter()
                .filter(|host| *host == "192.168.1.175")
                .count(),
            1,
            "duplicate host entries must be deduplicated"
        );
    }

    #[test]
    fn select_preferred_lan_ipv4_prioritizes_192_168_over_other_routes() {
        assert_eq!(
            select_preferred_lan_ipv4(&[
                Ipv4Addr::new(10, 0, 0, 5),
                Ipv4Addr::new(172, 16, 4, 20),
                Ipv4Addr::new(192, 168, 1, 175),
            ]),
            Some(Ipv4Addr::new(192, 168, 1, 175))
        );
        assert_eq!(
            select_preferred_lan_ipv4(&[
                Ipv4Addr::new(198, 18, 0, 1),
                Ipv4Addr::new(100, 64, 0, 2),
                Ipv4Addr::new(172, 20, 10, 4),
            ]),
            Some(Ipv4Addr::new(172, 20, 10, 4))
        );
        assert_eq!(
            select_preferred_lan_ipv4(&[Ipv4Addr::new(198, 18, 0, 1), Ipv4Addr::LOCALHOST]),
            None
        );
    }
}
