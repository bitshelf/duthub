//! Streamable HTTP long-session IO-tool responsiveness and SEP-1699 resume
//! recovery tests.
//!
//! Regression coverage for the reported hang: after many calls in one MCP
//! session, large IO-tool responses (`log_segment_read`, `resources/read`,
//! `log_export`) must keep arriving on their POST SSE streams, and a client
//! that abandons a POST stream mid-response must be able to recover the
//! generated response with a `Last-Event-ID` resume instead of hanging until
//! its own timeout.
//!
//! Everything runs on an ephemeral loopback listener with an in-memory
//! fixture state and a real log archive; no serial hardware is touched.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResponse, ClientConfig};
use rmcp::service::serve_client;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, DutAction, EndpointScope,
    generate_token,
};
use duthub_core::audit::AuditSink;
use duthub_core::lease::ControlLeaseManager;
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DutInfo, DutSummary, LogReadResult, McpState,
    ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::{ListenerHandle, spawn_http_listener_loopback};

const TEST_DUT_ID: &str = "dut-io";
const SEGMENT_TEXT_BYTES: usize = 160 * 1024;

/// Minimal state source: an archived log segment on disk, no live session.
struct IoFixtureState {
    log_dir: PathBuf,
}

impl IoFixtureState {
    fn new(log_dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { log_dir })
    }
}

impl McpState for IoFixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![DutSummary {
            dut_id: TEST_DUT_ID.into(),
            name: "Io Fixture".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "fixture".into(),
            port: "COM0".into(),
            baud: 115_200,
        }]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        if dut_id != TEST_DUT_ID {
            return None;
        }
        Some(DutInfo {
            dut_id: dut_id.to_owned(),
            name: "Io Fixture".into(),
            domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
            domain_path: "/".into(),
            source: "fixture".into(),
            serial: SerialBindInfo::default(),
            adb_serial: None,
            relay: None,
            captures: Vec::new(),
            mcp_label: None,
            session_lines: None,
        })
    }

    fn serial_read(&self, _dut_id: &str, _since_seq: u64, _limit: usize) -> Option<LogReadResult> {
        // No live session: IO tools fall back to the archived segment.
        None
    }

    fn log_archive_dir(&self) -> Option<PathBuf> {
        Some(self.log_dir.clone())
    }

    fn serial_write(
        &self,
        _dut_id: &str,
        _text: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("writes are unavailable in the IO fixture".into())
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
        Err("adb is unavailable in the IO fixture".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("flash is unavailable in the IO fixture".into())
    }

    fn approval_issue(
        &self,
        _dut_id: &str,
        _action: &str,
        _args_json: &str,
    ) -> ApprovalIssueResult {
        ApprovalIssueResult {
            token: String::new(),
            dut_id: String::new(),
            action: String::new(),
            expires_in_secs: 0,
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
            kind: duthub_core::ApprovalError::Missing,
        })
    }

    fn control_power(
        &self,
        _dut_id: &str,
        _on: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the IO fixture".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the IO fixture".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the IO fixture".into())
    }
}

/// Write one large deterministic log segment into `<work>/logs/<folder>/`.
fn plant_segment(work_dir: &Path) -> String {
    use std::fmt::Write as _;
    let folder = work_dir.join("logs").join("Io Fixture");
    std::fs::create_dir_all(&folder).expect("create log folder");
    let filename = format!(
        "{}0001-0001.log",
        duthub_core::log_archive::archive_prefix(TEST_DUT_ID)
    );
    let mut text = String::with_capacity(SEGMENT_TEXT_BYTES);
    for seq in 0.. {
        let _ = writeln!(text, "boot line {seq:06} deterministic fixture payload");
        if text.len() >= SEGMENT_TEXT_BYTES {
            break;
        }
    }
    std::fs::write(folder.join(&filename), text.as_bytes()).expect("write segment");
    format!("Io Fixture/{filename}")
}

fn access_context() -> (Arc<AccessContext>, String) {
    let token = generate_token();
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents: vec![AgentCredential {
            id: "cred-io".into(),
            listener_id: None,
            agent_name: "io-fixture-agent".into(),
            token: token.clone(),
            enabled: true,
            scope: EndpointScope::dut(TEST_DUT_ID),
            action_filter: Some(vec![DutAction::Read]),
        }],
        ..Default::default()
    });
    let ctx = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    (Arc::new(ctx), token)
}

fn spawn_fixture_listener(state: Arc<IoFixtureState>) -> (ListenerHandle, String, String) {
    let (access, token) = access_context();
    let handle =
        spawn_http_listener_loopback(state, Some(access), None, EndpointScope::root_domain())
            .expect("spawn loopback listener");
    let endpoint = format!("http://{}/mcp", handle.endpoint);
    (handle, endpoint, token)
}

async fn call_tool(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let params = CallToolRequestParams::new(tool.to_owned())
        .with_arguments(args.as_object().cloned().unwrap_or_default());
    let response = client
        .call_tool_once(params)
        .await
        .map_err(|e| e.to_string())?;
    let CallToolResponse::Complete(result) = response else {
        return Err("unexpected intermediate response".into());
    };
    if result.is_error == Some(true) {
        return Err(format!("{:?}", result.content));
    }
    Ok(result.structured_content.unwrap_or(Value::Null))
}

/// Parse `text/event-stream` blocks carrying data into `(id, data)` pairs.
/// Priming-only events (an empty `data:` line plus `retry:`) are skipped.
fn parse_sse_events(raw: &str) -> Vec<(Option<String>, String)> {
    raw.split("\n\n")
        .filter_map(|block| {
            let mut id = None;
            let mut data = String::new();
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("id:") {
                    id = Some(value.trim().to_owned());
                } else if let Some(value) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value.trim_start());
                }
            }
            (!data.is_empty()).then_some((id, data))
        })
        .collect()
}

/// Extract the `id:` field of one raw SSE event block, if present.
fn event_id_of_block(block: &str) -> Option<String> {
    block
        .lines()
        .find_map(|line| line.strip_prefix("id:"))
        .map(|value| value.trim().to_owned())
}

/// Split a raw SSE buffer at complete event boundaries.
fn split_complete_events(buffer: &str) -> (Vec<String>, String) {
    let mut events = Vec::new();
    let mut rest = buffer;
    while let Some(pos) = rest.find("\n\n") {
        let (event, remainder) = rest.split_at(pos + 2);
        events.push(event.to_owned());
        rest = remainder;
    }
    (events, rest.to_owned())
}

/// Read the first complete SSE event of a streaming response, returning its
/// event id and leaving the rest of the stream untouched (the caller drops
/// the response, simulating a client abandoning the POST mid-stream).
async fn first_event_id(response: reqwest::Response) -> Option<String> {
    let mut buffer = String::new();
    let mut stream = response;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match stream.chunk().await {
            Ok(Some(chunk)) => {
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                let (events, _rest) = split_complete_events(&buffer);
                if let Some(event) = events.first() {
                    return event_id_of_block(event);
                }
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    None
}

fn jsonrpc_response_id(data: &str) -> Option<Value> {
    serde_json::from_str::<Value>(data)
        .ok()
        .and_then(|parsed| parsed.get("id").cloned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_session_sustained_io_tool_calls_stay_responsive() {
    let work = tempfile::tempdir().expect("tempdir");
    let segment_id = plant_segment(work.path());
    let state = IoFixtureState::new(work.path().to_path_buf());
    let (handle, endpoint, token) = spawn_fixture_listener(state);

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("http client"),
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("connect");

    // One long-lived session issuing 36 mixed calls: light listings
    // interleaved with the large IO-tool responses that hit the reported hang.
    let mut segment_text_bytes = 0usize;
    for round in 0..12 {
        let listed = call_tool(&client, "dut_list", json!({}))
            .await
            .expect("dut_list must answer in the same session");
        assert!(
            listed.to_string().contains(TEST_DUT_ID),
            "round {round}: dut_list must still see the DUT"
        );

        let segments = call_tool(&client, "log_segments", json!({"dutId": TEST_DUT_ID}))
            .await
            .expect("log_segments must answer in the same session");
        let archived_id = segments["segments"][0]["id"]
            .as_str()
            .expect("segment id present")
            .to_owned();
        assert_eq!(archived_id, segment_id, "round {round}");

        let page = call_tool(
            &client,
            "log_segment_read",
            json!({"dutId": TEST_DUT_ID, "segmentId": archived_id, "offset": round * 4096}),
        )
        .await
        .expect("large log_segment_read must answer in the same session");
        let page_text = page["text"].as_str().expect("segment text present");
        assert!(
            page_text.len() >= 32 * 1024,
            "round {round}: segment page must be a large IO response, got {} bytes",
            page_text.len()
        );
        segment_text_bytes += page_text.len();

        let resource = client
            .read_resource(rmcp::model::ReadResourceRequestParams::new(format!(
                "duthub://dut/{TEST_DUT_ID}/logs/{archived_id}"
            )))
            .await
            .expect("resources/read must answer in the same session");
        assert!(
            !resource.contents.is_empty(),
            "round {round}: log resource must return contents"
        );

        let export = call_tool(&client, "log_export", json!({"dutId": TEST_DUT_ID}))
            .await
            .expect("log_export must answer in the same session");
        assert_eq!(export["ok"], json!(true), "round {round}");
        assert!(
            export["inlineText"].as_str().is_some_and(|t| !t.is_empty()),
            "round {round}: small export must be inlined"
        );
    }
    assert!(
        segment_text_bytes > 128 * 1024,
        "the sustained loop must have pulled large IO responses repeatedly"
    );

    client.cancel().await.expect("cancel client");
    assert!(
        handle.shutdown_and_join_with_timeout(Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_post_response_recovers_via_last_event_id() {
    let work = tempfile::tempdir().expect("tempdir");
    plant_segment(work.path());
    let state = IoFixtureState::new(work.path().to_path_buf());
    let (handle, endpoint, token) = spawn_fixture_listener(state);

    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");

    // 1. Negotiate a legacy (2025-06-18) session with a session id.
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "sse-recovery-test", "version": "0"}
        }
    });
    let response = http
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .bearer_auth(&token)
        .body(initialize.to_string())
        .send()
        .await
        .expect("initialize POST");
    assert_eq!(response.status(), 200, "initialize must be accepted");
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|value| value.to_str().ok())
        .expect("session id header")
        .to_owned();
    let events = parse_sse_events(&response.text().await.expect("initialize stream"));
    assert!(
        events
            .iter()
            .any(|(_, data)| { jsonrpc_response_id(data).is_some_and(|id| id == json!(1)) }),
        "initialize response must arrive on the POST stream"
    );

    let post_call = |_id: i64, body: Value| {
        let http = &http;
        let endpoint = &endpoint;
        let token = &token;
        let session_id = &session_id;
        async move {
            http.post(endpoint)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream")
                .header("Mcp-Session-Id", session_id)
                .header("MCP-Protocol-Version", "2025-06-18")
                .bearer_auth(token)
                .body(body.to_string())
                .send()
                .await
                .expect("call POST")
        }
    };

    // 2. Start a large IO-tool call, read only the SSE priming event, then
    //    abandon the POST stream the way the failing clients do.
    let call = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "log_segment_read",
            "arguments": {"dutId": TEST_DUT_ID, "segmentId": format!("Io Fixture/{}0001-0001.log", duthub_core::log_archive::archive_prefix(TEST_DUT_ID)), "offset": 0}
        }
    });
    let response = post_call(7, call).await;
    assert_eq!(
        response.status(),
        200,
        "tools/call must open its SSE stream"
    );
    let priming_id = first_event_id(response)
        .await
        .expect("POST stream must carry an SSE event id before the response");
    // Give the handler time to finish so the response event is persisted in
    // the resume store even though the POST connection is abandoned.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 3. Reconnect with Last-Event-ID and replay the missed response.
    let mut recovered: Option<String> = None;
    for _ in 0..20 {
        let resume = http
            .get(&endpoint)
            .header("Accept", "text/event-stream")
            .header("Mcp-Session-Id", &session_id)
            .header("Last-Event-ID", &priming_id)
            .bearer_auth(&token)
            .send()
            .await
            .expect("resume GET");
        assert_eq!(resume.status(), 200, "resume must be admitted");
        let body = resume.text().await.expect("resume stream body");
        let replayed = parse_sse_events(&body);
        if let Some((_, data)) = replayed
            .into_iter()
            .find(|(_, data)| jsonrpc_response_id(data).is_some_and(|id| id == json!(7)))
        {
            recovered = Some(data);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let data = recovered.expect("abandoned POST response must be recoverable via Last-Event-ID");
    let recovered_json: Value =
        serde_json::from_str(&data).expect("replayed event carries valid JSON-RPC");
    let text = recovered_json["result"]["structuredContent"]["text"]
        .as_str()
        .or_else(|| recovered_json["result"]["content"][0]["text"].as_str())
        .expect("replayed response carries the log text");
    assert!(
        text.len() >= 32 * 1024,
        "the recovered response must be the large IO payload, got {} bytes",
        text.len()
    );

    // 4. The session stays healthy afterwards: a follow-up call answers on its
    //    own POST stream as usual.
    let follow_up = post_call(
        8,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {"name": "dut_list", "arguments": {}}
        }),
    )
    .await;
    assert_eq!(follow_up.status(), 200);
    let body = follow_up.text().await.expect("follow-up stream");
    assert!(
        parse_sse_events(&body)
            .into_iter()
            .any(|(_, data)| { jsonrpc_response_id(&data).is_some_and(|id| id == json!(8)) }),
        "the session must keep answering calls after a resume"
    );

    assert!(
        handle.shutdown_and_join_with_timeout(Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_of_a_fresh_session_reports_missing_event_id() {
    let work = tempfile::tempdir().expect("tempdir");
    let state = IoFixtureState::new(work.path().to_path_buf());
    let (handle, endpoint, token) = spawn_fixture_listener(state);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "sse-recovery-test", "version": "0"}
        }
    });
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let response = http
        .post(&endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .bearer_auth(&token)
        .body(initialize.to_string())
        .send()
        .await
        .expect("initialize POST");
    assert_eq!(response.status(), 200);
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|value| value.to_str().ok())
        .expect("session id header")
        .to_owned();
    let _ = response.text().await;

    // A resume for an event id this session never produced must come back as
    // a clean 200 with an empty stream (no events), not an error loop.
    let resume = http
        .get(&endpoint)
        .header("Accept", "text/event-stream")
        .header("Mcp-Session-Id", &session_id)
        .header("Last-Event-ID", "duthub-9999")
        .bearer_auth(&token)
        .send()
        .await
        .expect("resume GET");
    assert_eq!(
        resume.status(),
        200,
        "resume must not error the EventSource"
    );
    let body = resume.text().await.expect("resume stream body");
    assert!(
        parse_sse_events(&body).is_empty(),
        "an unknown event id must replay nothing: {body}"
    );

    assert!(
        handle.shutdown_and_join_with_timeout(Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}
