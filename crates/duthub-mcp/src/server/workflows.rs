//! Listener-owned MCP workflows and immutable evidence exports.
mod files;
use super::{AccessContext, DutAction, McpServerCore, Principal};
use duthub_core::{
    dut_artifacts, log_archive,
    util::{hex_lower, lock_unpoisoned},
};
pub(crate) use files::{FILES, UploadReply};
use rmcp::{
    ErrorData, RoleServer,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CreateTaskResult, ProtocolVersion,
        ReadResourceResponse, ReadResourceResult, ResourceContents, Tool,
    },
    service::RequestContext,
    task_manager::{TaskContext, TaskExit, TaskManager, TaskOptions},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Seek, Write},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

pub(super) const LOG: &str = "log_evidence_prepare";
pub(super) const FIRMWARE: &str = "firmware_prepare";
const RETENTION: Duration = Duration::from_mins(15);
type Context = RequestContext<RoleServer>;
fn invalid(msg: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(msg.into(), None)
}
#[expect(
    clippy::needless_pass_by_value,
    reason = "used as an owned `map_err` handler"
)]
fn io_error(e: std::io::Error) -> ErrorData {
    ErrorData::internal_error(format!("Artifact I/O failed ({:?})", e.kind()), None)
}
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ErrorData> + Send + 'static,
) -> Result<T, ErrorData> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ErrorData::internal_error("Workflow worker stopped", None))?
}

/// Feed a whole file into a SHA-256 hasher without materializing it in memory.
fn hash_file(file: &mut std::fs::File, hasher: &mut Sha256) -> std::io::Result<u64> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
    }
}

#[derive(Clone)]
pub(crate) struct Grant {
    principal: Principal,
    access: Option<Arc<AccessContext>>,
    dut: String,
    action: DutAction,
}
impl Grant {
    pub(crate) fn check(&self) -> Result<(), ErrorData> {
        if let Some(access) = &self.access
            && self.principal != Principal::LocalAdmin
        {
            access
                .auth
                .authorize(&self.principal, &self.dut, self.action)
                .map_err(|_| {
                    crate::auth_http::unauthorized_error(&self.dut, self.action.as_str())
                })?;
        }
        Ok(())
    }
    pub(crate) fn verify(&self, principal: &Principal) -> Result<(), ErrorData> {
        if principal != &self.principal {
            return Err(invalid("Unknown workflow handle"));
        }
        self.check()
    }
}

struct Job {
    grant: Grant,
    manager: TaskManager,
    id: String,
}
impl Drop for Job {
    fn drop(&mut self) {
        let _ = self.manager.cancel_task(&self.id);
    }
}
pub(crate) struct Export {
    pub(crate) file: tempfile::NamedTempFile,
    pub(crate) size: u64,
    pub(crate) grant: Grant,
}
#[derive(Default)]
pub(crate) struct Workflows {
    uploads: Mutex<HashMap<String, Arc<files::Upload>>>,
    jobs: Mutex<HashMap<String, Job>>,
    exports: Mutex<HashMap<String, Arc<Export>>>,
}
impl Workflows {
    fn schedule_cleanup(self: &Arc<Self>, id: String) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(RETENTION).await;
            if let Some(store) = weak.upgrade() {
                lock_unpoisoned(&store.uploads).remove(&id);
                lock_unpoisoned(&store.jobs).remove(&id);
                lock_unpoisoned(&store.exports).remove(&id);
            }
        });
    }
    pub(crate) fn export(&self, id: &str) -> Option<Arc<Export>> {
        lock_unpoisoned(&self.exports).get(id).cloned()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LogArgs {
    dut_id: String,
    start_segment: Option<String>,
    end_segment: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FirmwareArgs {
    dut_id: String,
    filename: String,
    sha256: Option<String>,
}
struct LogJob {
    work_dir: PathBuf,
    artifact_root: PathBuf,
    args: LogArgs,
}
enum Work {
    Logs(LogJob),
    Upload(files::Commit),
    Firmware {
        root: PathBuf,
        name: String,
        args: FirmwareArgs,
    },
}
impl McpServerCore {
    pub(super) fn workflow_enabled(&self, name: &str) -> bool {
        !self.evidence_scope
            && match name {
                LOG => self.state.log_archive_dir().is_some(),
                FIRMWARE => self.notifier.is_some() && self.state.dut_artifact_root().is_some(),
                _ => false,
            }
    }
    pub(super) fn workflow_tool(&self, name: &str) -> Option<Tool> {
        if !self.workflow_enabled(name) {
            return None;
        }
        let (name, description, properties, required) = match name {
            LOG => (
                LOG,
                "Prepare immutable serial log evidence for a DUT.",
                json!({"dutId":{"type":"string"},"startSegment":{"type":"string"},"endSegment":{"type":"string"}}),
                vec!["dutId"],
            ),
            FIRMWARE => (
                FIRMWARE,
                "Verify a firmware image in the selected DUT archive.",
                json!({"dutId":{"type":"string"},"filename":{"type":"string"},"sha256":{"type":"string"}}),
                vec!["dutId", "filename"],
            ),
            _ => return None,
        };
        let schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        Some(Tool::new(name, description, schema.as_object()?.clone()))
    }
    pub(super) async fn prepare_workflow(
        &self,
        request: CallToolRequestParams,
        ctx: &Context,
    ) -> Result<CallToolResponse, ErrorData> {
        let principal = self.resolve_principal(ctx)?;
        let raw = Value::Object(request.arguments.unwrap_or_default());
        let dut = raw
            .get("dutId")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Missing dutId"))?
            .to_owned();
        let action = if request.name == LOG {
            DutAction::Read
        } else {
            DutAction::Flash
        };
        self.authorize(&principal, &dut, action)?;
        let info = self
            .state
            .dut_info(&dut)
            .ok_or_else(|| invalid("Unknown DUT"))?;
        let grant = Grant {
            principal,
            dut,
            action,
            access: self.access.clone(),
        };
        let download = self.file_capability(ctx, "download");
        let work = match request.name.as_ref() {
            FIRMWARE if raw.get("file").is_some() || request.request_state.is_some() => {
                match self.staged(
                    &raw,
                    request.request_state.as_deref(),
                    ctx,
                    &grant,
                    &info.name,
                )? {
                    Some(commit) => Work::Upload(commit),
                    None => return Ok(CallToolResult::success(vec![]).into()),
                }
            }
            LOG => {
                let work_dir = self
                    .state
                    .log_archive_dir()
                    .ok_or_else(|| invalid("No log archive"))?;
                let artifact_root = self
                    .state
                    .dut_artifact_root()
                    .unwrap_or_else(|| work_dir.clone());
                Work::Logs(LogJob {
                    work_dir,
                    artifact_root,
                    args: serde_json::from_value(raw).map_err(|e| invalid(e.to_string()))?,
                })
            }
            FIRMWARE => Work::Firmware {
                root: self
                    .state
                    .dut_artifact_root()
                    .ok_or_else(|| invalid("No artifact archive"))?,
                name: info.name,
                args: serde_json::from_value(raw).map_err(|e| invalid(e.to_string()))?,
            },
            _ => return Err(invalid("Unknown workflow")),
        };
        let caps = ctx.meta.client_capabilities().unwrap_or_default();
        let form = caps.elicitation.and_then(|e| e.form).is_some();
        let store = Arc::downgrade(&self.workflows);
        if ctx
            .protocol_version()
            .is_some_and(|v| v >= ProtocolVersion::V_2026_07_28)
            && ctx
                .meta
                .client_capabilities()
                .is_some_and(|c| c.supports_tasks())
        {
            let mut jobs = lock_unpoisoned(&self.workflows.jobs);
            if jobs.len() >= 128 {
                return Err(invalid("Task capacity reached"));
            }
            let manager = TaskManager::new();
            let owner = grant.clone();
            let mut options = TaskOptions::default();
            options.ttl_ms = Some(900_000);
            let task=manager.spawn(options,move|task| Box::pin(async move{
                tokio::select!{()=task.cancelled()=>Err(TaskExit::Cancelled),res=run(work,owner,store,form.then_some(&task),download)=>res}
            }));
            jobs.insert(
                task.task_id.clone(),
                Job {
                    grant,
                    manager,
                    id: task.task_id.clone(),
                },
            );
            self.workflows.schedule_cleanup(task.task_id.clone());
            Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
        } else {
            let result = run(work, grant, store, None, download)
                .await
                .map_err(|e| match e {
                    TaskExit::Error(err) => err,
                    TaskExit::Cancelled => invalid("Workflow cancelled"),
                })?;
            Ok(result.into())
        }
    }
    pub(super) fn manager(&self, id: &str, ctx: &Context) -> Result<TaskManager, ErrorData> {
        let principal = self.resolve_principal(ctx)?;
        let jobs = lock_unpoisoned(&self.workflows.jobs);
        let job = jobs.get(id).ok_or_else(|| invalid("Unknown task"))?;
        job.grant.verify(&principal)?;
        Ok(job.manager.clone())
    }
    pub(super) async fn read_export(
        &self,
        uri: &str,
        principal: &Principal,
    ) -> Result<ReadResourceResponse, ErrorData> {
        use base64::Engine as _;
        let tail = uri
            .strip_prefix("duthub://evidence/")
            .ok_or_else(|| invalid("Unknown export"))?;
        let (id, offset) = tail.split_once("?offset=").unwrap_or((tail, "0"));
        let offset = offset
            .parse::<u64>()
            .map_err(|_| invalid("Invalid offset"))?;
        let export = self
            .workflows
            .export(id)
            .ok_or_else(|| invalid("Unknown export"))?;
        export.grant.verify(principal)?;
        let bytes = blocking(move || {
            if offset > export.size {
                return Err(invalid("Offset exceeds export length"));
            }
            let mut file = export.file.reopen().map_err(io_error)?;
            file.seek(std::io::SeekFrom::Start(offset))
                .map_err(io_error)?;
            let mut bytes = Vec::new();
            file.take(256 * 1024)
                .read_to_end(&mut bytes)
                .map_err(io_error)?;
            Ok(bytes)
        })
        .await?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::blob(base64::engine::general_purpose::STANDARD.encode(bytes), uri)
                .with_mime_type("application/octet-stream"),
        ])
        .into())
    }
}
async fn run(
    work: Work,
    grant: Grant,
    store: Weak<Workflows>,
    task: Option<&TaskContext>,
    download: bool,
) -> Result<CallToolResult, TaskExit> {
    grant.check()?;
    let value=match work{
        Work::Upload(commit)=>commit.finish(grant,task).await?,
        Work::Logs(job)=>logs(job,grant,store,task).await?,
        Work::Firmware{root,name,args}=>blocking(move||{
            dut_artifacts::validate_image_filename(&args.filename).map_err(io_error)?;
            let (mut file,size,_)=dut_artifacts::open_owned_file(&root,&args.dut_id,&name,&format!("image/{}",args.filename)).map_err(io_error)?;
            let mut hash=Sha256::new();
            let bytes=hash_file(&mut file,&mut hash).map_err(io_error)?;
            let sha256=hex_lower(hash.finalize().as_slice());
            if bytes!=size || args.sha256.is_some_and(|v|!v.eq_ignore_ascii_case(&sha256)){
                return Err(invalid("Image size or SHA-256 mismatch"));
            }
            grant.check()?;
            Ok(json!({"dutId":args.dut_id,"filename":args.filename,"bytes":bytes,"sha256":sha256,"status":"verified"}))
        }).await?,
    };
    let target=download.then(||value.get("resourceUri")?.as_str()?.strip_prefix("duthub://evidence/")).flatten().map(|id|json!({"downloads":[{"name":"serial.log","mimeType":"application/octet-stream","size":value["bytes"],"path":format!("/files/{id}"),"credentials":"include"}]}));
    let mut result = CallToolResult::structured(value);
    if let Some(target) = target {
        result
            .meta
            .get_or_insert_with(Default::default)
            .insert(FILES.into(), target);
    }
    Ok(result)
}

async fn logs(
    job: LogJob,
    grant: Grant,
    store: Weak<Workflows>,
    task: Option<&TaskContext>,
) -> Result<Value, TaskExit> {
    let LogJob {
        work_dir,
        artifact_root,
        args,
    } = job;
    let (work_dir, artifact_root, segments) = blocking({
        let dut = args.dut_id.clone();
        move || {
            let roots = log_archive::resolve_roots(&work_dir, Some(&artifact_root));
            let segments = log_archive::snapshot_segments_with_paths(&roots, &dut, None, None);
            Ok((work_dir, artifact_root, segments))
        }
    })
    .await?;
    let ids: Vec<_> = segments.iter().map(|s| s.segment.id.as_str()).collect();
    let mut start = args.start_segment;
    let mut end = args.end_segment;
    if ids.len() > 1 && start.is_none() && end.is_none() {
        let Some(task) = task else {
            return Err(ErrorData::invalid_params(
                "Select startSegment and endSegment",
                Some(json!({"segments":ids})),
            )
            .into());
        };
        let choice = json!({"type":"string","enum":ids});
        let prompt=serde_json::from_value(json!({"method":"elicitation/create","params":{"mode":"form","message":"Select the first and last log segments.","requestedSchema":{"type":"object","properties":{"startSegment":choice,"endSegment":choice},"required":["startSegment","endSegment"]}}})).map_err(|e|invalid(e.to_string()))?;
        let answer = task.request_input("range", prompt).await?;
        if answer["action"] != "accept" {
            return Err(TaskExit::Cancelled);
        }
        start = Some(
            answer["content"]["startSegment"]
                .as_str()
                .ok_or_else(|| invalid("Missing startSegment"))?
                .to_owned(),
        );
        end = Some(
            answer["content"]["endSegment"]
                .as_str()
                .ok_or_else(|| invalid("Missing endSegment"))?
                .to_owned(),
        );
    }
    let index = |id: &str| {
        ids.iter()
            .position(|v| *v == id)
            .ok_or_else(|| invalid("Unknown segment"))
    };
    let first = start.as_deref().map(index).transpose()?.unwrap_or(0);
    let last = end
        .as_deref()
        .map(index)
        .transpose()?
        .map_or(ids.len(), |i| i + 1);
    if first >= last && !ids.is_empty() {
        return Err(invalid("Invalid segment order").into());
    }
    let selected = segments[first..last].to_vec();
    grant.check()?;
    let result=blocking(move||{
        let roots=log_archive::resolve_roots(&work_dir,Some(&artifact_root));
        let mut file=tempfile::NamedTempFile::new().map_err(io_error)?;
        let mut hash=Sha256::new();
        let mut preview=Vec::new();
        let mut size=0;
        let mut buffer=vec![0;65536];
        for item in &selected {
            let input=log_archive::open_snapshot_segment(&roots,&args.dut_id,item).map_err(io_error)?;
            let mut input=input.take(item.segment.bytes);
            while input.limit()>0 {
                let n=input.read(&mut buffer).map_err(io_error)?;
                if n==0{return Err(invalid("Log segment was truncated"));}
                file.write_all(&buffer[..n]).map_err(io_error)?;
                hash.update(&buffer[..n]);
                preview.extend_from_slice(&buffer[..n.min(4096-preview.len())]);
                size+=n as u64;
            }
        }
        grant.check()?;
        let store=store.upgrade().ok_or_else(||invalid("Listener stopped"))?;
        let id=uuid::Uuid::new_v4().to_string();
        let mut exports=lock_unpoisoned(&store.exports);
        if exports.len()>=128{return Err(invalid("Export capacity reached"));}
        exports.insert(id.clone(),Arc::new(Export{file,size,grant}));
        store.schedule_cleanup(id.clone());
        Ok(json!({"dutId":args.dut_id,"startSegment":selected.first().map(|s|&s.segment.id),"endSegment":selected.last().map(|s|&s.segment.id),"segmentCount":selected.len(),"bytes":size,"sha256":hex_lower(hash.finalize().as_slice()),"preview":String::from_utf8_lossy(&preview),"resourceUri":format!("duthub://evidence/{id}"),"chunkBytes":262_144}))
    }).await?;
    Ok(result)
}
