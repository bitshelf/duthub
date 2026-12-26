//! End-to-end tests for the streaming DUT file download channel
//! (`GET /dut/{dutId}/files/{*fileId}`): forced Bearer, DUT `read`
//! authorization, path-traversal rejection, single-range semantics with 416,
//! streamed O(1) bodies, `X-Content-SHA256` correctness and caching, and the
//! configurable `resources/read` limit.
//!
//! Everything runs on ephemeral loopback listeners with a real in-memory
//! fixture state and real artifact files; no serial hardware is touched.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientConfig, ReadResourceRequestParams,
};
use rmcp::service::serve_client;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::Value;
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

const TEST_DUT_ID: &str = "dut-dl";
const TEST_DUT_NAME: &str = "BoardOne";
/// Large artifact size: spans many 256 KiB stream chunks while staying fast.
const IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Fixture settings raise `resources/read` above the default 4 MiB so the
/// 5 MiB image can flow through `resources/read` too.
const CONFIGURED_RESOURCE_LIMIT: u64 = 8 * 1024 * 1024;

struct DownloadFixtureState {
    artifact_root: PathBuf,
}

impl McpState for DownloadFixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        vec![DutSummary {
            dut_id: TEST_DUT_ID.into(),
            name: TEST_DUT_NAME.into(),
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
            name: TEST_DUT_NAME.into(),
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
        Err("writes are unavailable in the download fixture".into())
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
        Err("adb is unavailable in the download fixture".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("flash is unavailable in the download fixture".into())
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
        Err("control is unavailable in the download fixture".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the download fixture".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _long_press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("control is unavailable in the download fixture".into())
    }
}

/// Deterministic fixture payload: well-distributed bytes that compress badly
/// and repeat at chunk boundaries.
fn fixture_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| {
            let mixed = index
                .wrapping_mul(31)
                .wrapping_add(usize::from(seed))
                .wrapping_mul(17);
            u8::try_from(mixed % 251).unwrap_or(b'x')
        })
        .collect()
}

/// Plant one artifact inside the owned DUT directory and return its path.
fn plant_file(work: &Path, file_id: &str, body: &[u8]) -> PathBuf {
    let (root_file, _) = duthub_core::dut_artifacts::create_file(
        work,
        TEST_DUT_ID,
        TEST_DUT_NAME,
        "plant-anchor.tmp",
    )
    .expect("create DUT dir via anchor file");
    drop(root_file);
    let dut_dir = work.join(TEST_DUT_NAME);
    std::fs::remove_file(dut_dir.join("plant-anchor.tmp")).expect("remove anchor");
    let path = dut_dir.join(file_id.replace('/', std::path::MAIN_SEPARATOR_STR));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create nested dirs");
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("create artifact");
    file.write_all(body).expect("write artifact");
    path
}

struct FixtureTokens {
    reader: String,
    outsider: String,
}

fn spawn_fixture(work: &Path) -> (ListenerHandle, String, FixtureTokens) {
    let reader = generate_token();
    let outsider = generate_token();
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents: vec![
            AgentCredential {
                id: "cred-reader".into(),
                listener_id: None,
                agent_name: "downloader".into(),
                token: reader.clone(),
                enabled: true,
                scope: EndpointScope::dut(TEST_DUT_ID),
                action_filter: Some(vec![DutAction::Read, DutAction::Flash]),
            },
            AgentCredential {
                id: "cred-outsider".into(),
                listener_id: None,
                agent_name: "outsider".into(),
                token: outsider.clone(),
                enabled: true,
                scope: EndpointScope::dut("dut-elsewhere"),
                action_filter: Some(vec![DutAction::Read]),
            },
        ],
        max_binary_resource_bytes: CONFIGURED_RESOURCE_LIMIT,
        ..Default::default()
    });
    let access = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    let state = Arc::new(DownloadFixtureState {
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
    let tokens = FixtureTokens { reader, outsider };
    (handle, base, tokens)
}

async fn get_download(
    base: &str,
    token: Option<&str>,
    file_id: &str,
    range: Option<&str>,
) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client");
    // fileId segments arrive percent-encoded (Chinese categories are common).
    let encoded: String = file_id
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~' | b'/') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    let mut request = client.get(format!("{base}/dut/{TEST_DUT_ID}/files/{encoded}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(range) = range {
        request = request.header("Range", range);
    }
    request.send().await.expect("download GET")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_download_end_to_end() {
    let work = tempfile::tempdir().expect("tempdir");
    let evidence = b"duthub download fixture evidence\r\nsecond line\n";
    let evidence_path = plant_file(work.path(), "evidence.bin", evidence);
    let image = fixture_bytes(IMAGE_BYTES, 7);
    let image_path = plant_file(work.path(), "image/firmware.bin", &image);
    let nested = b"deep nested read\r\n";
    plant_file(work.path(), "TEST/deep/nested.txt", nested);
    let image_sha = {
        let mut hasher = Sha256::new();
        hasher.update(&image);
        duthub_core::util::hex_lower(&hasher.finalize())
    };
    let (handle, base, tokens) = spawn_fixture(work.path());
    let evidence_size = evidence.len() as u64;
    let evidence_sha = {
        let mut hasher = Sha256::new();
        hasher.update(evidence);
        duthub_core::util::hex_lower(&hasher.finalize())
    };

    // 1) Missing and wrong Bearer tokens fail closed with 401.
    let anonymous = get_download(&base, None, "evidence.bin", None).await;
    assert_eq!(anonymous.status().as_u16(), 401, "no token must be 401");
    let wrong = get_download(&base, Some("dth-not-a-token"), "evidence.bin", None).await;
    assert_eq!(wrong.status().as_u16(), 401, "wrong token must be 401");

    // 2) A credential without a read grant on this DUT is 403.
    let outsider = get_download(&base, Some(&tokens.outsider), "evidence.bin", None).await;
    assert_eq!(outsider.status().as_u16(), 403, "no read grant must be 403");
    let body: Value = outsider.json().await.expect("error body");
    assert_eq!(body["code"], "UNAUTHORIZED", "{body}");

    // 3) Traversal and dotfile ids are rejected outright.
    for hostile in [
        "../../windows-secret",
        "..\\..\\windows-secret",
        ".duthub-dut-id",
        "image/.upload-x.part",
        "..",
        "image/../../other/firmware.bin",
    ] {
        let response = get_download(&base, Some(&tokens.reader), hostile, None).await;
        let status = response.status().as_u16();
        assert!(
            status == 400 || status == 403 || status == 404,
            "hostile id {hostile} must be rejected, got {status}"
        );
    }

    // 4) Full download: exact headers and bytes.
    let full = get_download(&base, Some(&tokens.reader), "evidence.bin", None).await;
    assert_eq!(full.status().as_u16(), 200, "download must succeed");
    let headers = full.headers().clone();
    assert_eq!(
        headers.get("content-length").unwrap(),
        &evidence_size.to_string(),
        "content-length must be exact"
    );
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
    assert_eq!(
        headers.get("x-content-sha256").unwrap(),
        &evidence_sha,
        "content hash header must match the file"
    );
    assert_eq!(
        headers.get("etag").unwrap(),
        &format!("\"{evidence_sha}\""),
        "strong etag from the digest"
    );
    assert!(
        headers.get("last-modified").is_some(),
        "last-modified must be present"
    );
    let disposition = headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        disposition.starts_with("attachment; filename="),
        "{disposition}"
    );
    assert!(disposition.contains("filename*=UTF-8''"), "{disposition}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert!(
        headers
            .get("content-type")
            .is_some_and(|value| value == "application/octet-stream"),
        "bin artifacts stream as octet-stream"
    );
    let body = full.bytes().await.expect("body");
    assert_eq!(&body[..], evidence, "downloaded bytes must match");

    // 5) The 5 MiB image streams in multiple 256 KiB chunks (not one buffer).
    let image_download =
        get_download(&base, Some(&tokens.reader), "image/firmware.bin", None).await;
    assert_eq!(image_download.status().as_u16(), 200);
    assert_eq!(
        image_download.headers().get("x-content-sha256").unwrap(),
        &image_sha,
        "large image hash must match"
    );
    let mut streamed = Vec::new();
    let mut chunks = 0usize;
    let mut stream = image_download;
    while let Some(chunk) = stream.chunk().await.expect("chunk") {
        chunks += 1;
        streamed.extend_from_slice(&chunk);
    }
    assert_eq!(streamed.len(), IMAGE_BYTES, "streamed length must be exact");
    assert!(
        chunks > 4,
        "a multi-MB body must stream in several chunks, got {chunks}"
    );

    // 6) Single-range semantics: prefix, open-ended, suffix, multi-range.
    let head = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=0-9"),
    )
    .await;
    assert_eq!(head.status().as_u16(), 206);
    let head_headers = head.headers().clone();
    assert_eq!(head_headers.get("content-length").unwrap(), "10");
    assert_eq!(
        head_headers.get("content-range").unwrap(),
        &format!("bytes 0-9/{evidence_size}")
    );
    let head_body = head.bytes().await.expect("range body");
    assert_eq!(&head_body[..], &evidence[..10]);

    let tail_from = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=10-"),
    )
    .await;
    assert_eq!(tail_from.status().as_u16(), 206);
    let tail_headers = tail_from.headers().clone();
    let tail_body = tail_from.bytes().await.expect("range body");
    assert_eq!(&tail_body[..], &evidence[10..]);
    assert_eq!(
        tail_headers.get("content-range").unwrap(),
        &format!("bytes 10-{}/{evidence_size}", evidence_size - 1)
    );

    let suffix = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=-5"),
    )
    .await;
    assert_eq!(suffix.status().as_u16(), 206);
    let suffix_body = suffix.bytes().await.expect("suffix body");
    assert_eq!(&suffix_body[..], &evidence[(evidence.len() - 5)..]);

    let multi = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=0-1,5-6"),
    )
    .await;
    assert_eq!(
        multi.status().as_u16(),
        206,
        "multi-range keeps the first range"
    );
    assert_eq!(
        multi.headers().get("content-range").unwrap(),
        &format!("bytes 0-1/{evidence_size}")
    );

    // 7) Unsatisfiable and malformed ranges.
    let beyond = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some(&format!("bytes={evidence_size}-{}", evidence_size + 5)),
    )
    .await;
    assert_eq!(beyond.status().as_u16(), 416);
    assert_eq!(
        beyond.headers().get("content-range").unwrap(),
        &format!("bytes */{evidence_size}")
    );
    let zero_suffix = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=-0"),
    )
    .await;
    assert_eq!(zero_suffix.status().as_u16(), 416);
    let malformed = get_download(
        &base,
        Some(&tokens.reader),
        "evidence.bin",
        Some("bytes=abc"),
    )
    .await;
    assert_eq!(
        malformed.status().as_u16(),
        200,
        "invalid range syntax falls back to a full response"
    );

    // 8) The manifest cache survives a second download with the same digest.
    let again = get_download(&base, Some(&tokens.reader), "evidence.bin", None).await;
    assert_eq!(
        again.headers().get("x-content-sha256").unwrap(),
        &evidence_sha
    );

    // 9) Rewriting the file invalidates the cached digest (size + mtime).
    let updated = b"rewritten fixture evidence with a different size\n";
    std::fs::write(&evidence_path, updated).expect("rewrite artifact");
    let stale = get_download(&base, Some(&tokens.reader), "evidence.bin", None).await;
    assert_eq!(stale.status().as_u16(), 200);
    let updated_sha = {
        let mut hasher = Sha256::new();
        hasher.update(updated);
        duthub_core::util::hex_lower(&hasher.finalize())
    };
    assert_eq!(
        stale.headers().get("x-content-sha256").unwrap(),
        &updated_sha,
        "stale manifest entries must not serve the old digest"
    );

    // 10) The image upload cache serves dut_files sha256 alongside mtime.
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
        .expect("connect");
    let params = CallToolRequestParams::new("dut_files".to_owned()).with_arguments(
        serde_json::json!({"dutId": TEST_DUT_ID})
            .as_object()
            .unwrap()
            .clone(),
    );
    let response = client.call_tool_once(params).await.expect("dut_files");
    let CallToolResponse::Complete(result) = response else {
        panic!("dut_files returned an intermediate response");
    };
    let payload = result.structured_content.expect("structured listing");
    let listed = payload["files"]
        .as_array()
        .expect("files array")
        .iter()
        .find(|file| file["id"] == "image/firmware.bin")
        .expect("image listed")
        .clone();
    assert_eq!(listed["sha256"], serde_json::json!(image_sha), "{listed}");
    assert!(
        listed["mtimeUnixMs"].as_u64().is_some(),
        "mtime must be present: {listed}"
    );

    // 11) dut_status publishes the download discovery template.
    let status_params = CallToolRequestParams::new("dut_status".to_owned()).with_arguments(
        serde_json::json!({"dutId": TEST_DUT_ID})
            .as_object()
            .unwrap()
            .clone(),
    );
    let status_response = client
        .call_tool_once(status_params)
        .await
        .expect("dut_status");
    let CallToolResponse::Complete(status_result) = status_response else {
        panic!("dut_status returned an intermediate response");
    };
    let status_payload = status_result.structured_content.expect("structured status");
    assert_eq!(
        status_payload["transfer"]["downloadUrlTemplate"],
        serde_json::json!(format!("{base}/dut/{TEST_DUT_ID}/files/<fileId>")),
        "{status_payload}"
    );
    assert_eq!(
        status_payload["transfer"]["canDownload"],
        serde_json::json!(true)
    );

    // 12) resources/read honors the configured 8 MiB limit for the 5 MiB image.
    let resource = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "duthub://dut/{TEST_DUT_ID}/files/image/firmware.bin"
        )))
        .await
        .expect("configured limit allows the 5 MiB image");
    assert!(
        !resource.contents.is_empty(),
        "resource must return contents"
    );

    client.cancel().await.expect("cancel client");
    drop(image_path);
    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_resource_limit_still_rejects_large_files() {
    let work = tempfile::tempdir().expect("tempdir");
    let image = fixture_bytes(IMAGE_BYTES, 3);
    plant_file(work.path(), "image/firmware.bin", &image);
    let reader = generate_token();
    let auth = AgentAccessRuntime::from_settings(AgentAccessSettings {
        enabled: true,
        agents: vec![AgentCredential {
            id: "cred-default-limit".into(),
            listener_id: None,
            agent_name: "default-limit-agent".into(),
            token: reader.clone(),
            enabled: true,
            scope: EndpointScope::dut(TEST_DUT_ID),
            action_filter: Some(vec![DutAction::Read]),
        }],
        // `max_binary_resource_bytes` omitted: the historical 4 MiB default.
        ..Default::default()
    });
    let access = AccessContext::new(
        auth,
        Arc::new(ControlLeaseManager::new(Some(AuditSink::memory()))),
        AuditSink::memory(),
    );
    let state = Arc::new(DownloadFixtureState {
        artifact_root: work.path().to_path_buf(),
    });
    let handle = spawn_http_listener_loopback(
        state,
        Some(Arc::new(access)),
        None,
        EndpointScope::root_domain(),
    )
    .expect("spawn loopback listener");
    let base = format!("http://{}", handle.endpoint);

    // The same 5 MiB image still downloads fine over HTTP (Read grant).
    let download = get_download(&base, Some(&reader), "image/firmware.bin", None).await;
    assert_eq!(download.status().as_u16(), 200);

    // resources/read keeps the default 4 MiB limit and the stable error code.
    let transport = StreamableHttpClientTransport::with_client(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client"),
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(reader),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .expect("connect");
    let error = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "duthub://dut/{TEST_DUT_ID}/files/image/firmware.bin"
        )))
        .await
        .expect_err("default limit must reject the 5 MiB image");
    let rendered = error.to_string();
    assert!(rendered.contains("RESOURCE_TOO_LARGE"), "{rendered}");
    assert!(
        rendered.contains("4194304"),
        "error carries the effective limit: {rendered}"
    );
    assert!(
        rendered.contains("/dut/{dutId}/files/{fileId}"),
        "{rendered}"
    );

    client.cancel().await.expect("cancel client");
    assert!(
        handle.shutdown_and_join_with_timeout(std::time::Duration::from_secs(5)),
        "listener must shut down cleanly"
    );
}
