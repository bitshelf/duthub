//! End-to-end HTTP + MCP tests for cgroup-style DUT domains:
//! - domain-scoped listener exposes only subtree DUTs and redacts ancestor summaries;
//! - `dut_files({})` omits unauthorized DUTs and sibling cross-branch access fails closed;
//! - `PUT /domain/{id}/image/{file}` and multi-chunk tus `/domain/{id}/transfer` upload shared images;
//! - child domain can read ancestor images but cannot overwrite ancestor images;
//! - malformed tus `sha256` returns `400`, wrong `Content-Type` returns `415`, mismatch returns `460`;
//! - active domain tus upload blocks `flash_update` with `UPLOAD_IN_PROGRESS`, and active flash blocks overwrite with `IMAGE_IN_USE`;
//! - `domain_list`, `domain_files`, `dut_files(category="image")`, `skill_export`, `serial_exec`, and shared-image `flash_update` work end-to-end;
//! - `root` global domain accesses all DUTs and domains.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::model::{CallToolRequestParams, ClientConfig, ReadResourceRequestParams};
use rmcp::service::serve_client;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, AgentListener, DutAction,
    EndpointScope, generate_token,
};
use duthub_core::audit::AuditSink;
use duthub_core::domain::{DomainTopology, DutDomain, ROOT_DOMAIN_ID};
use duthub_core::lease::ControlLeaseManager;
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig, HidConfig,
    McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
};
use duthub_mcp::auth_http::AccessContext;
use duthub_mcp::state::{
    AdbDeviceDto, ApprovalErr, ApprovalIssueResult, DomainSummaryDto, DutInfo, DutSummary,
    LogReadResult, McpState, ProcessResultDto, SerialBindInfo,
};
use duthub_mcp::transport::{spawn_http_listener_loopback, spawn_http_listener_on};

fn make_dut(id: &str, name: &str, domain_id: Option<&str>) -> DutConfig {
    DutConfig {
        id: id.into(),
        name: name.into(),
        domain_id: domain_id.map(str::to_owned),
        serial: SerialConfig::default(),
        adb: AdbConfig::default(),
        relay: RelayConfig::Disabled,
        mcp: McpConfig::default_http(),
        a2a: DutA2aConfig::default(),
        flash: FlashConfig::default(),
        media: DutMediaConfig::default(),
        heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
        openocd: OpenOcdConfig::default(),
        hid: HidConfig::default(),
    }
}

struct NoopNotifier;

impl duthub_mcp::notify::UserNotifier for NoopNotifier {
    fn notify(
        &self,
        _request: &duthub_mcp::notify::NotifyRequest,
    ) -> duthub_mcp::notify::NotifyOutcome {
        duthub_mcp::notify::NotifyOutcome::Queued
    }
}

struct DomainFixtureState {
    root: PathBuf,
    duts: DutsFile,
    topology: DomainTopology,
    leases: Arc<ControlLeaseManager>,
    serial_lines: std::sync::Mutex<Vec<duthub_mcp::state::LogLineDto>>,
    flashed_refs: std::sync::Mutex<Vec<(String, String)>>,
}

impl DomainFixtureState {
    fn new(root: PathBuf, leases: Arc<ControlLeaseManager>) -> Self {
        let duts = DutsFile {
            version: 1,
            hosts: Vec::new(),
            relay_boards: Vec::new(),
            alerts_by_dut: BTreeMap::new(),
            disabled_mcp_duts: BTreeSet::new(),
            mcp_loopback_only_duts: BTreeSet::new(),
            domains: vec![
                DutDomain {
                    id: "dom-lab".into(),
                    name: "LabA".into(),
                    parent_id: None,
                    description: "Lab A".into(),
                    allowed_actions: None,
                },
                DutDomain {
                    id: "dom-rk".into(),
                    name: "RK3576".into(),
                    parent_id: Some("dom-lab".into()),
                    description: "RK pool".into(),
                    allowed_actions: None,
                },
                DutDomain {
                    id: "dom-other".into(),
                    name: "OtherLab".into(),
                    parent_id: None,
                    description: "Sibling".into(),
                    allowed_actions: None,
                },
            ],
            disabled_mcp_domains: BTreeSet::new(),
            mcp_loopback_only_domains: BTreeSet::new(),
            duts: vec![
                make_dut("dut-root", "RootBoard", None),
                make_dut("dut-rk-1", "RKBoard1", Some("dom-rk")),
                make_dut("dut-rk-2", "RKBoard2", Some("dom-rk")),
                make_dut("dut-other", "OtherBoard", Some("dom-other")),
                make_dut(
                    "dut-iso",
                    "IsoBoard",
                    Some(duthub_core::domain::ISOLATED_DOMAIN_ID),
                ),
            ],
        };
        let topology = DomainTopology::from_duts(&duts);
        Self {
            root,
            duts,
            topology,
            leases,
            serial_lines: std::sync::Mutex::new(vec![duthub_mcp::state::LogLineDto {
                seq: 1,
                text: "root@rk3576:~# ".into(),
                is_tx: false,
            }]),
            flashed_refs: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl McpState for DomainFixtureState {
    fn list_duts(&self) -> Vec<DutSummary> {
        self.duts
            .duts
            .iter()
            .map(|d| {
                let dom_id = self.topology.dut_domain(&d.id).to_owned();
                let dom_path = self.topology.domain_path_display(&dom_id);
                DutSummary {
                    dut_id: d.id.clone(),
                    name: d.name.clone(),
                    source: "fixture".into(),
                    port: "COM1".into(),
                    baud: 115_200,
                    domain_id: dom_id,
                    domain_path: dom_path,
                }
            })
            .collect()
    }

    fn dut_info(&self, dut_id: &str) -> Option<DutInfo> {
        let d = self.duts.duts.iter().find(|d| d.id == dut_id)?;
        let dom_id = self.topology.dut_domain(&d.id).to_owned();
        let dom_path = self.topology.domain_path_display(&dom_id);
        Some(DutInfo {
            dut_id: d.id.clone(),
            name: d.name.clone(),
            source: "fixture".into(),
            domain_id: dom_id,
            domain_path: dom_path,
            serial: SerialBindInfo::default(),
            adb_serial: None,
            relay: None,
            captures: Vec::new(),
            mcp_label: None,
            session_lines: None,
        })
    }

    fn list_domains(&self) -> Vec<DomainSummaryDto> {
        self.topology
            .all_domain_ids()
            .iter()
            .map(|id| DomainSummaryDto {
                domain_id: id.clone(),
                name: self.topology.domain_display_name(id).to_owned(),
                parent_id: self.topology.parent_of(id).map(str::to_owned),
                path: self.topology.domain_path_display(id),
                description: self
                    .topology
                    .domain(id)
                    .map_or_default(|d| d.description.clone()),
                direct_dut_ids: self.topology.direct_dut_ids(id).iter().cloned().collect(),
                effective_dut_ids: self
                    .topology
                    .effective_dut_ids(id)
                    .iter()
                    .cloned()
                    .collect(),
                child_domain_ids: self.topology.child_domain_ids(id).to_vec(),
                effective_actions: self
                    .topology
                    .effective_actions(id)
                    .iter()
                    .map(|a| a.as_str().to_owned())
                    .collect(),
            })
            .collect()
    }

    fn domain_topology(&self) -> DomainTopology {
        self.topology.clone()
    }

    fn dut_artifact_root(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn serial_read(&self, dut_id: &str, since_seq: u64, limit: usize) -> Option<LogReadResult> {
        if dut_id != "dut-rk-1" {
            return None;
        }
        let guard = self.serial_lines.lock().unwrap();
        let lines: Vec<_> = guard
            .iter()
            .filter(|line| line.seq > since_seq)
            .take(limit)
            .cloned()
            .collect();
        let last_seq = guard.last().map_or(0, |line| line.seq);
        Some(LogReadResult {
            dut_id: dut_id.into(),
            session_id: Some("sess-rk-1".into()),
            last_seq,
            lines,
        })
    }

    fn serial_write(
        &self,
        dut_id: &str,
        text: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        if dut_id != "dut-rk-1" {
            return Err("unexpected dut".into());
        }
        let mut guard = self.serial_lines.lock().unwrap();
        let next = guard.last().map_or(1, |line| line.seq + 1);
        guard.push(duthub_mcp::state::LogLineDto {
            seq: next,
            text: format!("[TX] {text}"),
            is_tx: true,
        });
        guard.push(duthub_mcp::state::LogLineDto {
            seq: next + 1,
            text: "OK_DOMAIN_SERIAL\nroot@rk3576:~# ".into(),
            is_tx: false,
        });
        Ok(())
    }

    fn flash_list(&self, _preset_id: Option<&str>) -> Result<ProcessResultDto, String> {
        Ok(ProcessResultDto {
            exit_code: Some(0),
            stdout: "DevNo=1\tVid=0x2207,Pid=0x350e,LocationID=101\tMode=Loader\n".into(),
            stderr: String::new(),
            elapsed_ms: 10,
        })
    }

    fn flash_update(
        &self,
        dut_id: &str,
        file_id: &str,
        _preset_id: Option<&str>,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<ProcessResultDto, String> {
        self.flashed_refs
            .lock()
            .unwrap()
            .push((dut_id.to_owned(), file_id.to_owned()));
        Ok(ProcessResultDto {
            exit_code: Some(0),
            stdout: "Upgrade firmware ok.\n".into(),
            stderr: String::new(),
            elapsed_ms: 10,
        })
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
        Err("unavailable".into())
    }

    fn flash_test(&self, _preset_id: &str) -> Result<ProcessResultDto, String> {
        Err("unavailable".into())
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

    fn control_power(
        &self,
        _dut_id: &str,
        _on: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("unavailable".into())
    }

    fn control_reset(
        &self,
        _dut_id: &str,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("unavailable".into())
    }

    fn control_power_key(
        &self,
        _dut_id: &str,
        _press: bool,
        _approval_token: &str,
        _writer: duthub_core::lease::WriteIdentity,
    ) -> Result<(), String> {
        Err("unavailable".into())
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

    fn dut_acquire_control(
        &self,
        dut_id: &str,
        holder: duthub_core::lease::LeaseHolder,
        wait_ms: u64,
    ) -> Result<duthub_mcp::state::LeaseGrantDto, String> {
        let grant = self
            .leases
            .acquire_with_session(
                dut_id,
                &holder,
                "domain-e2e",
                (wait_ms > 0).then(|| std::time::Duration::from_millis(wait_ms)),
            )
            .map_err(|err| err.to_string())?;
        Ok(duthub_mcp::state::LeaseGrantDto {
            lease_id: grant.lease_id,
            dut_id: grant.dut_id,
            generation: grant.generation,
            expires_at_unix_ms: grant.expires_at_unix_ms,
            holder: grant.holder,
            session_name: grant.session_name,
            acquired_at_unix_ms: grant.acquired_at_unix_ms,
        })
    }

    fn dut_renew_control(
        &self,
        dut_id: &str,
        lease_id: &str,
    ) -> Result<duthub_mcp::state::LeaseGrantDto, String> {
        let grant = self
            .leases
            .renew(dut_id, lease_id)
            .map_err(|err| err.to_string())?;
        Ok(duthub_mcp::state::LeaseGrantDto {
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
}

fn sha256_hex(bytes: &[u8]) -> String {
    duthub_core::util::hex_lower(&Sha256::digest(bytes))
}

#[tokio::test]
async fn domain_mcp_enforces_scope_shared_images_and_write_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let leases = Arc::new(ControlLeaseManager::new(Some(AuditSink::memory())));
    let state = Arc::new(DomainFixtureState::new(
        tmp.path().to_path_buf(),
        leases.clone(),
    ));

    let root_tok = generate_token();
    let rk_tok = generate_token();
    let settings = AgentAccessSettings {
        enabled: true,
        listeners: vec![AgentListener {
            id: "listener-domain-dom-rk".into(),
            port: 0,
            scope: EndpointScope::domain("dom-rk"),
        }],
        agents: vec![
            AgentCredential {
                id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                listener_id: None,
                scope: EndpointScope::root_domain(),
                agent_name: "Root".into(),
                token: root_tok.clone(),
                enabled: true,
                action_filter: None,
            },
            AgentCredential {
                id: "cred-domain-dom-rk".into(),
                listener_id: Some("listener-domain-dom-rk".into()),
                scope: EndpointScope::domain("dom-rk"),
                agent_name: "RK3576".into(),
                token: rk_tok.clone(),
                enabled: true,
                action_filter: None,
            },
        ],
        ..Default::default()
    };

    let auth = AgentAccessRuntime::from_settings_and_topology(settings, state.topology.clone());
    let access = Arc::new(AccessContext::new(
        auth,
        leases.clone(),
        AuditSink::memory(),
    ));

    let root_handle = spawn_http_listener_loopback(
        state.clone(),
        Some(access.clone()),
        None,
        EndpointScope::root_domain(),
    )
    .unwrap();
    let rk_tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rk_handle = spawn_http_listener_on(
        rk_tcp,
        state.clone(),
        Some(access),
        Some(Arc::from("listener-domain-dom-rk")),
        EndpointScope::domain("dom-rk"),
        Some(Arc::new(NoopNotifier)),
    )
    .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // Root uploads shared firmware to ancestor domain LabA.
    let lab_payload = b"LAB_SHARED_FW_V1";
    let lab_sha = sha256_hex(lab_payload);
    let put_lab = http
        .put(format!(
            "http://{}/domain/dom-lab/image/common.img",
            root_handle.endpoint
        ))
        .bearer_auth(&root_tok)
        .header("x-content-sha256", &lab_sha)
        .body(lab_payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_lab.status(), reqwest::StatusCode::CREATED);

    // Child domain RK3576 CANNOT overwrite ancestor domain LabA's image.
    let deny_put = http
        .put(format!(
            "http://{}/domain/dom-lab/image/evil.img",
            rk_handle.endpoint
        ))
        .bearer_auth(&rk_tok)
        .body(b"tamper".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(deny_put.status(), reqwest::StatusCode::FORBIDDEN);

    // Child domain RK3576 CAN upload to its own domain image directory.
    let rk_payload = b"RK_SHARED_FW_V1";
    let put_rk = http
        .put(format!(
            "http://{}/domain/dom-rk/image/rk.img",
            rk_handle.endpoint
        ))
        .bearer_auth(&rk_tok)
        .body(rk_payload.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(put_rk.status(), reqwest::StatusCode::CREATED);

    // Child domain RK3576 CAN download ancestor LabA's shared image.
    let get_lab = http
        .get(format!(
            "http://{}/domain/dom-lab/image/common.img",
            rk_handle.endpoint
        ))
        .bearer_auth(&rk_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(get_lab.status(), reqwest::StatusCode::OK);
    assert_eq!(get_lab.bytes().await.unwrap().as_ref(), lab_payload);

    // Connect MCP client to RK3576 listener.
    let transport = StreamableHttpClientTransport::with_client(
        http.clone(),
        StreamableHttpClientTransportConfig::with_uri(format!("http://{}/mcp", rk_handle.endpoint))
            .auth_header(&rk_tok),
    );
    let client = serve_client(ClientConfig::default(), transport)
        .await
        .unwrap();

    // `dut_list` exposes only RK3576's 2 DUTs, never dut-root.
    let duts_res = client
        .call_tool(CallToolRequestParams::new("dut_list"))
        .await
        .unwrap();
    let duts_json: Value = duts_res.structured_content.unwrap();
    let dut_ids: Vec<&str> = duts_json["duts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["dut_id"].as_str().unwrap())
        .collect();
    assert_eq!(dut_ids, vec!["dut-rk-1", "dut-rk-2"]);

    // `domain_files` returns own rk.img + inherited common.img from dom-lab.
    let df_res = client
        .call_tool(CallToolRequestParams::new("domain_files"))
        .await
        .unwrap();
    let df_json: Value = df_res.structured_content.unwrap();
    let df_ids: Vec<&str> = df_json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert!(df_ids.contains(&"domain:dom-rk/image/rk.img"));
    assert!(df_ids.contains(&"domain:dom-lab/image/common.img"));

    // `dut_files(dutId="dut-rk-1", category="image")` surfaces both shared images.
    let f_res = client
        .call_tool(
            CallToolRequestParams::new("dut_files").with_arguments(
                json!({ "dutId": "dut-rk-1", "category": "image" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    let f_json: Value = f_res.structured_content.unwrap();
    let f_ids: Vec<&str> = f_json["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert!(f_ids.contains(&"domain:dom-rk/image/rk.img"));
    assert!(f_ids.contains(&"domain:dom-lab/image/common.img"));

    // `duthub://domain/dom-lab/image/common.img` resource read succeeds.
    let rr = client
        .read_resource(ReadResourceRequestParams::new(
            "duthub://domain/dom-lab/image/common.img",
        ))
        .await
        .unwrap();
    assert_ne!(rr.contents, [] as [rmcp::model::ResourceContents; 0]);

    // `domain_list` shows root + LabA + RK3576, hides dom-other, and redacts ancestor DUT/child lists.
    let dl = client
        .call_tool(CallToolRequestParams::new("domain_list"))
        .await
        .unwrap();
    let list_json: Value = dl.structured_content.unwrap();
    let domains_arr = list_json["domains"].as_array().unwrap();
    let dom_ids: Vec<&str> = domains_arr
        .iter()
        .map(|d| d["domainId"].as_str().unwrap())
        .collect();
    assert!(dom_ids.contains(&ROOT_DOMAIN_ID));
    assert!(dom_ids.contains(&"dom-lab"));
    assert!(dom_ids.contains(&"dom-rk"));
    assert!(
        !dom_ids.contains(&"dom-other"),
        "sibling domain must be hidden"
    );
    for d in domains_arr {
        for field in ["directDutIds", "effectiveDutIds"] {
            let ids: Vec<&str> = d[field]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert!(!ids.contains(&"dut-root"), "{field} leaked dut-root: {d}");
            assert!(!ids.contains(&"dut-other"), "{field} leaked dut-other: {d}");
        }
        let children: Vec<&str> = d["childDomainIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            !children.contains(&"dom-other"),
            "childDomainIds leaked dom-other: {d}"
        );
    }

    // `dut_files({})` without dutId returns only RK3576's authorized DUTs.
    let df_all = client
        .call_tool(CallToolRequestParams::new("dut_files"))
        .await
        .unwrap();
    let df_all_json: Value = df_all.structured_content.unwrap();
    let df_all_ids: Vec<&str> = df_all_json["duts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["dutId"].as_str().unwrap())
        .collect();
    assert_eq!(df_all_ids, vec!["dut-rk-1", "dut-rk-2"]);

    // Cross-branch sibling domain access fails closed (HTTP, domain_files, and flash_update).
    let deny_sibling_get = http
        .get(format!(
            "http://{}/domain/dom-other/image/sec.img",
            rk_handle.endpoint
        ))
        .bearer_auth(&rk_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(deny_sibling_get.status(), reqwest::StatusCode::FORBIDDEN);
    let deny_sibling_df = client
        .call_tool(
            CallToolRequestParams::new("domain_files").with_arguments(
                json!({ "domainId": "dom-other" })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    assert!(deny_sibling_df.is_err(), "sibling domain_files must fail");
    let deny_sibling_flash = client
        .call_tool(
            CallToolRequestParams::new("dut_control").with_arguments(
                json!({
                    "dutId": "dut-rk-1",
                    "action": "flash_update",
                    "fileId": "domain:dom-other/image/sec.img"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        deny_sibling_flash
            .to_string()
            .contains("DOMAIN_IMAGE_UNAUTHORIZED"),
        "{deny_sibling_flash}"
    );

    // Multi-chunk tus upload: malformed sha256 -> 400, wrong Content-Type -> 415,
    // mid-upload blocks flash_update with UPLOAD_IN_PROGRESS, checksum mismatch -> 460.
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    let tus_base = format!("http://{}/domain/dom-rk/transfer", rk_handle.endpoint);
    let bad_meta = http
        .post(&tus_base)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", "10")
        .header(
            "upload-metadata",
            format!("filename {},sha256 {}", b64("bad.img"), b64("not-a-sha")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_meta.status(), reqwest::StatusCode::BAD_REQUEST);

    let full_tus = b"CHUNK_ONE_CHUNK_TWO";
    let full_sha = sha256_hex(full_tus);
    let create_ok = http
        .post(&tus_base)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", full_tus.len().to_string())
        .header(
            "upload-metadata",
            format!(
                "filename {},sha256 {}",
                b64("tus_shared.img"),
                b64(&full_sha)
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(create_ok.status(), reqwest::StatusCode::CREATED);
    let loc = create_ok
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let tus_url = format!("http://{}{loc}", rk_handle.endpoint);

    // Wrong Content-Type rejected with 415.
    let bad_ct = http
        .patch(&tus_url)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-offset", "0")
        .header("content-type", "application/octet-stream")
        .body(full_tus[..10].to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ct.status(), reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Chunk 1 succeeds; mid-upload blocks flash_update with UPLOAD_IN_PROGRESS.
    let p1 = http
        .patch(&tus_url)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-offset", "0")
        .header("content-type", "application/offset+octet-stream")
        .body(full_tus[..10].to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(p1.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(p1.headers().get("upload-offset").unwrap(), "10");

    let head = http
        .head(&tus_url)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), reqwest::StatusCode::OK);
    assert_eq!(head.headers().get("upload-offset").unwrap(), "10");

    let blocked_flash = client
        .call_tool(
            CallToolRequestParams::new("dut_control").with_arguments(
                json!({
                    "dutId": "dut-rk-1",
                    "action": "flash_update",
                    "fileId": "domain:dom-rk/image/tus_shared.img"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        blocked_flash.to_string().contains("UPLOAD_IN_PROGRESS"),
        "expected UPLOAD_IN_PROGRESS mid-tus upload, got: {blocked_flash}"
    );

    // Chunk 2 completes and commits with verified SHA-256.
    let p2 = http
        .patch(&tus_url)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-offset", "10")
        .header("content-type", "application/offset+octet-stream")
        .body(full_tus[10..].to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(p2.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(p2.headers().get("x-content-sha256").unwrap(), &full_sha);

    // Checksum mismatch returns HTTP 460 and releases upload slot.
    let mismatch_create = http
        .post(&tus_base)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", "4")
        .header(
            "upload-metadata",
            format!(
                "filename {},sha256 {}",
                b64("badsum.img"),
                b64(&"0".repeat(64))
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch_create.status(), reqwest::StatusCode::CREATED);
    let mismatch_loc = mismatch_create
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let mismatch_patch = http
        .patch(format!("http://{}{mismatch_loc}", rk_handle.endpoint))
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-offset", "0")
        .header("content-type", "application/offset+octet-stream")
        .body(b"abcd".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch_patch.status().as_u16(), 460);

    // Active Protected flash on descendant DUT blocks overwriting same shared image with 409 IMAGE_IN_USE.
    let _ = leases
        .acquire("dut-rk-1", &duthub_core::lease::LeaseHolder::Gui, None)
        .unwrap();
    leases
        .enter_protected_with_file("dut-rk-1", "flash_update rk.img", Some("rk.img"))
        .unwrap();
    let busy_put = http
        .put(format!(
            "http://{}/domain/dom-rk/image/rk.img?overwrite=true",
            rk_handle.endpoint
        ))
        .bearer_auth(&rk_tok)
        .body(b"overwrite-during-flash".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(busy_put.status(), reqwest::StatusCode::CONFLICT);
    assert!(busy_put.text().await.unwrap().contains("IMAGE_IN_USE"));
    leases.exit_protected("dut-rk-1").unwrap();

    // tus DELETE cancels cleanly and releases upload slot.
    let del_create = http
        .post(&tus_base)
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .header("upload-length", "8")
        .header("upload-metadata", format!("filename {}", b64("cancel.img")))
        .send()
        .await
        .unwrap();
    assert_eq!(del_create.status(), reqwest::StatusCode::CREATED);
    let del_loc = del_create
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let del_resp = http
        .delete(format!("http://{}{del_loc}", rk_handle.endpoint))
        .bearer_auth(&rk_tok)
        .header("tus-resumable", "1.0.0")
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::NO_CONTENT);

    // `skill_export` on a domain endpoint appends the domain scope footer with granted actions.
    let skill_res = client
        .call_tool(CallToolRequestParams::new("skill_export"))
        .await
        .unwrap();
    let skill_json: Value = skill_res.structured_content.unwrap();
    let skill_md = skill_json["markdown"].as_str().unwrap();
    assert!(skill_md.contains("dom-rk"), "{skill_md}");
    assert!(
        skill_md.contains("/domain/dom-rk/image/"),
        "skill_export must include domain upload path: {skill_md}"
    );
    assert!(
        skill_md.contains("`flash`"),
        "skill_export must report flash grant: {skill_md}"
    );

    // Serial read + write work end-to-end under the domain-scoped token.
    let sr = client
        .call_tool(
            CallToolRequestParams::new("serial_read").with_arguments(
                json!({ "dutId": "dut-rk-1", "tail": 10 })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    assert!(sr.is_error != Some(true), "{sr:?}");

    let se = client
        .call_tool(
            CallToolRequestParams::new("serial_exec").with_arguments(
                json!({
                    "dutId": "dut-rk-1",
                    "text": "echo OK_DOMAIN_SERIAL\r",
                    "expect": "OK_DOMAIN_SERIAL",
                    "timeoutMs": 3000
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    let se_json: Value = se.structured_content.unwrap();
    assert_eq!(se_json["matchedBy"], "expect", "{se_json}");

    // Flashing with an explicit shared domain image reference succeeds and forwards the canonical ref.
    let fu = client
        .call_tool(
            CallToolRequestParams::new("dut_control").with_arguments(
                json!({
                    "dutId": "dut-rk-1",
                    "action": "flash_update",
                    "fileId": "domain:dom-rk/image/rk.img"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await
        .unwrap();
    assert!(fu.is_error != Some(true), "flash_update failed: {fu:?}");
    let flashed = state.flashed_refs.lock().unwrap().clone();
    assert_eq!(
        flashed,
        vec![(
            "dut-rk-1".to_owned(),
            "domain:dom-rk/image/rk.img".to_owned()
        )]
    );

    // Root global domain token MUST NOT see or control `isolated` DUTs.
    let root_transport = StreamableHttpClientTransport::with_client(
        http.clone(),
        StreamableHttpClientTransportConfig::with_uri(format!(
            "http://{}/mcp",
            root_handle.endpoint
        ))
        .auth_header(&root_tok),
    );
    let root_client = serve_client(ClientConfig::default(), root_transport)
        .await
        .unwrap();
    let root_duts = root_client
        .call_tool(CallToolRequestParams::new("dut_list"))
        .await
        .unwrap();
    let root_duts_json: Value = root_duts.structured_content.unwrap();
    let root_dut_ids: Vec<&str> = root_duts_json["duts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["dut_id"].as_str().unwrap())
        .collect();
    assert!(root_dut_ids.contains(&"dut-root"));
    assert!(
        !root_dut_ids.contains(&"dut-iso"),
        "root must never list isolated DUTs: {root_dut_ids:?}"
    );
    let iso_read = root_client
        .call_tool(
            CallToolRequestParams::new("serial_read").with_arguments(
                json!({ "dutId": "dut-iso", "tail": 5 })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await;
    assert!(iso_read.is_err(), "root must not read isolated DUT serial");
    let _ = root_client.cancel().await;

    let _ = client.cancel().await;
    drop(rk_handle);
    drop(root_handle);
}
