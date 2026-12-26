#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use duthub_agent::host::{BindingSource, SessionStatus};
use duthub_core::agent_access::{
    AgentAccessSettings, AgentCredential, AgentListener, DutAction, EndpointScope,
};
use duthub_core::agent_config::{AgentDefinition, AgentKind};
use duthub_core::backend::ChannelTestReport;
use duthub_core::keys::MemorySecretStore;
use duthub_core::lease::{LeaseAuthority, LeaseHolder, WriteIdentity};
use duthub_core::model::{DutA2aConfig, DutConfig, RelayChannels, RelayConfig, SerialConfig};
use duthub_core::util::lock_unpoisoned;
use duthub_core::{ControlBackend, ControlTarget, DeviceError, DeviceResult};
use duthub_headless::a2a_host::combined_reserved_ports;
use duthub_headless::mcp_host::McpRuntimeHandles;
use duthub_headless::{DaemonCore, DaemonOptions, HoldError, McpState, detect_lan_ipv4};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::snapshot::SnapshotState;
use duthub_sandbox::SandboxBackendKind;
use tempfile::TempDir;

#[derive(Default)]
struct RecordingControlBackend {
    calls: Mutex<Vec<(u16, bool)>>,
}

impl RecordingControlBackend {
    fn calls(&self) -> Vec<(u16, bool)> {
        lock_unpoisoned(&self.calls).clone()
    }
}

#[async_trait]
impl ControlBackend for RecordingControlBackend {
    async fn power(&self, target: &ControlTarget, on: bool) -> DeviceResult<()> {
        lock_unpoisoned(&self.calls).push((target.channel, on));
        Ok(())
    }

    async fn reset(&self, _target: &ControlTarget) -> DeviceResult<()> {
        Ok(())
    }

    async fn power_key(&self, _target: &ControlTarget, _long_press: bool) -> DeviceResult<()> {
        Ok(())
    }

    async fn channel_status(&self, _address: &str) -> DeviceResult<Vec<(u8, bool)>> {
        Err(DeviceError::Unsupported)
    }

    async fn channel_test(&self, _address: &str, _channel: u8) -> DeviceResult<ChannelTestReport> {
        Err(DeviceError::Unsupported)
    }

    async fn probe_channel(&self, _address: &str, _channel: u8) -> DeviceResult<Option<bool>> {
        Ok(Some(false))
    }
}

fn temp_core(
    control_backend: Option<Arc<dyn ControlBackend>>,
) -> (TempDir, Arc<DaemonCore>, tokio::runtime::Runtime) {
    let dir = TempDir::new().expect("create temp dir");
    let config_dir = dir.path().join(".duthub");
    let work_dir = config_dir.join("data");
    let artifact_root = dir.path().to_path_buf();
    std::fs::create_dir_all(&work_dir).expect("create work dir");

    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
    let options = DaemonOptions {
        config_dir,
        work_dir,
        artifact_root,
        secrets: Arc::new(MemorySecretStore::new()),
        hid_backend: None,
        control_backend,
        network_provider: None,
        start_protocol_servers: false,
        start_device_watchers: false,
        demo_delay_ms: 1,
    };
    let core =
        DaemonCore::start_with_handle(options, rt.handle().clone()).expect("start DaemonCore");
    (dir, core, rt)
}

fn sample_dut(id: &str) -> DutConfig {
    let mut dut: DutConfig = serde_json::from_str(&format!(
        r#"{{"id":"{id}","name":"Test DUT","serial":{{"host":"local","port":""}}}}"#
    ))
    .expect("deserialize sample DutConfig");
    dut.serial = SerialConfig {
        host: "local".into(),
        port: String::new(),
        baud: 115_200,
        format: "8N1".into(),
        disable_log_persistence: false,
        reference_log: None,
        split_logs: false,
        reference_similarity: None,
        highlight_agent_commands: true,
        garble_guard: true,
    };
    dut.relay = RelayConfig::UsbSerial {
        host: "local".into(),
        node: "COM99".into(),
        driver: "CH340".into(),
        channels: RelayChannels {
            power: Some(2),
            reset: Some(3),
            ..RelayChannels::default()
        },
    };
    dut
}

fn http_post_mcp(addr: SocketAddr, bearer: Option<&str>) -> u16 {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect MCP");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"parity-test","version":"1.0"}}}"#;
    let auth_header = bearer.map_or_default(|tok| format!("Authorization: Bearer {tok}\r\n"));
    let host_header = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => format!("127.0.0.1:{}", addr.port()),
        ip => format!("{ip}:{}", addr.port()),
    };
    let req = format!(
        "POST /mcp HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\n\
         {auth_header}\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .expect("write HTTP request");
    let mut resp = [0u8; 512];
    let n = stream.read(&mut resp).expect("read HTTP status");
    let head = String::from_utf8_lossy(&resp[..n]);
    let status_line = head.lines().next().expect("HTTP status line");
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .expect("numeric HTTP status code")
}

#[test]
fn lan_access_requires_auth_and_enforces_bearer() {
    let lan_ip = detect_lan_ipv4();
    if let Some(ip) = lan_ip {
        assert!(!ip.is_loopback(), "detected LAN IP must not be loopback");
        assert!(
            !ip.is_unspecified(),
            "detected LAN IP must not be unspecified"
        );
    }

    let state: Arc<dyn McpState> = Arc::new(SnapshotState::empty());
    let leases = Arc::new(duthub_core::lease::ControlLeaseManager::new(None));
    let audit = duthub_core::audit::AuditSink::memory();

    // 1. Fail closed to 127.0.0.1 and reject requests with 401 when auth is disabled,
    // even if lan_requested is true.
    let disabled_access = Arc::new(AccessContext::new(
        duthub_core::AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: false,
            lan_access: true,
            ..Default::default()
        }),
        leases.clone(),
        audit.clone(),
    ));
    let mut handles = McpRuntimeHandles::default();
    handles.reconcile(
        &state,
        None,
        Some(&disabled_access),
        0,
        true,
        &[],
        &std::collections::BTreeSet::new(),
        &std::collections::BTreeSet::new(),
        None,
    );
    let bound = handles.main.as_ref().expect("main listener started");
    assert_eq!(bound.endpoint.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(http_post_mcp(bound.endpoint, None), 401);
    handles.shutdown();

    // 2. When auth is enabled and lan_access is true, bind 0.0.0.0 and enforce Bearer auth.
    let valid_token = "dth-0123456789abcdefghijklmnopqrstuvwxyz0123456".to_owned();
    let enabled_access = Arc::new(AccessContext::new(
        duthub_core::AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            lan_access: true,
            agents: vec![AgentCredential {
                id: "cred-lan".into(),
                listener_id: None,
                agent_name: "lan-client".into(),
                token: valid_token.clone(),
                enabled: true,
                scope: EndpointScope::root_domain(),
                action_filter: Some(vec![DutAction::Read]),
            }],
            ..Default::default()
        }),
        leases,
        audit,
    ));
    let mut lan_handles = McpRuntimeHandles::default();
    lan_handles.reconcile(
        &state,
        None,
        Some(&enabled_access),
        0,
        true,
        &[],
        &std::collections::BTreeSet::new(),
        &std::collections::BTreeSet::new(),
        None,
    );
    let lan_bound = lan_handles.main.as_ref().expect("LAN listener started");
    let expected_ip = lan_ip.unwrap_or(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(lan_bound.endpoint.ip(), expected_ip);
    let loopback_endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, lan_bound.endpoint.port()));
    assert_eq!(http_post_mcp(loopback_endpoint, None), 401);
    assert_eq!(http_post_mcp(lan_bound.endpoint, None), 401);
    assert_eq!(
        http_post_mcp(lan_bound.endpoint, Some("dth-wrong-token")),
        401
    );
    let ok_status = http_post_mcp(lan_bound.endpoint, Some(&valid_token));
    assert!(
        ok_status < 400,
        "expected authenticated MCP initialize to succeed, got HTTP {ok_status}"
    );
    lan_handles.shutdown();
}

#[test]
fn openocd_and_hid_interfaces_fail_closed_for_unconfigured_duts() {
    let (_dir, core, _rt) = temp_core(None);
    let mut duts = core.config_snapshot().duts;
    duts.duts = vec![sample_dut("dut-1")];
    core.commit_duts(duts, None).expect("save sample DUT");

    let openocd_err = core
        .mcp_state()
        .openocd_exec(
            "dut-1",
            "status",
            None,
            None,
            None,
            None,
            WriteIdentity::gui(),
        )
        .expect_err("disabled OpenOCD probe must fail closed");
    assert!(openocd_err.contains("OpenOCD"), "{openocd_err}");

    let hid_err = core
        .mcp_state()
        .hid_exec(
            "dut-1",
            "type",
            Some("hello"),
            None,
            None,
            None,
            None,
            WriteIdentity::gui(),
        )
        .expect_err("disabled HID target must fail closed");
    assert!(hid_err.contains("HID"), "{hid_err}");

    core.shutdown();
}

#[test]
fn combined_reserved_ports_deduplicates_mcp_and_a2a_ports() {
    let (_dir, core, _rt) = temp_core(None);
    let mut settings = core.config_snapshot().settings;
    settings.agent_access.http_port = 17811;
    settings.agent_access.listeners = vec![
        AgentListener {
            id: "l-1".into(),
            port: 17812,
            scope: EndpointScope::root_domain(),
        },
        AgentListener {
            id: "l-dup".into(),
            port: 17811,
            scope: EndpointScope::root_domain(),
        },
    ];

    let mut dut_enabled = sample_dut("dut-a2a-on");
    dut_enabled.a2a = DutA2aConfig {
        enabled: true,
        port: 17820,
        agent_name: "DUT A2A".into(),
        bind_addr: Some("127.0.0.1".into()),
    };
    let mut dut_disabled = sample_dut("dut-a2a-off");
    dut_disabled.a2a = DutA2aConfig {
        enabled: false,
        port: 17821,
        agent_name: "Disabled A2A".into(),
        bind_addr: Some("127.0.0.1".into()),
    };
    let mut dut_dup_a2a = sample_dut("dut-a2a-dup");
    dut_dup_a2a.a2a = DutA2aConfig {
        enabled: true,
        port: 17820,
        agent_name: "DUT A2A Dup".into(),
        bind_addr: Some("127.0.0.1".into()),
    };

    let mut duts = core.config_snapshot().duts;
    duts.duts = vec![dut_enabled, dut_disabled, dut_dup_a2a];
    let reserved = combined_reserved_ports(&settings, &duts);
    assert!(reserved.contains(&17811));
    assert!(reserved.contains(&17812));
    assert!(reserved.contains(&17820));
    assert!(!reserved.contains(&17821));
    assert_eq!(reserved.iter().filter(|&&p| p == 17820).count(), 1);

    core.shutdown();
}

#[test]
fn manual_control_lock_blocks_agent_writes_until_released() {
    let (_dir, core, _rt) = temp_core(None);
    let leases = core.leases();
    let holder = LeaseHolder::Agent {
        agent_name: "agent".into(),
        credential_id: "cred-1".into(),
    };
    let grant = leases
        .acquire("dut-1", &holder, None)
        .expect("acquire agent lease");
    let agent_writer = WriteIdentity::Agent {
        lease_id: Some(grant.lease_id.clone()),
        generation: Some(grant.generation),
    };

    leases
        .admit_write("dut-1", &agent_writer)
        .expect("agent write allowed before manual lock");

    leases.set_manual_control(true).expect("enable manual lock");
    assert!(
        leases.admit_write("dut-1", &agent_writer).is_err(),
        "manual lock must block Agent writes"
    );
    assert!(
        leases.admit_write("dut-2", &WriteIdentity::gui()).is_ok(),
        "manual lock must keep GUI writes enabled"
    );

    leases
        .set_manual_control(false)
        .expect("release manual lock");
    assert!(
        leases.admit_write("dut-1", &agent_writer).is_err(),
        "previous agent lease invalidated by manual takeover must stay rejected"
    );
    let fresh_grant = leases
        .acquire("dut-1", &holder, None)
        .expect("re-acquire fresh agent lease after manual lock release");
    let fresh_writer = WriteIdentity::Agent {
        lease_id: Some(fresh_grant.lease_id),
        generation: Some(fresh_grant.generation),
    };
    leases
        .admit_write("dut-1", &fresh_writer)
        .expect("fresh agent write restored after releasing manual lock");

    core.shutdown();
}

#[test]
fn approval_tokens_are_single_use_and_bound_to_dut_and_action() {
    let (_dir, core, _rt) = temp_core(None);
    let state = core.mcp_state();
    let issued = state.approval_issue("dut-1", "control.power", r#"{"on":true}"#);

    assert!(
        state
            .approval_validate(&issued.token, "dut-2", "control.power", r#"{"on":true}"#)
            .is_err(),
        "approval must reject mismatched DUT"
    );
    assert!(
        state
            .approval_validate(&issued.token, "dut-1", "control.power", r#"{"on":false}"#)
            .is_err(),
        "approval must reject mismatched args"
    );
    state
        .approval_validate(&issued.token, "dut-1", "control.power", r#"{"on":true}"#)
        .expect("matching approval succeeds once");
    assert!(
        state
            .approval_validate(&issued.token, "dut-1", "control.power", r#"{"on":true}"#)
            .is_err(),
        "single-use approval replay must fail"
    );

    core.shutdown();
}

#[test]
fn hold_lease_enforces_exclusive_ownership_and_turns_off_same_physical_channel() {
    let backend = Arc::new(RecordingControlBackend::default());
    let (_dir, core, _rt) = temp_core(Some(backend.clone()));
    let dut = sample_dut("dut-hold");
    let holds = core.holds();

    holds
        .start_hold(1, dut.clone(), 2)
        .expect("client 1 acquires hold on CH2");
    let busy = holds
        .start_hold(2, dut.clone(), 2)
        .expect_err("client 2 must not hold the same DUT channel concurrently");
    assert!(matches!(busy, HoldError::Busy { channel: 2, .. }));

    let deadline = Instant::now() + Duration::from_secs(2);
    while backend.calls().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(backend.calls().first().copied(), Some((2, true)));

    holds.release_client(1);
    assert_eq!(holds.active_count(), 0);
    assert_eq!(backend.calls(), vec![(2, true), (2, false)]);

    core.shutdown();
}

#[test]
fn sandbox_status_reports_native_contract_without_panic() {
    let (_dir, core, _rt) = temp_core(None);
    let status = core.sandbox_status();
    if cfg!(windows) {
        if status.supported {
            assert_eq!(status.backend, SandboxBackendKind::ProcessContainer);
            assert!(status.tier.is_some());
        } else {
            assert!(!status.read_deny);
        }
    }
    core.shutdown();
}

#[test]
fn start_agent_session_and_host_manager_fail_closed() {
    let (_dir, core, _rt) = temp_core(None);
    let missing_key = core
        .start_agent_session("dut-1")
        .expect_err("goose without configured provider key must fail closed");
    assert_ne!(missing_key, "");

    let disabled_acp = AgentDefinition {
        id: "disabled-acp".into(),
        name: "Disabled ACP".into(),
        kind: AgentKind::Acp,
        program: None,
        args: Vec::new(),
        env_keys: Vec::new(),
        cli_profile: None,
        enabled: false,
        auth_mode: "inherit".into(),
        trust_level: "mcp_only".into(),
        expected_sha256: None,
    };
    let mut mgr = lock_unpoisoned(core.agents());
    let err = mgr
        .start_entry("dut-1", BindingSource::None, disabled_acp)
        .expect_err("HostManager::start_entry must reject disabled agent synchronously");
    assert_ne!(err.to_string(), "");
    assert!(mgr.view("dut-1").is_none());

    let err_no_binding = mgr
        .start_entry("dut-1", BindingSource::None, AgentDefinition::goose())
        .expect_err("HostManager::start_entry must reject goose without a model binding");
    assert_ne!(err_no_binding.to_string(), "");
    assert!(mgr.view("dut-1").is_none());

    let nonexistent_acp = AgentDefinition {
        id: "missing-bin".into(),
        name: "Missing Binary ACP".into(),
        kind: AgentKind::Acp,
        program: Some(if cfg!(windows) {
            r"C:\__duthub_nonexistent__\missing-agent.exe".into()
        } else {
            "/__duthub_nonexistent__/missing-agent".into()
        }),
        args: Vec::new(),
        env_keys: Vec::new(),
        cli_profile: None,
        enabled: true,
        auth_mode: "inherit".into(),
        trust_level: "mcp_only".into(),
        expected_sha256: None,
    };
    mgr.start_entry("dut-1", BindingSource::None, nonexistent_acp)
        .expect("worker starts and resolves external binary asynchronously");
    let view = mgr.view("dut-1").expect("session view created");
    drop(mgr);

    let deadline = Instant::now() + Duration::from_secs(3);
    while matches!(view.status(), SessionStatus::Starting) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        matches!(view.status(), SessionStatus::Failed(_)),
        "expected missing binary ACP worker to fail closed, got {:?}",
        view.status()
    );

    core.shutdown();
}
