//! End-to-end tests for the virtual `/` workspace MCP tools (`workspace_list`,
//! `workspace_read_text`), `duthub://workspace/{path}` resource reads, and
//! authenticated streaming `GET /workspace/files/{*path}` downloads.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::model::{CallToolRequestParams, ClientConfig, ReadResourceRequestParams};
use rmcp::service::serve_client;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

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

const DUT_ALLOWED_ID: &str = "dut-ws-allowed";
const DUT_ALLOWED_NAME: &str = "BoardAllowed";
const DUT_OTHER_ID: &str = "dut-ws-other";
const DUT_OTHER_NAME: &str = "BoardOther";

struct WorkspaceFixtureState {
    artifact_root: PathBuf,
}

impl McpState for WorkspaceFixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![
            DutSummary {
                dut_id: DUT_ALLOWED_ID.into(),
                name: DUT_ALLOWED_NAME.into(),
                domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
                domain_path: "/".into(),
                source: "fixture".into(),
                port: "COM10".into(),
                baud: 115_200,
            },
            DutSummary {
                dut_id: DUT_OTHER_ID.into(),
                name: DUT_OTHER_NAME.into(),
                domain_id: duthub_core::domain::ROOT_DOMAIN_ID.into(),
                domain_path: "/".into(),
                source: "fixture".into(),
                port: "COM11".into(),
                baud: 115_200,
            },
        ]
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        let name = match dut_id {
            DUT_ALLOWED_ID => DUT_ALLOWED_NAME,
            DUT_OTHER_ID => DUT_OTHER_NAME,
            _ => return None,
        };
        Some(DutInfo {
            dut_id: dut_id.to_owned(),
            name: name.into(),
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
        None
    }

    fn dut_artifact_root(&self) -> Option<PathBuf> {
        Some(self.artifact_root.clone())
    }

    fn serial_write(
        &self,
        _dut_id: &str,
        _text: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("writes are unavailable in the workspace fixture".into())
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
        Err("adb is unavailable in the workspace fixture".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("flash is unavailable in the workspace fixture".into())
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
        Err("control is unavailable in the workspace fixture".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the workspace fixture".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the workspace fixture".into())
    }
}

fn write_bytes(path: &Path, body: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .expect("open fixture file");
    file.write_all(body).expect("write fixture file");
}

fn plant_dut_file(work: &Path, dut_id: &str, dut_name: &str, rel_path: &str, body: &[u8]) {
    let (anchor, _) = duthub_core::dut_artifacts::create_file(work, dut_id, dut_name, "anchor.tmp")
        .expect("create DUT owner marker");
    drop(anchor);
    let dut_dir = work.join(dut_name);
    let _ = std::fs::remove_file(dut_dir.join("anchor.tmp"));
    write_bytes(&dut_dir.join(rel_path), body);
}

struct FixtureTokens {
    reader: String,
    no_grants: String,
}

fn spawn_fixture(work: &Path) -> (ListenerHandle, String, FixtureTokens) {
    let reader = generate_token();
    let no_grants = generate_token();
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents: vec![
            AgentCredential {
                id: "cred-ws-reader".into(),
                listener_id: None,
                agent_name: "ws-reader".into(),
                token: reader.clone(),
                enabled: true,
                scope: EndpointScope::dut(DUT_ALLOWED_ID),
                action_filter: Some(vec![DutAction::Read]),
            },
            AgentCredential {
                id: "cred-ws-empty".into(),
                listener_id: None,
                agent_name: "ws-empty".into(),
                token: no_grants.clone(),
                enabled: true,
                scope: EndpointScope::root_domain(),
                action_filter: Some(Vec::new()),
            },
        ],
        ..Default::default()
    });
    let access = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    let state = Arc::new(WorkspaceFixtureState {
        artifact_root: work.to_path_buf(),
    });
    let handle = spawn_http_listener_loopback(
        state,
        Some(Arc::new(access)),
        None,
        EndpointScope::root_domain(),
    )
    .expect("spawn loopback listener");
    let base = format!("http://{}", handle.endpoint);
    let tokens = FixtureTokens { reader, no_grants };
    (handle, base, tokens)
}

async fn get_workspace_file(
    base: &str,
    token: Option<&str>,
    rel_path: &str,
    range: Option<&str>,
) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let mut request = client.get(format!("{base}/workspace/files/{rel_path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(range) = range {
        request = request.header("Range", range);
    }
    request.send().await.expect("GET workspace file")
}

fn tool_json(result: &rmcp::model::CallToolResult) -> Value {
    let text = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
        .expect("tool result text");
    serde_json::from_str(text).expect("valid JSON tool payload")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_virtual_root_tools_resources_and_http_download_e2e() {
    let work = tempfile::tempdir().expect("tempdir");
    let root = work.path();

    // Public shared workspace files and directories, including non-ASCII/space names.
    let utf8_text = "alpha-\u{4E2D}\u{6587}-beta-\u{1F680}-gamma\nsecond line\n".as_bytes();
    write_bytes(&root.join("README.txt"), b"hello workspace root\n");
    write_bytes(&root.join("shared/docs/guide.md"), utf8_text);
    write_bytes(
        &root.join("shared/\u{4E2D}\u{6587} \u{7B14}\u{8BB0}.txt"),
        b"unicode note\n",
    );
    let binary_blob = vec![0x7f, b'E', b'L', b'F', 0x00, 0x01, 0x02, 0x03, 0xff];
    write_bytes(&root.join("shared/firmware.bin"), &binary_blob);

    // Dot-entries and internal config must remain invisible and unreadable.
    write_bytes(&root.join(".duthub/settings.json"), b"{\"secret\":true}");
    write_bytes(&root.join(".env"), b"SECRET=1");

    // Owned DUT folders: BoardAllowed visible to reader, BoardOther hidden/denied.
    plant_dut_file(
        root,
        DUT_ALLOWED_ID,
        DUT_ALLOWED_NAME,
        "notes.txt",
        b"allowed board note",
    );
    plant_dut_file(
        root,
        DUT_OTHER_ID,
        DUT_OTHER_NAME,
        "secret.txt",
        b"other board secret",
    );

    let (handle, base, tokens) = spawn_fixture(root);

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client"),
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(tokens.reader.clone()),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("connect MCP client");

    // 1) Root listing presents `/` and hides `.duthub`, `.env`, and `BoardOther`.
    let listed = client
        .call_tool(CallToolRequestParams::new("workspace_list"))
        .await
        .expect("workspace_list root");
    let list_json = tool_json(&listed);
    assert_eq!(list_json["root"], "/");
    assert_eq!(list_json["path"], "/");
    let entries = list_json["entries"].as_array().expect("entries array");
    let paths: Vec<&str> = entries.iter().filter_map(|e| e["path"].as_str()).collect();
    assert!(
        paths.contains(&"/README.txt"),
        "missing README.txt: {paths:?}"
    );
    assert!(paths.contains(&"/shared"), "missing shared dir: {paths:?}");
    assert!(
        paths.contains(&"/BoardAllowed"),
        "missing allowed DUT dir: {paths:?}"
    );
    assert!(
        !paths
            .iter()
            .any(|p| p.contains(".duthub") || p.contains(".env")),
        "dot entries must stay hidden: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.contains(DUT_OTHER_NAME)),
        "unauthorized DUT dir must stay hidden: {paths:?}"
    );

    // 2) Recursive listing includes nested files with virtual URLs, not host OS paths.
    let mut rec_args = serde_json::Map::new();
    rec_args.insert("path".into(), json!("/shared"));
    rec_args.insert("recursive".into(), json!(true));
    let listed_shared = client
        .call_tool(CallToolRequestParams::new("workspace_list").with_arguments(rec_args))
        .await
        .expect("workspace_list /shared");
    let shared_json = tool_json(&listed_shared);
    let serialized = shared_json.to_string();
    assert!(
        !serialized.contains(&root.display().to_string()),
        "host path leaked in tool payload: {serialized}"
    );
    let shared_entries = shared_json["entries"].as_array().expect("shared entries");
    let guide_entry = shared_entries
        .iter()
        .find(|e| e["path"] == "/shared/docs/guide.md")
        .expect("guide.md present");
    assert_eq!(
        guide_entry["downloadPath"],
        "/workspace/files/shared/docs/guide.md"
    );
    assert_eq!(
        guide_entry["resourceUri"],
        "duthub://workspace/shared/docs/guide.md"
    );

    // 3) UTF-8 multi-byte pagination splits cleanly along UTF-8 codepoint boundaries.
    let mut read_args_1 = serde_json::Map::new();
    read_args_1.insert("path".into(), json!("/shared/docs/guide.md"));
    read_args_1.insert("offset".into(), json!(0));
    read_args_1.insert("maxBytes".into(), json!(8));
    let chunk1 = tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("workspace_read_text").with_arguments(read_args_1),
            )
            .await
            .expect("read chunk 1"),
    );
    let bytes1 = chunk1["bytesRead"].as_u64().expect("bytesRead");
    assert!(bytes1 > 0 && bytes1 <= 8);
    assert_eq!(chunk1["eof"], false);
    let next_offset = chunk1["nextOffset"].as_u64().expect("nextOffset");

    let mut read_args_2 = serde_json::Map::new();
    read_args_2.insert("path".into(), json!("/shared/docs/guide.md"));
    read_args_2.insert("offset".into(), json!(next_offset));
    read_args_2.insert("maxBytes".into(), json!(1024));
    let chunk2 = tool_json(
        &client
            .call_tool(
                CallToolRequestParams::new("workspace_read_text").with_arguments(read_args_2),
            )
            .await
            .expect("read chunk 2"),
    );
    assert_eq!(chunk2["eof"], true);
    let reassembled = format!(
        "{}{}",
        chunk1["text"].as_str().expect("text1"),
        chunk2["text"].as_str().expect("text2")
    );
    assert_eq!(reassembled.as_bytes(), utf8_text);

    // 4) Binary NUL files reject text reads.
    let mut bin_args = serde_json::Map::new();
    bin_args.insert("path".into(), json!("/shared/firmware.bin"));
    let bin_err = client
        .call_tool(CallToolRequestParams::new("workspace_read_text").with_arguments(bin_args))
        .await
        .expect_err("binary file must be rejected by workspace_read_text");
    assert_ne!(bin_err.to_string(), "");

    // 5) Confinement rejects traversal, dotfiles, drive letters, ADS, reserved names, and unauthorized DUT dirs.
    for hostile in [
        "../outside.txt",
        "/../../etc/passwd",
        "/.duthub/settings.json",
        "/.env",
        "/C:/Windows/System32/drivers/etc/hosts",
        r"/shared\docs\guide.md",
        "/README.txt:stream",
        "/CON",
        &format!("/{DUT_OTHER_NAME}/secret.txt"),
    ] {
        let mut args = serde_json::Map::new();
        args.insert("path".into(), json!(hostile));
        let err = client
            .call_tool(CallToolRequestParams::new("workspace_read_text").with_arguments(args))
            .await;
        assert!(
            err.is_err(),
            "hostile path {hostile} must be rejected by workspace_read_text"
        );
    }

    // 6) MCP Resource reads under duthub://workspace/{path} work for text and binary.
    let res_text = client
        .read_resource(ReadResourceRequestParams::new(
            "duthub://workspace/shared/docs/guide.md",
        ))
        .await
        .expect("read text resource");
    assert_eq!(res_text.contents.len(), 1);

    let res_bin = client
        .read_resource(ReadResourceRequestParams::new(
            "duthub://workspace/shared/firmware.bin",
        ))
        .await
        .expect("read binary resource");
    assert_eq!(res_bin.contents.len(), 1);

    // Percent-encoded resourceUri for non-ASCII / space filename round-trips via read_resource.
    let unicode_entry = shared_entries
        .iter()
        .find(|e| e["name"] == "\u{4E2D}\u{6587} \u{7B14}\u{8BB0}.txt")
        .expect("unicode note entry present");
    let unicode_uri = unicode_entry["resourceUri"]
        .as_str()
        .expect("unicode resourceUri");
    assert!(
        unicode_uri.contains("%20") && unicode_uri.contains("%E4%B8%AD"),
        "resourceUri must be percent-encoded: {unicode_uri}"
    );
    let res_unicode = client
        .read_resource(ReadResourceRequestParams::new(unicode_uri))
        .await
        .expect("read percent-encoded workspace resource");
    assert_eq!(res_unicode.contents.len(), 1);

    client.cancel().await.expect("cancel MCP client");

    // 7) HTTP download checks: forced Bearer, zero-grant 403, confinement, 200 SHA-256, and 206 Range.
    let anon = get_workspace_file(&base, None, "shared/firmware.bin", None).await;
    assert_eq!(anon.status().as_u16(), 401);

    let denied =
        get_workspace_file(&base, Some(&tokens.no_grants), "shared/firmware.bin", None).await;
    assert_eq!(denied.status().as_u16(), 403);

    let other_dut = get_workspace_file(
        &base,
        Some(&tokens.reader),
        &format!("{DUT_OTHER_NAME}/secret.txt"),
        None,
    )
    .await;
    assert!(matches!(other_dut.status().as_u16(), 403 | 404));

    let dot_file =
        get_workspace_file(&base, Some(&tokens.reader), ".duthub/settings.json", None).await;
    assert!(matches!(dot_file.status().as_u16(), 400 | 403));

    let full = get_workspace_file(&base, Some(&tokens.reader), "shared/firmware.bin", None).await;
    assert_eq!(full.status().as_u16(), 200);
    let expected_sha = {
        let mut h = Sha256::new();
        h.update(&binary_blob);
        duthub_core::util::hex_lower(&h.finalize())
    };
    assert_eq!(
        full.headers()
            .get("x-content-sha256")
            .and_then(|v| v.to_str().ok()),
        Some(expected_sha.as_str())
    );
    let body = full.bytes().await.expect("full body bytes");
    assert_eq!(body.as_ref(), binary_blob.as_slice());

    let partial = get_workspace_file(
        &base,
        Some(&tokens.reader),
        "shared/firmware.bin",
        Some("bytes=2-5"),
    )
    .await;
    assert_eq!(partial.status().as_u16(), 206);
    let slice = partial.bytes().await.expect("partial body bytes");
    assert_eq!(slice.as_ref(), &binary_blob[2..=5]);

    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dut_dedicated_listener_confines_workspace_to_bound_dut_only() {
    let work = tempfile::tempdir().expect("tempdir");
    let root = work.path();

    write_bytes(&root.join("README.txt"), b"root file");
    write_bytes(&root.join("shared/guide.md"), b"shared guide");
    plant_dut_file(
        root,
        DUT_ALLOWED_ID,
        DUT_ALLOWED_NAME,
        "notes.txt",
        b"dut ok",
    );
    plant_dut_file(
        root,
        DUT_OTHER_ID,
        DUT_OTHER_NAME,
        "secret.txt",
        b"other dut",
    );

    let token = generate_token();
    let listener_id = "listener-dut-allowed";
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        listeners: vec![duthub_core::agent_access::AgentListener {
            id: listener_id.into(),
            port: 0,
            scope: EndpointScope::dut(DUT_ALLOWED_ID),
        }],
        agents: vec![AgentCredential {
            id: "cred-dut-allowed".into(),
            listener_id: Some(listener_id.into()),
            agent_name: "dut-allowed".into(),
            token: token.clone(),
            enabled: true,
            scope: EndpointScope::dut(DUT_ALLOWED_ID),
            action_filter: None,
        }],
        ..Default::default()
    });
    let access = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    let state = Arc::new(WorkspaceFixtureState {
        artifact_root: root.to_path_buf(),
    });
    let handle = spawn_http_listener_loopback(
        state,
        Some(Arc::new(access)),
        Some(Arc::from(listener_id)),
        EndpointScope::dut(DUT_ALLOWED_ID),
    )
    .expect("spawn DUT-dedicated loopback listener");
    let base = format!("http://{}", handle.endpoint);

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client"),
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(token.clone()),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("connect dedicated MCP client");

    let listed = tool_json(
        &client
            .call_tool(CallToolRequestParams::new("workspace_list"))
            .await
            .expect("workspace_list root on dedicated endpoint"),
    );
    let paths: Vec<&str> = listed["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(paths, vec![format!("/{DUT_ALLOWED_NAME}").as_str()]);

    for denied in [
        "/README.txt",
        "/shared/guide.md",
        &format!("/{DUT_OTHER_NAME}/secret.txt"),
    ] {
        let mut args = serde_json::Map::new();
        args.insert("path".into(), json!(denied));
        assert!(
            client
                .call_tool(CallToolRequestParams::new("workspace_read_text").with_arguments(args))
                .await
                .is_err(),
            "dedicated endpoint must deny {denied}"
        );
        let rel = denied.strip_prefix('/').unwrap_or(denied);
        assert!(
            client
                .read_resource(ReadResourceRequestParams::new(format!(
                    "duthub://workspace/{rel}"
                )))
                .await
                .is_err(),
            "dedicated endpoint resource read must deny {denied}"
        );
        let resp = get_workspace_file(&base, Some(&token), rel, None).await;
        assert_eq!(
            resp.status().as_u16(),
            403,
            "dedicated endpoint HTTP download must forbid {denied}"
        );
    }

    let mut ok_args = serde_json::Map::new();
    ok_args.insert(
        "path".into(),
        json!(format!("/{DUT_ALLOWED_NAME}/notes.txt")),
    );
    let ok = tool_json(
        &client
            .call_tool(CallToolRequestParams::new("workspace_read_text").with_arguments(ok_args))
            .await
            .expect("bound DUT file must remain readable"),
    );
    assert_eq!(ok["text"], "dut ok");

    let ok_http = get_workspace_file(
        &base,
        Some(&token),
        &format!("{DUT_ALLOWED_NAME}/notes.txt"),
        None,
    )
    .await;
    assert_eq!(ok_http.status().as_u16(), 200);
    assert_eq!(ok_http.text().await.unwrap(), "dut ok");

    client.cancel().await.expect("cancel MCP client");
    assert!(handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)));
}
