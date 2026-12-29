//! Contract tests for `dut_node`, `openocd`, and `hid` MCP tools:
//! - Plan-only endpoints keep the 11-tool read-only surface.
//! - `dut_node(run)` enforces the union of `DutAction` grants returned by the recipe planner.
//! - `openocd(status)` is read-only while mutating probe ops require `DutAction::Probe`.
//! - `hid` ops require `DutAction::Hid`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use duthub_core::LeaseHolder;
use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, DutAction, EndpointScope,
};
use duthub_core::audit::AuditSink;
use duthub_core::lease::{ControlLeaseManager, WriteIdentity};
use duthub_core::node::{DutNodeSummary, NodeCapability, NodeRecipe, NodeResource, RecipeStep};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::notify::{NotifyOutcome, NotifyRequest, UserNotifier};
use duthub_mcp::server::PLAN_TOOL_NAMES;
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, ControlStatusDto, DutInfo, DutSummary,
    HidResultDto, LeaseGrantDto, LogReadResult, McpState, OpenOcdResultDto, ProcessResultDto,
    SerialBindInfo,
};
use duthub_mcp::transport::http_router_for_scope;
use rmcp::model::{CallToolRequestParams, CallToolResponse, ClientConfig};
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

struct NodeMockState {
    planned_steps: Vec<RecipeStep>,
    leases: Arc<ControlLeaseManager>,
    executed: Mutex<Vec<String>>,
}

impl NodeMockState {
    fn new(planned_steps: Vec<RecipeStep>, leases: Arc<ControlLeaseManager>) -> Self {
        Self {
            planned_steps,
            leases,
            executed: Mutex::new(Vec::new()),
        }
    }
}

impl McpState for NodeMockState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![DutSummary {
            dut_id: "board-a".into(),
            name: "Board A".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "device".into(),
            port: "COM3".into(),
            baud: 115_200,
        }]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        (dut_id == "board-a").then(|| DutInfo {
            dut_id: "board-a".into(),
            name: "Board A".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "device".into(),
            serial: SerialBindInfo::default(),
            adb_serial: None,
            relay: None,
            captures: Vec::new(),
            mcp_label: None,
            session_lines: None,
        })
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
            generation: 1,
            queue_len: 0,
            protected_op: None,
            protected_file: None,
            temporary: false,
        })
    }

    fn serial_read(&self, _dut_id: &str, _since_seq: u64, _limit: usize) -> Option<LogReadResult> {
        None
    }

    fn serial_write(
        &self,
        _dut_id: &str,
        _text: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Ok(())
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
        Ok(())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Ok(())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: WriteIdentity,
    ) -> Result<(), String> {
        Ok(())
    }

    fn approval_issue(&self, dut_id: &str, action: &str, _args_json: &str) -> ApprovalIssueResult {
        ApprovalIssueResult {
            token: "tok".into(),
            dut_id: dut_id.into(),
            action: action.into(),
            expires_in_secs: 300,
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

    fn node_describe(&self, dut_id: &str) -> Result<DutNodeSummary, String> {
        Ok(DutNodeSummary {
            dut_id: dut_id.into(),
            name: "Board A".into(),
            resources: vec![NodeResource::Uart {
                host: "local".into(),
                port: "COM3".into(),
                baud: 115_200,
                format: "8N1".into(),
            }],
            capabilities: vec![NodeCapability::UartConsole, NodeCapability::Power],
            recipes: vec![NodeRecipe::Reboot],
        })
    }

    fn node_plan_recipe(
        &self,
        _dut_id: &str,
        _recipe: NodeRecipe,
    ) -> Result<Vec<RecipeStep>, String> {
        Ok(self.planned_steps.clone())
    }

    fn node_run_recipe(
        &self,
        dut_id: &str,
        recipe: NodeRecipe,
        _hold_ms: u64,
        _off_ms: u64,
        _writer: WriteIdentity,
    ) -> Result<Vec<RecipeStep>, String> {
        self.executed
            .lock()
            .unwrap()
            .push(format!("node:{dut_id}:{}", recipe.as_str()));
        Ok(self.planned_steps.clone())
    }

    fn openocd_exec(
        &self,
        dut_id: &str,
        op: &str,
        _file_id: Option<&str>,
        _address: Option<u64>,
        _value: Option<u32>,
        _count: Option<u32>,
        _writer: WriteIdentity,
    ) -> Result<OpenOcdResultDto, String> {
        self.executed
            .lock()
            .unwrap()
            .push(format!("openocd:{dut_id}:{op}"));
        Ok(OpenOcdResultDto {
            op: op.into(),
            output: "halted".into(),
            elapsed_ms: 4,
        })
    }

    fn hid_exec(
        &self,
        dut_id: &str,
        op: &str,
        _text: Option<&str>,
        _keys: Option<&[String]>,
        _dx: Option<i8>,
        _dy: Option<i8>,
        _buttons: Option<u8>,
        _writer: WriteIdentity,
    ) -> Result<HidResultDto, String> {
        self.executed
            .lock()
            .unwrap()
            .push(format!("hid:{dut_id}:{op}"));
        Ok(HidResultDto {
            op: op.into(),
            reports_sent: 2,
        })
    }
}

fn make_access(
    agents: Vec<AgentCredential>,
    leases: Arc<ControlLeaseManager>,
) -> Arc<AccessContext> {
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents,
        ..Default::default()
    });
    Arc::new(AccessContext::new(auth, leases, AuditSink::memory()))
}

fn cred_with(id: &str, token: &str, actions: Vec<DutAction>) -> AgentCredential {
    AgentCredential {
        listener_id: None,
        id: id.into(),
        agent_name: format!("agent-{id}"),
        token: token.into(),
        enabled: true,
        scope: EndpointScope::root_domain(),
        action_filter: Some(actions),
    }
}

async fn connect_client(
    router: axum::Router,
    token: &str,
) -> (
    RunningService<rmcp::RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let uri = format!("http://{addr}/mcp");
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(uri).auth_header(token.to_owned()),
    );
    let client = tokio::time::timeout(
        Duration::from_secs(10),
        serve_client(ClientConfig::default(), transport),
    )
    .await
    .expect("client init timeout")
    .expect("connect mcp client");
    (client, task)
}

async fn call_tool(
    client: &RunningService<rmcp::RoleClient, ClientConfig>,
    name: &'static str,
    args: Value,
) -> Result<Value, String> {
    let params = CallToolRequestParams::new(name.to_string()).with_arguments(
        args.as_object()
            .cloned()
            .expect("tool args must be JSON object"),
    );
    match client.call_tool_once(params).await {
        Ok(CallToolResponse::Complete(result)) => {
            if result.is_error.unwrap_or(false) {
                Err(format!("{result:?}"))
            } else {
                Ok(result.structured_content.unwrap_or(Value::Null))
            }
        }
        Ok(other) => Err(format!("unexpected tool response: {other:?}")),
        Err(error) => Err(error.to_string()),
    }
}

#[tokio::test]
async fn plan_tool_surface_stays_at_expected_count_and_annotations() {
    assert_eq!(PLAN_TOOL_NAMES.len(), 17);
    assert!(PLAN_TOOL_NAMES.contains(&"list_com_ports"));
    assert!(PLAN_TOOL_NAMES.contains(&"flash_list"));
    assert!(PLAN_TOOL_NAMES.contains(&"domain_list"));
    assert!(PLAN_TOOL_NAMES.contains(&"domain_files"));

    let tok_plan = duthub_core::agent_access::generate_token();
    let tok_full = duthub_core::agent_access::generate_token();
    let leases = Arc::new(ControlLeaseManager::new(None));
    let access = make_access(
        vec![
            cred_with("plan-reader", &tok_plan, vec![DutAction::Read]),
            cred_with(
                "full-operator",
                &tok_full,
                vec![
                    DutAction::Read,
                    DutAction::SerialWrite,
                    DutAction::Adb,
                    DutAction::Relay,
                    DutAction::Power,
                    DutAction::Reset,
                    DutAction::Flash,
                    DutAction::Capture,
                    DutAction::Probe,
                    DutAction::Hid,
                ],
            ),
        ],
        leases.clone(),
    );
    let state = Arc::new(NodeMockState::new(vec![RecipeStep::PowerCycle], leases));
    let plan_router = duthub_mcp::transport::http_router(state.clone(), Some(access.clone()));
    let user_router = http_router_for_scope(
        state,
        Some(access),
        None,
        EndpointScope::root_domain(),
        Some(Arc::new(NoopNotifier)),
    );

    let (plan_client, t_plan) = connect_client(plan_router, &tok_plan).await;
    let plan_tools = plan_client.list_all_tools().await.unwrap();
    assert_eq!(plan_tools.len(), 17);
    for tool in &plan_tools {
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("plan tool '{}' missing MCP annotations", tool.name));
        assert!(
            ann.read_only_hint.is_some()
                && ann.destructive_hint.is_some()
                && ann.idempotent_hint.is_some()
                && ann.open_world_hint.is_some(),
            "plan tool '{}' must declare all 4 MCP annotation hints: {ann:?}",
            tool.name
        );
    }
    let plan_flash_list = plan_tools
        .iter()
        .find(|t| t.name == "flash_list")
        .expect("flash_list must be exposed on Plan surface");
    let list_ann = plan_flash_list.annotations.as_ref().unwrap();
    assert_eq!(list_ann.read_only_hint, Some(true));
    assert_eq!(list_ann.destructive_hint, Some(false));
    assert_eq!(list_ann.idempotent_hint, Some(true));
    assert!(!plan_tools.iter().any(|t| t.name == "flash_update"));
    assert!(!plan_tools.iter().any(|t| t.name == "flash_reboot"));
    assert!(!plan_tools.iter().any(|t| t.name == "flash_test"));
    let plan_json_len = serde_json::to_vec(&plan_tools).unwrap().len();
    assert!(
        plan_json_len < 48 * 1024,
        "plan tools/list JSON exceeded 48 KiB budget: {plan_json_len} bytes"
    );

    let (full_client, t_full) = connect_client(user_router, &tok_full).await;
    let full_tools = full_client.list_all_tools().await.unwrap();
    assert_eq!(full_tools.len(), 27);
    for tool in &full_tools {
        let ann = tool
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("user tool '{}' missing MCP annotations", tool.name));
        assert!(
            ann.read_only_hint.is_some()
                && ann.destructive_hint.is_some()
                && ann.idempotent_hint.is_some()
                && ann.open_world_hint.is_some(),
            "user tool '{}' must declare all 4 MCP annotation hints: {ann:?}",
            tool.name
        );
    }
    let flash_update = full_tools
        .iter()
        .find(|t| t.name == "flash_update")
        .expect("flash_update must be exposed on User surface");
    let update_ann = flash_update.annotations.as_ref().unwrap();
    assert_eq!(update_ann.read_only_hint, Some(false));
    assert_eq!(update_ann.destructive_hint, Some(true));
    assert_eq!(update_ann.idempotent_hint, Some(false));
    assert!(!full_tools.iter().any(|t| t.name == "flash_reboot"));
    assert!(!full_tools.iter().any(|t| t.name == "flash_test"));
    let full_json_len = serde_json::to_vec(&full_tools).unwrap().len();
    assert!(
        full_json_len < 48 * 1024,
        "full tools/list JSON exceeded 48 KiB budget: {full_json_len} bytes"
    );

    let _ = plan_client.cancel().await;
    let _ = full_client.cancel().await;
    t_plan.abort();
    t_full.abort();
}

#[tokio::test]
async fn dut_node_enforces_union_of_recipe_grants_and_probe_hid_grants() {
    let tok_read = duthub_core::agent_access::generate_token();
    let tok_reset_only = duthub_core::agent_access::generate_token();
    let tok_power = duthub_core::agent_access::generate_token();
    let tok_probe = duthub_core::agent_access::generate_token();
    let tok_hid = duthub_core::agent_access::generate_token();

    let leases = Arc::new(ControlLeaseManager::new(None));
    let access = make_access(
        vec![
            cred_with("reader", &tok_read, vec![DutAction::Read]),
            cred_with(
                "resetter",
                &tok_reset_only,
                vec![DutAction::Read, DutAction::Reset],
            ),
            cred_with("power", &tok_power, vec![DutAction::Read, DutAction::Power]),
            cred_with("probe", &tok_probe, vec![DutAction::Read, DutAction::Probe]),
            cred_with("hid", &tok_hid, vec![DutAction::Read, DutAction::Hid]),
        ],
        leases.clone(),
    );

    let state = Arc::new(NodeMockState::new(vec![RecipeStep::PowerCycle], leases));
    let router = http_router_for_scope(
        state.clone(),
        Some(access),
        None,
        EndpointScope::root_domain(),
        Some(Arc::new(NoopNotifier)),
    );

    let (reader, t1) = connect_client(router.clone(), &tok_read).await;
    let desc = call_tool(
        &reader,
        "dut_node",
        json!({"dutId": "board-a", "action": "describe"}),
    )
    .await
    .expect("describe succeeds with read grant");
    assert_eq!(desc["node"]["dutId"], "board-a");

    let status = call_tool(
        &reader,
        "openocd",
        json!({"dutId": "board-a", "op": "status"}),
    )
    .await
    .expect("openocd status succeeds with read grant");
    assert_eq!(status["op"], "status");

    let err_halt = call_tool(
        &reader,
        "openocd",
        json!({"dutId": "board-a", "op": "halt"}),
    )
    .await
    .expect_err("openocd halt requires probe grant");
    assert!(err_halt.contains("UNAUTHORIZED"), "{err_halt}");

    let err_hid = call_tool(
        &reader,
        "hid",
        json!({"dutId": "board-a", "op": "key_chord", "keys": ["ctrl", "c"]}),
    )
    .await
    .expect_err("hid requires hid grant");
    assert!(err_hid.contains("UNAUTHORIZED"), "{err_hid}");

    // Reset-only token must fail when the planned recipe step requires Power.
    let (resetter, t2) = connect_client(router.clone(), &tok_reset_only).await;
    let err_recipe = call_tool(
        &resetter,
        "dut_node",
        json!({"dutId": "board-a", "action": "run", "recipe": "reboot"}),
    )
    .await
    .expect_err("reboot planned as PowerCycle must deny reset-only token");
    assert!(err_recipe.contains("UNAUTHORIZED"), "{err_recipe}");

    // Power token succeeds.
    let (power, t3) = connect_client(router.clone(), &tok_power).await;
    let run_ok = call_tool(
        &power,
        "dut_node",
        json!({"dutId": "board-a", "action": "run", "recipe": "reboot"}),
    )
    .await
    .expect("power token runs PowerCycle recipe");
    assert_eq!(run_ok["recipe"], "reboot");

    // Probe token succeeds on openocd halt.
    let (probe, t4) = connect_client(router.clone(), &tok_probe).await;
    let halt_ok = call_tool(&probe, "openocd", json!({"dutId": "board-a", "op": "halt"}))
        .await
        .expect("probe token runs openocd halt");
    assert_eq!(halt_ok["op"], "halt");

    // HID token succeeds on key_chord.
    let (hid, t5) = connect_client(router, &tok_hid).await;
    let hid_ok = call_tool(
        &hid,
        "hid",
        json!({"dutId": "board-a", "op": "key_chord", "keys": ["ctrl", "alt", "del"]}),
    )
    .await
    .expect("hid token runs key_chord");
    assert_eq!(hid_ok["reportsSent"], 2);

    for (c, t) in [
        (reader, t1),
        (resetter, t2),
        (power, t3),
        (probe, t4),
        (hid, t5),
    ] {
        c.cancel().await.ok();
        t.abort();
    }
}
