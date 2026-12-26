//! Streaming HTTP endpoints for domain-shared firmware images:
//!
//! - `PUT /domain/{domain_id}/image/{filename}`: single-request streaming upload
//!   with optional `X-Content-SHA256` and `?overwrite=true`.
//! - `GET /domain/{domain_id}/image/{filename}`: streaming shared image download.
//! - `OPTIONS|POST /domain/{domain_id}/transfer` and
//!   `HEAD|PATCH|DELETE /domain/{domain_id}/transfer/{upload_id}`: resumable tus 1.0.0 uploads.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, options};
use sha2::{Digest, Sha256};

use duthub_core::Principal;
use duthub_core::agent_access::DutAction;
use duthub_core::audit::AuditOutcome;
use duthub_core::domain_artifacts::{
    commit_domain_image_upload_temp, create_domain_image_upload_temp, lookup_domain_file_hash,
    open_domain_image_for_read, open_domain_image_upload_temp_for_write, record_domain_file_hash,
    remove_domain_image_upload_temp,
};
use duthub_core::dut_artifacts::validate_image_filename;
use duthub_core::lease::LeasePhase;
use duthub_core::util::{hex_lower, lock_unpoisoned};

use crate::auth_http::AccessContext;
use crate::http_transfer::{
    HttpTransferState, MAX_IMAGE_UPLOAD_BYTES, PutImageQuery, StreamWriteConfig, TUS_VERSION,
    json_error, json_response, parse_optional_sha256_header, parse_tus_metadata,
    require_tus_resumable, stream_body_to_file, stream_opened_file_response,
};

const MAX_DOMAIN_TUS_SESSIONS: usize = 64;
const DOMAIN_TUS_IDLE_TTL: std::time::Duration = std::time::Duration::from_mins(30);

pub(crate) struct DomainTusUploadSession {
    domain_id: String,
    folder_name: String,
    root: PathBuf,
    temp_name: String,
    final_name: String,
    overwrite: bool,
    subject: String,
    total_length: u64,
    offset: u64,
    expected_sha256: Option<String>,
    hasher: Option<Sha256>,
    busy: bool,
    last_active: std::time::Instant,
}

struct TempFileGuard {
    root: PathBuf,
    domain_id: String,
    folder_name: String,
    temp_name: String,
    armed: bool,
}

impl TempFileGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_domain_image_upload_temp(
                &self.root,
                &self.domain_id,
                &self.folder_name,
                &self.temp_name,
            );
        }
    }
}

fn evict_expired_domain_tus_sessions(ctx: &HttpTransferState) {
    let now = std::time::Instant::now();
    let expired: Vec<DomainTusUploadSession> = {
        let mut sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        let ids: Vec<String> = sessions
            .iter()
            .filter(|(_, s)| !s.busy && now.duration_since(s.last_active) > DOMAIN_TUS_IDLE_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| sessions.remove(&id))
            .collect()
    };
    for sess in expired {
        remove_domain_image_upload_temp(
            &sess.root,
            &sess.domain_id,
            &sess.folder_name,
            &sess.temp_name,
        );
        if let Some(access) = ctx.access.as_ref() {
            access.end_domain_upload(&sess.domain_id, &sess.final_name);
        }
    }
}

fn tus_json_error(status: StatusCode, payload: serde_json::Value) -> Response {
    let mut resp = json_error(status, payload);
    resp.headers_mut()
        .insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    resp
}

fn with_tus_resumable(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    resp
}

struct ActiveDomainUploadGuard {
    access: Option<Arc<AccessContext>>,
    domain_id: String,
    filename: String,
    armed: bool,
}

impl ActiveDomainUploadGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveDomainUploadGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(ctx) = self.access.as_ref()
        {
            ctx.end_domain_upload(&self.domain_id, &self.filename);
        }
    }
}

pub(crate) fn domain_routes(transfer: HttpTransferState) -> axum::Router {
    axum::Router::new()
        .route(
            "/domain/{domain_id}/image/{filename}",
            get(handle_get_domain_image).put(handle_put_domain_image),
        )
        .route(
            "/domain/{domain_id}/transfer",
            options(handle_domain_tus_options).post(handle_domain_tus_create),
        )
        .route(
            "/domain/{domain_id}/transfer/{upload_id}",
            options(handle_domain_tus_options)
                .head(handle_domain_tus_head)
                .patch(handle_domain_tus_patch)
                .delete(handle_domain_tus_delete),
        )
        .with_state(transfer)
}

fn resolve_domain_target(
    ctx: &HttpTransferState,
    domain_id: &str,
) -> Result<(PathBuf, String), Box<Response>> {
    let root = ctx.state.dut_artifact_root().ok_or_else(|| {
        Box::new(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "error": "artifact_root_unavailable" }),
        ))
    })?;
    let folder = ctx.state.domain_folder_name(domain_id).ok_or_else(|| {
        Box::new(json_error(
            StatusCode::NOT_FOUND,
            serde_json::json!({
                "error": "domain_not_found",
                "domainId": domain_id,
                "hint": "Call MCP tool domain_list to discover valid domainId values."
            }),
        ))
    })?;
    Ok((root, folder))
}

fn ensure_domain_upload_slot_open(
    ctx: &HttpTransferState,
    domain_id: &str,
    target_filename: &str,
) -> Result<(), Box<Response>> {
    let Some(access) = ctx.access.as_ref() else {
        return Ok(());
    };
    if access.lease.manual_control() {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "manual_takeover",
                "code": "MANUAL_CONTROL",
                "domainId": domain_id,
                "hint": "Manual Takeover is active in duthub; wait for the operator to disable it before uploading shared images."
            }),
        )));
    }
    let topology = ctx.state.domain_topology();
    for dut_id in topology.effective_dut_ids(domain_id) {
        let status = access.lease.status(dut_id);
        if status.phase == LeasePhase::Protected
            && let Some(active_file) = status.protected_file.as_deref()
        {
            let active_base = active_file
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(active_file);
            if active_base.eq_ignore_ascii_case(target_filename) {
                return Err(Box::new(json_error(
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "error": "image_in_use",
                        "code": "IMAGE_IN_USE",
                        "domainId": domain_id,
                        "dutId": dut_id,
                        "file": active_file,
                        "hint": "A DUT in this domain is currently flashing this shared image; wait until flashing finishes or upload under a new filename."
                    }),
                )));
            }
        }
    }
    Ok(())
}

fn reserve_domain_upload_guard(
    ctx: &HttpTransferState,
    domain_id: &str,
    filename: &str,
) -> Result<ActiveDomainUploadGuard, Box<Response>> {
    if let Some(access) = ctx.access.as_ref()
        && !access.try_begin_domain_upload(domain_id, filename)
    {
        return Err(Box::new(json_error(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "upload_in_progress",
                "code": "UPLOAD_IN_PROGRESS",
                "domainId": domain_id,
                "filename": filename,
                "hint": "Another upload for this domain image is already in progress."
            }),
        )));
    }
    Ok(ActiveDomainUploadGuard {
        access: ctx.access.clone(),
        domain_id: domain_id.to_owned(),
        filename: filename.to_owned(),
        armed: true,
    })
}

fn audit_domain(
    ctx: &HttpTransferState,
    principal: &Principal,
    event: &str,
    domain_id: &str,
    outcome: AuditOutcome,
    detail: &str,
) {
    if let Some(access) = ctx.access.as_ref() {
        let (agent, cred) = principal
            .audit_identity()
            .map_or((None, None), |(a, c)| (Some(a), Some(c)));
        let subject = format!("domain:{domain_id}");
        access
            .audit
            .record(event, agent, cred, Some(&subject), outcome, Some(detail));
    }
}

fn record_domain_upload_hash(
    root: &std::path::Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
    sha256: &str,
) {
    let recorded = open_domain_image_for_read(root, domain_id, folder_name, filename).and_then(
        |(_, size, mtime_unix_ms)| {
            record_domain_file_hash(
                root,
                domain_id,
                folder_name,
                filename,
                sha256,
                size,
                mtime_unix_ms,
            )
        },
    );
    if let Err(err) = recorded {
        eprintln!("[mcp] domain upload hash cache failed for {domain_id}/{filename}: {err}");
    }
}

fn principal_subject(principal: &Principal) -> String {
    match principal {
        Principal::LocalAdmin => "local-admin".to_owned(),
        Principal::Agent { credential_id, .. } => credential_id.clone(),
    }
}

async fn handle_put_domain_image(
    State(ctx): State<HttpTransferState>,
    Path((domain_id, filename)): Path<(String, String)>,
    Query(query): Query<PutImageQuery>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Body,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Flash) {
        return *resp;
    }
    let clean_name = match validate_image_filename(&filename) {
        Ok(name) => name.to_owned(),
        Err(err) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "error": "invalid_filename",
                    "code": "INVALID_FILE_ID",
                    "detail": err.to_string(),
                }),
            );
        }
    };
    if let Err(resp) = ensure_domain_upload_slot_open(&ctx, &domain_id, &clean_name) {
        return *resp;
    }
    let _guard = match reserve_domain_upload_guard(&ctx, &domain_id, &clean_name) {
        Ok(guard) => guard,
        Err(resp) => return *resp,
    };
    let expected_sha256 = match parse_optional_sha256_header(&headers, "x-content-sha256") {
        Ok(val) => val,
        Err(msg) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "invalid_checksum_header", "detail": msg }),
            );
        }
    };
    let declared_len = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if let Some(declared) = declared_len
        && declared > MAX_IMAGE_UPLOAD_BYTES
    {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({ "error": "payload_too_large", "maxBytes": MAX_IMAGE_UPLOAD_BYTES }),
        );
    }
    let (root, folder_name) = match resolve_domain_target(&ctx, &domain_id) {
        Ok(pair) => pair,
        Err(resp) => return *resp,
    };
    let temp_name = format!(".upload-{}.part", uuid::Uuid::new_v4().simple());
    let (std_file, _) =
        match create_domain_image_upload_temp(&root, &domain_id, &folder_name, &temp_name) {
            Ok(pair) => pair,
            Err(err) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": "upload_init_failed", "detail": err.to_string() }),
                );
            }
        };
    let mut temp_guard = TempFileGuard {
        root: root.clone(),
        domain_id: domain_id.clone(),
        folder_name: folder_name.clone(),
        temp_name: temp_name.clone(),
        armed: true,
    };
    if let Some(declared) = declared_len
        && declared > 0
    {
        // Best-effort preallocation to reduce fragmentation; streaming still enforces limits.
        let _ = std_file.set_len(declared);
    }
    let (received, hasher) = match stream_body_to_file(
        body,
        std_file,
        StreamWriteConfig {
            start_offset: 0,
            max_total_bytes: MAX_IMAGE_UPLOAD_BYTES,
            overflow_status: StatusCode::PAYLOAD_TOO_LARGE,
            overflow_payload: serde_json::json!({
                "error": "payload_too_large",
                "maxBytes": MAX_IMAGE_UPLOAD_BYTES
            }),
            truncate_to_written: true,
        },
        Sha256::new(),
    )
    .await
    {
        Ok(pair) => pair,
        Err((status, payload)) => {
            return json_error(status, payload);
        }
    };
    if received == 0 {
        return json_error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "empty_upload" }),
        );
    }
    if let Err(resp) = ensure_domain_upload_slot_open(&ctx, &domain_id, &clean_name) {
        return *resp;
    }
    let actual_sha256 = hex_lower(&hasher.finalize());
    if let Some(expected) = expected_sha256.as_deref()
        && expected != actual_sha256
    {
        audit_domain(
            &ctx,
            &principal,
            "domain.image.upload",
            &domain_id,
            AuditOutcome::Denied,
            &format!("PUT {clean_name} checksum mismatch"),
        );
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "error": "checksum_mismatch",
                "expectedSha256": expected,
                "actualSha256": actual_sha256
            }),
        );
    }
    let commit_res = commit_domain_image_upload_temp(
        &root,
        &domain_id,
        &folder_name,
        &temp_name,
        &clean_name,
        query.overwrite,
    );
    temp_guard.disarm();
    match commit_res {
        Ok(file_id) => {
            audit_domain(
                &ctx,
                &principal,
                "domain.image.upload",
                &domain_id,
                AuditOutcome::Ok,
                &format!("PUT {file_id} bytes={received} sha256={actual_sha256}"),
            );
            record_domain_upload_hash(&root, &domain_id, &folder_name, &clean_name, &actual_sha256);
            json_response(
                StatusCode::CREATED,
                serde_json::json!({
                    "ok": true,
                    "domainId": domain_id,
                    "fileId": file_id,
                    "bytes": received,
                    "sha256": actual_sha256,
                }),
            )
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => json_error(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "image_already_exists",
                "detail": err.to_string(),
                "hint": "Choose a new filename or append ?overwrite=true to replace the shared image."
            }),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "upload_commit_failed", "detail": err.to_string() }),
        ),
    }
}

async fn handle_get_domain_image(
    State(ctx): State<HttpTransferState>,
    Path((domain_id, filename)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Read) {
        return *resp;
    }
    let clean_name = match validate_image_filename(&filename) {
        Ok(name) => name.to_owned(),
        Err(err) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "invalid_filename", "detail": err.to_string() }),
            );
        }
    };
    let (root, folder_name) = match resolve_domain_target(&ctx, &domain_id) {
        Ok(pair) => pair,
        Err(resp) => return *resp,
    };
    let (root_for_open, dom_for_open, folder_for_open, name_for_open) = (
        root.clone(),
        domain_id.clone(),
        folder_name.clone(),
        clean_name.clone(),
    );
    let opened = match tokio::task::spawn_blocking(move || {
        let (std_file, size, mtime_unix_ms) = open_domain_image_for_read(
            &root_for_open,
            &dom_for_open,
            &folder_for_open,
            &name_for_open,
        )?;
        let known_sha = lookup_domain_file_hash(
            &root_for_open,
            &dom_for_open,
            &folder_for_open,
            &name_for_open,
            size,
            mtime_unix_ms,
        );
        Ok::<_, std::io::Error>((std_file, size, mtime_unix_ms, known_sha))
    })
    .await
    {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            return json_error(
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": "image_not_found" }),
            );
        }
        Ok(Err(err)) => {
            return json_error(
                StatusCode::FORBIDDEN,
                serde_json::json!({ "error": "image_forbidden", "detail": err.to_string() }),
            );
        }
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "open_worker_failed", "detail": err.to_string() }),
            );
        }
    };
    let (std_file, size, mtime_unix_ms, known_sha) = opened;
    let display_name = format!("domain:{domain_id}/image/{clean_name}");
    stream_opened_file_response(
        &ctx,
        &principal,
        "domain_image",
        &display_name,
        std_file,
        size,
        mtime_unix_ms,
        known_sha,
        None,
        &headers,
    )
    .await
}

async fn handle_domain_tus_options(
    State(ctx): State<HttpTransferState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    h.insert("tus-version", HeaderValue::from_static(TUS_VERSION));
    h.insert(
        "tus-extension",
        HeaderValue::from_static("creation,termination"),
    );
    if let Ok(val) = HeaderValue::from_str(&MAX_IMAGE_UPLOAD_BYTES.to_string()) {
        h.insert("tus-max-size", val);
    }
    resp
}

async fn handle_domain_tus_create(
    State(ctx): State<HttpTransferState>,
    Path(domain_id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    if let Err(resp) = require_tus_resumable(&headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Flash) {
        return *resp;
    }
    let Some(total_length) = headers
        .get("upload-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return tus_json_error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "missing_upload_length" }),
        );
    };
    if total_length == 0 {
        return tus_json_error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "empty_upload" }),
        );
    }
    if total_length > MAX_IMAGE_UPLOAD_BYTES {
        return tus_json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            serde_json::json!({ "error": "payload_too_large", "maxBytes": MAX_IMAGE_UPLOAD_BYTES }),
        );
    }
    let metadata = parse_tus_metadata(&headers);
    let Some(raw_filename) = metadata.get("filename") else {
        return tus_json_error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "missing_filename_metadata" }),
        );
    };
    let clean_name = match validate_image_filename(raw_filename) {
        Ok(name) => name.to_owned(),
        Err(err) => {
            return tus_json_error(
                StatusCode::BAD_REQUEST,
                serde_json::json!({ "error": "invalid_filename", "detail": err.to_string() }),
            );
        }
    };
    let overwrite = metadata
        .get("overwrite")
        .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1");
    evict_expired_domain_tus_sessions(&ctx);
    let expected_sha256 = match metadata.get("sha256") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(trimmed)
            } else {
                return tus_json_error(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({
                        "error": "invalid_checksum_metadata",
                        "detail": "Upload-Metadata 'sha256' must be a 64-character hex SHA-256 digest."
                    }),
                );
            }
        }
    };
    if let Err(resp) = ensure_domain_upload_slot_open(&ctx, &domain_id, &clean_name) {
        return with_tus_resumable(*resp);
    }
    let mut upload_guard = match reserve_domain_upload_guard(&ctx, &domain_id, &clean_name) {
        Ok(guard) => guard,
        Err(resp) => return with_tus_resumable(*resp),
    };
    let (root, folder_name) = match resolve_domain_target(&ctx, &domain_id) {
        Ok(pair) => pair,
        Err(resp) => return with_tus_resumable(*resp),
    };
    let upload_id = uuid::Uuid::new_v4().simple().to_string();
    let temp_name = format!(".upload-{upload_id}.part");
    let (std_file, _) =
        match create_domain_image_upload_temp(&root, &domain_id, &folder_name, &temp_name) {
            Ok(pair) => pair,
            Err(err) => {
                return tus_json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({ "error": "upload_init_failed", "detail": err.to_string() }),
                );
            }
        };
    // Best-effort preallocation to reduce fragmentation; upload-length enforces exact size.
    let _ = std_file.set_len(total_length);
    drop(std_file);
    {
        let mut sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        if sessions.len() >= MAX_DOMAIN_TUS_SESSIONS {
            remove_domain_image_upload_temp(&root, &domain_id, &folder_name, &temp_name);
            return tus_json_error(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({ "error": "too_many_uploads" }),
            );
        }
        sessions.insert(
            upload_id.clone(),
            DomainTusUploadSession {
                domain_id: domain_id.clone(),
                folder_name,
                root,
                temp_name,
                final_name: clean_name,
                overwrite,
                subject: principal_subject(&principal),
                total_length,
                offset: 0,
                expected_sha256,
                hasher: Some(Sha256::new()),
                busy: false,
                last_active: std::time::Instant::now(),
            },
        );
    }
    upload_guard.disarm();
    let location = format!("/domain/{domain_id}/transfer/{upload_id}");
    let mut resp = StatusCode::CREATED.into_response();
    let h = resp.headers_mut();
    h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    if let Ok(loc) = HeaderValue::from_str(&location) {
        h.insert(axum::http::header::LOCATION, loc);
    }
    resp
}

async fn handle_domain_tus_head(
    State(ctx): State<HttpTransferState>,
    Path((domain_id, upload_id)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    if let Err(resp) = require_tus_resumable(&headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Flash) {
        return *resp;
    }
    let subject = principal_subject(&principal);
    let (offset, total_length) = {
        let sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        let Some(sess) = sessions.get(&upload_id) else {
            return tus_json_error(
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": "upload_not_found" }),
            );
        };
        if sess.domain_id != domain_id || sess.subject != subject {
            return tus_json_error(
                StatusCode::FORBIDDEN,
                serde_json::json!({ "error": "upload_owner_mismatch" }),
            );
        }
        (sess.offset, sess.total_length)
    };
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    h.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    if let Ok(v) = HeaderValue::from_str(&offset.to_string()) {
        h.insert("upload-offset", v);
    }
    if let Ok(v) = HeaderValue::from_str(&total_length.to_string()) {
        h.insert("upload-length", v);
    }
    resp
}

async fn handle_domain_tus_patch(
    State(ctx): State<HttpTransferState>,
    Path((domain_id, upload_id)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Body,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    if let Err(resp) = require_tus_resumable(&headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Flash) {
        return *resp;
    }
    let content_type_ok = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/offset+octet-stream")
        });
    if !content_type_ok {
        return tus_json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            serde_json::json!({
                "error": "invalid_content_type",
                "expected": "application/offset+octet-stream"
            }),
        );
    }
    let Some(req_offset) = headers
        .get("upload-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return tus_json_error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "error": "missing_upload_offset" }),
        );
    };
    let subject = principal_subject(&principal);
    let (total_length, final_name, root, folder_name, temp_name, overwrite, expected_sha, hasher) = {
        let mut sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        let Some(sess) = sessions.get_mut(&upload_id) else {
            return tus_json_error(
                StatusCode::NOT_FOUND,
                serde_json::json!({ "error": "upload_not_found" }),
            );
        };
        if sess.domain_id != domain_id || sess.subject != subject {
            return tus_json_error(
                StatusCode::FORBIDDEN,
                serde_json::json!({ "error": "upload_owner_mismatch" }),
            );
        }
        if sess.busy {
            return tus_json_error(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": "upload_busy" }),
            );
        }
        if sess.offset != req_offset {
            return tus_json_error(
                StatusCode::CONFLICT,
                serde_json::json!({
                    "error": "offset_mismatch",
                    "expectedOffset": sess.offset,
                    "actualOffset": req_offset
                }),
            );
        }
        let Some(hasher) = sess.hasher.take() else {
            return tus_json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({ "error": "upload_hasher_unavailable" }),
            );
        };
        sess.busy = true;
        sess.last_active = std::time::Instant::now();
        (
            sess.total_length,
            sess.final_name.clone(),
            sess.root.clone(),
            sess.folder_name.clone(),
            sess.temp_name.clone(),
            sess.overwrite,
            sess.expected_sha256.clone(),
            hasher,
        )
    };
    let release_busy = |hasher_back: Option<Sha256>, new_offset: Option<u64>| {
        let mut sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        if let Some(sess) = sessions.get_mut(&upload_id) {
            sess.busy = false;
            sess.last_active = std::time::Instant::now();
            if let Some(h) = hasher_back {
                sess.hasher = Some(h);
            }
            if let Some(off) = new_offset {
                sess.offset = off;
            }
        }
    };
    if let Err(resp) = ensure_domain_upload_slot_open(&ctx, &domain_id, &final_name) {
        release_busy(Some(hasher), None);
        return with_tus_resumable(*resp);
    }
    let std_file = match open_domain_image_upload_temp_for_write(
        &root,
        &domain_id,
        &folder_name,
        &temp_name,
    ) {
        Ok(f) => f,
        Err(err) => {
            release_busy(Some(hasher), None);
            return tus_json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "upload_open_failed", "detail": err.to_string() }),
            );
        }
    };
    let rollback_hasher = hasher.clone();
    let (written, updated_hasher) = match stream_body_to_file(
        body,
        std_file,
        StreamWriteConfig {
            start_offset: req_offset,
            max_total_bytes: total_length,
            overflow_status: StatusCode::BAD_REQUEST,
            overflow_payload: serde_json::json!({ "error": "upload_exceeds_length" }),
            truncate_to_written: false,
        },
        hasher,
    )
    .await
    {
        Ok(pair) => pair,
        Err((status, payload)) => {
            release_busy(Some(rollback_hasher), None);
            return tus_json_error(status, payload);
        }
    };
    let new_offset = req_offset.saturating_add(written);
    if new_offset < total_length {
        release_busy(Some(updated_hasher), Some(new_offset));
        let mut resp = StatusCode::NO_CONTENT.into_response();
        let h = resp.headers_mut();
        h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
        if let Ok(v) = HeaderValue::from_str(&new_offset.to_string()) {
            h.insert("upload-offset", v);
        }
        return resp;
    }

    lock_unpoisoned(&ctx.domain_tus_sessions).remove(&upload_id);
    // Session-scoped active upload guard is released automatically when this PATCH finishes.
    let _release_upload = ActiveDomainUploadGuard {
        access: ctx.access.clone(),
        domain_id: domain_id.clone(),
        filename: final_name.clone(),
        armed: true,
    };
    let actual_sha256 = hex_lower(&updated_hasher.finalize());
    if let Some(expected) = expected_sha.as_deref()
        && expected != actual_sha256
    {
        remove_domain_image_upload_temp(&root, &domain_id, &folder_name, &temp_name);
        audit_domain(
            &ctx,
            &principal,
            "domain.image.upload",
            &domain_id,
            AuditOutcome::Denied,
            &format!("TUS {final_name} checksum mismatch"),
        );
        let status = StatusCode::from_u16(460).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
        return tus_json_error(
            status,
            serde_json::json!({
                "error": "checksum_mismatch",
                "expectedSha256": expected,
                "actualSha256": actual_sha256
            }),
        );
    }
    if let Err(resp) = ensure_domain_upload_slot_open(&ctx, &domain_id, &final_name) {
        remove_domain_image_upload_temp(&root, &domain_id, &folder_name, &temp_name);
        return with_tus_resumable(*resp);
    }
    match commit_domain_image_upload_temp(
        &root,
        &domain_id,
        &folder_name,
        &temp_name,
        &final_name,
        overwrite,
    ) {
        Ok(file_id) => {
            audit_domain(
                &ctx,
                &principal,
                "domain.image.upload",
                &domain_id,
                AuditOutcome::Ok,
                &format!("TUS {file_id} bytes={total_length} sha256={actual_sha256}"),
            );
            record_domain_upload_hash(&root, &domain_id, &folder_name, &final_name, &actual_sha256);
            let mut resp = StatusCode::NO_CONTENT.into_response();
            let h = resp.headers_mut();
            h.insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
            if let Ok(v) = HeaderValue::from_str(&new_offset.to_string()) {
                h.insert("upload-offset", v);
            }
            if let Ok(v) = HeaderValue::from_str(&file_id) {
                h.insert("x-duthub-file-id", v);
            }
            if let Ok(v) = HeaderValue::from_str(&actual_sha256) {
                h.insert("x-content-sha256", v);
            }
            resp
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => tus_json_error(
            StatusCode::CONFLICT,
            serde_json::json!({ "error": "image_already_exists", "detail": err.to_string() }),
        ),
        Err(err) => tus_json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": "upload_commit_failed", "detail": err.to_string() }),
        ),
    }
}

async fn handle_domain_tus_delete(
    State(ctx): State<HttpTransferState>,
    Path((domain_id, upload_id)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = ctx.validate_host_and_origin(&uri, &headers) {
        return *resp;
    }
    if let Err(resp) = require_tus_resumable(&headers) {
        return *resp;
    }
    let principal =
        match ctx.authenticate_request(&headers, extensions.get::<ConnectInfo<SocketAddr>>()) {
            Ok(p) => p,
            Err(resp) => return *resp,
        };
    if let Err(resp) = ctx.authorize_domain_action(&principal, &domain_id, DutAction::Flash) {
        return *resp;
    }
    let subject = principal_subject(&principal);
    let removed = {
        let mut sessions = lock_unpoisoned(&ctx.domain_tus_sessions);
        match sessions.get(&upload_id) {
            Some(sess) if sess.domain_id == domain_id && sess.subject == subject && !sess.busy => {
                sessions.remove(&upload_id)
            }
            Some(sess) if sess.busy => {
                return tus_json_error(
                    StatusCode::CONFLICT,
                    serde_json::json!({ "error": "upload_busy" }),
                );
            }
            Some(_) => {
                return tus_json_error(
                    StatusCode::FORBIDDEN,
                    serde_json::json!({ "error": "upload_owner_mismatch" }),
                );
            }
            None => {
                return tus_json_error(
                    StatusCode::NOT_FOUND,
                    serde_json::json!({ "error": "upload_not_found" }),
                );
            }
        }
    };
    if let Some(sess) = removed {
        remove_domain_image_upload_temp(
            &sess.root,
            &sess.domain_id,
            &sess.folder_name,
            &sess.temp_name,
        );
        if let Some(access) = ctx.access.as_ref() {
            access.end_domain_upload(&sess.domain_id, &sess.final_name);
        }
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp.headers_mut()
        .insert("tus-resumable", HeaderValue::from_static(TUS_VERSION));
    resp
}
