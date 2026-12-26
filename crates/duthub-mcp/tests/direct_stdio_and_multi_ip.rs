//! Integration tests for dynamic multi-IP `Host` validation (LAN + overlay VPN
//! simultaneously) and scoped direct-IPC `stdio` (`McpServerCore::for_direct_stdio`).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, DutAction, EndpointScope,
};
use duthub_core::audit::AuditSink;
use duthub_core::domain::{DomainTopology, DutDomain, ROOT_DOMAIN_ID};
use duthub_core::lease::{ControlLeaseManager, LeaseHolder, WriteIdentity};
use duthub_core::net::{HostNetworkInterface, NetworkInterfaceProvider, NetworkKind};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::server::McpServerCore;
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DutInfo, DutSummary, LeaseGrantDto,
    LogReadResult, McpState, ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::{serve_stdio_on_io, spawn_http_listener_on_with_network};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ClientHandler, RoleClient, ServiceExt as _};

#[derive(Debug)]
struct MockNetProvider {
    interfaces: Arc<Mutex<Vec<HostNetworkInterface>>>,
}

impl MockNetProvider {
    fn new(initial: Vec<HostNetworkInterface>) -> (Self, Arc<Mutex<Vec<HostNetworkInterface>>>) {
        let shared = Arc::new(Mutex::new(initial));
        (
            Self {
                interfaces: shared.clone(),
            },
            shared,
        )
    }
}

impl NetworkInterfaceProvider for MockNetProvider {
    fn list_interfaces(&self) -> Vec<HostNetworkInterface> {
        self.interfaces.lock().unwrap().clone()
    }
}

struct ScopedTestState {
    lease: Arc<ControlLeaseManager>,
    topology: DomainTopology,
    writes: Mutex<Vec<String>>,
}

impl ScopedTestState {
    fn new(lease: Arc<ControlLeaseManager>, topology: DomainTopology) -> Arc<Self> {
        Arc::new(Self {
            lease,
            topology,
            writes: Mutex::new(Vec::new()),
        })
    }
}

impl McpState for ScopedTestState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![
            DutSummary {
                dut_id: "dut-a".into(),
                name: "Board A".into(),
                domain_id: "dom-ro".into(),
                domain_path: "/ro".into(),
                source: "idle".into(),
                port: "COM1".into(),
                baud: 115_200,
            },
            DutSummary {
                dut_id: "dut-b".into(),
                name: "Board B".into(),
                domain_id: ROOT_DOMAIN_ID.into(),
                domain_path: "/".into(),
                source: "idle".into(),
                port: "COM2".into(),
                baud: 115_200,
            },
        ]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        match dut_id {
            "dut-a" => Some(DutInfo {
                dut_id: "dut-a".into(),
                name: "Board A".into(),
                domain_id: "dom-ro".into(),
                domain_path: "/ro".into(),
                source: "idle".into(),
                serial: SerialBindInfo {
                    host: "local".into(),
                    port: "COM1".into(),
                    baud: 115_200,
                    format: "8N1".into(),
                },
                adb_serial: Some("SERIAL-A".into()),
                relay: None,
                captures: Vec::new(),
                mcp_label: None,
                session_lines: None,
            }),
            "dut-b" => Some(DutInfo {
                dut_id: "dut-b".into(),
                name: "Board B".into(),
                domain_id: ROOT_DOMAIN_ID.into(),
                domain_path: "/".into(),
                source: "idle".into(),
                serial: SerialBindInfo {
                    host: "local".into(),
                    port: "COM2".into(),
                    baud: 115_200,
                    format: "8N1".into(),
                },
                adb_serial: Some("SERIAL-B".into()),
                relay: None,
                captures: Vec::new(),
                mcp_label: None,
                session_lines: None,
            }),
            _ => None,
        }
    }

    fn domain_topology(&self) -> DomainTopology {
        self.topology.clone()
    }

    fn serial_read(&self, _dut_id: &str, _since_seq: u64, _limit: usize) -> Option<LogReadResult> {
        None
    }

    fn serial_write(
        &self,
        dut_id: &str,
        _text: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        self.writes.lock().unwrap().push(dut_id.to_owned());
        Ok(())
    }

    fn adb_list(&self) -> Vec<AdbDeviceDto> {
        vec![
            AdbDeviceDto {
                serial: "SERIAL-A".into(),
                state: "device".into(),
                model: Some("Alpha".into()),
            },
            AdbDeviceDto {
                serial: "SERIAL-B".into(),
                state: "device".into(),
                model: Some("Beta".into()),
            },
        ]
    }

    fn adb_shell(
        &self,
        _dut_id: &str,
        _argv: &[String],
        _writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("test double".into())
    }

    fn control_power(
        &self,
        _dut_id: &str,
        _on: bool,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("test double".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("test double".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("test double".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("test double".into())
    }

    fn approval_issue(&self, dut_id: &str, action: &str, _args_json: &str) -> ApprovalIssueResult {
        ApprovalIssueResult {
            token: "apr-test".into(),
            dut_id: dut_id.to_owned(),
            action: action.to_owned(),
            expires_in_secs: 60,
        }
    }

    fn approval_validate(
        &self,
        _token: &str,
        _dut_id: &str,
        _action: &str,
        _args_json: &str,
    ) -> Result<(), ApprovalErr> {
        Ok(())
    }

    fn dut_acquire_control(
        &self,
        dut_id: &str,
        holder: LeaseHolder,
        wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        let wait = (wait_ms > 0).then(|| Duration::from_millis(wait_ms));
        self.lease
            .acquire(dut_id, &holder, wait)
            .map(|g| LeaseGrantDto {
                lease_id: g.lease_id,
                dut_id: g.dut_id,
                generation: g.generation,
                expires_at_unix_ms: g.expires_at_unix_ms,
                holder: g.holder,
                session_name: g.session_name,
                acquired_at_unix_ms: g.acquired_at_unix_ms,
            })
            .map_err(|e| format!("LeaseRequired/DUT_BUSY: {}", e.message()))
    }
}

fn test_access(token: &str) -> Arc<AccessContext> {
    let settings = AgentAccessSettings {
        enabled: true,
        lan_access: true,
        agents: vec![AgentCredential {
            id: "cred-domain-root".into(),
            listener_id: None,
            scope: EndpointScope::root_domain(),
            agent_name: "root".into(),
            token: token.into(),
            enabled: true,
            action_filter: None,
        }],
        ..Default::default()
    };
    let lease = Arc::new(ControlLeaseManager::new(None));
    Arc::new(AccessContext::new(
        AgentAccessRuntime::from_settings(settings),
        lease,
        AuditSink::memory(),
    ))
}

#[derive(Default)]
struct DummyClient;

impl ClientHandler for DummyClient {}

async fn send_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    extra_headers: &[(&str, &str)],
) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect test listener");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    req.push_str("Content-Length: 2\r\nContent-Type: application/json\r\n\r\n{}");
    stream.write_all(req.as_bytes()).await.expect("write http");
    stream.flush().await.expect("flush http");

    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.expect("read http");
    let text = String::from_utf8_lossy(&buf);
    let status_line = text.lines().next().unwrap_or_default();
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn wildcard_listener_accepts_lan_and_newly_added_overlay_ip_simultaneously() {
    let token = duthub_core::agent_access::generate_token();
    let access = test_access(&token);
    let empty_duts = duthub_core::model::DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: std::collections::BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: Vec::new(),
    };
    let state: Arc<dyn McpState> =
        ScopedTestState::new(access.lease.clone(), DomainTopology::from_duts(&empty_duts));
    let (provider, shared) = MockNetProvider::new(vec![HostNetworkInterface {
        ip: "192.168.1.50".into(),
        name: "WLAN".into(),
        description: String::new(),
        kind: NetworkKind::Lan,
        provider: None,
    }]);
    let provider: Arc<dyn NetworkInterfaceProvider> = Arc::new(provider);

    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind wildcard");
    let port = listener.local_addr().unwrap().port();
    let connect_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let handle = spawn_http_listener_on_with_network(
        listener,
        state,
        Some(access),
        None,
        EndpointScope::root_domain(),
        None,
        Some(provider),
    )
    .expect("spawn wildcard listener");

    // Initial LAN IP passes Host guard (reaches auth -> 401 without Bearer).
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("192.168.1.50:{port}"),
            &[]
        )
        .await,
        401
    );
    // Unknown external host and browser Origin are blocked with 403.
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("evil.example:{port}"),
            &[]
        )
        .await,
        403
    );
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("192.168.1.50:{port}"),
            &[("Origin", "http://evil.example")],
        )
        .await,
        403
    );

    // Wait past the 1s miss-refresh throttle, then add an overlay VPN IP live.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    shared.lock().unwrap().push(HostNetworkInterface {
        ip: "100.92.14.8".into(),
        name: "Tailscale".into(),
        description: String::new(),
        kind: NetworkKind::Overlay,
        provider: Some("Tailscale".into()),
    });

    // Both LAN and newly added Overlay IPs are accepted simultaneously on /mcp and transfer routes.
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("192.168.1.50:{port}"),
            &[]
        )
        .await,
        401
    );
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("100.92.14.8:{port}"),
            &[]
        )
        .await,
        401
    );
    assert_eq!(
        send_http_request(
            connect_addr,
            "GET",
            "/dut/dut-a/logs/export",
            &format!("100.92.14.8:{port}"),
            &[],
        )
        .await,
        401
    );
    assert_eq!(
        send_http_request(
            connect_addr,
            "POST",
            "/mcp",
            &format!("10.99.99.99:{port}"),
            &[]
        )
        .await,
        403
    );

    assert!(handle.shutdown_and_join_with_timeout(Duration::from_secs(2)));
}

#[tokio::test]
async fn direct_stdio_enforces_dut_scope_and_domain_action_caps() {
    let token = duthub_core::agent_access::generate_token();
    let access = test_access(&token);
    let mut duts = duthub_core::model::DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: std::collections::BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: vec![DutDomain {
            id: "dom-ro".into(),
            name: "ReadOnly".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: Some(vec![DutAction::Read]),
        }],
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: Vec::new(),
    };
    let mut dut_a: duthub_core::model::DutConfig = serde_json::from_str(
        r#"{"id":"dut-a","name":"Board A","serial":{"host":"local","port":"COM1"}}"#,
    )
    .unwrap();
    dut_a.domain_id = Some("dom-ro".into());
    duts.duts.push(dut_a);
    let topology = DomainTopology::from_duts(&duts);
    access.auth.update_topology(topology.clone());
    let state: Arc<dyn McpState> = ScopedTestState::new(access.lease.clone(), topology);

    // 1. DUT-scoped direct stdio exposes only dut-a and hides dut-b ADB serial.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let (cr, cw) = tokio::io::split(client_io);
    let server = McpServerCore::for_direct_stdio(
        state.clone(),
        Some(access.clone()),
        EndpointScope::dut("dut-a"),
        None,
        0,
    );
    let server_task = tokio::spawn(async move { serve_stdio_on_io(server, sr, sw).await });
    let client: rmcp::service::RunningService<RoleClient, DummyClient> = DummyClient
        .serve(AsyncRwTransport::new_client(cr, cw))
        .await
        .expect("connect direct stdio dut-a");

    let list = client
        .call_tool(rmcp::model::CallToolRequestParams::new("dut_list"))
        .await
        .expect("dut_list");
    let list_text = serde_json::to_string(&list).unwrap();
    assert!(list_text.contains("dut-a"), "{list_text}");
    assert!(!list_text.contains("dut-b"), "{list_text}");

    let status_b = client
        .call_tool(
            rmcp::model::CallToolRequestParams::new("dut_status").with_arguments(
                serde_json::json!({ "dutId": "dut-b" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    assert!(status_b.is_err() || status_b.unwrap().is_error == Some(true));

    let adb = client
        .call_tool(rmcp::model::CallToolRequestParams::new("adb_list_devices"))
        .await
        .expect("adb_list_devices");
    let adb_text = serde_json::to_string(&adb).unwrap();
    assert!(adb_text.contains("SERIAL-A"), "{adb_text}");
    assert!(!adb_text.contains("SERIAL-B"), "{adb_text}");

    client.cancel().await.expect("close client");
    let _ = server_task.await;

    // 2. Read-only custom domain direct stdio allows reads and denies writes.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let (cr, cw) = tokio::io::split(client_io);
    let ro_server = McpServerCore::for_direct_stdio(
        state,
        Some(access),
        EndpointScope::domain("dom-ro"),
        None,
        0,
    );
    let server_task = tokio::spawn(async move { serve_stdio_on_io(ro_server, sr, sw).await });
    let client: rmcp::service::RunningService<RoleClient, DummyClient> = DummyClient
        .serve(AsyncRwTransport::new_client(cr, cw))
        .await
        .expect("connect direct stdio dom-ro");

    let write_res = client
        .call_tool(
            rmcp::model::CallToolRequestParams::new("serial_write").with_arguments(
                serde_json::json!({ "dutId": "dut-a", "text": "ls\n" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    assert!(
        write_res.is_err() || write_res.unwrap().is_error == Some(true),
        "read-only domain direct stdio must reject serial_write"
    );

    client.cancel().await.expect("close client");
    let _ = server_task.await;
}
