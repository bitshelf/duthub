//! Handler-level tests for `GET /dut/{dutId}/logs/export` (plain and gzip):
//! successful exports disclose segment metadata in headers, and failures or
//! skipped segments surface their sanitized reason instead of a bare
//! `log_export_failed` 500.
//!
//! The unreadable-segment cases hold an exclusive handle on a planted segment
//! file (Windows-only sharing semantics), which deterministically reproduces
//! the failure mode where an archived segment disappears or becomes unreadable
//! between the export snapshot and the read (e.g. quota rotation). No serial
//! hardware is involved.

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(windows)]
use serde_json::Value;

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, DutAction, DutGrant, generate_token,
};
use duthub_core::audit::AuditSink;
use duthub_core::lease::ControlLeaseManager;
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DutInfo, DutSummary, LogReadResult, McpState,
    ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::ListenerHandle;

const TEST_DUT_ID: &str = "dut-io";

/// Minimal state source: an archived log segment directory, no live session.
struct ExportFixtureState {
    log_dir: PathBuf,
}

impl McpState for ExportFixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![DutSummary {
            dut_id: TEST_DUT_ID.into(),
            name: "Export Fixture".into(),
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
            name: "Export Fixture".into(),
            source: "fixture".into(),
            serial: SerialBindInfo::default(),
            adb_serial: None,
            relay: None,
            mcp_label: None,
            session_lines: None,
        })
    }

    fn serial_read(&self, _dut_id: &str, _since_seq: u64, _limit: usize) -> Option<LogReadResult> {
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
        Err("writes are unavailable in the export fixture".into())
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
        Err("adb is unavailable in the export fixture".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("flash is unavailable in the export fixture".into())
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
        Err("control is unavailable in the export fixture".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the export fixture".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the export fixture".into())
    }
}

/// Plant one archived segment and return its file path.
fn plant_segment(work: &Path, seq: u32, body: &[u8]) -> PathBuf {
    use std::io::Write as _;
    let folder = work.join("logs").join("Export Fixture");
    std::fs::create_dir_all(&folder).expect("create log folder");
    let filename = format!(
        "{}0001-{seq:04}.log",
        duthub_core::log_archive::archive_prefix(TEST_DUT_ID)
    );
    let path = folder.join(&filename);
    let mut file = std::fs::File::create(&path).expect("create segment");
    file.write_all(body).expect("write segment");
    path
}

fn spawn_fixture(work: &Path) -> (ListenerHandle, String, String) {
    let token = generate_token();
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents: vec![AgentCredential {
            id: "cred-export".into(),
            listener_id: None,
            agent_name: "export-fixture-agent".into(),
            token: token.clone(),
            enabled: true,
            grants: vec![DutGrant {
                dut_id: TEST_DUT_ID.into(),
                actions: vec![DutAction::Read],
            }],
        }],
        ..Default::default()
    });
    let access = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    let state = Arc::new(ExportFixtureState {
        log_dir: work.to_path_buf(),
    });
    let handle = duthub_mcp::transport::spawn_http_listener_loopback(
        state,
        Some(Arc::new(access)),
        None,
        None,
    )
    .expect("spawn loopback listener");
    // Transfer routes are mounted on the listener root, not under /mcp.
    let base = format!("http://{}", handle.endpoint);
    (handle, base, token)
}

async fn get_export(endpoint: &str, token: &str, query: &str) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    let url = if query.is_empty() {
        format!("{endpoint}/dut/{TEST_DUT_ID}/logs/export")
    } else {
        format!("{endpoint}/dut/{TEST_DUT_ID}/logs/export?{query}")
    };
    client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("export GET")
}

#[tokio::test]
async fn export_serves_plain_and_gzip_with_segment_headers() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let work = tempfile::tempdir().expect("tempdir");
    let prefix = duthub_core::log_archive::archive_prefix(TEST_DUT_ID);
    plant_segment(
        work.path(),
        1,
        b"\x1b[32mboot alpha\x1b[0m payload one\nsecond line\n",
    );
    plant_segment(work.path(), 2, b"\x1b[31mboot beta\x1b[0m payload two\n");
    let (handle, endpoint, token) = spawn_fixture(work.path());

    let plain = get_export(&endpoint, &token, "").await;
    assert_eq!(plain.status().as_u16(), 200, "export must not 500");
    assert!(
        plain
            .headers()
            .get("content-type")
            .is_some_and(|value| value.to_str().unwrap().starts_with("text/plain")),
        "plain export must be text"
    );
    assert_eq!(
        plain.headers().get("x-duthub-segments").unwrap(),
        "2",
        "both segments are included"
    );
    assert!(
        plain
            .headers()
            .get("x-duthub-total-bytes")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|bytes| bytes > 0),
        "total raw bytes must be disclosed"
    );
    let sha = plain
        .headers()
        .get("x-duthub-sha256")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(sha.len(), 64, "sha256 header must be a hex digest");
    assert!(sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(
        plain.headers().get("x-duthub-skipped-segments").is_none(),
        "a fully readable archive must not disclose skips"
    );
    let body = plain.text().await.expect("body");
    assert!(
        body.contains(&format!(
            "=== segment: Export Fixture/{prefix}0001-0001.log"
        )),
        "{body}"
    );
    assert!(body.contains("boot alpha payload one"), "{body}");
    assert!(body.contains("boot beta payload two"), "{body}");
    assert!(
        !body.contains("\x1b["),
        "ANSI must be stripped by default: {body}"
    );

    let raw = get_export(&endpoint, &token, "stripAnsi=false").await;
    assert_eq!(raw.status().as_u16(), 200);
    let raw_body = raw.text().await.expect("body");
    assert!(
        raw_body.contains("\x1b[32m"),
        "stripAnsi=false keeps ANSI: {raw_body}"
    );

    let gz = get_export(&endpoint, &token, "format=gzip").await;
    assert_eq!(gz.status().as_u16(), 200, "gzip export must not 500");
    assert!(
        gz.headers()
            .get("content-type")
            .is_some_and(|value| value.to_str().unwrap().starts_with("application/gzip")),
        "gzip export must be gzip"
    );
    assert_eq!(gz.headers().get("x-duthub-segments").unwrap(), "2");
    let gz_bytes = gz.bytes().await.expect("gzip body");
    let mut decoder = flate2::read::GzDecoder::new(&gz_bytes[..]);
    let mut unpacked = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut unpacked).expect("gunzip");
    assert_eq!(
        unpacked, body,
        "gzip and plain exports carry the same payload"
    );

    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

/// Reproduce an unreadable archived segment: a segment file held open with an
/// exclusive handle (no sharing) fails to open at export read time while it
/// still enters the snapshot through directory metadata.
#[cfg(windows)]
fn lock_segment_exclusively(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .expect("open segment with an exclusive handle")
}

#[cfg(windows)]
#[tokio::test]
async fn export_discloses_skipped_segments_with_reason_instead_of_500() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let work = tempfile::tempdir().expect("tempdir");
    let readable = plant_segment(work.path(), 1, b"readable alpha evidence\n");
    let locked_path = plant_segment(work.path(), 2, b"locked beta evidence\n");
    let _lock = lock_segment_exclusively(&locked_path);
    let (handle, endpoint, token) = spawn_fixture(work.path());

    for query in ["", "format=gzip"] {
        let response = get_export(&endpoint, &token, query).await;
        assert_eq!(
            response.status().as_u16(),
            200,
            "a partially unreadable archive must not 500 ({query})"
        );
        assert_eq!(
            response.headers().get("x-duthub-skipped-segments").unwrap(),
            "1",
            "the unreadable segment must be disclosed ({query})"
        );
        assert_eq!(
            response.headers().get("x-duthub-segments").unwrap(),
            "1",
            "only the readable segment is included ({query})"
        );
        let reason = response
            .headers()
            .get("x-duthub-skipped-reason")
            .expect("skip reason header")
            .to_str()
            .expect("header is ascii")
            .to_owned();
        assert!(
            reason.contains("os error"),
            "reason carries the io error: {reason}"
        );
        assert!(
            !reason.contains(':') || !reason.contains('\\'),
            "reason must not carry local paths: {reason}"
        );
        assert!(
            !reason.contains(&work.path().display().to_string()),
            "reason must not carry the archive root: {reason}"
        );
        let body = response.bytes().await.expect("body");
        if query.is_empty() {
            let text = String::from_utf8_lossy(&body).into_owned();
            assert!(text.contains("readable alpha evidence"), "{text}");
            assert!(
                !text.contains("locked beta evidence"),
                "the skipped segment must not be in the payload: {text}"
            );
        } else {
            let mut decoder = flate2::read::GzDecoder::new(&body[..]);
            let mut unpacked = String::new();
            std::io::Read::read_to_string(&mut decoder, &mut unpacked).expect("gunzip");
            assert!(unpacked.contains("readable alpha evidence"), "{unpacked}");
            assert!(!unpacked.contains("locked beta evidence"), "{unpacked}");
        }
    }
    drop(readable);
    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn total_export_failure_returns_reason_not_silent_500() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let work = tempfile::tempdir().expect("tempdir");
    let locked_path = plant_segment(work.path(), 1, b"locked evidence\n");
    let _lock = lock_segment_exclusively(&locked_path);
    let (handle, endpoint, token) = spawn_fixture(work.path());

    for query in ["", "format=gzip"] {
        let response = get_export(&endpoint, &token, query).await;
        assert_eq!(
            response.status().as_u16(),
            500,
            "every segment failing is a real error ({query})"
        );
        let body: Value = response.json().await.expect("error body is json");
        assert_eq!(body["error"], "log_export_failed", "{body}");
        let reason = body["reason"].as_str().expect("reason is a string");
        assert!(!reason.is_empty(), "the reason must be present: {body}");
        assert_ne!(
            reason, "log_export_failed",
            "the reason must be specific: {body}"
        );
        assert!(
            reason.contains("all 1 segment(s) failed to read"),
            "the reason summarizes the failure: {body}"
        );
        assert!(
            reason.contains("os error"),
            "the reason carries the io error: {body}"
        );
        assert!(
            !reason.contains(&work.path().display().to_string()),
            "the reason must not carry the archive root: {body}"
        );
        assert!(
            !reason.contains(":\\"),
            "the reason must not carry drive paths: {body}"
        );
    }
    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

/// MCP `log_export` over a real rmcp HTTP stack: unreadable segments are
/// disclosed in `skippedSegments` instead of surfacing as a bare tool error.
#[cfg(windows)]
#[tokio::test]
async fn mcp_log_export_discloses_skipped_segments() {
    use rmcp::model::{CallToolRequestParams, CallToolResponse, ClientConfig};
    use rmcp::service::serve_client;
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    };

    let _ = rustls::crypto::ring::default_provider().install_default();
    let work = tempfile::tempdir().expect("tempdir");
    let readable = plant_segment(work.path(), 1, b"mcp readable evidence\n");
    let locked_path = plant_segment(work.path(), 2, b"mcp locked evidence\n");
    let _lock = lock_segment_exclusively(&locked_path);
    let (handle, base, token) = spawn_fixture(work.path());

    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client"),
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("connect");
    let params = CallToolRequestParams::new("log_export".to_owned()).with_arguments(
        serde_json::json!({"dutId": TEST_DUT_ID})
            .as_object()
            .unwrap()
            .clone(),
    );
    let response = client
        .call_tool_once(params)
        .await
        .expect("log_export must answer");
    let CallToolResponse::Complete(result) = response else {
        panic!("log_export returned an intermediate response");
    };
    assert!(
        result.is_error != Some(true),
        "log_export must not fail: {:?}",
        result.content
    );
    let payload = result.structured_content.expect("structured payload");
    assert_eq!(payload["segmentCount"], serde_json::json!(1), "{payload}");
    assert_eq!(
        payload["skippedSegments"],
        serde_json::json!(1),
        "{payload}"
    );
    let detail = &payload["skippedSegmentsDetail"];
    assert!(
        detail.as_array().is_some_and(|entries| entries.len() == 1),
        "{payload}"
    );
    assert!(
        detail[0]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("os error")),
        "{payload}"
    );
    assert!(
        !payload
            .to_string()
            .contains(&work.path().display().to_string()),
        "payload must not carry local paths: {payload}"
    );
    let inline = payload["inlineText"].as_str().expect("inline text");
    assert!(inline.contains("mcp readable evidence"), "{inline}");
    assert!(!inline.contains("mcp locked evidence"), "{inline}");
    drop(readable);
    client.cancel().await.expect("cancel client");
    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}
