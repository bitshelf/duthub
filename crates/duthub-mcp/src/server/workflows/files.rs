//! MCP file uploads backend for listener-owned workflows.
//!
//! Implements the draft `io.modelcontextprotocol/files` extension: a client
//! sends file metadata in `tools/call`, uploads the bytes to
//! `PUT /mcp/files/{id}`, then retries the same call with `requestState`.
//! Bytes never enter JSON-RPC, so large firmware images stay out of model
//! context. The retry only commits the staged file after re-checking the
//! owner, DUT, declared size, and SHA-256.

use super::{Grant, McpServerCore, Principal, Workflows, blocking, invalid, io_error};
use crate::http_transfer::{MAX_IMAGE_UPLOAD_BYTES, StreamWriteConfig, stream_body_to_file};
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use duthub_core::dut_artifacts;
use duthub_core::util::lock_unpoisoned;
use rmcp::model::{JsonObject, Tool};
use rmcp::service::RequestContext;
use rmcp::task_manager::TaskContext;
use rmcp::{ErrorData, RoleServer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Extension identifier shared by the server capability, tool annotations,
/// and the result `_meta` download target.
pub(crate) const FILES: &str = "io.modelcontextprotocol/files";

/// Upper bound on concurrently staged uploads, matching the task and export caps.
const MAX_PENDING_UPLOADS: usize = 128;

/// Per-request extensions marker shared with the `/mcp` middleware. The
/// middleware knows the request `Host`, so handlers can emit an absolute
/// upload URL without guessing the listener address.
#[derive(Clone, Debug, Default)]
pub(crate) struct UploadReply {
    base_url: Option<String>,
}

impl UploadReply {
    pub(crate) fn for_headers(headers: &HeaderMap) -> Self {
        let base_url = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .filter(|host| !host.is_empty())
            .map(|host| format!("http://{host}"));
        Self { base_url }
    }

    pub(crate) fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    /// Upload targets travel in the tool result, so the response passes
    /// through unchanged. The signature is kept so the body-limit middleware
    /// can finalize every `/mcp` POST in one place.
    #[expect(
        clippy::unused_self,
        reason = "kept as a method so the middleware finalizes every POST through one receiver"
    )]
    pub(crate) fn finish(self, response: Response) -> std::future::Ready<Response> {
        std::future::ready(response)
    }
}

/// Lifecycle of one staged upload file.
enum Staged {
    Pending,
    Writing,
    Ready { bytes: u64, sha256: String },
    Failed,
}

/// A staged firmware upload. The temporary file lives inside the DUT's
/// `image/` directory so the commit is an atomic rename.
pub(crate) struct Upload {
    id: String,
    url: String,
    principal: Principal,
    root: PathBuf,
    dut_id: String,
    dut_name: String,
    filename: String,
    expected_bytes: Option<u64>,
    expected_sha256: Option<String>,
    temp_name: String,
    temp_path: Mutex<Option<PathBuf>>,
    state: Mutex<Staged>,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Upload")
            .field("dut_id", &self.dut_id)
            .field("filename", &self.filename)
            .field(
                "state",
                &std::mem::discriminant(&*lock_unpoisoned(&self.state)),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        dut_artifacts::remove_image_upload_temp(
            &self.root,
            &self.dut_id,
            &self.dut_name,
            &self.temp_name,
        );
    }
}

/// One finite step of a `firmware_prepare` upload flow. `ready == false`
/// means "result carries the upload target"; `ready == true` means the
/// client retried with `requestState` and the file is staged.
pub(crate) struct Commit {
    upload: Arc<Upload>,
    ready: bool,
}

impl std::fmt::Debug for Commit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Commit")
            .field("upload", &self.upload)
            .field("ready", &self.ready)
            .finish()
    }
}

impl Commit {
    pub(crate) async fn finish(
        self,
        grant: Grant,
        _task: Option<&TaskContext>,
    ) -> Result<Value, rmcp::task_manager::TaskExit> {
        grant.check()?;
        let upload = self.upload;
        if !self.ready {
            return Ok(upload_required(&upload));
        }
        let (bytes, sha256) = {
            let state = lock_unpoisoned(&upload.state);
            match &*state {
                Staged::Ready { bytes, sha256 } => (*bytes, sha256.clone()),
                Staged::Pending | Staged::Writing => {
                    return Err(invalid("Upload not complete").into());
                }
                Staged::Failed => return Err(invalid("Upload failed").into()),
            }
        };
        if upload
            .expected_bytes
            .is_some_and(|expected| expected != bytes)
        {
            return Err(invalid("Uploaded size does not match the declared size").into());
        }
        if upload
            .expected_sha256
            .as_deref()
            .is_some_and(|expected| !expected.eq_ignore_ascii_case(&sha256))
        {
            return Err(invalid("Uploaded SHA-256 does not match the declared digest").into());
        }
        let temp_path = lock_unpoisoned(&upload.temp_path)
            .clone()
            .ok_or_else(|| invalid("Upload not received"))?;
        let root = upload.root.clone();
        let dut_id = upload.dut_id.clone();
        let dut_name = upload.dut_name.clone();
        let temp_name = upload.temp_name.clone();
        let filename = upload.filename.clone();
        let digest = sha256.clone();
        let file_id = blocking(move || {
            // Re-hash the staged file so a rewrite between PUT and the retry
            // cannot smuggle different bytes past the declared digest.
            let mut file = std::fs::File::open(&temp_path).map_err(io_error)?;
            let mut hasher = Sha256::new();
            let copied = super::hash_file(&mut file, &mut hasher).map_err(io_error)?;
            let actual = duthub_core::util::hex_lower(hasher.finalize().as_slice());
            if copied != bytes || actual != digest {
                return Err(invalid("Staged upload changed before commit"));
            }
            let file_id = dut_artifacts::commit_image_upload_temp(
                &root, &dut_id, &dut_name, &temp_name, &filename, false,
            )
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    invalid("Image already exists; choose a different filename")
                }
                _ => io_error(error),
            })?;
            let (_, size, mtime) =
                dut_artifacts::open_owned_file(&root, &dut_id, &dut_name, &file_id)
                    .map_err(io_error)?;
            dut_artifacts::record_file_hash(
                &root, &dut_id, &dut_name, &file_id, &digest, size, mtime,
            )
            .map_err(io_error)?;
            Ok(file_id)
        })
        .await?;
        Ok(json!({
            "dutId": upload.dut_id,
            "filename": upload.filename,
            "fileId": file_id,
            "bytes": bytes,
            "sha256": sha256,
            "status": "verified",
        }))
    }
}

fn upload_required(upload: &Upload) -> Value {
    json!({
        "dutId": upload.dut_id,
        "filename": upload.filename,
        "status": "upload_required",
        "uploads": [{
            "fileId": upload.id,
            "url": upload.url,
            "method": "PUT",
            "headers": {"content-type": "application/octet-stream"},
            "credentials": "include",
            "maxBytes": MAX_IMAGE_UPLOAD_BYTES,
        }],
        "requestState": upload.id,
    })
}

impl Workflows {
    /// Accept the body of `PUT /mcp/files/{id}` and stage it next to the DUT
    /// archive. The owner check keeps one credential from filling another
    /// agent's upload target.
    pub(crate) async fn receive(&self, id: &str, principal: &Principal, body: Body) -> Response {
        let Some(upload) = lock_unpoisoned(&self.uploads).get(id).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if upload.principal != *principal {
            return StatusCode::FORBIDDEN.into_response();
        }
        {
            let mut state = lock_unpoisoned(&upload.state);
            let pending = matches!(*state, Staged::Pending);
            if !pending {
                drop(state);
                return (
                    StatusCode::CONFLICT,
                    axum::Json(json!({"error": "upload_already_received"})),
                )
                    .into_response();
            }
            *state = Staged::Writing;
        }
        let (std_file, temp_path) = match dut_artifacts::create_image_upload_temp(
            &upload.root,
            &upload.dut_id,
            &upload.dut_name,
            &upload.temp_name,
        ) {
            Ok(pair) => pair,
            Err(error) => {
                *lock_unpoisoned(&upload.state) = Staged::Failed;
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error": "upload_init_failed", "detail": error.to_string()})),
                )
                    .into_response();
            }
        };
        let config = StreamWriteConfig {
            start_offset: 0,
            max_total_bytes: MAX_IMAGE_UPLOAD_BYTES,
            overflow_status: StatusCode::PAYLOAD_TOO_LARGE,
            overflow_payload: json!({
                "error": "payload_too_large",
                "maxBytes": MAX_IMAGE_UPLOAD_BYTES,
            }),
            truncate_to_written: true,
        };
        let (bytes, hasher) = match stream_body_to_file(body, std_file, config, Sha256::new()).await
        {
            Ok(pair) => pair,
            Err((status, payload)) => {
                dut_artifacts::remove_image_upload_temp(
                    &upload.root,
                    &upload.dut_id,
                    &upload.dut_name,
                    &upload.temp_name,
                );
                *lock_unpoisoned(&upload.state) = Staged::Failed;
                return (status, axum::Json(payload)).into_response();
            }
        };
        let sha256 = duthub_core::util::hex_lower(hasher.finalize().as_slice());
        let mismatch = if bytes == 0 {
            Some("Upload body must not be empty")
        } else if upload
            .expected_bytes
            .is_some_and(|expected| expected != bytes)
        {
            Some("Uploaded size does not match the declared size")
        } else if upload
            .expected_sha256
            .as_deref()
            .is_some_and(|expected| !expected.eq_ignore_ascii_case(&sha256))
        {
            Some("Uploaded SHA-256 does not match the declared digest")
        } else {
            None
        };
        if let Some(error) = mismatch {
            dut_artifacts::remove_image_upload_temp(
                &upload.root,
                &upload.dut_id,
                &upload.dut_name,
                &upload.temp_name,
            );
            *lock_unpoisoned(&upload.state) = Staged::Failed;
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "upload_mismatch", "detail": error})),
            )
                .into_response();
        }
        *lock_unpoisoned(&upload.temp_path) = Some(temp_path);
        *lock_unpoisoned(&upload.state) = Staged::Ready {
            bytes,
            sha256: sha256.clone(),
        };
        axum::Json(json!({
            "fileId": id,
            "bytes": bytes,
            "sha256": sha256,
        }))
        .into_response()
    }
}

impl McpServerCore {
    /// File uploads need an authenticated HTTP listener and the experimental
    /// switch; direct stdio and evidence snapshots never advertise them.
    pub(crate) fn files_enabled(&self) -> bool {
        !self.evidence_scope
            && !self.is_direct_stdio()
            && self
                .access
                .as_ref()
                .is_some_and(|access| access.auth.settings().experimental_file_uploads)
    }

    /// Whether the requesting client declared the upload or download half of
    /// the files extension. Unsupported clients keep the text-only tool.
    pub(super) fn file_capability(&self, context: &RequestContext<RoleServer>, kind: &str) -> bool {
        if !self.files_enabled() {
            return false;
        }
        context
            .client_capabilities()
            .and_then(|capabilities| capabilities.extensions)
            .and_then(|extensions| extensions.get(FILES).cloned())
            .is_some_and(|settings| settings.get(kind).is_some())
    }

    /// `tools/list` entry for a workflow tool, negotiated against the client
    /// capabilities. A files-capable client sees the `x-mcp-file` argument on
    /// `firmware_prepare`; every other client sees the plain filename schema.
    pub(crate) fn negotiated_tool(
        &self,
        name: &str,
        context: &RequestContext<RoleServer>,
    ) -> Option<Tool> {
        let mut tool = self.workflow_tool(name)?;
        if name == super::FIRMWARE && self.file_capability(context, "upload") {
            let mut schema: JsonObject = (*tool.input_schema).clone();
            if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                properties.insert(
                    "file".to_owned(),
                    json!({
                        "type": "object",
                        "x-mcp-file": {
                            "accept": ["application/octet-stream"],
                            "maxSize": MAX_IMAGE_UPLOAD_BYTES,
                        },
                        "properties": {
                            "id": {"type": "string"},
                            "name": {"type": "string"},
                            "mimeType": {"type": "string"},
                            "size": {"type": "integer"},
                            "sha256": {"type": "string"},
                        },
                        "required": ["name"],
                    }),
                );
            }
            tool.input_schema = Arc::new(schema);
        }
        Some(tool)
    }

    /// Parse the upload half of `firmware_prepare`. Without `requestState`
    /// this registers a target and returns the upload instruction; with it,
    /// the staged file is handed to [`Commit::finish`] for verification.
    pub(super) fn staged(
        &self,
        raw: &Value,
        request_state: Option<&str>,
        context: &RequestContext<RoleServer>,
        grant: &Grant,
        dut_name: &str,
    ) -> Result<Option<Commit>, ErrorData> {
        if !self.files_enabled() {
            return Err(invalid("File uploads are not enabled"));
        }
        if let Some(state) = request_state {
            let upload = lock_unpoisoned(&self.workflows.uploads)
                .get(state)
                .cloned()
                .ok_or_else(|| invalid("Unknown upload state"))?;
            if upload.principal != grant.principal || upload.dut_id != grant.dut {
                return Err(invalid("Unknown upload state"));
            }
            if let Some(filename) = raw.get("filename").and_then(Value::as_str)
                && filename != upload.filename
            {
                return Err(invalid("Upload state does not match this request"));
            }
            return Ok(Some(Commit {
                upload,
                ready: true,
            }));
        }
        let metadata = raw
            .get("file")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid("Missing file metadata"))?;
        let filename = raw
            .get("filename")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Missing filename"))?;
        dut_artifacts::validate_image_filename(filename).map_err(io_error)?;
        if let Some(name) = metadata.get("name").and_then(Value::as_str)
            && name != filename
        {
            return Err(invalid("file.name must match filename"));
        }
        let expected_bytes = metadata.get("size").and_then(Value::as_u64);
        let expected_sha256 = metadata
            .get("sha256")
            .and_then(Value::as_str)
            .or_else(|| raw.get("sha256").and_then(Value::as_str))
            .map(str::to_owned);
        let root = self
            .state
            .dut_artifact_root()
            .ok_or_else(|| invalid("No artifact archive"))?;
        let id = uuid::Uuid::new_v4().to_string();
        let base_url = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<UploadReply>())
            .and_then(UploadReply::base_url)
            .unwrap_or("");
        let upload = Arc::new(Upload {
            url: format!("{base_url}/mcp/files/{id}"),
            id: id.clone(),
            principal: grant.principal.clone(),
            root,
            dut_id: grant.dut.clone(),
            dut_name: dut_name.to_owned(),
            filename: filename.to_owned(),
            expected_bytes,
            expected_sha256,
            temp_name: format!(".mcp-upload-{}.part", uuid::Uuid::new_v4().simple()),
            temp_path: Mutex::new(None),
            state: Mutex::new(Staged::Pending),
        });
        let mut uploads = lock_unpoisoned(&self.workflows.uploads);
        if uploads.len() >= MAX_PENDING_UPLOADS {
            return Err(invalid("Upload capacity reached"));
        }
        uploads.insert(id.clone(), Arc::clone(&upload));
        drop(uploads);
        self.workflows.schedule_cleanup(id);
        Ok(Some(Commit {
            upload,
            ready: false,
        }))
    }
}
