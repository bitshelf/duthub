#![forbid(unsafe_code)]

//! DUT folder ownership through the MCP surface: a folder owned by another DUT
//! answers with a coded error that names the folder and its owner and asks the
//! host to raise the operator decision, while `agent_feedback` keeps the entry.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResponse, ClientConfig};
use rmcp::service::{RunningService, serve_client};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};

use duthub_core::agent_access::{
    AgentAccessSettings, AgentCredential, AgentListener, DutAction, EndpointScope,
};
use duthub_core::audit::AuditSink;
use duthub_core::lease::ControlLeaseManager;
use duthub_core::util::lock_unpoisoned;
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::notify::{NotifyOutcome, NotifyRequest, UserNotifier};
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DutInfo, DutSummary, LogReadResult, McpState,
    ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::http_router_for_scope;

/// One decision the MCP layer asked the host to raise.
type Raised = (String, String, String);

struct FixtureState {
    artifact_root: PathBuf,
    /// Folder-ownership decisions the MCP layer asked the host to raise.
    raised: Mutex<Vec<Raised>>,
    /// What the host answers when asked: whether the operator is being told.
    notified: bool,
}

impl McpState for FixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![DutSummary {
            dut_id: "dut-a".into(),
            name: "Alpha".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "idle".into(),
            port: "COM30".into(),
            baud: 115_200,
        }]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        (dut_id == "dut-a").then(|| DutInfo {
            dut_id: dut_id.into(),
            name: "Alpha".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "idle".into(),
            serial: SerialBindInfo {
                host: "local".into(),
                port: "COM30".into(),
                baud: 115_200,
                format: "8N1".into(),
            },
            adb_serial: None,
            relay: None,
            captures: Vec::new(),
            mcp_label: None,
            session_lines: None,
        })
    }

    fn serial_read(&self, dut_id: &str, since_seq: u64, _limit: usize) -> Option<LogReadResult> {
        Some(LogReadResult {
            dut_id: dut_id.into(),
            session_id: None,
            last_seq: since_seq,
            lines: Vec::new(),
        })
    }

    fn dut_artifact_root(&self) -> Option<PathBuf> {
        Some(self.artifact_root.clone())
    }

    fn report_dut_dir_orphan(&self, dut_id: &str, directory: &str, owner: &str) -> bool {
        lock_unpoisoned(&self.raised).push((dut_id.into(), directory.into(), owner.into()));
        self.notified
    }

    fn serial_write(
        &self,
        _dut_id: &str,
        _text: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("fixture is read-only".into())
    }

    fn adb_list(&self) -> Vec<AdbDeviceDto> {
        Vec::new()
    }

    fn adb_shell(
        &self,
        _dut_id: &str,
        _argv: &[String],
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        Err("fixture is read-only".into())
    }

    fn control_power(
        &self,
        _dut_id: &str,
        _on: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("fixture is read-only".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("fixture is read-only".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("fixture is read-only".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("fixture is read-only".into())
    }

    fn approval_issue(&self, dut_id: &str, action: &str, _args_json: &str) -> ApprovalIssueResult {
        ApprovalIssueResult {
            token: "apr-fixture".into(),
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
        Err(ApprovalErr {
            kind: duthub_core::ApprovalError::Unknown,
        })
    }
}

/// Host notifier that accepts every notice, so the listener exposes
/// `agent_feedback`.
struct AcceptingNotifier;

impl UserNotifier for AcceptingNotifier {
    fn notify(&self, _request: &NotifyRequest) -> NotifyOutcome {
        NotifyOutcome::Queued
    }
}

/// A workspace whose `Alpha` folder belongs to another DUT than the configured
/// `dut-a`, which is also named `Alpha`.
fn workspace(notified: bool) -> (tempfile::TempDir, Arc<FixtureState>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut file, _) =
        duthub_core::dut_artifacts::create_file(dir.path(), "dut-other", "Alpha", "a.txt")
            .expect("claim the folder");
    file.write_all(b"alpha").expect("write artifact");
    drop(file);
    let state = Arc::new(FixtureState {
        artifact_root: dir.path().to_path_buf(),
        raised: Mutex::new(Vec::new()),
        notified,
    });
    (dir, state)
}

async fn connect(
    state: Arc<FixtureState>,
    token: &str,
) -> (
    RunningService<rmcp::RoleClient, ClientConfig>,
    tokio::task::JoinHandle<()>,
) {
    let access = AccessContext::new(
        duthub_core::AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: true,
            agents: vec![AgentCredential {
                id: "cred-a".into(),
                listener_id: Some("listener-a".into()),
                agent_name: "bound-agent".into(),
                token: token.into(),
                enabled: true,
                scope: EndpointScope::dut("dut-a"),
                action_filter: Some(vec![DutAction::Read]),
            }],
            listeners: vec![AgentListener {
                id: "listener-a".into(),
                port: 0,
                scope: EndpointScope::dut("dut-a"),
            }],
            ..Default::default()
        }),
        Arc::new(ControlLeaseManager::new(None)),
        AuditSink::memory(),
    );
    let router = http_router_for_scope(
        state,
        Some(Arc::new(access)),
        Some(Arc::from("listener-a")),
        EndpointScope::dut("dut-a"),
        Some(Arc::new(AcceptingNotifier)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token.to_string()),
    );
    let client = tokio::time::timeout(
        Duration::from_secs(10),
        serve_client(ClientConfig::default(), transport),
    )
    .await
    .expect("client init timeout")
    .expect("client init");
    (client, task)
}

async fn call(
    client: &RunningService<rmcp::RoleClient, ClientConfig>,
    name: &str,
    arguments: Value,
) -> Result<Value, rmcp::ErrorData> {
    let params = CallToolRequestParams::new(name.to_string())
        .with_arguments(arguments.as_object().expect("object args").clone());
    match client.call_tool_once(params).await {
        Ok(CallToolResponse::Complete(result)) if result.is_error.unwrap_or(false) => {
            Err(rmcp::ErrorData::internal_error(format!("{result:?}"), None))
        }
        Ok(CallToolResponse::Complete(result)) => {
            Ok(result.structured_content.unwrap_or(Value::Null))
        }
        Ok(other) => Err(rmcp::ErrorData::internal_error(
            format!("unexpected tool response: {other:?}"),
            None,
        )),
        Err(rmcp::service::ServiceError::McpError(error)) => Err(error),
        Err(other) => Err(rmcp::ErrorData::internal_error(other.to_string(), None)),
    }
}

#[tokio::test]
async fn folder_conflict_is_a_coded_error_that_asks_the_operator() {
    let token = duthub_core::agent_access::generate_token();
    let (_dir, state) = workspace(true);
    let (client, task) = connect(state.clone(), &token).await;

    // `dut_files` defaults to the bound DUT; `dut_file_read` needs the explicit id.
    for (tool, arguments) in [
        ("dut_files", json!({ "category": "feedback" })),
        (
            "dut_file_read",
            json!({ "dutId": "dut-a", "fileId": "a.txt" }),
        ),
    ] {
        let error = call(&client, tool, arguments).await.expect_err(tool);
        assert_eq!(error.code, rmcp::model::ErrorCode(-32000));
        assert!(
            error.message.contains("DUT_DIR_OWNED_BY_ANOTHER"),
            "{tool} message: {}",
            error.message
        );
        let data = error.data.expect("coded error data");
        assert_eq!(data["code"], "DUT_DIR_OWNED_BY_ANOTHER");
        assert_eq!(data["directory"], "Alpha");
        assert_eq!(data["ownerDutId"], "dut-other");
        assert_eq!(data["humanNotified"], true);
    }
    let raised = vec![
        (
            "dut-a".to_owned(),
            "Alpha".to_owned(),
            "dut-other".to_owned(),
        ),
        (
            "dut-a".to_owned(),
            "Alpha".to_owned(),
            "dut-other".to_owned(),
        ),
    ];
    assert_eq!(*lock_unpoisoned(&state.raised), raised);

    // Feedback is kept even though the DUT folder is closed.
    let data = call(
        &client,
        "agent_feedback",
        json!({
            "category": "bug",
            "severity": "high",
            "title": "Folder conflict",
            "detail": "dut_files is rejected."
        }),
    )
    .await
    .expect("agent_feedback");
    assert_eq!(data["ok"], true);
    assert_eq!(data["dutId"], "dut-a");
    assert_eq!(data["stored"], "workspace");
    assert!(data["resourceUri"].is_null());
    let file_id = data["fileId"].as_str().expect("file id");
    assert!(file_id.starts_with("feedback/"));
    assert!(
        state.artifact_root.join(file_id).is_file(),
        "feedback must exist in the workspace folder"
    );
    assert_eq!(lock_unpoisoned(&state.raised).len(), raised.len() + 1);

    drop(client);
    task.abort();
}

#[tokio::test]
async fn human_notified_reports_what_the_host_answered() {
    let token = duthub_core::agent_access::generate_token();
    let (_dir, state) = workspace(false);
    let (client, task) = connect(state.clone(), &token).await;

    let error = call(&client, "dut_files", json!({ "category": "feedback" }))
        .await
        .expect_err("dut_files must report the conflict");
    let data = error.data.expect("coded error data");
    assert_eq!(data["humanNotified"], false);
    assert_eq!(lock_unpoisoned(&state.raised).len(), 1);

    drop(client);
    task.abort();
}
