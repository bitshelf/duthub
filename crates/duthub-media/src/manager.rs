//! Headless media capture manager and MCP `MediaOpRequest` bridge for `duthubd`.
//!
//! Owns active per-DUT [`Capture`] streams, mirrors active stream URLs into
//! [`MediaUrls`], implements [`duthub_core::media_op::MediaOpSubmitter`], and
//! reclaims idle ephemeral captures on the daemon's 50 ms scheduler tick.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use duthub_core::dut_quota::DutQuota;
use duthub_core::media_op::{
    MediaArtifact, MediaOp, MediaOpError, MediaOpReply, MediaOpRequest, MediaOpSubmitter,
    RecordingHandle, RecordingId,
};
use duthub_core::model::{CaptureInput, CaptureSettings, DutConfig};
use duthub_core::util::lock_unpoisoned;

use crate::backend::{
    DemandEntry, DemandKind, LeaseId, MEDIA_CAPTURE_ENDED, MEDIA_CAPTURE_FAILED,
    MEDIA_CAPTURE_UNAVAILABLE, MEDIA_NOT_BOUND, MEDIA_RECORDING_IN_PROGRESS,
    MEDIA_RECORDING_UNKNOWN, MEDIA_START_FAILED, ReclaimDecision, artifact_bytes, effective_idle,
    png_dimensions, resolved_capture_settings,
};
use crate::capture::{Capture, MediaUrls, Source};
use crate::preview_sampler::{PreviewFrame, PreviewFrameSampler};

const OP_QUEUE_CAPACITY: usize = 64;

/// Summary of one active capture stream in [`MediaManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaStreamStatus {
    pub dut_id: String,
    pub source: String,
    pub url: String,
    pub ready: bool,
    pub ended: bool,
    pub recording: bool,
    pub status: String,
}

/// Parse a wire capture source name (`hdmi`, `camera`, `capture-<id>`).
#[must_use]
pub fn parse_source(raw: &str) -> Option<Source> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("hdmi") {
        return Some(Source::Hdmi);
    }
    if trimmed.eq_ignore_ascii_case("camera") {
        return Some(Source::Camera);
    }
    trimmed
        .strip_prefix("capture-")
        .or_else(|| trimmed.strip_prefix("device:"))
        .and_then(|id| id.parse::<u32>().ok())
        .map(Source::Device)
}

/// Thread-safe handle handed to MCP and IPC layers implementing
/// [`duthub_core::media_op::MediaOpSubmitter`].
#[derive(Clone)]
pub struct MediaOpQueueHandle {
    tx: mpsc::SyncSender<MediaOpRequest>,
}

impl std::fmt::Debug for MediaOpQueueHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaOpQueueHandle").finish_non_exhaustive()
    }
}

impl MediaOpSubmitter for MediaOpQueueHandle {
    fn submit(&self, request: MediaOpRequest) -> Result<(), MediaOpRequest> {
        match self.tx.try_send(request) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(req) | mpsc::TrySendError::Disconnected(req)) => Err(req),
        }
    }
}

struct ActiveRecording {
    dut_id: String,
    source: Source,
    first_path: PathBuf,
    started: Instant,
    note: Option<String>,
    lease_id: LeaseId,
}

struct ScreenshotTask {
    dut_id: String,
    source: Source,
    lease_id: LeaseId,
    note: Option<String>,
    reply: tokio::sync::oneshot::Sender<MediaOpReply>,
    rx: mpsc::Receiver<Result<PathBuf, String>>,
}

/// Headless capture manager owned by `DaemonCore`.
pub struct MediaManager {
    work_dir: PathBuf,
    quota: Arc<DutQuota>,
    settings: CaptureSettings,
    urls: MediaUrls,
    captures: BTreeMap<(String, Source), Capture>,
    samplers: BTreeMap<(String, Source), PreviewFrameSampler>,
    demands: BTreeMap<(String, Source), DemandEntry>,
    monitor_leases: BTreeMap<(u64, String, Source), LeaseId>,
    recordings: BTreeMap<RecordingId, ActiveRecording>,
    screenshots: Vec<ScreenshotTask>,
    next_lease: LeaseId,
    next_recording: RecordingId,
    op_rx: mpsc::Receiver<MediaOpRequest>,
    submitter: MediaOpQueueHandle,
}

impl std::fmt::Debug for MediaManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaManager")
            .field("active_captures", &self.captures.len())
            .field("active_samplers", &self.samplers.len())
            .field("active_recordings", &self.recordings.len())
            .finish_non_exhaustive()
    }
}

impl MediaManager {
    /// Construct a headless capture manager rooted at `work_dir`.
    #[must_use]
    pub fn new(work_dir: PathBuf, quota: Arc<DutQuota>, settings: CaptureSettings) -> Self {
        let (op_tx, op_rx) = mpsc::sync_channel(OP_QUEUE_CAPACITY);
        Self {
            work_dir,
            quota,
            settings,
            urls: Arc::new(Mutex::new(BTreeMap::new())),
            captures: BTreeMap::new(),
            samplers: BTreeMap::new(),
            demands: BTreeMap::new(),
            monitor_leases: BTreeMap::new(),
            recordings: BTreeMap::new(),
            screenshots: Vec::new(),
            next_lease: 1,
            next_recording: 1,
            op_rx,
            submitter: MediaOpQueueHandle { tx: op_tx },
        }
    }

    #[must_use]
    pub fn submitter(&self) -> Arc<dyn MediaOpSubmitter> {
        Arc::new(self.submitter.clone())
    }

    #[must_use]
    pub fn urls_handle(&self) -> MediaUrls {
        Arc::clone(&self.urls)
    }

    pub fn update_settings(&mut self, settings: CaptureSettings) {
        self.settings = settings;
    }

    #[must_use]
    pub fn settings(&self) -> &CaptureSettings {
        &self.settings
    }

    /// Return currently active MPEG-TS URLs keyed by source wire name for `dut_id`.
    #[must_use]
    pub fn urls_for_dut(&self, dut_id: &str) -> BTreeMap<String, String> {
        lock_unpoisoned(&self.urls)
            .get(dut_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether any capture is actively recording (used by daemon idle-shutdown guard).
    #[must_use]
    pub fn has_active_recordings(&self) -> bool {
        !self.recordings.is_empty() || self.captures.values().any(Capture::is_recording)
    }

    /// Stop captures whose saved DUT bindings were removed or altered.
    pub fn reconcile_bindings(&mut self, duts: &[DutConfig]) {
        let mut keep = BTreeSet::new();
        for dut in duts {
            for source in Source::sources(&dut.media) {
                if source.input(&dut.media).has_video() {
                    keep.insert((dut.id.clone(), source));
                }
            }
        }
        self.captures.retain(|key, _| keep.contains(key));
        self.samplers.retain(|key, _| keep.contains(key));
        self.demands.retain(|key, _| keep.contains(key));
        self.monitor_leases
            .retain(|(_, dut_id, source), _| keep.contains(&(dut_id.clone(), *source)));
        self.sync_urls();
    }

    /// Explicitly start a capture stream for `(dut, source)` if not already active.
    pub fn ensure_capture(
        &mut self,
        dut: &DutConfig,
        source: Source,
        ephemeral: bool,
    ) -> Result<String, String> {
        let key = (dut.id.clone(), source);
        if let Some(existing) = self.captures.get(&key) {
            if !existing.has_ended() {
                return Ok(existing.url.clone());
            }
            self.captures.remove(&key);
        }
        let input = source.input(&dut.media);
        if !input.has_video() {
            return Err("capture source has no configured video input".into());
        }
        let resolved = resolved_capture_settings(&self.settings);
        let capture = Capture::start(&resolved, input)?;
        let url = capture.url.clone();
        self.captures.insert(key.clone(), capture);
        self.demands
            .entry(key)
            .or_insert_with(|| DemandEntry::new(ephemeral));
        self.sync_urls();
        Ok(url)
    }

    /// Pin a capture stream under manual control (desktop UI / explicit IPC start).
    pub fn start_manual(&mut self, dut: &DutConfig, source: Source) -> Result<String, String> {
        let url = self.ensure_capture(dut, source, false)?;
        let key = (dut.id.clone(), source);
        let lease = self.alloc_lease();
        let entry = self
            .demands
            .entry(key)
            .or_insert_with(|| DemandEntry::new(false));
        entry.ephemeral = false;
        entry.acquire(lease, DemandKind::Manual, Instant::now());
        Ok(url)
    }

    /// Stop an active capture for `(dut_id, source)`.
    pub fn stop_capture(&mut self, dut_id: &str, source: Source) {
        let key = (dut_id.to_owned(), source);
        self.samplers.remove(&key);
        self.captures.remove(&key);
        self.demands.remove(&key);
        self.monitor_leases
            .retain(|(_, d, s), _| !(d == dut_id && *s == source));
        self.recordings
            .retain(|_, rec| !(rec.dut_id == dut_id && rec.source == source));
        self.sync_urls();
    }

    /// Acquire or refresh a client-scoped 30 fps monitor lease + sampler for
    /// `(dut, source)`. When `tools.capture.keepWarmOnClose` is enabled, the
    /// demand entry is marked keep-warm so releasing the lease leaves the
    /// capture and sampler alive for the configured idle window, letting a
    /// reopened monitor panel reuse the already-locked device instead of paying
    /// the `DirectShow` open and HDMI re-sync again. The default (disabled)
    /// keeps the original behavior: closing the panel stops the capture.
    pub fn acquire_monitor(
        &mut self,
        client_id: u64,
        dut: &DutConfig,
        source: Source,
    ) -> Result<String, String> {
        let url = self.ensure_capture(dut, source, false)?;
        let key = (dut.id.clone(), source);
        let monitor_key = (client_id, dut.id.clone(), source);
        let lease_id = if let Some(&existing) = self.monitor_leases.get(&monitor_key) {
            existing
        } else {
            let id = self.alloc_lease();
            self.monitor_leases.insert(monitor_key, id);
            id
        };
        let entry = self
            .demands
            .entry(key.clone())
            .or_insert_with(|| DemandEntry::new(false));
        entry.ephemeral = false;
        entry.keep_warm = self.settings.keep_warm_on_close;
        entry.acquire(lease_id, DemandKind::Monitor, Instant::now());

        let need_sampler = match self.samplers.get(&key) {
            Some(sampler) => !sampler.is_running() || sampler.url() != url,
            None => true,
        };
        if need_sampler {
            let ffmpeg_path = self
                .captures
                .get(&key)
                .ok_or_else(|| "capture unavailable".to_owned())?
                .ffmpeg_path()
                .to_path_buf();
            let sampler = PreviewFrameSampler::start(&ffmpeg_path, &url)?;
            self.samplers.insert(key, sampler);
        }
        Ok(url)
    }

    /// Fetch the latest 30 fps sampled JPEG frame for `(dut, source)` if `seq > after_seq`.
    pub fn latest_frame(
        &mut self,
        client_id: u64,
        dut: &DutConfig,
        source: Source,
        after_seq: u64,
    ) -> Result<Option<PreviewFrame>, String> {
        let _url = self.acquire_monitor(client_id, dut, source)?;
        let key = (dut.id.clone(), source);
        Ok(self
            .samplers
            .get(&key)
            .and_then(|sampler| sampler.latest_after(after_seq)))
    }

    /// Release one client's monitor lease for `(dut_id, source)`.
    pub fn release_monitor(&mut self, client_id: u64, dut_id: &str, source: Source) {
        let monitor_key = (client_id, dut_id.to_owned(), source);
        let Some(lease_id) = self.monitor_leases.remove(&monitor_key) else {
            return;
        };
        let key = (dut_id.to_owned(), source);
        if let Some(entry) = self.demands.get_mut(&key) {
            entry.release(lease_id);
        }
        self.reclaim_idle(Instant::now());
        if !self.captures.contains_key(&key) {
            self.samplers.remove(&key);
        }
    }

    /// Release all monitor leases owned by a disconnecting IPC client.
    pub fn release_client_monitors(&mut self, client_id: u64) {
        let keys: Vec<(u64, String, Source)> = self
            .monitor_leases
            .keys()
            .filter(|(cid, _, _)| *cid == client_id)
            .cloned()
            .collect();
        if keys.is_empty() {
            return;
        }
        for monitor_key in keys {
            if let Some(lease_id) = self.monitor_leases.remove(&monitor_key) {
                let key = (monitor_key.1, monitor_key.2);
                if let Some(entry) = self.demands.get_mut(&key) {
                    // A disconnected client is gone for good: do not keep the
                    // capture device warm for the idle window.
                    entry.keep_warm = false;
                    entry.release(lease_id);
                }
            }
        }
        self.reclaim_idle(Instant::now());
    }

    /// Return current status snapshots for all active captures.
    #[must_use]
    pub fn capture_statuses(&self) -> Vec<MediaStreamStatus> {
        self.captures
            .iter()
            .map(|((dut_id, source), capture)| MediaStreamStatus {
                dut_id: dut_id.clone(),
                source: source.key().into_owned(),
                url: capture.url.clone(),
                ready: capture.ready(),
                ended: capture.has_ended(),
                recording: capture.is_recording(),
                status: capture.status(),
            })
            .collect()
    }

    /// Ensure capture is running and construct a standalone blocking screenshot closure.
    pub fn prepare_screenshot(
        &mut self,
        dut: &DutConfig,
        source: Source,
    ) -> Result<impl FnOnce() -> Result<PathBuf, String> + use<>, String> {
        let _ = self.ensure_capture(dut, source, false)?;
        let key = (dut.id.clone(), source);
        let capture = self
            .captures
            .get(&key)
            .ok_or_else(|| "capture unavailable".to_owned())?;
        Ok(capture.screenshot(&self.work_dir, &dut.id, &dut.name, Arc::clone(&self.quota)))
    }

    /// Start a manual recording on `(dut, source)`.
    pub fn start_recording_manual(
        &mut self,
        dut: &DutConfig,
        source: Source,
    ) -> Result<PathBuf, String> {
        let _ = self.ensure_capture(dut, source, false)?;
        let key = (dut.id.clone(), source);
        let capture = self
            .captures
            .get_mut(&key)
            .ok_or_else(|| "capture unavailable".to_owned())?;
        if capture.is_recording() {
            return Err("recording already in progress for this source".to_owned());
        }
        let path = capture.record(&self.work_dir, &dut.id, &dut.name, Arc::clone(&self.quota))?;
        if let Some(entry) = self.demands.get_mut(&key) {
            entry.recording = true;
        }
        Ok(path)
    }

    /// Stop an active manual or managed recording on `(dut_id, source)`.
    pub fn stop_recording_manual(&mut self, dut_id: &str, source: Source) -> Result<(), String> {
        let key = (dut_id.to_owned(), source);
        let capture = self
            .captures
            .get_mut(&key)
            .ok_or_else(|| "capture is not running for this source".to_owned())?;
        capture.stop_recording();
        if let Some(entry) = self.demands.get_mut(&key) {
            entry.recording = false;
            entry.agent_recording = None;
        }
        self.recordings
            .retain(|_, rec| !(rec.dut_id == dut_id && rec.source == source));
        Ok(())
    }

    /// Launch an external `ffplay` preview window if running on the capture host.
    pub fn open_external_preview(
        &mut self,
        dut: &DutConfig,
        source: Source,
    ) -> Result<String, String> {
        let url = self.ensure_capture(dut, source, false)?;
        let key = (dut.id.clone(), source);
        let lease_id = self.alloc_lease();
        let now = Instant::now();
        let entry = self
            .demands
            .entry(key.clone())
            .or_insert_with(|| DemandEntry::new(false));
        entry.ephemeral = false;
        entry.acquire_hold(
            lease_id,
            DemandKind::ExternalPreview,
            now,
            crate::backend::HOLD_SECS,
        );
        let resolved = resolved_capture_settings(&self.settings);
        let title = format!("{} - {}", dut.name, source.named_label(&dut.media));
        let capture = self
            .captures
            .get_mut(&key)
            .ok_or_else(|| "capture unavailable".to_owned())?;
        capture.preview(&resolved, &title)?;
        Ok(url)
    }

    /// Stop all captures, recordings, samplers, and pending operations (daemon shutdown step 3).
    pub fn stop_all(&mut self) {
        self.samplers.clear();
        self.monitor_leases.clear();
        for capture in self.captures.values() {
            capture.stop_recording();
        }
        self.recordings.clear();
        self.captures.clear();
        self.demands.clear();
        self.screenshots.clear();
        self.sync_urls();
    }

    /// Drive queued MCP/IPC media operations, screenshot completions, recording
    /// polls, and idle capture reclamation (called on the 50 ms daemon tick).
    pub fn tick(&mut self, duts: &[DutConfig]) {
        let now = Instant::now();
        while let Ok(request) = self.op_rx.try_recv() {
            self.handle_op(request, duts, now);
        }
        self.poll_screenshots();
        self.poll_recordings();
        self.reclaim_idle(now);
    }

    fn sync_urls(&self) {
        let mut map = lock_unpoisoned(&self.urls);
        map.clear();
        for ((dut_id, source), capture) in &self.captures {
            if capture.has_ended() {
                continue;
            }
            map.entry(dut_id.clone())
                .or_default()
                .insert(source.key().into_owned(), capture.url.clone());
        }
    }

    fn alloc_lease(&mut self) -> LeaseId {
        let id = self.next_lease;
        self.next_lease = self.next_lease.wrapping_add(1).max(1);
        id
    }

    fn alloc_recording_id(&mut self) -> RecordingId {
        let id = self.next_recording;
        self.next_recording = self.next_recording.wrapping_add(1).max(1);
        id
    }

    fn resolve_source(dut: &DutConfig, requested: Option<&str>) -> Option<Source> {
        if let Some(raw) = requested {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("hdmi") {
                return dut.media.hdmi.has_video().then_some(Source::Hdmi);
            }
            if trimmed.eq_ignore_ascii_case("camera") {
                return dut.media.camera.has_video().then_some(Source::Camera);
            }
            if let Some(id_str) = trimmed
                .strip_prefix("capture-")
                .or_else(|| trimmed.strip_prefix("device:"))
                && let Ok(id) = id_str.parse::<u32>()
            {
                let src = Source::Device(id);
                return src.input(&dut.media).has_video().then_some(src);
            }
            return None;
        }
        Source::sources(&dut.media).find(|src| src.input(&dut.media).has_video())
    }

    fn handle_op(&mut self, request: MediaOpRequest, duts: &[DutConfig], now: Instant) {
        let dut = duts.iter().find(|d| d.id == request.dut_id);
        match request.op {
            MediaOp::Snapshot { note } => {
                let Some(dut) = dut else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_NOT_BOUND,
                        message: "DUT not found in saved configuration".into(),
                    }));
                    return;
                };
                let Some(src) = Self::resolve_source(dut, request.source.as_deref()) else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_NOT_BOUND,
                        message: "no matching enabled capture source for DUT".into(),
                    }));
                    return;
                };
                if let Err(err) = self.ensure_capture(dut, src, true) {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_START_FAILED,
                        message: err,
                    }));
                    return;
                }
                let key = (dut.id.clone(), src);
                let lease = self.alloc_lease();
                self.demands
                    .entry(key.clone())
                    .or_insert_with(|| DemandEntry::new(true))
                    .acquire(lease, DemandKind::AgentOp, now);
                let Some(capture) = self.captures.get(&key) else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_CAPTURE_UNAVAILABLE,
                        message: "capture unavailable".into(),
                    }));
                    return;
                };
                let task =
                    capture.screenshot(&self.work_dir, &dut.id, &dut.name, Arc::clone(&self.quota));
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(task());
                });
                self.screenshots.push(ScreenshotTask {
                    dut_id: dut.id.clone(),
                    source: src,
                    lease_id: lease,
                    note,
                    reply: request.reply,
                    rx,
                });
            }
            MediaOp::RecordStart { note } => {
                let Some(dut) = dut else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_NOT_BOUND,
                        message: "DUT not found in saved configuration".into(),
                    }));
                    return;
                };
                let Some(src) = Self::resolve_source(dut, request.source.as_deref()) else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_NOT_BOUND,
                        message: "no matching enabled capture source for DUT".into(),
                    }));
                    return;
                };
                if self
                    .recordings
                    .values()
                    .any(|rec| rec.dut_id == dut.id && rec.source == src)
                {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_RECORDING_IN_PROGRESS,
                        message: "recording already in progress for this source".into(),
                    }));
                    return;
                }
                if let Err(err) = self.ensure_capture(dut, src, true) {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_START_FAILED,
                        message: err,
                    }));
                    return;
                }
                let key = (dut.id.clone(), src);
                let lease = self.alloc_lease();
                let recording_id = self.alloc_recording_id();
                let Some(capture) = self.captures.get_mut(&key) else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_CAPTURE_UNAVAILABLE,
                        message: "capture unavailable".into(),
                    }));
                    return;
                };
                match capture.record(&self.work_dir, &dut.id, &dut.name, Arc::clone(&self.quota)) {
                    Ok(first_path) => {
                        let entry = self
                            .demands
                            .entry(key)
                            .or_insert_with(|| DemandEntry::new(true));
                        entry.acquire(lease, DemandKind::AgentOp, now);
                        entry.recording = true;
                        entry.agent_recording = Some(recording_id);
                        let started_at_ms = unix_millis();
                        let handle = RecordingHandle {
                            recording_id,
                            source: src.key().into_owned(),
                            first_path: first_path.display().to_string(),
                            started_at_ms,
                            note: note.clone(),
                        };
                        self.recordings.insert(
                            recording_id,
                            ActiveRecording {
                                dut_id: dut.id.clone(),
                                source: src,
                                first_path,
                                started: now,
                                note,
                                lease_id: lease,
                            },
                        );
                        let _ = request.reply.send(MediaOpReply::Recording(handle));
                    }
                    Err(err) => {
                        let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                            code: MEDIA_CAPTURE_FAILED,
                            message: err,
                        }));
                    }
                }
            }
            MediaOp::RecordStop { recording_id } => {
                let Some(active) = self.recordings.remove(&recording_id) else {
                    let _ = request.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_RECORDING_UNKNOWN,
                        message: format!("unknown recording id '{recording_id}'"),
                    }));
                    return;
                };
                let key = (active.dut_id.clone(), active.source);
                let final_path = if let Some(capture) = self.captures.get_mut(&key) {
                    capture.stop_recording();
                    active.first_path.clone()
                } else {
                    active.first_path.clone()
                };
                if let Some(entry) = self.demands.get_mut(&key) {
                    entry.recording = false;
                    entry.agent_recording = None;
                    entry.release(active.lease_id);
                }
                let bytes = artifact_bytes(&final_path).unwrap_or(0);
                let rotated = final_path != active.first_path;
                let artifact = MediaArtifact {
                    path: final_path.display().to_string(),
                    first_path: Some(active.first_path.display().to_string()),
                    rotated,
                    bytes,
                    width: None,
                    height: None,
                    duration_secs: Some(active.started.elapsed().as_secs()),
                    note: active.note,
                    source: Some(active.source.key().into_owned()),
                };
                let _ = request.reply.send(MediaOpReply::Artifact(artifact));
            }
        }
    }

    fn poll_screenshots(&mut self) {
        let mut remaining = Vec::new();
        for task in self.screenshots.drain(..) {
            match task.rx.try_recv() {
                Ok(Ok(path)) => {
                    let key = (task.dut_id.clone(), task.source);
                    if let Some(entry) = self.demands.get_mut(&key) {
                        entry.release(task.lease_id);
                    }
                    let artifact = build_snapshot_artifact(
                        &path,
                        task.note,
                        Some(task.source.key().into_owned()),
                    );
                    let _ = task.reply.send(MediaOpReply::Artifact(artifact));
                }
                Ok(Err(err)) => {
                    let key = (task.dut_id.clone(), task.source);
                    if let Some(entry) = self.demands.get_mut(&key) {
                        entry.release(task.lease_id);
                    }
                    let _ = task.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_CAPTURE_FAILED,
                        message: err,
                    }));
                }
                Err(mpsc::TryRecvError::Empty) => remaining.push(task),
                Err(mpsc::TryRecvError::Disconnected) => {
                    let key = (task.dut_id.clone(), task.source);
                    if let Some(entry) = self.demands.get_mut(&key) {
                        entry.release(task.lease_id);
                    }
                    let _ = task.reply.send(MediaOpReply::Err(MediaOpError {
                        code: MEDIA_CAPTURE_ENDED,
                        message: "screenshot worker disconnected".into(),
                    }));
                }
            }
        }
        self.screenshots = remaining;
    }

    fn poll_recordings(&mut self) {
        for ((dut_id, source), capture) in &mut self.captures {
            let is_rec = capture.is_recording();
            if let Some(entry) = self.demands.get_mut(&(dut_id.clone(), *source)) {
                entry.recording = is_rec;
            }
            if capture.poll_recording().is_some() {
                let ended: Vec<RecordingId> = self
                    .recordings
                    .iter()
                    .filter(|(_, r)| r.dut_id == *dut_id && r.source == *source)
                    .map(|(id, _)| *id)
                    .collect();
                for id in ended {
                    self.recordings.remove(&id);
                }
            }
        }
    }

    fn reclaim_idle(&mut self, now: Instant) {
        let idle = effective_idle(&self.settings);
        let mut to_stop = Vec::new();
        for (key, entry) in &mut self.demands {
            entry.sweep_expired(now);
            match entry.decide(now, idle) {
                ReclaimDecision::StopNow | ReclaimDecision::Reclaim => to_stop.push(key.clone()),
                ReclaimDecision::Keep | ReclaimDecision::Pinned | ReclaimDecision::NotLeased => {}
            }
        }
        if !to_stop.is_empty() {
            for key in to_stop {
                self.samplers.remove(&key);
                self.captures.remove(&key);
                self.demands.remove(&key);
                self.monitor_leases
                    .retain(|(_, dut_id, source), _| !(*dut_id == key.0 && *source == key.1));
            }
            self.sync_urls();
        }
    }
}

/// Validate that no two saved DUTs bind the exact same capture video endpoint.
pub fn validate_bindings(duts: &[DutConfig]) -> Result<(), String> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for dut in duts {
        for input in [&dut.media.hdmi, &dut.media.camera]
            .into_iter()
            .chain(dut.media.devices.iter().map(|d| &d.input))
        {
            if !input.has_video() {
                continue;
            }
            let key = normalize_video_key(&input.video);
            if let Some(other) = seen.insert(key, dut.id.clone())
                && other != dut.id
            {
                return Err(format!(
                    "capture video device '{}' is bound to multiple DUTs ({other} and {})",
                    input.video.trim(),
                    dut.id
                ));
            }
        }
    }
    Ok(())
}

fn normalize_video_key(video: &str) -> String {
    let trimmed = video.trim();
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn build_snapshot_artifact(
    path: &Path,
    note: Option<String>,
    source: Option<String>,
) -> MediaArtifact {
    let bytes = artifact_bytes(path).unwrap_or(0);
    let (width, height) = std::fs::read(path)
        .ok()
        .and_then(|data| png_dimensions(&data))
        .map_or((None, None), |(w, h)| (Some(w), Some(h)));
    MediaArtifact {
        path: path.display().to_string(),
        first_path: None,
        rotated: false,
        bytes,
        width,
        height,
        duration_secs: None,
        note,
        source,
    }
}

/// Resolve a saved [`CaptureInput`] for `(dut, source)`.
#[must_use]
pub fn saved_capture(dut: &DutConfig, source: Source) -> &CaptureInput {
    source.input(&dut.media)
}
