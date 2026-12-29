//! Serial session commands, shared logging, and the demo driver.
//!
//! The demo replays normal boot and kernel panic fixtures.
//! It then starts an interactive simulated shell for testing without hardware.
//! The hardware driver uses the same command channel with a real serial port
//! and renders the device's own echo through the terminal emulator.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};

use tokio::sync::mpsc;

use std::time::Duration;

use tokio::sync::Notify;

use duthub_core::audit::{AuditOutcome, AuditSink};
use duthub_core::ipc::{ChunkStyle, EventEnvelope, UiEvent};
use duthub_core::lease::{LeaseAuthority, WriteCtx};
use duthub_core::{DeviceError, DeviceResult};

use crate::bus::EventBus;
use crate::logs::SessionLogWriter;
use crate::session::LineEnding;

/// Maximum number of bytes merged into one keyboard write.
/// The limit covers typical keystroke bursts without delaying other commands.
/// Keep the batching helper available when the hardware feature is disabled.
#[cfg_attr(not(feature = "real-hardware"), allow(dead_code))]
pub(crate) const TX_MERGE_BYTES: usize = 256;

/// Merge consecutive queued byte writes with the same lease context and the
/// same annotation flag, so a batch is shown exactly the way it was queued.
/// Return the first incompatible command for ordered dispatch by the caller.
/// Keep each original command separate in the batch for auditing.
/// The admission check already ran for each command.
/// The actor rechecks the shared lease just before writing the batch.
#[cfg_attr(not(feature = "real-hardware"), allow(dead_code))]
pub(crate) fn absorb_keystrokes(
    cmd_rx: &mut tokio::sync::mpsc::Receiver<SessionCommand>,
    first: Vec<u8>,
    lease: Option<&WriteCtx>,
    annotate: bool,
) -> (Vec<Vec<u8>>, Option<SessionCommand>) {
    let total = |batch: &[Vec<u8>]| batch.iter().map(std::vec::Vec::len).sum::<usize>();
    let mut batch = vec![first];
    let mut deferred = None;
    while total(&batch) < TX_MERGE_BYTES {
        match cmd_rx.try_recv() {
            Ok(SessionCommand::WriteBytes {
                bytes: more,
                lease: more_lease,
                annotate: more_annotate,
            }) if more_lease.as_ref() == lease
                && more_annotate == annotate
                && total(&batch) + more.len() <= TX_MERGE_BYTES =>
            {
                batch.push(more);
            }
            Ok(other) => {
                deferred = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
    (batch, deferred)
}

/// Commands sent to the task that owns the serial handle.
pub enum SessionCommand {
    /// A line of input with or without an existing line ending.
    /// The lease context comes from write admission and can be absent on permitted unleased paths.
    /// `annotate` marks a write an operator cannot see being typed (an Agent's),
    /// so the session publishes it as a `[TX]` line.
    /// `osc_highlight` asks the VT actor to bracket this write with OSC 3008 / OSC 133
    /// command boundaries so no `# [agent]` suffix is needed.
    Write {
        text: String,
        lease: Option<WriteCtx>,
        annotate: bool,
        osc_highlight: bool,
    },
    /// A complete multiline heartbeat probe with its source script for the demo.
    WriteHeartbeatBatch {
        text: String,
        batch: std::sync::Arc<crate::heartbeat::HeartbeatBatch>,
        lease: Option<WriteCtx>,
    },
    /// Send keyboard bytes as supplied, including Enter and Backspace.
    /// The hardware path adds neither a line ending nor local echo.
    /// `annotate` has the same meaning as on `Write`.
    WriteBytes {
        bytes: Vec<u8>,
        lease: Option<WriteCtx>,
        annotate: bool,
    },
    /// Change the baud rate. Hardware sessions reopen the port and confirm via `reply`.
    SetBaud {
        baud: u32,
        reply: Option<tokio::sync::oneshot::Sender<DeviceResult<()>>>,
    },
    /// Push a fresh screen snapshot immediately (e.g. after baud override metadata changes).
    RefreshScreen,
    /// Resize the terminal grid after a viewport change.
    Resize { cols: usize, rows: usize },
    /// Reset local terminal emulation.
    ResetTerminal,
    /// Clear tracked OSC 3008 / OSC 133 semantic context (e.g. after a hardware reset).
    ClearContext,
    ReadTerminalHistory {
        skip: usize,
        reply: tokio::sync::oneshot::Sender<crate::term::TerminalHistoryPage>,
    },
    /// Set the suffix used by subsequent line writes.
    SetEnding(LineEnding),
    /// Write a segment marker to the text log and its corresponding index.
    Mark(String),
    /// Request session shutdown.
    Close,
}

impl std::fmt::Debug for SessionCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Write {
                text,
                lease,
                annotate,
                osc_highlight,
            } => f
                .debug_struct("Write")
                .field("text_len", &text.len())
                .field("lease", lease)
                .field("annotate", annotate)
                .field("osc_highlight", osc_highlight)
                .finish(),
            Self::WriteHeartbeatBatch { text, lease, .. } => f
                .debug_struct("WriteHeartbeatBatch")
                .field("text_len", &text.len())
                .field("lease", lease)
                .finish_non_exhaustive(),
            Self::WriteBytes {
                bytes,
                lease,
                annotate,
            } => f
                .debug_struct("WriteBytes")
                .field("bytes_len", &bytes.len())
                .field("lease", lease)
                .field("annotate", annotate)
                .finish(),
            Self::SetBaud { baud, .. } => f
                .debug_struct("SetBaud")
                .field("baud", baud)
                .finish_non_exhaustive(),
            Self::RefreshScreen => f.write_str("RefreshScreen"),
            Self::Resize { cols, rows } => f
                .debug_struct("Resize")
                .field("cols", cols)
                .field("rows", rows)
                .finish(),
            Self::ResetTerminal => f.write_str("ResetTerminal"),
            Self::ClearContext => f.write_str("ClearContext"),
            Self::ReadTerminalHistory { skip, .. } => f
                .debug_struct("ReadTerminalHistory")
                .field("skip", skip)
                .finish_non_exhaustive(),
            Self::SetEnding(ending) => f.debug_tuple("SetEnding").field(ending).finish(),
            Self::Mark(label) => f.debug_tuple("Mark").field(label).finish(),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// Ordered messages sent to the session log writer.
pub(crate) enum LogMsg {
    /// Record raw receive bytes and their lossy UTF-8 text.
    Raw { bytes: Vec<u8>, text: String },
    /// Record the TX annotation and whether the command carried wire bytes.
    Tx { wire_activity: bool, text: String },
    /// Track keyboard activity for boot segmentation.
    Keystrokes(bool),
    /// Append a text annotation.
    Note(String),
    /// Append a segment marker and emit an error annotation if it fails.
    Mark(String),
    /// Return the marker result to a control boundary that must wait for persistence.
    /// Return the result after earlier log messages have drained.
    MarkSync {
        line: String,
        ack: std::sync::mpsc::Sender<DeviceResult<()>>,
    },
    SetLogMode {
        enabled: bool,
        split: bool,
        reference: Option<crate::boot_reference::BootReference>,
    },
    /// Open a brand-new per-cycle boot capture file after draining prior RX writes.
    BeginBootCapture {
        capture: crate::logs::BootCycleCapture,
        ack: std::sync::mpsc::Sender<DeviceResult<()>>,
    },
    /// Flush and close the active per-cycle boot capture file.
    EndBootCapture {
        ack: std::sync::mpsc::Sender<DeviceResult<()>>,
    },
    /// Acknowledge after all earlier log messages have reached disk.
    Flush(std::sync::mpsc::Sender<()>),
}

/// Complete the write after releasing the log mutex.
enum LogOutcome {
    Ok,
    Failed(DeviceError),
    SyncAck(
        std::sync::mpsc::Sender<DeviceResult<()>>,
        Option<DeviceError>,
    ),
}

/// Write one queued message, reporting storage failures outside the serial event stream.
fn apply_log_msg(
    logs: &Arc<Mutex<SessionLogWriter>>,
    msg: LogMsg,
    mut on_error: impl FnMut(&DeviceError),
) {
    let outcome = {
        let Ok(mut writer) = logs.lock() else {
            return;
        };
        if !matches!(
            &msg,
            LogMsg::Raw { .. }
                | LogMsg::MarkSync { .. }
                | LogMsg::SetLogMode { .. }
                | LogMsg::BeginBootCapture { .. }
                | LogMsg::EndBootCapture { .. }
        ) && let Err(error) = writer.flush_rx_prefix()
        {
            tracing::warn!(%error, "Failed to flush the pending serial log prefix");
        }
        match msg {
            LogMsg::Raw { bytes, text } => writer
                .append_rx(bytes, &text)
                .map_or_else(LogOutcome::Failed, |()| LogOutcome::Ok),
            LogMsg::Tx {
                wire_activity,
                text,
            } => {
                let _ = writer.append_line(wire_activity, &text);
                LogOutcome::Ok
            }
            LogMsg::Keystrokes(active) => {
                let _ = writer.observe_keystrokes(active);
                LogOutcome::Ok
            }
            LogMsg::Note(line) => {
                let _ = writer.note(&line);
                LogOutcome::Ok
            }
            LogMsg::Mark(line) => {
                let result = writer.mark(&line);
                match result {
                    Ok(()) => LogOutcome::Ok,
                    Err(err) => LogOutcome::Failed(err),
                }
            }
            LogMsg::MarkSync { line, ack } => {
                let result = writer.power_mark(&line);
                match result {
                    Ok(()) => LogOutcome::SyncAck(ack, None),
                    Err(err) => LogOutcome::SyncAck(ack, Some(err)),
                }
            }
            LogMsg::SetLogMode {
                enabled,
                split,
                reference,
            } => writer
                .set_log_mode(enabled, split, reference)
                .map_or_else(LogOutcome::Failed, |()| LogOutcome::Ok),
            LogMsg::BeginBootCapture { capture, ack } => {
                let result = writer.begin_boot_capture(capture);
                match result {
                    Ok(()) => LogOutcome::SyncAck(ack, None),
                    Err(err) => LogOutcome::SyncAck(ack, Some(err)),
                }
            }
            LogMsg::EndBootCapture { ack } => {
                let result = writer.end_boot_capture();
                match result {
                    Ok(()) => LogOutcome::SyncAck(ack, None),
                    Err(err) => LogOutcome::SyncAck(ack, Some(err)),
                }
            }
            LogMsg::Flush(ack) => {
                let _ = ack.send(());
                LogOutcome::Ok
            }
        }
    };
    match outcome {
        LogOutcome::Ok => {}
        LogOutcome::Failed(err) => on_error(&err),
        LogOutcome::SyncAck(ack, error) => {
            if let Some(err) = &error {
                on_error(err);
            }
            let _ = ack.send(match error {
                Some(err) => Err(err),
                None => Ok(()),
            });
        }
    }
}

/// Write and flush each record on a dedicated thread.
/// This keeps disk I/O off the serial echo path.
/// Exit only once the channel is closed and every queued message has been received.
fn run_log_writer(
    logs: &Arc<Mutex<SessionLogWriter>>,
    rx: &std::sync::mpsc::Receiver<LogMsg>,
    session_id: &str,
    dut_id: &str,
    finished: &(Mutex<bool>, Condvar),
) {
    let mut last_error = None;
    let mut on_error = |err: &DeviceError| {
        let error = err.to_string();
        if last_error.as_deref() != Some(error.as_str()) {
            tracing::warn!(%session_id, %dut_id, %error, "Serial log write failed");
            last_error = Some(error);
        }
    };
    while let Ok(msg) = rx.recv() {
        apply_log_msg(logs, msg, &mut on_error);
    }
    let pending_error = logs
        .lock()
        .ok()
        .and_then(|mut writer| writer.flush_rx_prefix().err());
    if let Some(error) = pending_error {
        on_error(&error);
    }
    let (lock, cvar) = finished;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
}

/// Result of feeding raw RX bytes (or polling quiet recovery) through [`crate::garbled::RxGarbleGuard`].
#[derive(Debug, Default)]
pub struct RawEmitOutcome {
    /// Bytes approved for the VT100 emulator (`None` when staged or paused).
    pub vt_bytes: Option<Vec<u8>>,
    /// True when the caller should push a fresh `ScreenSnapshot` even without VT input.
    pub force_snapshot: bool,
}

pub(crate) type BootGarbleAbortMap =
    Arc<Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>>;

/// Send byte and text records to the writer and publish events to the session buffer and bus.
pub struct SessionCtx {
    pub dut_id: String,
    pub session_id: String,
    bus: Arc<EventBus>,
    logs: Option<Arc<Mutex<SessionLogWriter>>>,
    /// Optional asynchronous channel for receive, transmit, and annotation records.
    log_tx: Option<std::sync::mpsc::Sender<LogMsg>>,
    /// Completion signal used during shutdown after closing the channel.
    log_finished: Option<Arc<(Mutex<bool>, Condvar)>>,
    reconnect_notify: Option<std::sync::Arc<Notify>>,
    /// Optional lease authority for the final write check.
    lease_authority: Option<Arc<dyn LeaseAuthority>>,
    /// Optional audit sink for denied writes.
    audit: Option<Arc<AuditSink>>,
    /// Per-DUT garble-guard switches shared with `DeviceService` (default `true` when attached).
    garble_enabled: Option<Arc<Mutex<HashMap<String, bool>>>>,
    /// Shared per-DUT active temporary baud-override metadata.
    baud_overrides: Option<Arc<Mutex<HashMap<String, duthub_core::ipc::BaudOverrideInfo>>>>,
    /// Shared live active baud rate for diagnostic messages.
    active_baud: Arc<std::sync::atomic::AtomicU32>,
    /// Optional abort flag set when garble pause trips during boot learning.
    boot_garble_abort: Option<BootGarbleAbortMap>,
    /// Raw-byte garble meter & zero-pollution log guard (RX path only).
    garble: Mutex<crate::garbled::RxGarbleGuard>,
}

impl std::fmt::Debug for SessionCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionCtx")
            .field("dut_id", &self.dut_id)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl SessionCtx {
    pub async fn begin_actor_io(&self) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        match self.lease_authority.as_ref() {
            Some(authority) => Some(authority.serial_io().read().await),
            None => None,
        }
    }
    pub fn new(dut_id: &str, session_id: &str, bus: Arc<EventBus>) -> Self {
        Self {
            dut_id: dut_id.to_string(),
            session_id: session_id.to_string(),
            bus,
            logs: None,
            log_tx: None,
            log_finished: None,
            reconnect_notify: None,
            lease_authority: None,
            audit: None,
            garble_enabled: None,
            baud_overrides: None,
            active_baud: Arc::new(std::sync::atomic::AtomicU32::new(115_200)),
            boot_garble_abort: None,
            garble: Mutex::new(crate::garbled::RxGarbleGuard::default()),
        }
    }

    /// Share per-DUT garble-guard settings with the device service.
    /// Runtime updates affect active sessions.
    #[must_use]
    pub fn with_garble(mut self, map: Arc<Mutex<HashMap<String, bool>>>) -> Self {
        self.garble_enabled = Some(map);
        self
    }

    /// Share per-DUT temporary baud override metadata with the device service.
    #[must_use]
    pub fn with_baud_overrides(
        mut self,
        map: Arc<Mutex<HashMap<String, duthub_core::ipc::BaudOverrideInfo>>>,
    ) -> Self {
        self.baud_overrides = Some(map);
        self
    }

    /// Attach the shared live active baud counter owned by the session handle.
    #[must_use]
    pub fn with_active_baud(mut self, active_baud: Arc<std::sync::atomic::AtomicU32>) -> Self {
        self.active_baud = active_baud;
        self
    }

    /// Attach the shared boot-learning garble abort map.
    #[must_use]
    pub fn with_boot_garble_abort(mut self, map: BootGarbleAbortMap) -> Self {
        self.boot_garble_abort = Some(map);
        self
    }

    /// Reads the per-DUT switch. Absent entries default to `true` when a map is attached.
    fn garble_on(&self) -> bool {
        let Some(map) = &self.garble_enabled else {
            return false;
        };
        match map.lock() {
            Ok(guard) => guard.get(&self.dut_id).copied().unwrap_or(true),
            // A poisoned switch map means a writer panicked; fail closed to safe logging guard.
            Err(_) => true,
        }
    }

    fn baud_override_info(&self) -> Option<duthub_core::ipc::BaudOverrideInfo> {
        let map = self.baud_overrides.as_ref()?;
        match map.lock() {
            Ok(guard) => guard.get(&self.dut_id).cloned(),
            Err(_) => None,
        }
    }

    fn signal_boot_garble_abort(&self) {
        let Some(map) = &self.boot_garble_abort else {
            return;
        };
        if let Ok(guard) = map.lock()
            && let Some(flag) = guard.get(&self.dut_id)
        {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn with_garble_guard<R>(
        &self,
        update: impl FnOnce(&mut crate::garbled::RxGarbleGuard) -> R,
    ) -> R {
        match self.garble.lock() {
            Ok(mut guard) => update(&mut guard),
            Err(poisoned) => update(&mut poisoned.into_inner()),
        }
    }

    /// Current garble statistics for the next snapshot (also applies a runtime
    /// switch flip: turning detection off resets the guard to `Clean`).
    pub fn garble_stats(&self) -> duthub_core::ipc::GarbledStats {
        let enabled = self.garble_on();
        self.with_garble_guard(|guard| {
            guard.set_enabled(enabled);
            guard.stats()
        })
    }

    /// Whether the guard is currently buffering or paused and wants quiet-tick polling.
    #[must_use]
    pub fn garble_needs_quiet_poll(&self) -> bool {
        self.with_garble_guard(|guard| guard.needs_quiet_poll())
    }

    /// Clears the detection window (terminal reset).
    pub fn reset_garble(&self) {
        self.with_garble_guard(|guard| {
            let _ = guard.reset();
        });
    }

    /// Clears the detection window after a confirmed baud-rate switch and notes the recovery.
    pub fn reset_garble_for_baud(&self, old_baud: u32, new_baud: u32) {
        let suppressed = self.with_garble_guard(crate::garbled::RxGarbleGuard::reset);
        if suppressed > 0 {
            let note = format!(
                "[serial] [garble-guard] reset after baud switch {old_baud} -> {new_baud} (suppressed {suppressed} garbled bytes)"
            );
            self.emit_text(&note, ChunkStyle::Dim);
        }
    }

    /// Attach the log writer and start its dedicated thread.
    /// Each message still writes and flushes before processing the next one.
    /// The serial actor can continue rendering echo while the writer performs disk I/O.
    #[must_use]
    pub fn with_logs(mut self, logs: Arc<Mutex<SessionLogWriter>>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<LogMsg>();
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let spawned = std::thread::Builder::new()
            .name(format!("serial-log-{}", self.session_id))
            .spawn({
                let logs_for_thread = Arc::clone(&logs);
                let session_id = self.session_id.clone();
                let dut_id = self.dut_id.clone();
                let finished = Arc::clone(&finished);
                move || run_log_writer(&logs_for_thread, &rx, &session_id, &dut_id, &finished)
            });
        if spawned.is_ok() {
            self.log_tx = Some(tx);
            self.log_finished = Some(finished);
        }
        self.logs = Some(logs);
        self
    }

    /// Clone the log sender for synchronous control boundaries.
    pub(crate) fn log_sender(&self) -> Option<std::sync::mpsc::Sender<LogMsg>> {
        self.log_tx.clone()
    }

    /// Queue a log message, or write inline if the thread is unavailable.
    fn enqueue_log(&self, msg: LogMsg) {
        let msg = match &self.log_tx {
            Some(tx) => match tx.send(msg) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(undelivered)) => undelivered,
            },
            None => msg,
        };
        if let Some(logs) = &self.logs {
            apply_log_msg(logs, msg, |error| {
                tracing::warn!(
                    session_id = %self.session_id, dut_id = %self.dut_id,
                    %error, "Serial log write failed"
                );
            });
        }
    }

    /// Wait until all earlier log messages have reached disk.
    pub fn flush_logs(&self) {
        if let Some(tx) = &self.log_tx {
            let (ack, rx) = std::sync::mpsc::channel();
            if tx.send(LogMsg::Flush(ack)).is_ok() {
                let _ = rx.recv_timeout(Duration::from_secs(3));
            }
        }
    }

    /// Attach the signal that wakes a reconnect backoff.
    #[must_use]
    pub fn with_reconnect_notify(mut self, notify: std::sync::Arc<Notify>) -> Self {
        self.reconnect_notify = Some(notify);
        self
    }

    /// Attach the authority that checks a lease immediately before a serial write.
    #[must_use]
    pub fn with_lease_authority(mut self, authority: Option<Arc<dyn LeaseAuthority>>) -> Self {
        self.lease_authority = authority;
        self
    }

    /// Attach the audit sink.
    #[must_use]
    pub fn with_audit(mut self, audit: Option<Arc<AuditSink>>) -> Self {
        self.audit = audit;
        self
    }

    /// Whether passive VT100 terminal query replies (e.g., CPR for `resize`) may transmit
    /// on the UART. Blocked while RX garble is active/paused or while the DUT is write-locked
    /// (`Protected`).
    #[must_use]
    pub(crate) fn allow_vt_reply(&self) -> bool {
        let garble = self.garble_stats();
        if garble.level != duthub_core::ipc::GarbleLevel::Clean || garble.log_guard_paused {
            return false;
        }
        !self
            .lease_authority
            .as_ref()
            .is_some_and(|authority| authority.is_write_locked(&self.dut_id))
    }

    /// Recheck any command lease immediately before the serial write.
    /// On failure, return false and record an error annotation and denial.
    pub fn admit_actor_write(&self, lease: &Option<WriteCtx>) -> bool {
        let Some(ctx) = lease else {
            return true; // No lease required (legacy tests / transitional path).
        };
        let Some(authority) = &self.lease_authority else {
            return true;
        };
        match authority.validate_ctx(&self.dut_id, ctx) {
            Ok(()) => true,
            Err(duthub_core::lease::LeaseError::Protected { .. }) => {
                // Drop queued writes silently during normal protected operations (e.g. flashing).
                false
            }
            Err(err) => {
                let note = format!("[lease] stale write intercepted: {}", err.message());
                self.emit_text(&note, ChunkStyle::Error);
                if let Some(audit) = &self.audit {
                    audit.record(
                        "write.deny",
                        None,
                        None,
                        Some(&self.dut_id),
                        AuditOutcome::Denied,
                        Some(&format!(
                            "actor recheck denied lease={} gen={}: {}",
                            ctx.lease_id,
                            ctx.generation,
                            err.message()
                        )),
                    );
                }
                false
            }
        }
    }

    fn write_log(&self, line: &str) {
        self.enqueue_log(LogMsg::Note(line.to_string()));
    }

    pub fn emit_text(&self, text: &str, style: ChunkStyle) -> EventEnvelope {
        self.write_log(text);
        self.bus.publish(
            &self.session_id,
            &self.dut_id,
            crate::bus::chunk(text, style),
        )
    }

    pub fn emit_disconnected(&self, reason: &str) -> EventEnvelope {
        self.bus.publish(
            &self.session_id,
            &self.dut_id,
            UiEvent::SerialDisconnected {
                reason: reason.to_string(),
            },
        )
    }

    /// The demo echoes every transmitted line into the terminal stream.
    pub fn emit_tx(&self, wire_payload: &str, display_text: &str) {
        #[cfg(test)]
        self.bus
            .demo_wire
            .lock()
            .unwrap()
            .extend_from_slice(wire_payload.as_bytes());
        self.publish_tx(wire_payload.as_bytes(), display_text);
    }

    /// Put a write in front of every reader as a `[TX]` line: the audit log,
    /// the terminal stream the desktop and MCP read, and anything else that
    /// follows the session. Returns the published line so a driver can print
    /// the same text into its terminal grid. The hardware driver calls this
    /// for Agent writes, which the device does not echo back; an operator's
    /// own keystrokes and the heartbeat probe are not annotated.
    pub fn publish_tx(&self, wire_payload: &[u8], display_text: &str) -> String {
        let note = format!("[TX] {}", single_line_tx(display_text));
        self.enqueue_log(LogMsg::Tx {
            wire_activity: !wire_payload.is_empty(),
            text: note.clone(),
        });
        self.bus.publish(
            &self.session_id,
            &self.dut_id,
            crate::bus::chunk(note.clone(), ChunkStyle::Good),
        );
        note
    }

    /// Real line writes store a TX annotation in the text log.
    /// They do not emit local terminal echo or a transmit event.
    /// The emulator renders the target shell's own output.
    pub fn log_tx(&self, wire_payload: &[u8], display_text: &str) {
        let display = single_line_tx(display_text);
        self.enqueue_log(LogMsg::Tx {
            wire_activity: !wire_payload.is_empty(),
            text: format!("[TX] {display}"),
        });
    }

    fn apply_guard_decision(&self, decision: crate::garbled::GuardDecision) -> RawEmitOutcome {
        if let Some(transition) = decision.transition {
            match transition {
                crate::garbled::GuardTransition::EnteredPause { permille } => {
                    self.signal_boot_garble_abort();
                    let baud = self.active_baud.load(std::sync::atomic::Ordering::Acquire);
                    let pct_whole = permille / 10;
                    let pct_frac = permille % 10;
                    let note = format!(
                        "[serial] [garble-guard] paused disk logging: garbled RX detected at {baud} baud ({pct_whole}.{pct_frac}% bad bytes); fix baud rate to resume"
                    );
                    self.emit_text(&note, ChunkStyle::Error);
                }
                crate::garbled::GuardTransition::Resumed { suppressed_bytes } => {
                    let note = format!(
                        "[serial] [garble-guard] resumed disk logging (suppressed {suppressed_bytes} garbled bytes)"
                    );
                    self.emit_text(&note, ChunkStyle::Dim);
                }
            }
        }
        let vt_bytes = decision.emit_bytes.filter(|b| !b.is_empty());
        if let Some(clean) = &vt_bytes {
            self.enqueue_log(LogMsg::Raw {
                bytes: clean.clone(),
                text: String::from_utf8_lossy(clean).to_string(),
            });
        }
        RawEmitOutcome {
            vt_bytes,
            force_snapshot: decision.stats_dirty,
        }
    }

    /// Publish a previously filtered raw RX chunk to `EventBus`.
    ///
    /// Splitting `filter_raw` from `publish_raw_chunk` lets real serial sessions feed
    /// ESC-bearing chunks through the VT emulator before waking MCP prompt waiters.
    pub(crate) fn publish_raw_chunk(&self, clean: &[u8]) {
        let text = String::from_utf8_lossy(clean).to_string();
        self.bus.publish(
            &self.session_id,
            &self.dut_id,
            crate::bus::chunk(text, ChunkStyle::Normal),
        );
    }

    /// Filter raw RX bytes through [`crate::garbled::RxGarbleGuard`] and persist
    /// to disk without yet publishing `SerialChunk` to `EventBus`.
    pub(crate) fn filter_raw(&self, bytes: &[u8]) -> RawEmitOutcome {
        let garble_on = self.garble_on();
        let now = std::time::Instant::now();
        let decision = self.with_garble_guard(|guard| {
            guard.set_enabled(garble_on);
            guard.ingest(bytes, now)
        });
        self.apply_guard_decision(decision)
    }

    /// Filter raw RX bytes through [`crate::garbled::RxGarbleGuard`] before
    /// logging to disk, publishing to `EventBus`, or feeding the VT100 emulator.
    pub fn emit_raw(&self, bytes: &[u8]) -> RawEmitOutcome {
        let outcome = self.filter_raw(bytes);
        if let Some(clean) = &outcome.vt_bytes {
            self.publish_raw_chunk(clean);
        }
        outcome
    }

    /// Resolve staged glitches or quiet clean prompts after a silence interval without
    /// publishing the recovered chunk to `EventBus`.
    pub(crate) fn filter_garble_quiet(&self) -> RawEmitOutcome {
        let garble_on = self.garble_on();
        let now = std::time::Instant::now();
        let decision = self.with_garble_guard(|guard| {
            guard.set_enabled(garble_on);
            guard.poll_quiet_recovery(now)
        });
        self.apply_guard_decision(decision)
    }

    /// Resolve staged glitches or quiet clean prompts after a silence interval.
    pub fn poll_garble_quiet(&self) -> RawEmitOutcome {
        let outcome = self.filter_garble_quiet();
        if let Some(clean) = &outcome.vt_bytes {
            self.publish_raw_chunk(clean);
        }
        outcome
    }

    /// Track keyboard activity without echoing the keys locally.
    /// The device echo supplies subsequent text.
    pub fn log_keystrokes(&self, bytes: &[u8]) {
        self.enqueue_log(LogMsg::Keystrokes(!bytes.is_empty()));
    }

    /// Publish a new hardware terminal snapshot for complete viewport replacement.
    /// Consume the snapshot to avoid a deep copy.
    /// Garble statistics and temporary baud override metadata are stamped here.
    pub fn emit_screen(&self, mut screen: duthub_core::ipc::ScreenSnapshot) {
        screen.garbled = self.garble_stats();
        screen.baud_override = self.baud_override_info();
        self.bus.publish(
            &self.session_id,
            &self.dut_id,
            UiEvent::SerialScreen {
                screen: std::sync::Arc::new(screen),
            },
        );
    }

    /// Queue a storage-only log boundary.
    pub fn emit_mark(&self, label: &str) {
        self.enqueue_log(LogMsg::Mark(format!("[mark] {label}")));
    }

    /// Wait for reconnect backoff or a manual reconnect notification.
    pub async fn reconnect_wait(&self, backoff: Duration) {
        match &self.reconnect_notify {
            Some(notify) => {
                let notified = notify.notified();
                tokio::pin!(notified);
                tokio::select! {
                    () = &mut notified => {}
                    () = tokio::time::sleep(backoff) => {}
                }
            }
            None => tokio::time::sleep(backoff).await,
        }
    }
}

impl Drop for SessionCtx {
    fn drop(&mut self) {
        // Close the log sender and let the thread drain before it exits.
        // This preserves the queued bytes and text when the session closes.
        self.log_tx = None;
        if let Some(finished) = &self.log_finished {
            let (lock, cvar) = &**finished;
            let guard = lock.lock().unwrap();
            let _ = cvar
                .wait_timeout_while(guard, Duration::from_secs(3), |done| !*done)
                .unwrap();
        }
    }
}

/// Escape CR, LF, and control characters as printable text in TX annotations.
/// This keeps each annotation on one log line without allowing terminal escape
/// injection, so readers cannot mistake continuations or controls for device output.
pub(crate) fn single_line_tx(text: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\x00'..='\x1f' => {
                out.push('^');
                out.push(char::from((ch as u8) + b'@'));
            }
            '\x7f' => out.push_str("^?"),
            '\u{80}'..='\u{9f}' => {
                // Writing into a `String` cannot fail.
                let _ = write!(out, "\\x{:02X}", ch as u32);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Render raw key bytes for a `[TX]` annotation.
/// Printable ASCII is shown as typed and every other byte in caret notation
/// (`^C` for Ctrl+C, `^[` for Esc), so a control key is never invisible.
#[must_use]
pub(crate) fn tx_bytes_display(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        match byte {
            0x20..=0x7e => out.push(char::from(byte)),
            0x00..=0x1f => {
                out.push('^');
                out.push(char::from(byte + b'@'));
            }
            0x7f => out.push_str("^?"),
            other => {
                // Writing into a `String` cannot fail.
                let _ = write!(out, "\\x{other:02X}");
            }
        }
    }
    out
}

/// Highlight kernel errors and prompts and render other lines normally.
#[must_use]
pub fn classify_line(text: &str) -> ChunkStyle {
    let lower = text.to_ascii_lowercase();
    if lower.contains("panic")
        || lower.contains("oops")
        || lower.contains("bug:")
        || lower.contains("call trace")
        || lower.contains("error")
        || lower.contains("failed")
    {
        return ChunkStyle::Error;
    }
    let trimmed_end = text.trim_end();
    if trimmed_end.ends_with('#') || trimmed_end.ends_with('$') || trimmed_end.ends_with("login:") {
        return ChunkStyle::Prompt;
    }
    ChunkStyle::Normal
}

// The hardware driver feeds bytes directly into the terminal emulator.
// The target shell supplies echo, prompts, and cursor movement.
// The text log receives the same read chunks without reconstructing lines.

// ---------------------------------------------------------------------------
// Demo driver
// ---------------------------------------------------------------------------

const BOOT_FIXTURE: &str = include_str!("../../../tests/fixture-logs/rk3576-boot.log");
const PANIC_FIXTURE: &str = include_str!("../../../tests/fixture-logs/kernel-panic.log");

/// Replay data for demo boot and simulated kernel panic.
pub fn boot_fixture() -> Vec<String> {
    BOOT_FIXTURE.lines().map(str::to_string).collect()
}

pub fn panic_fixture() -> Vec<String> {
    PANIC_FIXTURE.lines().map(str::to_string).collect()
}

/// Demo driver: replays boot logs, runs an interactive shell, and exits on `Close` or cancellation.
pub async fn run_demo_session(
    ctx: SessionCtx,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    line_delay_ms: u64,
) {
    let mut ending = LineEnding::default();
    for line in boot_fixture() {
        ctx.emit_text(&line, classify_line(&line));
        tokio::time::sleep(std::time::Duration::from_millis(line_delay_ms)).await;
    }
    ctx.emit_text("RK3576 login: root", ChunkStyle::Normal);
    ctx.emit_text("root@rk3576:~# ", ChunkStyle::Prompt);

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SessionCommand::Write { text, lease, .. } => {
                // Actor-side `[E]` recheck: verify lease generation immediately before write;
                // if stale or taken over, drop the write (note + audit) without touching serial.
                if !ctx.admit_actor_write(&lease) {
                    continue;
                }
                // TX echo matches the real driver: Good style + `[TX]` prefix (the demo shell
                // prompt line below simulates device-side local echo).
                ctx.emit_tx(&ending.apply(&text), &text);
                let command = text.trim();
                if command.is_empty() {
                    ctx.emit_text("root@rk3576:~# ", ChunkStyle::Prompt);
                    continue;
                }
                ctx.emit_text(&format!("root@rk3576:~# {command}"), ChunkStyle::Prompt);
                emit_demo_response(&ctx, command);
                ctx.emit_text("root@rk3576:~# ", ChunkStyle::Prompt);
            }
            SessionCommand::WriteHeartbeatBatch { text, batch, lease } => {
                if !ctx.admit_actor_write(&lease) {
                    continue;
                }
                ctx.emit_tx(&ending.apply(&text), &text);
                ctx.emit_text(&batch.begin_marker(), ChunkStyle::Normal);
                for command in batch
                    .script
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    emit_demo_response(&ctx, command);
                }
                ctx.emit_text(&batch.end_marker(), ChunkStyle::Normal);
            }
            SessionCommand::SetBaud { baud, reply } => {
                let prev = ctx
                    .active_baud
                    .swap(baud, std::sync::atomic::Ordering::AcqRel);
                ctx.reset_garble_for_baud(prev, baud);
                ctx.emit_text(
                    &format!("(demo) Baud changed: {prev} -> {baud}"),
                    ChunkStyle::Dim,
                );
                ctx.emit_screen(duthub_core::ipc::ScreenSnapshot::default());
                if let Some(tx) = reply {
                    let _ = tx.send(Ok(()));
                }
            }
            SessionCommand::RefreshScreen => {
                ctx.emit_screen(duthub_core::ipc::ScreenSnapshot::default());
            }
            SessionCommand::Mark(label) => {
                ctx.emit_mark(&label);
            }
            SessionCommand::SetEnding(new_ending) => {
                ending = new_ending;
                ctx.emit_text(
                    &format!("(demo) 行尾策略 → {}", new_ending.label()),
                    ChunkStyle::Dim,
                );
            }
            SessionCommand::WriteBytes {
                bytes,
                lease,
                annotate,
            } => {
                // Actor-side `[E]` recheck (same as `Write`).
                if !ctx.admit_actor_write(&lease) {
                    continue;
                }
                if annotate && !bytes.is_empty() {
                    let _ = ctx.publish_tx(&bytes, &tx_bytes_display(&bytes));
                }
                // Demo has no emulator: echo keystroke bytes via lossy UTF-8.
                let command = String::from_utf8_lossy(&bytes).trim().to_string();
                if !command.is_empty() {
                    ctx.emit_text(&format!("Executed (demo): {command}"), ChunkStyle::Normal);
                }
                ctx.emit_text("root@rk3576:~# ", ChunkStyle::Prompt);
            }
            SessionCommand::Resize { .. }
            | SessionCommand::ResetTerminal
            | SessionCommand::ClearContext
            | SessionCommand::ReadTerminalHistory { .. } => {
                // Demo has no terminal grid; ignore.
            }
            SessionCommand::Close => break,
        }
    }
    ctx.emit_disconnected("session closed");
}

fn emit_demo_response(ctx: &SessionCtx, command: &str) {
    match command {
        "pwd" => {
            ctx.emit_text("/root", ChunkStyle::Normal);
        }
        "whoami" => {
            ctx.emit_text("root", ChunkStyle::Normal);
        }
        "uname -a" => {
            ctx.emit_text(
                "Linux rk3576 6.1.118 #1 SMP PREEMPT aarch64 GNU/Linux",
                ChunkStyle::Normal,
            );
        }
        "ls" => {
            ctx.emit_text(
                "bin  boot  dev  etc  home  lib  media  mnt  opt  proc  root  run  sys  tmp  usr  var",
                ChunkStyle::Normal,
            );
        }
        "uptime" => {
            ctx.emit_text(
                " 00:12:40 up 4 days,  2 users,  load average: 0.05, 0.07, 0.06",
                ChunkStyle::Normal,
            );
        }
        c if c.starts_with("dmesg") => {
            for line in panic_fixture() {
                ctx.emit_text(&line, classify_line(&line));
            }
        }
        "clear" => {
            // The UI handles `clear` locally; the demo driver only emits a notice.
            ctx.emit_text("(demo) 屏幕已清空（本地终端处理 clear）", ChunkStyle::Dim);
        }
        "help" => {
            ctx.emit_text(
                "Demo commands: uname -a, whoami, pwd, ls, uptime, dmesg, clear",
                ChunkStyle::Dim,
            );
        }
        "reboot" => {
            ctx.emit_text("Reboot requested (simulation only)", ChunkStyle::Normal);
        }
        other => {
            ctx.emit_text(&format!("Executed (demo): {other}"), ChunkStyle::Normal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_flags_kernel_errors() {
        assert_eq!(
            classify_line("Kernel panic - not syncing: Fatal"),
            ChunkStyle::Error
        );
        assert_eq!(classify_line("[   42.90]Oops: 96000047"), ChunkStyle::Error);
        assert_eq!(
            classify_line("[   3.512] systemd[1]: Started Serial Getty."),
            ChunkStyle::Normal
        );
        assert_eq!(classify_line("root@rk3576:~# "), ChunkStyle::Prompt);
    }

    #[tokio::test]
    async fn demo_session_replays_boot_and_answers_uname() {
        let bus = Arc::new(EventBus::new(256));
        let (tx, rx) = mpsc::channel(8);
        let ctx = SessionCtx::new("dut-demo", "sess-demo", bus.clone());
        let handle = tokio::spawn(run_demo_session(ctx, rx, 0));
        // Wait for boot log replay to finish.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        tx.send(SessionCommand::Write {
            text: "uname -a\n".into(),
            lease: None,
            annotate: false,
            osc_highlight: false,
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let log: Vec<String> = bus
            .read_log("sess-demo", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        let boot_len = boot_fixture().len();
        assert!(
            log.len() >= boot_len + 3,
            "expected boot lines + input echo + response + prompt"
        );
        assert!(log.iter().any(|l| l.contains("aarch64 GNU/Linux")));
        assert!(log.iter().any(|l| l.ends_with("root@rk3576:~# uname -a")));
        drop(tx);
        let _ = handle.await;
        // Final event after close is Disconnected, and sequence stops advancing.
        let after_close = bus.last_seq("sess-demo");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            after_close,
            bus.last_seq("sess-demo"),
            "no further events should arrive after exit"
        );
    }

    #[tokio::test]
    async fn write_produces_tx_echo_and_setending_takes_effect() {
        let bus = Arc::new(EventBus::new(256));
        let (tx, rx) = mpsc::channel(8);
        let ctx = SessionCtx::new("dut-tx", "sess-tx", bus.clone());
        let handle = tokio::spawn(run_demo_session(ctx, rx, 0));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        tx.send(SessionCommand::Write {
            text: "echo-a".into(),
            lease: None,
            annotate: false,
            osc_highlight: false,
        })
        .await
        .unwrap();
        tx.send(SessionCommand::SetEnding(LineEnding::Crlf))
            .await
            .unwrap();
        tx.send(SessionCommand::Write {
            text: "echo-b".into(),
            lease: None,
            annotate: false,
            osc_highlight: false,
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let lines: Vec<String> = bus
            .read_log("sess-tx", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            lines.iter().any(|l| l == "[TX] echo-a"),
            "write must produce TX echo line; got {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l == "[TX] echo-b"),
            "write after SetEnding must still produce TX echo"
        );
        drop(tx);
        let _ = handle.await;
    }

    /// Actor-side `[E]` recheck: a command carrying a stale or unknown lease context
    /// is dropped before serial I/O with an error note and never emits a TX echo (INV-04).
    #[tokio::test]
    async fn actor_recheck_drops_stale_generation_write() {
        use duthub_core::audit::AuditSink;
        use duthub_core::lease::{ControlLeaseManager, WriteCtx};
        let bus = Arc::new(EventBus::new(256));
        let (tx, rx) = mpsc::channel(8);
        let authority: Arc<dyn LeaseAuthority> =
            Arc::new(ControlLeaseManager::new(Some(AuditSink::memory())));
        let audit = AuditSink::memory();
        let ctx = SessionCtx::new("dut-e", "sess-e", bus.clone())
            .with_lease_authority(Some(authority.clone()))
            .with_audit(Some(audit.clone()));
        let handle = tokio::spawn(run_demo_session(ctx, rx, 0));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        // No holder owns this lease in the manager: validation rejects and drops it.
        let stale = Some(WriteCtx {
            lease_id: "lease-stale".into(),
            generation: 7,
        });
        tx.send(SessionCommand::Write {
            text: "stale-cmd".into(),
            lease: stale,
            annotate: false,
            osc_highlight: false,
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let lines: Vec<String> = bus
            .read_log("sess-e", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            lines.iter().any(|l| l.contains("stale write intercepted")),
            "expected stale-write interception note: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l == "[TX] stale-cmd"),
            "stale write must not touch serial or emit TX echo: {lines:?}"
        );
        // Audit `write.deny`.
        let denied = audit
            .recent(50)
            .iter()
            .any(|e| e.action == "write.deny" && e.dut.as_deref() == Some("dut-e"));
        assert!(denied, "actor denial must be recorded in audit");
        drop(tx);
        let _ = handle.await;
    }

    #[test]
    fn fixtures_contain_panic_evidence() {
        let panic = panic_fixture().join("\n");
        assert!(panic.contains("Kernel panic - not syncing"));
        assert!(panic.contains("Call trace:"));
        assert!(
            boot_fixture()
                .iter()
                .any(|l| l.contains("Started Serial Getty"))
        );
    }

    /// Single-line `[TX]` annotations: both `emit_tx` (terminal bus) and `log_tx`
    /// (`.log` audit stream) escape newlines in `display_text` as literal `\n`/`\r`
    /// with no unprefixed continuation lines.
    #[test]
    fn tx_annotation_is_single_line_for_multiline_text() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/tx-single-line")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-txml").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-txml", "sess-txml", bus.clone()).with_logs(logs);
        let expected = "[TX] echo C1\\necho C2";
        // `emit_tx`: terminal bus stream must stay on one line.
        ctx.emit_tx("echo C1\necho C2\n", "echo C1\necho C2");
        let chunks: Vec<String> = bus
            .read_log("sess-txml", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            chunks.iter().any(|t| t == expected),
            "[TX] bus annotation must be single-line with escaped newlines: {chunks:?}"
        );
        // `log_tx`: `.log` audit stream must also stay on one line.
        ctx.log_tx(b"echo C1\recho C2\r\n", "echo C1\r\necho C2");
        ctx.flush_logs();
        let text = std::fs::read_to_string(dir.join("sess-txml.log")).unwrap();
        assert!(
            text.lines().any(|line| line == "[TX] echo C1\\r\\necho C2"),
            ".log must contain single-line [TX] annotation: {text:?}"
        );
        assert!(
            !text.lines().any(|line| line == "echo C2"),
            ".log must not contain unprefixed [TX] continuation lines: {text:?}"
        );
        assert!(!dir.join("sess-txml.bin").exists());
    }

    /// `publish_tx` is what the hardware driver uses for an Agent's write. It
    /// returns the one line every reader gets: on the bus for the desktop and
    /// MCP, in the `.log` for audit.
    #[test]
    fn publish_tx_returns_the_line_it_publishes() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/tx-publish")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-txpub").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-txpub", "sess-txpub", bus.clone()).with_logs(logs);
        let note = ctx.publish_tx(b"rockusb 0 mmc 0\r", "rockusb 0 mmc 0\r");
        assert_eq!(note, "[TX] rockusb 0 mmc 0\\r");
        let chunks: Vec<(String, ChunkStyle)> = bus
            .read_log("sess-txpub", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, style } => Some((text.clone(), *style)),
                _ => None,
            })
            .collect();
        assert_eq!(chunks, vec![(note.clone(), ChunkStyle::Good)]);
        ctx.flush_logs();
        let text = std::fs::read_to_string(dir.join("sess-txpub.log")).unwrap();
        assert!(
            text.lines().any(|line| line == note),
            ".log must hold the published line: {text:?}"
        );
    }

    /// Control keys have no printed form: they are shown in caret notation so
    /// a `[TX]` line never hides what was sent.
    #[test]
    fn key_bytes_display_uses_caret_notation_for_controls() {
        assert_eq!(tx_bytes_display(b"\x03"), "^C");
        assert_eq!(tx_bytes_display(b"\x1b[B"), "^[[B");
        assert_eq!(tx_bytes_display(b"ls\r"), "ls^M");
        assert_eq!(tx_bytes_display(b"S 2\x7f\xff"), "S 2^?\\xFF");
        assert_eq!(tx_bytes_display(b""), "");
    }

    #[test]
    fn single_line_tx_escapes_ansi_and_control_bytes() {
        assert_eq!(
            single_line_tx("\x1b[2J\x1b]0;pwn\x07\x00\t\x7f\u{9b}2J\r\n测试"),
            "^[[2J^[]0;pwn^G^@\\t^?\\x9B2J\\r\\n测试"
        );
    }

    #[tokio::test]
    async fn demo_session_annotates_only_annotated_write_bytes() {
        let bus = Arc::new(EventBus::new(128));
        let ctx = SessionCtx::new("dut-demo-tx", "sess-demo-tx", bus.clone());
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let handle = tokio::spawn(run_demo_session(ctx, rx, 0));

        tx.send(SessionCommand::WriteBytes {
            bytes: b"ls".to_vec(),
            lease: None,
            annotate: false,
        })
        .await
        .unwrap();
        tx.send(SessionCommand::WriteBytes {
            bytes: b"\x03".to_vec(),
            lease: None,
            annotate: true,
        })
        .await
        .unwrap();
        tx.send(SessionCommand::Close).await.unwrap();
        handle.await.unwrap();

        let tx_notes: Vec<String> = bus
            .read_log("sess-demo-tx", 0, usize::MAX)
            .into_iter()
            .filter_map(|e| match e.event {
                UiEvent::SerialChunk { text, style }
                    if style == ChunkStyle::Good && text.starts_with("[TX] ") =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(tx_notes, vec!["[TX] ^C".to_owned()]);
    }

    /// The writer persists text entries in enqueue order.
    #[test]
    fn log_writer_preserves_enqueue_order_and_drains() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/log-order")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-logorder").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-lo", "sess-logorder", bus.clone()).with_logs(logs);
        ctx.emit_raw(b"rx-1");
        ctx.log_tx(b"tx-1", "tx-1");
        ctx.log_keystrokes(b"key-1");
        ctx.emit_text("[note] hello", ChunkStyle::Dim);
        ctx.emit_mark("seg-a");
        ctx.emit_raw(b"rx-2");
        ctx.flush_logs();

        let text = std::fs::read_to_string(dir.join("sess-logorder.log")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let pos = |needle: &str| {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("The log is missing {needle}: {text:?}"))
        };
        assert_eq!(pos("rx-1"), 0, "RX text must appear first");
        assert!(pos("[TX] tx-1") > pos("rx-1"));
        assert!(pos("[note] hello") > pos("[TX] tx-1"));
        assert!(pos("[mark] seg-a") > pos("[note] hello"));
        // Mark splits subsequent output into a new segment file: `rx-2` must appear in a segment.
        let seg_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                let name = p.to_string_lossy();
                name.contains("sess-logorder") && name.contains(".log")
            })
            .collect();
        assert!(
            seg_files.iter().any(|p| {
                std::fs::read_to_string(p)
                    .unwrap_or_default()
                    .contains("rx-2")
            }),
            "RX after mark must land in the new segment: {seg_files:?}"
        );
    }

    /// Drop drain: dropping `SessionCtx` without calling `flush_logs` must still
    /// drain all pending messages on the writer thread before exit (zero byte loss).
    #[test]
    fn ctx_drop_drains_pending_log_messages() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/log-drop")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-logdrop").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-ld", "sess-logdrop", bus).with_logs(logs);
        for i in 0..64 {
            ctx.emit_raw(format!("drop-{i}").as_bytes());
        }
        drop(ctx); // Drop directly without flushing.
        let text = std::fs::read_to_string(dir.join("sess-logdrop.log")).unwrap();
        assert!(
            text.contains("drop-63"),
            "last record must be persisted: {text:?}"
        );
        assert!(
            text.contains("drop-0"),
            "first record must be persisted: {text:?}"
        );
    }

    // ---- TX batching (`absorb_keystrokes`) ----

    fn push_writes(
        tx: &tokio::sync::mpsc::Sender<SessionCommand>,
        lease: Option<&WriteCtx>,
        payloads: &[&[u8]],
    ) {
        for p in payloads {
            tx.try_send(SessionCommand::WriteBytes {
                bytes: p.to_vec(),
                lease: lease.cloned(),
                annotate: false,
            })
            .unwrap();
        }
    }

    /// Consecutive same-lease keystrokes merge into one batch in enqueue order while
    /// keeping each original command as a separate element for per-command audit logging.
    #[test]
    fn consecutive_same_lease_writes_merge_in_order() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-1".into(),
            generation: 3,
        });
        push_writes(&tx, lease.as_ref(), &[b"a", b"bc", b"def"]);
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"x".to_vec(), lease.as_ref(), false);
        assert!(deferred.is_none(), "no foreign command should remain");
        assert_eq!(
            batch.concat(),
            b"xabcdef".to_vec(),
            "byte order must be preserved"
        );
        assert_eq!(batch.len(), 4, "original command boundaries preserved");
    }

    /// Foreign-lease keystrokes are never merged; non-keystroke commands immediately truncate and return.
    #[test]
    fn foreign_lease_and_other_commands_are_deferred() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let gui = Some(WriteCtx {
            lease_id: "gui-1".into(),
            generation: 1,
        });
        let agent = Some(WriteCtx {
            lease_id: "agent-9".into(),
            generation: 7,
        });
        push_writes(&tx, agent.as_ref(), &[b"agent"]);
        tx.try_send(SessionCommand::Resize { cols: 80, rows: 24 })
            .unwrap();
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"gui".to_vec(), gui.as_ref(), false);
        assert_eq!(
            batch,
            vec![b"gui".to_vec()],
            "foreign lease must not be merged"
        );
        let Some(SessionCommand::WriteBytes { bytes, lease, .. }) = deferred else {
            panic!("Return input with a different lease to the queue");
        };
        assert_eq!(bytes, b"agent".to_vec());
        assert_eq!(lease, agent);
        // Absorb again: `Resize` must be returned untouched.
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"z".to_vec(), agent.as_ref(), false);
        assert_eq!(
            batch,
            vec![b"z".to_vec()],
            "same lease with no more queued keystrokes"
        );
        let Some(SessionCommand::Resize { cols, rows }) = deferred else {
            panic!("Return the Resize command unchanged");
        };
        assert_eq!((cols, rows), (80, 24));
    }

    /// A person's keystrokes and an Agent's are annotated differently, so the
    /// same lease never merges them into one write.
    #[test]
    fn different_annotation_flags_are_deferred() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "lease-1".into(),
            generation: 1,
        });
        push_writes(&tx, lease.as_ref(), &[b"gui"]);
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"\x03".to_vec(), lease.as_ref(), true);
        assert_eq!(
            batch,
            vec![b"\x03".to_vec()],
            "an unannotated keystroke must stay separate"
        );
        let Some(SessionCommand::WriteBytes {
            bytes,
            lease: l,
            annotate,
        }) = deferred
        else {
            panic!("Return the unannotated keystroke to the queue");
        };
        assert_eq!((bytes, l, annotate), (b"gui".to_vec(), lease, false));
    }

    /// Truncate at the merge byte cap: oversized keystrokes are deferred whole without splitting.
    #[test]
    fn merge_stops_at_byte_cap() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-1".into(),
            generation: 2,
        });
        let big = vec![b'k'; 200];
        let big2 = vec![b'm'; 100];
        tx.try_send(SessionCommand::WriteBytes {
            bytes: big2.clone(),
            lease: lease.clone(),
            annotate: false,
        })
        .unwrap();
        let (batch, deferred) = absorb_keystrokes(&mut rx, big, lease.as_ref(), false);
        assert_eq!(batch.iter().map(std::vec::Vec::len).sum::<usize>(), 200);
        let Some(SessionCommand::WriteBytes {
            bytes, lease: l, ..
        }) = deferred
        else {
            panic!("Leave the entire oversized input for the next batch");
        };
        assert_eq!(bytes, big2, "oversized keystroke must not be split");
        assert_eq!(l, lease);
    }

    /// Unleased path (`lease = None`) with an empty queue returns only the initial payload.
    #[test]
    fn empty_queue_returns_first_only() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        drop(tx);
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"only".to_vec(), None, false);
        assert_eq!(batch, vec![b"only".to_vec()]);
        assert!(deferred.is_none());
    }

    // ---- TX batching boundaries (PERF-1: behavior on both sides of cap) ----

    /// PERF-1 boundary 1: 100 + 156 = 256 hits the exact cap (`<=` absorbs it),
    /// then the loop exits without pulling the next same-lease keystroke from the queue.
    #[test]
    fn merge_accumulates_to_exact_cap_and_leaves_next_queued() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-cap".into(),
            generation: 1,
        });
        let hundred = vec![b'a'; 100];
        let one_fiftysix = vec![b'b'; 156];
        let ten = vec![b'c'; 10];
        push_writes(
            &tx,
            lease.as_ref(),
            &[one_fiftysix.as_slice(), ten.as_slice()],
        );
        let (batch, deferred) = absorb_keystrokes(&mut rx, hundred, lease.as_ref(), false);
        assert_eq!(
            batch.len(),
            2,
            "command reaching exact cap must be included"
        );
        assert_eq!(
            batch.iter().map(std::vec::Vec::len).sum::<usize>(),
            TX_MERGE_BYTES,
            "merged size must equal exact cap"
        );
        assert!(
            deferred.is_none(),
            "exiting at exact cap must not pull the next command"
        );
        let SessionCommand::WriteBytes {
            bytes, lease: l, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("Expected the remaining command to be keyboard input");
        };
        assert_eq!(
            bytes, ten,
            "overflowing keystroke remains whole in the queue"
        );
        assert_eq!(l, lease);
        assert!(rx.try_recv().is_err(), "queue should now be empty");
    }

    /// PERF-1 boundary 2: when the initial keystroke already equals the cap, nothing
    /// else is absorbed and the next same-lease command stays queued untouched.
    #[test]
    fn first_command_at_cap_merges_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-cap2".into(),
            generation: 1,
        });
        let at_cap = vec![b'x'; TX_MERGE_BYTES];
        let small = vec![b'y'; 5];
        push_writes(&tx, lease.as_ref(), &[small.as_slice()]);
        let (batch, deferred) = absorb_keystrokes(&mut rx, at_cap.clone(), lease.as_ref(), false);
        assert_eq!(
            batch,
            vec![at_cap],
            "at cap: batch holds only the first command without splitting"
        );
        assert!(deferred.is_none());
        let SessionCommand::WriteBytes {
            bytes, lease: l, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("Leave the entire same-lease command for the next batch");
        };
        assert_eq!(bytes, small);
        assert_eq!(l, lease);
    }

    /// PERF-1 sustained burst: 10 x 60 B same-lease commands (600 B > 256 B cap)
    /// absorb in 3 rounds (4 + 4 + 2), each <= cap with every command intact and
    /// globally ordered without drops or reordering.
    #[test]
    fn sustained_burst_merges_in_order_without_splitting_commands() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-burst".into(),
            generation: 4,
        });
        let cmds: Vec<Vec<u8>> = (0..10u8).map(|i| vec![b'0' + i; 60]).collect();
        let rest: Vec<&[u8]> = cmds[1..].iter().map(std::vec::Vec::as_slice).collect();
        push_writes(&tx, lease.as_ref(), &rest);
        let (b1, d1) = absorb_keystrokes(&mut rx, cmds[0].clone(), lease.as_ref(), false);
        let Some(SessionCommand::WriteBytes {
            bytes, lease: l, ..
        }) = d1
        else {
            panic!("Return the entire fifth command to the queue");
        };
        assert_eq!(bytes, cmds[4]);
        assert_eq!(l, lease);
        let (b2, d2) = absorb_keystrokes(&mut rx, bytes, lease.as_ref(), false);
        let Some(SessionCommand::WriteBytes {
            bytes, lease: l, ..
        }) = d2
        else {
            panic!("Return the entire ninth command to the queue");
        };
        assert_eq!(bytes, cmds[8]);
        assert_eq!(l, lease);
        let (b3, d3) = absorb_keystrokes(&mut rx, bytes, lease.as_ref(), false);
        assert!(d3.is_none(), "entire burst should be consumed");
        for batch in [&b1, &b2, &b3] {
            assert!(
                batch.iter().map(std::vec::Vec::len).sum::<usize>() <= TX_MERGE_BYTES,
                "batch size must not exceed merge cap"
            );
        }
        assert_eq!(b1.len(), 4);
        assert_eq!(b2.len(), 4);
        assert_eq!(b3.len(), 2);
        let merged: Vec<&Vec<u8>> = b1.iter().chain(b2.iter()).chain(b3.iter()).collect();
        let expected: Vec<&Vec<u8>> = cmds.iter().collect();
        assert_eq!(
            merged, expected,
            "cross-round batching must not reorder or split commands"
        );
    }

    /// PERF-1 interleaved lease truncation: an agent write inside a GUI burst truncates
    /// absorption immediately without skipping ahead to later GUI commands, preserving global order.
    #[test]
    fn interleaved_lease_burst_truncates_at_foreign_command() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let gui = Some(WriteCtx {
            lease_id: "gui".into(),
            generation: 1,
        });
        let agent = Some(WriteCtx {
            lease_id: "agent".into(),
            generation: 2,
        });
        let c0 = vec![b'a'; 50];
        let c1 = vec![b'b'; 50];
        let c2 = vec![b'c'; 50];
        let c3 = vec![b'd'; 50];
        push_writes(&tx, agent.as_ref(), &[c1.as_slice()]);
        push_writes(&tx, gui.as_ref(), &[c2.as_slice(), c3.as_slice()]);
        // Round 1: `c0` (gui) followed by foreign `c1` truncates immediately and returns `c1`.
        let (b1, d1) = absorb_keystrokes(&mut rx, c0.clone(), gui.as_ref(), false);
        assert_eq!(
            b1,
            vec![c0.clone()],
            "batch before foreign lease must contain only the first command"
        );
        let Some(SessionCommand::WriteBytes {
            bytes: deferred1,
            lease: l1,
            ..
        }) = d1
        else {
            panic!("Return input with a different lease unchanged");
        };
        assert_eq!(deferred1, c1);
        assert_eq!(l1, agent);
        // Round 2: deferred `c1` (agent) followed by gui `c2` truncates again, proving `c2` stayed before `c3`.
        let (b2, d2) = absorb_keystrokes(&mut rx, deferred1, agent.as_ref(), false);
        assert_eq!(b2, vec![c1.clone()]);
        let Some(SessionCommand::WriteBytes {
            bytes: deferred2,
            lease: l2,
            ..
        }) = d2
        else {
            panic!("Return input with a different lease unchanged");
        };
        assert_eq!(deferred2, c2);
        assert_eq!(l2, gui);
        // Round 3: `c2` and `c3` share the GUI lease and merge cleanly.
        let (b3, d3) = absorb_keystrokes(&mut rx, deferred2, gui.as_ref(), false);
        assert!(d3.is_none());
        assert_eq!(b3, vec![c2.clone(), c3.clone()]);
    }

    // ---- RX log pipeline (PERF-2: synchronous bus publish + disk I/O only on writer thread) ----

    /// PERF-2: `emit_raw` synchronously publishes `SerialChunk` to the bus (preserving
    /// MCP `serial_read` / audit visibility) with zero disk I/O on the caller thread.
    /// Holding the log mutex blocks the writer thread deterministically so the log can
    /// stay empty until released, then drain in order on `flush_logs`.
    #[test]
    fn emit_raw_publishes_to_bus_synchronously_and_defers_disk_to_writer() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/perf2-bus-sync")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-busio").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-busio", "sess-busio", bus.clone()).with_logs(logs.clone());
        // 1) Hold the log mutex so the writer thread blocks on lock before writing to disk.
        let guard = logs.lock().unwrap();
        ctx.emit_raw(b"rx-bus-1");
        ctx.emit_raw(b"rx-bus-2");
        ctx.log_tx(b"tx-bus", "tx-bus");
        // 2) `emit_raw` returns with chunks already visible on the bus synchronously.
        let chunks: Vec<String> = bus
            .read_log("sess-busio", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            chunks,
            vec!["rx-bus-1".to_string(), "rx-bus-2".to_string()],
            "RX chunks must be published to the bus synchronously"
        );
        // 3) While the writer thread is blocked, both log files stay empty (no caller-thread disk I/O).
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-busio.log")).unwrap(),
            "",
            "zero caller-thread disk I/O: .log must stay empty while writer is blocked"
        );
        drop(guard);
        // 4) Flush barrier ensures all queued messages are written and flushed in order.
        ctx.flush_logs();
        let text = std::fs::read_to_string(dir.join("sess-busio.log")).unwrap();
        assert_eq!(
            text, "rx-bus-1\nrx-bus-2\n[TX] tx-bus\n",
            "writer thread must flush queued records in order after unlock"
        );
    }

    // ---- Session shutdown drain (LOG-6: Drop drain + byte-exact preservation) ----

    /// Dropping the context drains mixed event types in enqueue order.
    #[test]
    fn ctx_drop_drains_mixed_events_in_order() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/log6-drop-order")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-drop6").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-drop6", "sess-drop6", bus).with_logs(logs);
        ctx.emit_raw(b"R1");
        ctx.log_tx(b"T1", "T1");
        ctx.log_keystrokes(b"K1");
        ctx.emit_text("[note] N1", ChunkStyle::Dim);
        ctx.emit_raw("R2-中文".as_bytes());
        ctx.log_tx(b"T2\r\n", "T2");
        ctx.log_keystrokes(&[b'K', b'2', 0x7f]);
        ctx.emit_text("[note] N2", ChunkStyle::Dim);
        drop(ctx); // Drop directly without flushing; Drop closes the channel and waits for drain.
        let text = std::fs::read_to_string(dir.join("sess-drop6.log")).unwrap();
        assert_eq!(
            text, "R1\n[TX] T1\n[note] N1\nR2-中文\n[TX] T2\n[note] N2\n",
            ".log line order must match enqueue order"
        );
    }

    /// Uses a valid archive-safe name (raw COM port names are reserved on Windows and rejected by
    /// `name_component`; the desktop layer guards them via `archive_safe_name`).
    #[test]
    fn ctx_portable_archive_drains_only_text() {
        let root = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/log12-portable")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let saving = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let quota = duthub_core::dut_quota::DutQuota::new(64 * 1024 * 1024);
        let logs = Arc::new(std::sync::Mutex::new(SessionLogWriter::portable_archive(
            &root, "dut-com8", "dut-com8", saving, quota,
        )));
        let bus = Arc::new(EventBus::new(64));
        let ctx = SessionCtx::new("dut-com8", "sess-com8", bus).with_logs(logs);
        ctx.log_keystrokes(b"k1");
        ctx.emit_raw(b"R1");
        drop(ctx);
        let logs_dir = root
            .join("dut-com8")
            .join(duthub_core::dut_artifacts::SERIAL_LOGS_DIR);
        let entries: Vec<String> = std::fs::read_dir(&logs_dir)
            .expect("first message must create portable segment directory")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name != ".log-sequence")
            .collect();
        assert_eq!(entries.len(), 1, "one segment per stream: {entries:?}");
        assert!(entries.iter().all(|name| name.starts_with("dut-com8-001_")));
        assert!(entries.iter().any(|name| {
            std::path::Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
        }));
        assert_eq!(
            std::fs::read_to_string(logs_dir.join(&entries[0])).unwrap(),
            "R1\n"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Merged keystrokes preserve command boundaries and only device echo enters the log.
    #[test]
    fn merged_batch_keystroke_audit_lands_per_command_in_order() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/demo/perf1-audit")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let lease = Some(WriteCtx {
            lease_id: "gui-audit".into(),
            generation: 1,
        });
        let second = b"s\r".to_vec();
        let backspace = vec![0x7f_u8];
        push_writes(
            &tx,
            lease.as_ref(),
            &[second.as_slice(), backspace.as_slice()],
        );
        let (batch, deferred) = absorb_keystrokes(&mut rx, b"l".to_vec(), lease.as_ref(), false);
        assert!(deferred.is_none());
        assert_eq!(
            batch,
            vec![b"l".to_vec(), second.clone(), backspace.clone()],
            "merged batch must preserve each original command element"
        );
        let bus = Arc::new(EventBus::new(64));
        let logs = Arc::new(std::sync::Mutex::new(
            SessionLogWriter::new(&dir, "sess-kaudit").unwrap(),
        ));
        let ctx = SessionCtx::new("dut-ka", "sess-kaudit", bus).with_logs(logs);
        for element in &batch {
            ctx.log_keystrokes(element);
            ctx.emit_raw(b"<echo>");
        }
        ctx.flush_logs();
        let text = std::fs::read_to_string(dir.join("sess-kaudit.log")).unwrap();
        assert_eq!(
            text, "<echo>\n<echo>\n<echo>\n",
            "only device echoes belong in the text log"
        );
    }

    /// Garble guard wiring: pauses disk/bus emission on heavy garble, emits one
    /// diagnostic notice, stamps snapshots, and resets cleanly when disabled.
    #[test]
    fn garble_reaches_the_snapshot_only_when_enabled() {
        let bus = Arc::new(EventBus::new(64));
        let switch = Arc::new(Mutex::new(HashMap::new()));
        switch
            .lock()
            .unwrap()
            .insert("dut-garble".to_string(), true);
        let ctx =
            SessionCtx::new("dut-garble", "sess-garble", bus.clone()).with_garble(switch.clone());

        // 512 counted NUL bytes fast-trip the guard and emit zero raw garbage chunks.
        let outcome = ctx.emit_raw(&[0x00u8; 512]);
        assert!(outcome.vt_bytes.is_none());
        assert!(outcome.force_snapshot);
        let outcome2 = ctx.emit_raw(b"ok\r\n");
        assert!(outcome2.vt_bytes.is_none());
        ctx.emit_screen(duthub_core::ipc::ScreenSnapshot::default());

        let events = bus.read_log("sess-garble", 0, usize::MAX);
        let normal_chunks: Vec<String> = events
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk {
                    text,
                    style: ChunkStyle::Normal,
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            normal_chunks.is_empty(),
            "garbled raw bytes must not flood SerialChunk: {normal_chunks:?}"
        );
        let notices: Vec<String> = events
            .iter()
            .filter_map(|e| match &e.event {
                UiEvent::SerialChunk {
                    text,
                    style: ChunkStyle::Error,
                } if text.contains("[garble-guard] paused") => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1, "expected exactly one pause notice");
        let screen = events
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                UiEvent::SerialScreen { screen } => Some(screen.clone()),
                _ => None,
            })
            .expect("snapshot must be published to bus");
        assert_eq!(screen.garbled.level, duthub_core::ipc::GarbleLevel::Garbled);
        assert!(screen.garbled.log_guard_paused);
        assert_eq!(screen.garbled.suppressed_log_bytes, 512);

        // Runtime switch flip: disabling resets the guard and reports Clean.
        switch
            .lock()
            .unwrap()
            .insert("dut-garble".to_string(), false);
        ctx.emit_screen(duthub_core::ipc::ScreenSnapshot::default());
        let screen = bus
            .read_log("sess-garble", 0, usize::MAX)
            .into_iter()
            .rev()
            .find_map(|e| match e.event {
                UiEvent::SerialScreen { screen } => Some(screen),
                _ => None,
            })
            .expect("snapshot must be published to bus");
        assert_eq!(screen.garbled.level, duthub_core::ipc::GarbleLevel::Clean);
        assert!(!screen.garbled.log_guard_paused);
        assert_eq!(screen.garbled.control_permille, 0);
        assert_eq!(screen.garbled.window_bytes, 0);
    }

    #[test]
    fn garble_guard_writes_zero_garbled_bytes_to_disk_log() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/device")
            .join(format!("garble-zero-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = Arc::new(Mutex::new(SessionLogWriter::new(&dir, "sess-g").unwrap()));
        let bus = Arc::new(EventBus::new(64));
        let switch = Arc::new(Mutex::new(HashMap::new()));
        let ctx = SessionCtx::new("dut-g", "sess-g", bus)
            .with_logs(logs)
            .with_garble(switch);

        let noise: Vec<u8> = [0x00u8, 0xfe, 0x80, 0xfc, 0xff]
            .iter()
            .copied()
            .cycle()
            .take(4096)
            .collect();
        let first = ctx.emit_raw(&noise);
        assert!(first.vt_bytes.is_none());
        let second = ctx.emit_raw(&noise);
        assert!(second.vt_bytes.is_none());
        let clean = b"Linux version 6.1.118 (builder@lab) #1 SMP PREEMPT aarch64 GNU/Linux\r\n";
        let third = ctx.emit_raw(clean);
        assert_eq!(third.vt_bytes.as_deref(), Some(clean.as_slice()));
        ctx.flush_logs();
        drop(ctx);

        let content = std::fs::read(dir.join("sess-g.log")).unwrap();
        assert!(
            !content.contains(&0x00),
            "disk log must contain zero NUL bytes"
        );
        let text = String::from_utf8(content).expect("disk log must stay valid UTF-8");
        assert!(
            !text.contains('\u{fffd}'),
            "disk log must not contain U+FFFD replacement chars: {text:?}"
        );
        assert!(text.contains("[garble-guard] paused disk logging"));
        assert!(text.contains("[garble-guard] resumed disk logging"));
        assert!(text.contains("Linux version 6.1.118"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ut_session_ctx_blocks_vt_reply_when_garbled_or_write_locked() {
        let bus = Arc::new(EventBus::new(16));
        let leases = Arc::new(duthub_core::lease::ControlLeaseManager::new(None));
        let switch = Arc::new(Mutex::new(HashMap::new()));
        let ctx = SessionCtx::new("dut-vt", "sess-vt", bus)
            .with_garble(switch)
            .with_lease_authority(Some(leases.clone()));

        assert!(ctx.allow_vt_reply(), "free clean session allows VT replies");

        let _grant = leases
            .acquire(
                "dut-vt",
                &duthub_core::lease::LeaseHolder::Agent {
                    agent_name: "a".into(),
                    credential_id: "c".into(),
                },
                None,
            )
            .expect("acquire lease");
        assert!(ctx.allow_vt_reply(), "held session allows VT replies");

        leases
            .set_manual_control(true)
            .expect("enable manual takeover");
        assert!(
            ctx.allow_vt_reply(),
            "manual takeover allows human resize VT replies"
        );
        leases
            .set_manual_control(false)
            .expect("disable manual takeover");

        let _grant = leases
            .acquire(
                "dut-vt",
                &duthub_core::lease::LeaseHolder::Agent {
                    agent_name: "a".into(),
                    credential_id: "c".into(),
                },
                None,
            )
            .expect("re-acquire lease after manual takeover");
        leases
            .enter_protected("dut-vt", "flash")
            .expect("enter protected");
        assert!(
            !ctx.allow_vt_reply(),
            "protected flash phase must block VT replies"
        );
        leases.exit_protected("dut-vt").expect("exit protected");
        assert!(ctx.allow_vt_reply(), "recovered session allows VT replies");

        let noise: Vec<u8> = [0x00u8, 0xfe, 0x80, 0xfc, 0xff]
            .iter()
            .copied()
            .cycle()
            .take(4096)
            .collect();
        let _ = ctx.emit_raw(&noise);
        let _ = ctx.emit_raw(&noise);
        assert!(
            !ctx.allow_vt_reply(),
            "garbled paused RX must block VT replies"
        );
    }
}
