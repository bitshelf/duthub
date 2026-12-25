//! Integration tests for read-only `list_com_ports` discovery (including
//! DUT-scoped privacy isolation) and prompt-aware `serial_exec` features
//! (`waitForPrompt`, `promptRegex`, `subPrompt`, `--More--` auto-pagination,
//! sequential `commands` batching, `raw`, and `wake`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, AgentListener, DutAction, DutGrant,
};
use duthub_core::audit::AuditSink;
use duthub_core::lease::{ControlLeaseManager, LeaseHolder, WriteIdentity};
use duthub_core::{SerialPortInfo, SerialPortKind, SerialPortStatus};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::notify::{NotifyOutcome, NotifyRequest, UserNotifier};
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, ControlStatusDto, DutInfo, DutSummary,
    LeaseGrantDto, LogLineDto, LogReadResult, McpState, ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::http_router_on_dut_with_notifier;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::service::{RunningService, serve_client};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct NoopNotifier;
impl UserNotifier for NoopNotifier {
    fn notify(&self, _request: &NotifyRequest) -> NotifyOutcome {
        NotifyOutcome::Queued
    }
}

struct MockComAndConsoleState {
    leases: Arc<ControlLeaseManager>,
    ports: Mutex<Vec<SerialPortInfo>>,
    lines: Mutex<Vec<LogLineDto>>,
    tx_log: Mutex<Vec<String>>,
    raw_writes: Mutex<Vec<Vec<u8>>>,
    /// Optional scripted console responses popped per `serial_write`/`serial_write_raw`.
    scripted: Mutex<VecDeque<String>>,
    /// Second response sent automatically after receiving a pager advance (`b" "`).
    pager_follow_up: Mutex<Option<String>>,
    /// If true, `wake` (`b"\r"`) triggers a shell prompt reply.
    reply_prompt_on_cr: Mutex<bool>,
    /// Optional shell-comment marker returned by `agent_command_marker`.
    command_marker: Mutex<Option<String>>,
    /// Per-DUT command tagging enablement controlled by `commandTag`.
    command_tag_enabled: Mutex<bool>,
    /// Optional RX payload injected on the first `serial_read` poll with `since_seq > 0`.
    on_poll_rx: Mutex<Option<String>>,
    /// Mocked live active baud rate, garble stats, and temporary override state.
    active_baud: Mutex<u32>,
    configured_baud: u32,
    garble_stats: Mutex<duthub_core::ipc::GarbledStats>,
    baud_override: Mutex<Option<duthub_core::ipc::BaudOverrideInfo>>,
    /// When set, switches to this baud trigger garbled stats so `verifyMs` rolls back.
    garble_on_baud: Mutex<Option<u32>>,
}

impl MockComAndConsoleState {
    fn new(leases: Arc<ControlLeaseManager>) -> Self {
        Self {
            leases,
            ports: Mutex::new(vec![
                SerialPortInfo {
                    port: "COM10".into(),
                    kind: SerialPortKind::Usb,
                    description: Some("USB-SERIAL CH340".into()),
                    manufacturer: Some("wch.cn".into()),
                    product: Some("CH340".into()),
                    serial_number: Some("SN-A".into()),
                    usb_vid: Some(0x1a86),
                    usb_pid: Some(0x7523),
                    status: SerialPortStatus::InUse,
                },
                SerialPortInfo {
                    port: "COM11".into(),
                    kind: SerialPortKind::Usb,
                    description: Some("CP2102 UART".into()),
                    manufacturer: Some("Silicon Labs".into()),
                    product: Some("CP2102".into()),
                    serial_number: Some("SN-B".into()),
                    usb_vid: Some(0x10c4),
                    usb_pid: Some(0xea60),
                    status: SerialPortStatus::Free,
                },
                SerialPortInfo {
                    port: "COM99".into(),
                    kind: SerialPortKind::Usb,
                    description: Some("Unbound FTDI".into()),
                    manufacturer: Some("FTDI".into()),
                    product: Some("FT232R".into()),
                    serial_number: Some("SN-UNBOUND".into()),
                    usb_vid: Some(0x0403),
                    usb_pid: Some(0x6001),
                    status: SerialPortStatus::Free,
                },
            ]),
            lines: Mutex::new(vec![LogLineDto {
                seq: 1,
                text: "boot complete\r\n".into(),
                is_tx: false,
            }]),
            tx_log: Mutex::new(Vec::new()),
            raw_writes: Mutex::new(Vec::new()),
            scripted: Mutex::new(VecDeque::new()),
            pager_follow_up: Mutex::new(None),
            reply_prompt_on_cr: Mutex::new(false),
            command_marker: Mutex::new(None),
            command_tag_enabled: Mutex::new(true),
            on_poll_rx: Mutex::new(None),
            active_baud: Mutex::new(115_200),
            configured_baud: 115_200,
            garble_stats: Mutex::new(duthub_core::ipc::GarbledStats::default()),
            baud_override: Mutex::new(None),
            garble_on_baud: Mutex::new(None),
        }
    }

    fn push_rx(&self, text: &str) {
        let mut lines = self.lines.lock().unwrap();
        let next = lines.last().map_or(1, |l| l.seq + 1);
        lines.push(LogLineDto {
            seq: next,
            text: text.to_owned(),
            is_tx: false,
        });
    }
}

impl McpState for MockComAndConsoleState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![
            DutSummary {
                dut_id: "dut-a".into(),
                name: "Alpha".into(),
                source: "device".into(),
                port: "COM10".into(),
                baud: 115_200,
            },
            DutSummary {
                dut_id: "dut-b".into(),
                name: "Beta".into(),
                source: "idle".into(),
                port: "COM11".into(),
                baud: 115_200,
            },
        ]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        let (name, source, port) = match dut_id {
            "dut-a" => ("Alpha", "device", "COM10"),
            "dut-b" => ("Beta", "idle", "COM11"),
            _ => return None,
        };
        Some(DutInfo {
            dut_id: dut_id.into(),
            name: name.into(),
            source: source.into(),
            serial: SerialBindInfo {
                host: "local".into(),
                port: port.into(),
                baud: 115_200,
                format: "8N1".into(),
            },
            adb_serial: None,
            relay: None,
            captures: Vec::new(),
            mcp_label: None,
            session_lines: self.lines.lock().unwrap().last().map(|l| l.seq),
        })
    }

    fn discover_com_ports(&self, probe_status: bool) -> Result<Vec<SerialPortInfo>, String> {
        let mut out = self.ports.lock().unwrap().clone();
        if !probe_status {
            for port in &mut out {
                if port.status == SerialPortStatus::Free {
                    port.status = SerialPortStatus::Unknown;
                }
            }
        }
        Ok(out)
    }

    fn dut_acquire_control(
        &self,
        dut_id: &str,
        holder: LeaseHolder,
        wait_ms: u64,
    ) -> Result<LeaseGrantDto, String> {
        let grant = self
            .leases
            .acquire_with_session(
                dut_id,
                &holder,
                "test",
                (wait_ms > 0).then(|| Duration::from_millis(wait_ms)),
            )
            .map_err(|err| err.to_string())?;
        Ok(LeaseGrantDto {
            lease_id: grant.lease_id,
            dut_id: grant.dut_id,
            generation: grant.generation,
            expires_at_unix_ms: grant.expires_at_unix_ms,
            holder: grant.holder,
            session_name: grant.session_name,
            acquired_at_unix_ms: grant.acquired_at_unix_ms,
        })
    }

    fn dut_release_control(&self, dut_id: &str, lease_id: &str) -> Result<(), String> {
        self.leases
            .release(dut_id, lease_id)
            .map_err(|err| err.to_string())
    }

    fn dut_control_status(&self, dut_id: &str) -> Result<ControlStatusDto, String> {
        Ok(ControlStatusDto {
            dut_id: dut_id.into(),
            state: "free".into(),
            holder: None,
            session_name: None,
            acquired_at_unix_ms: None,
            occupied_secs: None,
            remaining_secs: None,
            generation: 0,
            queue_len: 0,
            protected_op: None,
            protected_file: None,
            temporary: false,
        })
    }

    fn serial_read(&self, dut_id: &str, since_seq: u64, limit: usize) -> Option<LogReadResult> {
        if dut_id != "dut-a" {
            return None;
        }
        if since_seq > 0
            && let Some(injected) = self.on_poll_rx.lock().expect("on_poll_rx lock").take()
        {
            self.push_rx(&injected);
        }
        let guard = self.lines.lock().unwrap();
        let lines: Vec<_> = guard
            .iter()
            .filter(|l| l.seq > since_seq)
            .take(limit)
            .cloned()
            .collect();
        let last_seq = lines.last().map_or(since_seq, |l| l.seq);
        Some(LogReadResult {
            dut_id: dut_id.into(),
            session_id: Some("sess-dut-a".into()),
            last_seq,
            lines,
        })
    }

    fn serial_write(
        &self,
        _dut_id: &str,
        text: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        self.tx_log.lock().unwrap().push(text.to_owned());
        if let Some(reply) = self.scripted.lock().unwrap().pop_front() {
            self.push_rx(&reply);
        }
        Ok(())
    }

    fn serial_write_raw(
        &self,
        _dut_id: &str,
        bytes: &[u8],
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        self.raw_writes.lock().unwrap().push(bytes.to_vec());
        if bytes == b" "
            && let Some(follow_up) = self.pager_follow_up.lock().unwrap().take()
        {
            self.push_rx(&follow_up);
        } else if bytes == b"\r" && *self.reply_prompt_on_cr.lock().unwrap() {
            self.push_rx("\r\nroot@rk3588:~# ");
        }
        Ok(())
    }

    fn agent_command_marker(&self, dut_id: &str) -> Option<String> {
        if dut_id != "dut-a" || !*self.command_tag_enabled.lock().unwrap() {
            return None;
        }
        self.command_marker.lock().unwrap().clone()
    }

    fn set_highlight_agent_commands(&self, dut_id: &str, enabled: bool) -> Result<bool, String> {
        if dut_id != "dut-a" {
            return Err(format!("DUT not found: {dut_id}"));
        }
        *self.command_tag_enabled.lock().unwrap() = enabled;
        Ok(enabled)
    }

    fn serial_override_baud(
        &self,
        dut_id: &str,
        req: duthub_mcp::state::BaudOverrideRequest,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        if dut_id != "dut-a" {
            return Err(format!("SESSION_NOT_OPEN: {dut_id}"));
        }
        if self.leases.manual_control() {
            return Err("LeaseRequired/MANUAL_CONTROL: manual takeover active".into());
        }
        let mut active = self.active_baud.lock().unwrap();
        let prev = *active;
        *active = req.baud;
        drop(active);
        let ov = (req.baud != self.configured_baud).then(|| duthub_core::ipc::BaudOverrideInfo {
            baud: req.baud,
            configured_baud: self.configured_baud,
            expires_at_unix_ms: duthub_core::audit::unix_ms() + req.ttl_secs * 1000,
            holder: req.holder,
            reason: req.reason,
        });
        self.baud_override.lock().unwrap().clone_from(&ov);
        if *self.garble_on_baud.lock().unwrap() == Some(req.baud) {
            *self.garble_stats.lock().unwrap() = duthub_core::ipc::GarbledStats {
                level: duthub_core::ipc::GarbleLevel::Garbled,
                control_permille: 850,
                window_bytes: 512,
                log_guard_paused: true,
                suppressed_log_bytes: 512,
            };
        } else {
            *self.garble_stats.lock().unwrap() = duthub_core::ipc::GarbledStats::default();
        }
        Ok(duthub_core::BaudSwitchOutcome {
            previous_baud: prev,
            baud: req.baud,
            configured_baud: self.configured_baud,
            applied_live: true,
            persisted: false,
            baud_override: ov,
        })
    }

    fn serial_revert_baud(
        &self,
        dut_id: &str,
        _reason: &str,
    ) -> Result<duthub_core::BaudSwitchOutcome, String> {
        if dut_id != "dut-a" {
            return Err(format!("SESSION_NOT_OPEN: {dut_id}"));
        }
        let mut active = self.active_baud.lock().unwrap();
        let prev = *active;
        *active = self.configured_baud;
        drop(active);
        *self.baud_override.lock().unwrap() = None;
        *self.garble_stats.lock().unwrap() = duthub_core::ipc::GarbledStats::default();
        Ok(duthub_core::BaudSwitchOutcome {
            previous_baud: prev,
            baud: self.configured_baud,
            configured_baud: self.configured_baud,
            applied_live: prev != self.configured_baud,
            persisted: false,
            baud_override: None,
        })
    }

    fn serial_active_baud(&self, dut_id: &str) -> Option<u32> {
        (dut_id == "dut-a").then(|| *self.active_baud.lock().unwrap())
    }

    fn serial_garble_stats(&self, dut_id: &str) -> Option<duthub_core::ipc::GarbledStats> {
        (dut_id == "dut-a").then(|| self.garble_stats.lock().unwrap().clone())
    }

    fn serial_baud_override(&self, dut_id: &str) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        (dut_id == "dut-a").then(|| self.baud_override.lock().unwrap().clone())?
    }

    fn adb_list(&self) -> Vec<AdbDeviceDto> {
        Vec::new()
    }

    fn adb_shell(
        &self,
        _dut_id: &str,
        _argv: &[String],
        _writer: WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("unused".into())
    }

    fn control_power(
        &self,
        _dut_id: &str,
        _on: bool,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("unused".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("unused".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Err("unused".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("unused".into())
    }

    fn approval_issue(&self, dut_id: &str, action: &str, _args_json: &str) -> ApprovalIssueResult {
        ApprovalIssueResult {
            token: "apr-test".into(),
            dut_id: dut_id.into(),
            action: action.into(),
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
        Err(ApprovalErr {
            kind: duthub_core::ApprovalError::Unknown,
        })
    }
}

async fn connect_router(
    router: axum::Router,
    token: &str,
) -> (
    RunningService<rmcp::RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::new(),
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token.to_owned()),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("mcp client init");
    (client, task)
}

async fn call_json(
    client: &RunningService<rmcp::RoleClient, ClientConfig>,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let resp = client
        .call_tool(
            CallToolRequestParams::new(tool.to_owned())
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .map_err(|err| err.to_string())?;
    let text = resp
        .content
        .first()
        .and_then(|c| c.as_text())
        .map_or_default(|t| t.text.clone());
    if resp.is_error.unwrap_or(false) {
        Err(text)
    } else {
        serde_json::from_str(&text).map_err(|err| format!("{err}: {text}"))
    }
}

#[tokio::test]
async fn list_com_ports_admin_and_dut_scoped_isolation() {
    let leases = Arc::new(ControlLeaseManager::new(None));
    let state = Arc::new(MockComAndConsoleState::new(leases.clone()));

    // 1. In-process LocalAdmin (stdio/local surface) sees all 3 ports including unbound COM99.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let local_server = duthub_mcp::server::McpServerCore::new(state.clone(), None);
    let server_task = tokio::spawn(async move {
        let running = rmcp::service::serve_server(local_server, server_io)
            .await
            .expect("local mcp server");
        let _ = running.waiting().await;
    });
    let admin_client = serve_client(ClientConfig::default(), client_io)
        .await
        .expect("local mcp client init");
    let admin_res = call_json(&admin_client, "list_com_ports", json!({}))
        .await
        .expect("admin list_com_ports");
    assert_eq!(admin_res["count"], 3, "{admin_res}");
    let ports = admin_res["ports"].as_array().unwrap();
    let com10 = ports.iter().find(|p| p["portName"] == "COM10").unwrap();
    assert_eq!(com10["kind"], "usb");
    assert_eq!(com10["status"], "in_use");
    assert_eq!(com10["vidPid"], "1a86:7523");
    assert_eq!(com10["manufacturer"], "wch.cn");
    assert_eq!(com10["product"], "CH340");
    assert_eq!(com10["serialNumber"], "SN-A");
    assert_eq!(com10["boundDutId"], "dut-a");
    assert_eq!(com10["boundDutName"], "Alpha");
    assert_eq!(com10["sessionOpen"], true);
    let com11 = ports.iter().find(|p| p["portName"] == "COM11").unwrap();
    assert_eq!(com11["boundDutId"], "dut-b");
    assert_eq!(com11["sessionOpen"], false);
    assert!(ports.iter().any(|p| p["portName"] == "COM99"));
    admin_client.cancel().await.ok();
    server_task.abort();

    // 2. Global HTTP credential (dut-a + dut-b read) sees COM10 and COM11, not unbound COM99.
    let global_token = duthub_core::agent_access::generate_token();
    let scoped_token = duthub_core::agent_access::generate_token();
    let access = Arc::new(AccessContext::new(
        AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            agents: vec![
                AgentCredential {
                    id: "cred-global".into(),
                    listener_id: None,
                    agent_name: "agent-global".into(),
                    token: global_token.clone(),
                    enabled: true,
                    grants: vec![
                        DutGrant {
                            dut_id: "dut-a".into(),
                            actions: vec![DutAction::Read],
                        },
                        DutGrant {
                            dut_id: "dut-b".into(),
                            actions: vec![DutAction::Read],
                        },
                    ],
                },
                AgentCredential {
                    id: "cred-a".into(),
                    listener_id: Some("dut-a-mcp".into()),
                    agent_name: "agent-a".into(),
                    token: scoped_token.clone(),
                    enabled: true,
                    grants: vec![DutGrant {
                        dut_id: "dut-a".into(),
                        actions: vec![DutAction::Read],
                    }],
                },
            ],
            listeners: vec![AgentListener {
                id: "dut-a-mcp".into(),
                port: 0,
                dut_id: Some("dut-a".into()),
            }],
            ..Default::default()
        }),
        leases,
        AuditSink::memory(),
    ));
    let global_router = http_router_on_dut_with_notifier(
        state.clone(),
        Some(access.clone()),
        None,
        None,
        Some(Arc::new(NoopNotifier)),
    );
    let (global_client, global_task) = connect_router(global_router, &global_token).await;
    let global_res = call_json(&global_client, "list_com_ports", json!({}))
        .await
        .expect("global list_com_ports");
    let global_raw = global_res.to_string();
    assert_eq!(global_res["count"], 2, "{global_res}");
    assert!(global_raw.contains("COM10"));
    assert!(global_raw.contains("COM11"));
    assert!(
        !global_raw.contains("COM99"),
        "must not leak unbound port: {global_raw}"
    );
    global_client.cancel().await.ok();
    global_task.abort();

    // 3. DUT-scoped credential sees only COM10 (bound to dut-a), never COM11 or COM99.
    let scoped_router = http_router_on_dut_with_notifier(
        state.clone(),
        Some(access),
        Some(Arc::from("dut-a-mcp")),
        Some(Arc::from("dut-a")),
        Some(Arc::new(NoopNotifier)),
    );
    let (scoped_client, scoped_task) = connect_router(scoped_router, &scoped_token).await;
    let scoped_res = call_json(&scoped_client, "list_com_ports", json!({}))
        .await
        .expect("scoped list_com_ports");
    let raw = scoped_res.to_string();
    assert_eq!(scoped_res["count"], 1, "{scoped_res}");
    assert_eq!(scoped_res["ports"][0]["portName"], "COM10");
    assert!(!raw.contains("COM11"), "must not leak dut-b port: {raw}");
    assert!(!raw.contains("COM99"), "must not leak unbound port: {raw}");
    assert!(scoped_res.get("hint").is_none(), "{scoped_res}");

    // 3. When dut-a's bound port disappears while unbound ports remain, return hint & metadata.
    state.ports.lock().unwrap().retain(|p| p.port != "COM10");
    let missing_res = call_json(
        &scoped_client,
        "list_com_ports",
        json!({ "probeStatus": false }),
    )
    .await
    .expect("scoped list_com_ports missing");
    let missing_raw = missing_res.to_string();
    assert_eq!(missing_res["count"], 0, "{missing_res}");
    assert_eq!(missing_res["boundPorts"], json!(["COM10"]));
    assert_eq!(missing_res["hostHasUnboundPorts"], true);
    assert!(
        missing_res["hint"]
            .as_str()
            .is_some_and(|h| h.contains("unbound serial port")),
        "{missing_res}"
    );
    assert!(!missing_raw.contains("COM11"), "{missing_raw}");
    assert!(!missing_raw.contains("COM99"), "{missing_raw}");

    scoped_client.cancel().await.ok();
    scoped_task.abort();
}

fn build_rw_access(
    leases: Arc<ControlLeaseManager>,
    cred_id: &str,
    agent_name: &str,
    token: &str,
) -> Arc<AccessContext> {
    Arc::new(AccessContext::new(
        AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            agents: vec![AgentCredential {
                id: cred_id.into(),
                listener_id: None,
                agent_name: agent_name.into(),
                token: token.into(),
                enabled: true,
                grants: vec![DutGrant {
                    dut_id: "dut-a".into(),
                    actions: vec![DutAction::Read, DutAction::SerialWrite],
                }],
            }],
            ..Default::default()
        }),
        leases,
        AuditSink::memory(),
    ))
}

async fn connect_rw_agent(
    state: Arc<MockComAndConsoleState>,
    leases: Arc<ControlLeaseManager>,
    cred_id: &str,
    agent_name: &str,
) -> (
    RunningService<rmcp::RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    let token = duthub_core::agent_access::generate_token();
    let access = build_rw_access(leases, cred_id, agent_name, &token);
    let router = http_router_on_dut_with_notifier(
        state,
        Some(access),
        None,
        None,
        Some(Arc::new(NoopNotifier)),
    );
    connect_router(router, &token).await
}

#[tokio::test]
async fn serial_exec_prompt_aware_subprompt_pager_batch_raw_and_wake() {
    let leases = Arc::new(ControlLeaseManager::new(None));
    let state = Arc::new(MockComAndConsoleState::new(leases.clone()));
    let (client, task) = connect_rw_agent(state.clone(), leases, "cred-rw", "console-agent").await;

    // 1. Default prompt regex + output cleanup (strips ANSI, echo, trailing prompt).
    state
        .scripted
        .lock()
        .unwrap()
        .push_back("uname -a\r\n\x1b[0;32mLinux rk3588 6.1\x1b[0m\r\nroot@rk3588:~# ".into());
    let res = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "uname -a", "waitForPrompt": true, "timeoutMs": 1000 }),
    )
    .await
    .expect("default prompt match");
    assert_eq!(res["matchedBy"], "prompt", "{res}");
    assert_eq!(res["matchedPrompt"], "root@rk3588:~#");
    assert_eq!(res["output"], "Linux rk3588 6.1");

    // 2. Custom promptRegex.
    state
        .scripted
        .lock()
        .unwrap()
        .push_back("ver\r\nv2.3\r\nmyboard>> ".into());
    let res = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "text": "ver",
            "promptRegex": r"myboard>>\s*$",
            "timeoutMs": 1000
        }),
    )
    .await
    .expect("custom prompt regex");
    assert_eq!(res["matchedBy"], "prompt", "{res}");
    assert_eq!(res["output"], "v2.3");

    // 3. Interactive sub-prompt early exit preserves `Password:` and returns hint.
    state
        .scripted
        .lock()
        .unwrap()
        .push_back("su -\r\nPassword: ".into());
    let res = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "su -", "waitForPrompt": true, "timeoutMs": 1000 }),
    )
    .await
    .expect("sub-prompt detection");
    assert_eq!(res["matchedBy"], "subPrompt", "{res}");
    assert_eq!(res["subPrompt"], "Password:");
    assert_eq!(res["output"], "Password:");
    assert!(res["hint"].as_str().is_some_and(|h| !h.is_empty()));

    // 4. `--More--` auto-pagination sends `b" "`, strips marker, merges pages.
    state.raw_writes.lock().unwrap().clear();
    *state.pager_follow_up.lock().unwrap() = Some("line 2\r\nroot@rk3588:~# ".into());
    state
        .scripted
        .lock()
        .unwrap()
        .push_back("cat long\r\nline 1\r\n --More-- ".into());
    let res = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "text": "cat long",
            "waitForPrompt": true,
            "autoPage": true,
            "timeoutMs": 1000
        }),
    )
    .await
    .expect("auto-pagination");
    assert_eq!(res["matchedBy"], "prompt", "{res}");
    assert_eq!(res["pagesAdvanced"], 1);
    assert_eq!(res["output"], "line 1\nline 2");
    assert!(
        state
            .raw_writes
            .lock()
            .unwrap()
            .iter()
            .any(|bytes| bytes.as_slice() == b" ")
    );

    // 5. Sequential `commands` batch stops early on `subPrompt` without sending remaining commands.
    state.tx_log.lock().unwrap().clear();
    {
        let mut q = state.scripted.lock().unwrap();
        q.push_back("id\r\nuid=0(root)\r\nroot@rk3588:~# ".into());
        q.push_back("su -\r\nPassword: ".into());
        q.push_back("should-not-run\r\nroot@rk3588:~# ".into());
    }
    let res = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "commands": ["id", "su -", "should-not-run"],
            "timeoutMs": 1000
        }),
    )
    .await
    .expect("sequential batch");
    assert_eq!(res["totalCount"], 3, "{res}");
    assert_eq!(res["completedCount"], 2, "{res}");
    assert_eq!(res["results"][0]["matchedBy"], "prompt");
    assert_eq!(res["results"][0]["output"], "uid=0(root)");
    assert_eq!(res["results"][1]["matchedBy"], "subPrompt");
    assert_eq!(res["results"][1]["subPrompt"], "Password:");
    assert_eq!(
        *state.tx_log.lock().unwrap(),
        vec!["id".to_owned(), "su -".to_owned()]
    );

    // 6. `raw: true` sends verbatim bytes via `serial_write_raw`.
    state.raw_writes.lock().unwrap().clear();
    let _ = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "RAW\x03", "raw": true }),
    )
    .await
    .expect("raw write");
    assert_eq!(*state.raw_writes.lock().unwrap(), vec![b"RAW\x03".to_vec()]);

    // 7. `wake: true` + `waitForPrompt: true` sends bare CR after bookmarking cursor and matches prompt.
    state.raw_writes.lock().unwrap().clear();
    *state.reply_prompt_on_cr.lock().unwrap() = true;
    let res = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "wake": true, "waitForPrompt": true, "timeoutMs": 1000 }),
    )
    .await
    .expect("wake prompt");
    assert_eq!(res["matchedBy"], "prompt", "{res}");
    assert_eq!(res["matchedPrompt"], "root@rk3588:~#");
    assert_eq!(*state.raw_writes.lock().unwrap(), vec![b"\r".to_vec()]);

    client.cancel().await.ok();
    task.abort();
}

/// SDV for MCP command tagging, echo stripping, bypass rules, and `commandTag` self-toggle.
/// # Brief
/// 1. Enable default `# [agent]` marker and verify `serial_exec` (text, single prompt-aware,
///    batch, soft reboot, and `thenSend`) appends the marker while keeping `output` and
///    `results[].command` free of marker leakage.
/// 2. Verify custom marker `# [bot]` applies dynamically and bypasses apply to `raw`, `keys`,
///    `wake`, bare `\r`, heredocs, and interactive `Password:` replies.
/// 3. Verify `serial_exec(commandTag=false/true)` toggles tagging standalone and combined with
///    commands, and `requestId` replay/conflict checks operate on the original request fields.
#[tokio::test]
async fn sdv_mcp_agent_command_tagging_echo_cleanup_and_toggle() {
    let leases = Arc::new(ControlLeaseManager::new(None));
    let state = Arc::new(MockComAndConsoleState::new(leases.clone()));
    *state.command_marker.lock().expect("command_marker lock") = Some("# [agent]".into());
    let (client, task) = connect_rw_agent(state.clone(), leases, "cred-tag", "tag-agent").await;
    let lease = call_json(
        &client,
        "dut_control",
        json!({ "dutId": "dut-a", "action": "acquire_lease", "sessionName": "tag-test" }),
    )
    .await
    .expect("acquire lease");
    let lease_id = lease["leaseId"]
        .as_str()
        .expect("leaseId string")
        .to_owned();

    // 1. serial_exec text appends marker before CR, while requestId replay/conflict checks original fields.
    let w1 = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "text": "uname -a\r",
            "timeoutMs": 200,
            "leaseId": lease_id,
            "requestId": "req-tag-1"
        }),
    )
    .await
    .expect("serial_exec tagged");
    assert_eq!(w1["ok"], true, "{w1}");
    assert!(w1.get("replayed").is_none(), "{w1}");
    let w2 = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "text": "uname -a\r",
            "timeoutMs": 200,
            "leaseId": lease_id,
            "requestId": "req-tag-1"
        }),
    )
    .await
    .expect("serial_exec replay");
    assert_eq!(w2["replayed"], true, "{w2}");
    let conflict = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "text": "uname -a\r",
            "commandTag": false,
            "timeoutMs": 200,
            "leaseId": lease_id,
            "requestId": "req-tag-1"
        }),
    )
    .await
    .expect_err("changing commandTag with same requestId must conflict");
    assert!(
        conflict.contains("REQUEST_ID_CONFLICT"),
        "unexpected conflict error: {conflict}"
    );
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["uname -a # [agent]\r".to_owned()]
    );

    // 2. Prompt-aware single and batch serial_exec strip echoed tagged command cleanly.
    state.tx_log.lock().expect("tx_log lock").clear();
    state
        .scripted
        .lock()
        .expect("scripted lock")
        .push_back("id # [agent]\r\nuid=0(root)\r\nroot@rk3588:~# ".into());
    let single = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "id", "waitForPrompt": true, "leaseId": lease_id }),
    )
    .await
    .expect("single prompt exec");
    assert_eq!(single["output"], "uid=0(root)", "{single}");
    assert!(
        !single["output"]
            .as_str()
            .expect("output string")
            .contains("[agent]")
    );
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["id # [agent]".to_owned()]
    );

    state.tx_log.lock().expect("tx_log lock").clear();
    state
        .scripted
        .lock()
        .expect("scripted lock")
        .push_back("echo ok # [agent]\r\nok\r\nroot@rk3588:~# ".into());
    let batch = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "commands": ["echo ok"], "leaseId": lease_id }),
    )
    .await
    .expect("batch exec");
    assert_eq!(batch["results"][0]["command"], "echo ok");
    assert_eq!(batch["results"][0]["output"], "ok");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["echo ok # [agent]".to_owned()]
    );

    // 3. Soft reboot and thenSend tag commands; custom marker applies dynamically.
    *state.command_marker.lock().expect("command_marker lock") = Some("# [bot]".into());
    state.tx_log.lock().expect("tx_log lock").clear();
    let soft = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "reboot": "soft",
            "rebootCommand": "reboot\r",
            "thenSend": "printenv\r",
            "timeoutMs": 500,
            "leaseId": lease_id
        }),
    )
    .await
    .expect("soft reboot + thenSend");
    assert_eq!(soft["ok"], true, "{soft}");
    assert_eq!(soft["rebootTriggered"], "soft", "{soft}");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec![
            "reboot # [bot]\r".to_owned(),
            "printenv # [bot]\r".to_owned()
        ]
    );

    // 4. Bypasses: bare CR, heredoc, raw, keys, wake, and interactive Password: reply stay untagged.
    state.tx_log.lock().expect("tx_log lock").clear();
    state.raw_writes.lock().expect("raw_writes lock").clear();
    let bare_cr = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "\r", "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("bare CR write");
    assert_eq!(bare_cr["ok"], true, "{bare_cr}");
    let heredoc = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "cat <<'EOF'\nhi\nEOF\n", "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("heredoc write");
    assert_eq!(heredoc["ok"], true, "{heredoc}");
    let raw = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "secret", "raw": true, "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("raw write");
    assert_eq!(raw["ok"], true, "{raw}");
    let keys_wake = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "keys": ["ctrl+c"], "wake": true, "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("keys + wake");
    assert_eq!(keys_wake["ok"], true, "{keys_wake}");
    assert_eq!(keys_wake["keysSent"], 1, "{keys_wake}");
    *state.on_poll_rx.lock().expect("on_poll_rx lock") = Some("Password: ".into());
    let interactive = call_json(
        &client,
        "serial_exec",
        json!({
            "dutId": "dut-a",
            "waitFor": "Password:",
            "send": "s3cr3t\r",
            "timeoutMs": 500,
            "leaseId": lease_id
        }),
    )
    .await
    .expect("interactive password reply");
    assert_eq!(interactive["ok"], true, "{interactive}");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec![
            "\r".to_owned(),
            "cat <<'EOF'\nhi\nEOF\n".to_owned(),
            "s3cr3t\r".to_owned()
        ]
    );
    assert_eq!(
        *state.raw_writes.lock().expect("raw_writes lock"),
        vec![b"secret".to_vec(), b"\r".to_vec(), vec![0x03]]
    );

    // 5. Agent self-toggle disables tagging standalone, then re-enables alongside a command.
    let off = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "commandTag": false, "leaseId": lease_id }),
    )
    .await
    .expect("disable commandTag");
    assert_eq!(off["commandTag"], false);
    state.tx_log.lock().expect("tx_log lock").clear();
    let untagged = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "text": "uname -r\r", "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("untagged write");
    assert_eq!(untagged["ok"], true, "{untagged}");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["uname -r\r".to_owned()]
    );

    let on = call_json(
        &client,
        "serial_exec",
        json!({ "dutId": "dut-a", "commandTag": true, "text": "date\r", "timeoutMs": 200, "leaseId": lease_id }),
    )
    .await
    .expect("re-enable commandTag");
    assert_eq!(on["commandTag"], true);
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["uname -r\r".to_owned(), "date # [bot]\r".to_owned()]
    );

    client.cancel().await.ok();
    task.abort();
}

/// SDV for `McpServerCore::serial_write_tool` command tagging and untagged `requestId` replay.
/// # Brief
/// 1. Configure `# [agent]` marker and call `serial_write_tool` with `text: "dmesg\r"` and
///    `requestId: "sw-tag-1"`; verify `queued`, `replayed: false`, and tagged wire output.
/// 2. Replay the exact untagged `text` with the same `requestId`; verify `replayed: true` and
///    no duplicate write.
/// 3. Reuse `requestId` with different `text`; verify `REQUEST_ID_CONFLICT`.
#[test]
fn sdv_mcp_serial_write_tool_tags_and_replays_on_untagged_digest() {
    use duthub_core::Principal;
    use duthub_mcp::auth_http::CurrentPrincipal;
    use duthub_mcp::server::McpServerCore;
    use rmcp::handler::server::wrapper::{Json, Parameters};

    let leases = Arc::new(ControlLeaseManager::new(None));
    let state = Arc::new(MockComAndConsoleState::new(leases.clone()));
    *state.command_marker.lock().expect("command_marker lock") = Some("# [agent]".into());
    let token = duthub_core::agent_access::generate_token();
    let access = build_rw_access(leases.clone(), "cred-sw", "sw-agent", &token);
    let server = McpServerCore::new(state.clone(), Some(access));
    let holder = LeaseHolder::Agent {
        agent_name: "sw-agent".into(),
        credential_id: "cred-sw".into(),
    };
    let grant = leases
        .acquire_with_session("dut-a", &holder, "sw-tag", None)
        .expect("acquire lease");
    let principal = Principal::Agent {
        credential_id: "cred-sw".into(),
        agent_name: "sw-agent".into(),
    };
    let send = |text: &str| {
        server.serial_write_tool(
            Parameters(
                serde_json::from_value(json!({
                    "dutId": "dut-a",
                    "text": text,
                    "leaseId": grant.lease_id,
                    "requestId": "sw-tag-1"
                }))
                .expect("serial_write args"),
            ),
            CurrentPrincipal(principal.clone()),
        )
    };

    let Json(first) = send("dmesg\r").expect("first serial_write_tool");
    assert_eq!(first["status"], "queued", "{first}");
    assert_eq!(first["replayed"], false, "{first}");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["dmesg # [agent]\r".to_owned()]
    );

    let Json(replay) = send("dmesg\r").expect("replayed serial_write_tool");
    assert_eq!(replay["replayed"], true, "{replay}");
    assert_eq!(
        *state.tx_log.lock().expect("tx_log lock"),
        vec!["dmesg # [agent]\r".to_owned()]
    );

    let conflict = send("uptime\r")
        .err()
        .expect("changed text with same requestId must conflict");
    assert_eq!(
        conflict.data.expect("conflict data")["code"],
        "REQUEST_ID_CONFLICT"
    );
}

#[tokio::test]
async fn serial_set_baud_temporary_override_verify_rollback_and_telemetry() {
    let leases = Arc::new(ControlLeaseManager::new(None));
    let state = Arc::new(MockComAndConsoleState::new(Arc::clone(&leases)));
    *state.garble_stats.lock().unwrap() = duthub_core::ipc::GarbledStats {
        level: duthub_core::ipc::GarbleLevel::Garbled,
        control_permille: 780,
        window_bytes: 512,
        log_guard_paused: true,
        suppressed_log_bytes: 1024,
    };
    *state.garble_on_baud.lock().unwrap() = Some(9_600);

    let token = duthub_core::agent_access::generate_token();
    let access = Arc::new(AccessContext::new(
        AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            agents: vec![AgentCredential {
                id: "cred-baud".into(),
                listener_id: None,
                agent_name: "agent-baud".into(),
                token: token.clone(),
                enabled: true,
                grants: vec![DutGrant {
                    dut_id: "dut-a".into(),
                    actions: vec![DutAction::Read, DutAction::SerialWrite],
                }],
            }],
            ..AgentAccessSettings::default()
        }),
        leases,
        AuditSink::memory(),
    ));
    let router = http_router_on_dut_with_notifier(
        state.clone(),
        Some(access),
        None,
        None,
        Some(Arc::new(NoopNotifier)),
    );
    let (client, task) = connect_router(router, &token).await;

    // 1. dut_status and serial_read surface garbled status, activeBaud, and hint.
    let status = call_json(&client, "dut_status", json!({ "dutId": "dut-a" }))
        .await
        .expect("dut_status");
    assert_eq!(status["serial"]["activeBaud"], 115_200);
    assert_eq!(status["serial"]["configuredBaud"], 115_200);
    assert_eq!(status["serial"]["garbled"]["logGuardPaused"], true);
    assert!(
        status["serial"]["baudHint"]
            .as_str()
            .unwrap()
            .contains("1500000")
    );

    let read = call_json(
        &client,
        "serial_read",
        json!({ "dutId": "dut-a", "tail": 5 }),
    )
    .await
    .expect("serial_read");
    assert_eq!(read["garbled"]["logGuardPaused"], true);
    assert!(read["hint"].as_str().unwrap().contains("serial_set_baud"));

    // 2. Temporary override sends ZERO TX bytes and does not persist.
    let applied = call_json(
        &client,
        "serial_set_baud",
        json!({ "dutId": "dut-a", "baud": 1_500_000, "ttlSecs": 60, "verifyMs": 100, "reason": "uboot 1.5M" }),
    )
    .await
    .expect("serial_set_baud 1500000");
    assert_eq!(applied["baud"], 1_500_000);
    assert_eq!(applied["configuredBaud"], 115_200);
    assert_eq!(applied["temporary"], true);
    assert_eq!(applied["persisted"], false);
    assert!(state.tx_log.lock().unwrap().is_empty());
    assert!(state.raw_writes.lock().unwrap().is_empty());
    assert_eq!(state.serial_active_baud("dut-a"), Some(1_500_000));

    // 3. Switching to a garbled baud with verifyMs auto-reverts back to previous override (1.5M).
    let garbled_err = call_json(
        &client,
        "serial_set_baud",
        json!({ "dutId": "dut-a", "baud": 9_600, "verifyMs": 100, "revertOnGarble": true }),
    )
    .await
    .expect_err("garbled verify must fail and roll back");
    assert!(garbled_err.contains("BAUD_VERIFY_GARBLED"), "{garbled_err}");
    assert_eq!(state.serial_active_baud("dut-a"), Some(1_500_000));

    // 4. Explicit revert restores human baseline (115200).
    let reverted = call_json(
        &client,
        "serial_set_baud",
        json!({ "dutId": "dut-a", "revert": true }),
    )
    .await
    .expect("serial_set_baud revert");
    assert_eq!(reverted["reverted"], true);
    assert_eq!(reverted["baud"], 115_200);
    assert_eq!(state.serial_active_baud("dut-a"), Some(115_200));

    // 5. Validation errors: both baud & revert, neither, out of range.
    assert!(
        call_json(&client, "serial_set_baud", json!({ "dutId": "dut-a" }))
            .await
            .is_err()
    );
    assert!(
        call_json(
            &client,
            "serial_set_baud",
            json!({ "dutId": "dut-a", "baud": 115_200, "revert": true })
        )
        .await
        .is_err()
    );
    assert!(
        call_json(
            &client,
            "serial_set_baud",
            json!({ "dutId": "dut-a", "baud": 0 })
        )
        .await
        .is_err()
    );

    client.cancel().await.ok();
    task.abort();
}
