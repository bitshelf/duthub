//! Real serial I/O backed by Tokio serial under the real-hardware feature.
//!
//! A single task owns the UART, reads from it, and handles queued commands.
//! Feed received bytes directly into the terminal emulator.
//!   The device controls echo, prompts, the cursor, and ANSI modes.
//!   The UI renders terminal snapshots. A person's keystrokes rely on the
//!   device echo; an Agent's write is recorded as a `[TX]` entry in the text
//!   log and event stream without printing a duplicate `[TX]` row onto the VT
//!   terminal grid.
//! Write the UTF-8 representation of received bytes to the text log.
//!   The event bus also publishes the received chunks for MCP serial reads.
//!   An Agent's write is published as a `[TX]` chunk ahead of the device reply.
//! Publish a disconnection event and then retry with exponential backoff.
//!   Keep the terminal screen across reconnects.
//! Changing baud closes the current handle and reopens it at the new speed.

use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::Instrument as _;

use duthub_core::ipc::{
    ChunkStyle, SERIAL_CONNECT_FAILED_PREFIX, SERIAL_CONNECTED_NOTICE, SERIAL_CONNECTING_PREFIX,
    SERIAL_OPEN_FAILED_REASON_PREFIX,
};

use crate::demo::{SessionCommand, SessionCtx, absorb_keystrokes, tx_bytes_display};
use crate::osc_context::{OscContextTracker, OscSemanticEvent};
use crate::session::{LineEnding, reconnect_backoff};
use crate::term::{self, TermGrid, VtReplyBudget};

const READ_BUF: usize = 4096;
/// Continuous output shares a frame, while the first echo after idle publishes immediately.
const SNAPSHOT_TICK: Duration = Duration::from_millis(8);
/// A key that keeps being sent, such as Ctrl+C during a boot countdown, is
/// annotated on the screen this often instead of on every repeat.
const KEY_NOTE_INTERVAL: Duration = Duration::from_secs(1);
const RECONNECT_BASE: Duration = Duration::from_millis(300);
const RECONNECT_MAX: Duration = Duration::from_secs(8);

/// Advance the reader-task shadow tracker for `bytes` and report whether the VT
/// thread must process `bytes` synchronously before `SerialChunk` publication.
///
/// Covers split OSC terminators (`BEL` / `0xC2 0x9C` without `ESC`), split `ESC c`
/// RIS, and `>16` unprompted newlines, while keeping plain CSI SGR output on the
/// non-blocking async path.
fn shadow_advance_rx(
    shadow_osc: &mut OscContextTracker,
    shadow_pending_agent: &mut bool,
    bytes: &[u8],
) -> bool {
    let proto_before = shadow_osc.semantic_shell_protocol();
    let mut saw_event = false;
    let mut missed_cmd = false;
    shadow_osc.feed_with_events(bytes, *shadow_pending_agent, |ev| {
        saw_event = true;
        match ev {
            OscSemanticEvent::CommandStart { .. } | OscSemanticEvent::TerminalReset { .. } => {
                *shadow_pending_agent = false;
            }
            OscSemanticEvent::PromptStart { .. } | OscSemanticEvent::ShellPrompt { .. } => {
                if *shadow_pending_agent {
                    *shadow_pending_agent = false;
                    missed_cmd = true;
                }
            }
            OscSemanticEvent::ContextEnd { .. } => {}
        }
    });
    if missed_cmd {
        shadow_osc.note_missed_command_boundary();
    }
    saw_event || proto_before != shadow_osc.semantic_shell_protocol()
}

enum ConnectedExit {
    Close,
    Disconnected,
    Reopen {
        stream: tokio_serial::SerialStream,
        new_baud: u32,
        reply: Option<tokio::sync::oneshot::Sender<duthub_core::DeviceResult<()>>>,
    },
}

struct ConnectedState<'a> {
    ctx: &'a SessionCtx,
    cmd_rx: &'a mut mpsc::Receiver<SessionCommand>,
    vt: &'a term::VtActor,
    vt_reply_rx: &'a mut mpsc::Receiver<Vec<u8>>,
    vt_reply_budget: &'a mut VtReplyBudget,
    clear_context_epoch: &'a std::sync::atomic::AtomicU64,
    last_clear_epoch: &'a mut u64,
    shadow_osc: &'a mut OscContextTracker,
    shadow_pending_agent: &'a mut bool,
    ending: &'a mut LineEnding,
    last_key_note: &'a mut Option<(Vec<u8>, Instant)>,
    screen_dirty: &'a mut bool,
    snapshot_max_rows: usize,
    port: &'a str,
    current_baud: u32,
}

async fn sync_clear_if_needed(state: &mut ConnectedState<'_>) -> bool {
    let latest = state
        .clear_context_epoch
        .load(std::sync::atomic::Ordering::Acquire);
    if latest != *state.last_clear_epoch {
        *state.last_clear_epoch = latest;
        state.shadow_osc.reset();
        *state.shadow_pending_agent = false;
        while state.vt_reply_rx.try_recv().is_ok() {}
        state.vt.clear_context().await;
        *state.screen_dirty = true;
        return true;
    }
    false
}

async fn feed_rx_ordered(
    state: &mut ConnectedState<'_>,
    vt_bytes: Vec<u8>,
    snapshot_due: bool,
    last_snapshot: &mut Option<Instant>,
    snapshot_tick: &mut tokio::time::Interval,
    span: tracing::Span,
) {
    let now = Instant::now();
    let needs_vt_sync = shadow_advance_rx(state.shadow_osc, state.shadow_pending_agent, &vt_bytes);
    if needs_vt_sync {
        // Update semantic OSC 3008 / 133 state in the VT thread BEFORE publishing
        // `SerialChunk` to EventBus so MCP waiters observe transitions immediately.
        if snapshot_due {
            if let Some(snap) = state
                .vt
                .feed_and_snapshot(vt_bytes.clone(), state.snapshot_max_rows)
                .instrument(span)
                .await
            {
                state.ctx.emit_screen(snap);
                *state.screen_dirty = false;
                *last_snapshot = Some(now);
                snapshot_tick.reset();
            } else {
                *state.screen_dirty = true;
            }
        } else {
            state.vt.feed_sync(vt_bytes.clone()).instrument(span).await;
            *state.screen_dirty = true;
        }
        state.ctx.publish_raw_chunk(&vt_bytes);
    } else {
        state.ctx.publish_raw_chunk(&vt_bytes);
        if snapshot_due {
            if let Some(snap) = state
                .vt
                .feed_and_snapshot(vt_bytes, state.snapshot_max_rows)
                .instrument(span)
                .await
            {
                state.ctx.emit_screen(snap);
                *state.screen_dirty = false;
                *last_snapshot = Some(now);
                snapshot_tick.reset();
            } else {
                *state.screen_dirty = true;
            }
        } else {
            state.vt.feed(vt_bytes).instrument(span).await;
            *state.screen_dirty = true;
        }
    }
}

async fn run_connected_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    state: &mut ConnectedState<'_>,
) -> ConnectedExit {
    let mut buf = vec![0u8; READ_BUF];
    let mut snapshot_tick = tokio::time::interval(SNAPSHOT_TICK);
    snapshot_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_snapshot = None::<Instant>;
    let mut pending = std::collections::VecDeque::new();
    loop {
        let _ = sync_clear_if_needed(state).await;
        let cmd = match pending.pop_front() {
            Some(c) => c,
            None => {
                tokio::select! {
                    read = stream.read(&mut buf) => match read {
                        Ok(0) => {
                            state.ctx.emit_disconnected("device EOF");
                            return ConnectedExit::Disconnected;
                        }
                        Ok(n) => {
                            let span = tracing::info_span!("serial.receive", bytes = n);
                            let raw = span.in_scope(|| state.ctx.filter_raw(&buf[..n]));
                            let now = Instant::now();
                            if let Some(vt_bytes) = raw.vt_bytes {
                                let snapshot_due = last_snapshot.is_none_or(|last| {
                                    now.duration_since(last) >= SNAPSHOT_TICK
                                });
                                feed_rx_ordered(
                                    state,
                                    vt_bytes,
                                    snapshot_due,
                                    &mut last_snapshot,
                                    &mut snapshot_tick,
                                    span,
                                )
                                .await;
                            } else if raw.force_snapshot {
                                if let Some(snap) = state
                                    .vt
                                    .tick_snapshot(now, true, state.snapshot_max_rows)
                                    .await
                                {
                                    state.ctx.emit_screen(snap);
                                    *state.screen_dirty = false;
                                    last_snapshot = Some(now);
                                    snapshot_tick.reset();
                                } else {
                                    *state.screen_dirty = true;
                                }
                            }
                            continue;
                        }
                        Err(err) => {
                            state.ctx.emit_disconnected(&format!("read error: {err}"));
                            return ConnectedExit::Disconnected;
                        }
                    },
                    cmd = state.cmd_rx.recv() => match cmd {
                        None | Some(SessionCommand::Close) => {
                            let _ = stream.shutdown().await;
                            return ConnectedExit::Close;
                        }
                        Some(c) => c,
                    },
                    Some(reply) = state.vt_reply_rx.recv() => {
                        if sync_clear_if_needed(state).await {
                            continue;
                        }
                        if state.ctx.allow_vt_reply() && state.vt_reply_budget.allow(Instant::now()) {
                            let _io = state.ctx.begin_actor_io().await;
                            if !sync_clear_if_needed(state).await
                                && state.ctx.allow_vt_reply()
                                && let Err(err) = stream.write_all(&reply).await
                            {
                                tracing::debug!(
                                    dut_id = %state.ctx.dut_id,
                                    %err,
                                    "Failed to write VT100 query reply"
                                );
                            }
                        }
                        continue;
                    }
                    _ = snapshot_tick.tick() => {
                        if state.ctx.garble_needs_quiet_poll() {
                            let quiet = state.ctx.filter_garble_quiet();
                            if let Some(vt_bytes) = quiet.vt_bytes {
                                feed_rx_ordered(
                                    state,
                                    vt_bytes,
                                    false,
                                    &mut last_snapshot,
                                    &mut snapshot_tick,
                                    tracing::Span::current(),
                                )
                                .await;
                            } else if quiet.force_snapshot {
                                *state.screen_dirty = true;
                            }
                        }
                        if let Some(snap) = state
                            .vt
                            .tick_snapshot(
                                Instant::now(),
                                *state.screen_dirty,
                                state.snapshot_max_rows,
                            )
                            .await
                        {
                            *state.screen_dirty = false;
                            state.ctx.emit_screen(snap);
                            last_snapshot = Some(Instant::now());
                            snapshot_tick.reset();
                        }
                        continue;
                    }
                }
            }
        };
        let annotate = matches!(&cmd, SessionCommand::Write { annotate: true, .. });
        let osc_highlight = matches!(
            &cmd,
            SessionCommand::Write {
                osc_highlight: true,
                ..
            }
        );
        match cmd {
            SessionCommand::Close => {
                let _ = stream.shutdown().await;
                return ConnectedExit::Close;
            }
            SessionCommand::Write { text, lease, .. }
            | SessionCommand::WriteHeartbeatBatch { text, lease, .. } => {
                let _io = state.ctx.begin_actor_io().await;
                if !state.ctx.admit_actor_write(&lease) {
                    continue;
                }
                if osc_highlight && !text.trim().is_empty() {
                    let armed = state.shadow_osc.is_semantic_shell_ready();
                    state.vt.begin_agent_command(text.clone()).await;
                    *state.shadow_pending_agent = armed;
                } else {
                    state.vt.cancel_pending_agent_command().await;
                    *state.shadow_pending_agent = false;
                }
                let payload = state.ending.apply(&text);
                match stream.write_all(payload.as_bytes()).await {
                    Ok(()) => {
                        if annotate {
                            let _ = state.ctx.publish_tx(payload.as_bytes(), &text);
                        } else {
                            state.ctx.log_tx(payload.as_bytes(), &text);
                        }
                    }
                    Err(err) => {
                        if osc_highlight {
                            state.vt.cancel_pending_agent_command().await;
                            *state.shadow_pending_agent = false;
                        }
                        state
                            .ctx
                            .emit_text(&format!("[serial] 写入失败: {err}"), ChunkStyle::Error);
                    }
                }
            }
            SessionCommand::WriteBytes {
                bytes,
                lease,
                annotate,
            } => {
                let (batch, deferred) =
                    absorb_keystrokes(state.cmd_rx, bytes, lease.as_ref(), annotate);
                if let Some(other) = deferred {
                    pending.push_back(other);
                }
                let merged = batch.concat();
                let _io = state.ctx.begin_actor_io().await;
                if !state.ctx.admit_actor_write(&lease) {
                    continue;
                }
                state.vt.cancel_pending_agent_command().await;
                *state.shadow_pending_agent = false;
                let write = stream
                    .write_all(&merged)
                    .instrument(tracing::info_span!(
                        "serial.key_write",
                        bytes = merged.len()
                    ))
                    .await;
                match write {
                    Ok(()) => {
                        for piece in &batch {
                            state.ctx.log_keystrokes(piece);
                        }
                        if annotate && !merged.is_empty() {
                            let now = Instant::now();
                            if due_key_note(state.last_key_note.as_ref(), &merged, now) {
                                let _ = state.ctx.publish_tx(&merged, &tx_bytes_display(&merged));
                                *state.last_key_note = Some((merged.clone(), now));
                            }
                        }
                    }
                    Err(err) => {
                        state
                            .ctx
                            .emit_text(&format!("[serial] 写入失败: {err}"), ChunkStyle::Error);
                    }
                }
            }
            SessionCommand::Resize { cols, rows } => {
                if cols > 0 && rows > 0 {
                    state.vt.resize(TermGrid::new(cols, rows)).await;
                    *state.screen_dirty = true;
                }
            }
            SessionCommand::ResetTerminal => {
                let snap = state.vt.reset_and_snapshot(state.snapshot_max_rows).await;
                state.shadow_osc.reset();
                *state.shadow_pending_agent = false;
                *state.last_clear_epoch = state
                    .clear_context_epoch
                    .load(std::sync::atomic::Ordering::Acquire);
                while state.vt_reply_rx.try_recv().is_ok() {}
                state.ctx.reset_garble();
                *state.screen_dirty = false;
                state.ctx.emit_screen(snap);
                last_snapshot = Some(Instant::now());
                snapshot_tick.reset();
            }
            SessionCommand::ClearContext => {
                // Delegate to epoch check so a delayed queued ClearContext never wipes
                // fresh post-reset OSC context after `sync_clear_if_needed` already ran.
                let _ = sync_clear_if_needed(state).await;
            }
            SessionCommand::ReadTerminalHistory { skip, reply } => {
                if !reply.is_closed() {
                    state.vt.read_history(skip, reply).await;
                }
            }
            SessionCommand::Mark(label) => {
                state.ctx.emit_mark(&label);
            }
            SessionCommand::SetEnding(new_ending) => {
                *state.ending = new_ending;
                state.ctx.emit_text(
                    &format!("[serial] 行尾策略 → {}", new_ending.label()),
                    ChunkStyle::Dim,
                );
            }
            SessionCommand::RefreshScreen => {
                let now = Instant::now();
                if let Some(snap) = state
                    .vt
                    .tick_snapshot(now, true, state.snapshot_max_rows)
                    .await
                {
                    *state.screen_dirty = false;
                    state.ctx.emit_screen(snap);
                    last_snapshot = Some(now);
                    snapshot_tick.reset();
                } else {
                    *state.screen_dirty = true;
                }
            }
            SessionCommand::SetBaud {
                baud: new_baud,
                reply,
            } => {
                let _ = stream.shutdown().await;
                state
                    .ctx
                    .emit_text(&connecting_notice(state.port, new_baud), ChunkStyle::Dim);
                match tokio_serial::SerialStream::open(&tokio_serial::new(state.port, new_baud)) {
                    Ok(reopened) => {
                        return ConnectedExit::Reopen {
                            stream: reopened,
                            new_baud,
                            reply,
                        };
                    }
                    Err(err) => {
                        state
                            .ctx
                            .emit_text(&connect_failed_notice(state.port, &err), ChunkStyle::Error);
                        let open_err = duthub_core::DeviceError::Invalid(format!(
                            "failed to open {} @ {new_baud}: {err}",
                            state.port
                        ));
                        if let Ok(restored) = tokio_serial::SerialStream::open(&tokio_serial::new(
                            state.port,
                            state.current_baud,
                        )) {
                            state.ctx.emit_text(
                                &format!(
                                    "[serial] reverted {} back to {} baud after reopen failure",
                                    state.port, state.current_baud
                                ),
                                ChunkStyle::Dim,
                            );
                            if let Some(tx) = reply {
                                let _ = tx.send(Err(open_err));
                            }
                            return ConnectedExit::Reopen {
                                stream: restored,
                                new_baud: state.current_baud,
                                reply: None,
                            };
                        }
                        if let Some(tx) = reply {
                            let _ = tx.send(Err(open_err));
                        }
                        return ConnectedExit::Disconnected;
                    }
                }
            }
        }
    }
}

/// Console-style notice printed before every open attempt.
fn connecting_notice(port: &str, baud: u32) -> String {
    format!("{SERIAL_CONNECTING_PREFIX}{port} @ {baud}...")
}

/// Console-style notice printed when the port cannot be opened.
fn connect_failed_notice(port: &str, err: &impl std::fmt::Display) -> String {
    format!("{SERIAL_CONNECT_FAILED_PREFIX}{port}: {err}")
}

/// Whether a key write must be annotated now: always the first time these
/// bytes go out, then no more often than `KEY_NOTE_INTERVAL` while the same
/// key keeps repeating. `last` is the previously annotated key and its time.
fn due_key_note(last: Option<&(Vec<u8>, Instant)>, bytes: &[u8], now: Instant) -> bool {
    last.is_none_or(|(seen, at)| {
        seen.as_slice() != bytes || now.duration_since(*at) >= KEY_NOTE_INTERVAL
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "session actor receives owned channel, port config, shared state flags, and VT bounds"
)]
pub(crate) async fn run_real_session(
    ctx: SessionCtx,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    port: String,
    baud: u32,
    opened_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    active_baud: std::sync::Arc<std::sync::atomic::AtomicU32>,
    semantic_shell_protocol: std::sync::Arc<std::sync::atomic::AtomicU8>,
    clear_context_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    scrollback_rows: usize,
    snapshot_max_rows: usize,
) {
    // Keep the terminal emulator across reconnects.
    // A new session reads the configured history and snapshot limits. History covers at least the snapshot.
    let snapshot_max_rows = snapshot_max_rows.max(100);
    let (vt, mut vt_reply_rx) = term::VtActor::spawn_with_replies_and_protocol(
        scrollback_rows.max(snapshot_max_rows),
        &semantic_shell_protocol,
        &clear_context_epoch,
    );
    let mut vt_reply_budget = VtReplyBudget::new();
    let mut shadow_osc = OscContextTracker::new();
    let mut screen_dirty = false;

    let mut current_baud = baud;
    active_baud.store(current_baud, std::sync::atomic::Ordering::Release);
    let mut ending = LineEnding::default();
    let mut attempt: u32 = 0;
    let mut ever_opened = false;
    // The bytes and time of the last key annotation, to space out repeats.
    let mut last_key_note: Option<(Vec<u8>, Instant)> = None;
    let mut pending_baud_reply: Option<
        tokio::sync::oneshot::Sender<duthub_core::DeviceResult<()>>,
    > = None;

    'reconnect: loop {
        // Open the serial device. Print the attempt first so the terminal reads
        // like an interactive console session.
        ctx.emit_text(&connecting_notice(&port, current_baud), ChunkStyle::Dim);
        let stream = match tokio_serial::SerialStream::open(&tokio_serial::new(&port, current_baud))
        {
            Ok(stream) => stream,
            Err(err) => {
                ctx.emit_text(&connect_failed_notice(&port, &err), ChunkStyle::Error);
                ctx.emit_disconnected(&format!("{SERIAL_OPEN_FAILED_REASON_PREFIX}{err}"));
                if let Some(reply) = pending_baud_reply.take() {
                    let _ = reply.send(Err(duthub_core::DeviceError::Invalid(format!(
                        "failed to open {port} @ {current_baud}: {err}"
                    ))));
                }
                // Report the initial open failure once and exit.
                // This avoids flooding the log when the port is already in use.
                // After a successful connection, use backoff for a disconnect or failed reopen.
                if !ever_opened {
                    return;
                }
                attempt += 1;
                let backoff = reconnect_backoff(attempt, RECONNECT_BASE, RECONNECT_MAX);
                if let Some(cmd) = tokio::select! {
                    () = ctx.reconnect_wait(backoff) => None,
                    cmd = cmd_rx.recv() => Some(cmd),
                } {
                    match cmd {
                        None | Some(SessionCommand::Close) => return,
                        Some(SessionCommand::SetBaud {
                            baud: new_baud,
                            reply,
                        }) => {
                            current_baud = new_baud;
                            pending_baud_reply = reply;
                            attempt = 0;
                        }
                        Some(SessionCommand::RefreshScreen) => {
                            if let Some(snap) = vt
                                .tick_snapshot(Instant::now(), true, snapshot_max_rows)
                                .await
                            {
                                ctx.emit_screen(snap);
                            }
                        }
                        Some(_) => {}
                    }
                }
                continue 'reconnect;
            }
        };
        attempt = 0;
        ever_opened = true;
        active_baud.store(current_baud, std::sync::atomic::Ordering::Release);
        opened_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        ctx.emit_text(SERIAL_CONNECTED_NOTICE, ChunkStyle::Dim);
        // Drop queued VT replies and stale OSC 3008 context from before reconnect.
        while vt_reply_rx.try_recv().is_ok() {}
        shadow_osc.reset();
        let mut shadow_pending_agent = false;
        let mut last_clear_epoch = clear_context_epoch.load(std::sync::atomic::Ordering::Acquire);
        vt.clear_context().await;
        if let Some(reply) = pending_baud_reply.take() {
            let _ = reply.send(Ok(()));
        }

        let mut active_stream = stream;
        loop {
            let mut state = ConnectedState {
                ctx: &ctx,
                cmd_rx: &mut cmd_rx,
                vt: &vt,
                vt_reply_rx: &mut vt_reply_rx,
                vt_reply_budget: &mut vt_reply_budget,
                clear_context_epoch: &clear_context_epoch,
                last_clear_epoch: &mut last_clear_epoch,
                shadow_osc: &mut shadow_osc,
                shadow_pending_agent: &mut shadow_pending_agent,
                ending: &mut ending,
                last_key_note: &mut last_key_note,
                screen_dirty: &mut screen_dirty,
                snapshot_max_rows,
                port: &port,
                current_baud,
            };
            match run_connected_stream(&mut active_stream, &mut state).await {
                ConnectedExit::Close => return,
                ConnectedExit::Disconnected => break,
                ConnectedExit::Reopen {
                    stream: reopened,
                    new_baud,
                    reply,
                } => {
                    let prev_baud = current_baud;
                    current_baud = new_baud;
                    active_baud.store(new_baud, std::sync::atomic::Ordering::Release);
                    while vt_reply_rx.try_recv().is_ok() {}
                    shadow_osc.reset();
                    shadow_pending_agent = false;
                    last_clear_epoch =
                        clear_context_epoch.load(std::sync::atomic::Ordering::Acquire);
                    vt.clear_context().await;
                    if new_baud != prev_baud {
                        ctx.reset_garble_for_baud(prev_baud, new_baud);
                        ctx.emit_text(SERIAL_CONNECTED_NOTICE, ChunkStyle::Dim);
                    }
                    active_stream = reopened;
                    if let Some(snap) = vt
                        .tick_snapshot(Instant::now(), true, snapshot_max_rows)
                        .await
                    {
                        screen_dirty = false;
                        ctx.emit_screen(snap);
                    }
                    if let Some(tx) = reply {
                        let _ = tx.send(Ok(()));
                    }
                }
            }
        }
        // Retry after a disconnect. A manual reconnect or baud change can wake the backoff early.
        attempt += 1;
        let backoff = reconnect_backoff(attempt, RECONNECT_BASE, RECONNECT_MAX);
        if let Some(cmd) = tokio::select! {
            () = ctx.reconnect_wait(backoff) => None,
            cmd = cmd_rx.recv() => Some(cmd),
        } {
            match cmd {
                None | Some(SessionCommand::Close) => return,
                Some(SessionCommand::SetBaud {
                    baud: new_baud,
                    reply,
                }) => {
                    current_baud = new_baud;
                    pending_baud_reply = reply;
                    attempt = 0;
                }
                Some(SessionCommand::RefreshScreen) => {
                    if let Some(snap) = vt
                        .tick_snapshot(Instant::now(), true, snapshot_max_rows)
                        .await
                    {
                        ctx.emit_screen(snap);
                    }
                }
                Some(_) => {}
            }
        }
    }
}

/// Enumerate local serial ports with USB metadata and report a short error on failure.
pub fn available_ports() -> duthub_core::DeviceResult<Vec<duthub_core::SerialPortInfo>> {
    use duthub_core::{SerialPortKind, SerialPortStatus};

    let ports = tokio_serial::available_ports()
        .map_err(|e| duthub_core::DeviceError::Invalid(e.to_string()))?;
    let mut out: Vec<_> = ports
        .into_iter()
        .map(|p| match p.port_type {
            tokio_serial::SerialPortType::UsbPort(usb) => {
                let description = Some(
                    format!(
                        "USB {:04x}:{:04x} {}",
                        usb.vid,
                        usb.pid,
                        usb.product
                            .as_deref()
                            .or(usb.manufacturer.as_deref())
                            .unwrap_or_default()
                    )
                    .trim_end()
                    .to_string(),
                );
                duthub_core::SerialPortInfo {
                    port: p.port_name,
                    kind: SerialPortKind::Usb,
                    description,
                    manufacturer: usb.manufacturer,
                    product: usb.product,
                    serial_number: usb.serial_number,
                    usb_vid: Some(usb.vid),
                    usb_pid: Some(usb.pid),
                    status: SerialPortStatus::Unknown,
                }
            }
            tokio_serial::SerialPortType::BluetoothPort => duthub_core::SerialPortInfo {
                port: p.port_name,
                kind: SerialPortKind::Bluetooth,
                description: Some("Bluetooth".into()),
                manufacturer: None,
                product: None,
                serial_number: None,
                usb_vid: None,
                usb_pid: None,
                status: SerialPortStatus::Unknown,
            },
            tokio_serial::SerialPortType::PciPort => duthub_core::SerialPortInfo {
                port: p.port_name,
                kind: SerialPortKind::Pci,
                description: Some("PCI".into()),
                manufacturer: None,
                product: None,
                serial_number: None,
                usb_vid: None,
                usb_pid: None,
                status: SerialPortStatus::Unknown,
            },
            tokio_serial::SerialPortType::Unknown => duthub_core::SerialPortInfo {
                port: p.port_name,
                kind: SerialPortKind::Unknown,
                description: None,
                manufacturer: None,
                product: None,
                serial_number: None,
                usb_vid: None,
                usb_pid: None,
                status: SerialPortStatus::Unknown,
            },
        })
        .collect();
    out.sort_by(|a, b| a.port.cmp(&b.port));
    Ok(out)
}

/// Non-destructively test whether a serial port can be opened (no bytes written).
#[must_use]
pub fn probe_port_status(port_name: &str) -> duthub_core::SerialPortStatus {
    use duthub_core::SerialPortStatus;

    match tokio_serial::new(port_name, 9_600)
        .timeout(Duration::from_millis(50))
        .open()
    {
        Ok(port) => {
            drop(port);
            SerialPortStatus::Free
        }
        Err(err) => {
            let msg = err.to_string().to_ascii_lowercase();
            if msg.contains("denied")
                || msg.contains("in use")
                || msg.contains("busy")
                || msg.contains("access")
            {
                SerialPortStatus::InUse
            } else {
                SerialPortStatus::Unknown
            }
        }
    }
}

/// Short human-readable hint listing OS-visible serial ports for error messages.
#[must_use]
pub fn ports_hint() -> String {
    match available_ports() {
        Ok(ports) if !ports.is_empty() => {
            let names: Vec<&str> = ports.iter().map(|p| p.port.as_str()).collect();
            format!("available ports: {}", names.join(", "))
        }
        Ok(_) => "no serial ports detected".into(),
        Err(_) => "could not enumerate serial ports".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConnectedExit, ConnectedState, Duration, Instant, KEY_NOTE_INTERVAL, OscContextTracker,
        SessionCommand, SessionCtx, VtReplyBudget, connect_failed_notice, connecting_notice,
        due_key_note, run_connected_stream, shadow_advance_rx,
    };
    use crate::bus::EventBus;
    use crate::osc_context::SemanticProtocol;
    use crate::session::LineEnding;
    use crate::term::{VT_REPLY_MAX_PER_WINDOW, VT_REPLY_WINDOW, VtActor};
    use duthub_core::ipc::{
        SERIAL_CONNECT_FAILED_PREFIX, SERIAL_CONNECTED_NOTICE, SERIAL_CONNECTING_PREFIX,
        SERIAL_OPEN_FAILED_REASON_PREFIX, UiEvent,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    #[test]
    fn ut_vt_reply_budget_caps_flood() {
        let start = Instant::now();
        let mut budget = VtReplyBudget::with_start(start);
        for _ in 0..VT_REPLY_MAX_PER_WINDOW {
            assert!(budget.allow(start));
        }
        assert!(!budget.allow(start));
        assert!(budget.allow(start + VT_REPLY_WINDOW));
    }

    #[test]
    fn ut_shadow_advance_rx_syncs_on_split_terminators_ris_and_expiry_not_csi() {
        let mut tracker = OscContextTracker::new();
        let mut pending = false;
        assert!(!shadow_advance_rx(
            &mut tracker,
            &mut pending,
            b"\x1b[32mplain green\x1b[0m"
        ));
        assert!(!shadow_advance_rx(
            &mut tracker,
            &mut pending,
            b"\x1b]3008;start=s1;type=shell"
        ));
        // Split BEL terminator (contains no ESC).
        assert!(shadow_advance_rx(&mut tracker, &mut pending, b"\x07"));
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );
        // Split UTF-8 C1 ST terminator (0xC2 0x9C, contains no ESC).
        assert!(!shadow_advance_rx(
            &mut tracker,
            &mut pending,
            b"\x1b]3008;start=c1;type=command"
        ));
        assert!(shadow_advance_rx(&mut tracker, &mut pending, b"\xc2\x9c"));
        assert_eq!(tracker.semantic_shell_protocol(), None);
        // Split ESC c RIS.
        assert!(!shadow_advance_rx(&mut tracker, &mut pending, b"\x1b"));
        assert!(shadow_advance_rx(&mut tracker, &mut pending, b"c"));

        // >16 unprompted newlines expire stale shell prompt and force VT sync.
        assert!(shadow_advance_rx(
            &mut tracker,
            &mut pending,
            b"\x1b]3008;start=s2;type=shell\x07"
        ));
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );
        assert!(!shadow_advance_rx(&mut tracker, &mut pending, &[b'\n'; 16]));
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );
        assert!(shadow_advance_rx(&mut tracker, &mut pending, b"\n"));
        assert_eq!(tracker.semantic_shell_protocol(), None);
    }

    #[tokio::test]
    async fn ut_run_connected_stream_orders_sync_drains_clear_epoch_suppresses_locked_replies_and_cancels_on_write_err()
     {
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

        struct ToggleFailWriteStream<S> {
            inner: S,
            fail_writes: Arc<AtomicBool>,
        }

        impl<S: AsyncRead + Unpin> AsyncRead for ToggleFailWriteStream<S> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        impl<S: AsyncWrite + Unpin> AsyncWrite for ToggleFailWriteStream<S> {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.fail_writes.load(Ordering::Acquire) {
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "simulated tx error",
                    )));
                }
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }

            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        let bus = Arc::new(EventBus::new(64));
        let mut rx_bus = bus.subscribe();
        let lease_mgr = Arc::new(duthub_core::lease::ControlLeaseManager::new(None));
        let ctx = SessionCtx::new("dut-r", "sess-r", Arc::clone(&bus))
            .with_lease_authority(Some(lease_mgr.clone()));
        let proto = Arc::new(AtomicU8::new(0));
        let clear_epoch = Arc::new(AtomicU64::new(0));
        let (vt, mut vt_reply_rx) =
            VtActor::spawn_with_replies_and_protocol(200, &proto, &clear_epoch);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let (mut device, session_duplex) = tokio::io::duplex(4096);
        let fail_writes = Arc::new(AtomicBool::new(false));
        let mut session_stream = ToggleFailWriteStream {
            inner: session_duplex,
            fail_writes: Arc::clone(&fail_writes),
        };

        let clear_epoch_task = Arc::clone(&clear_epoch);
        let proto_task = Arc::clone(&proto);
        let task = tokio::spawn(async move {
            let mut budget = VtReplyBudget::new();
            let mut last_clear = clear_epoch_task.load(Ordering::Acquire);
            let mut shadow_osc = OscContextTracker::new();
            let mut shadow_pending = false;
            let mut ending = LineEnding::Lf;
            let mut last_key_note = None;
            let mut screen_dirty = false;
            let mut state = ConnectedState {
                ctx: &ctx,
                cmd_rx: &mut cmd_rx,
                vt: &vt,
                vt_reply_rx: &mut vt_reply_rx,
                vt_reply_budget: &mut budget,
                clear_context_epoch: &clear_epoch_task,
                last_clear_epoch: &mut last_clear,
                shadow_osc: &mut shadow_osc,
                shadow_pending_agent: &mut shadow_pending,
                ending: &mut ending,
                last_key_note: &mut last_key_note,
                screen_dirty: &mut screen_dirty,
                snapshot_max_rows: 100,
                port: "DUPLEX",
                current_baud: 115_200,
            };
            let exit = run_connected_stream(&mut session_stream, &mut state).await;
            assert!(matches!(exit, ConnectedExit::Close));
            drop(proto_task);
            (last_clear, shadow_pending)
        });

        // 1. Split OSC 3008 across two chunks: protocol updates BEFORE SerialChunk arrives.
        device
            .write_all(b"\x1b]3008;start=s1;type=shell")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        device.write_all(b"\x07").await.unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(2), rx_bus.recv())
                .await
                .unwrap()
                .unwrap();
            if let UiEvent::SerialChunk { text, .. } = env.event
                && text.contains('\x07')
            {
                assert_eq!(
                    SemanticProtocol::from_u8(proto.load(Ordering::Acquire)),
                    Some(SemanticProtocol::Osc3008)
                );
                break;
            }
        }

        // 2. Advancing clear_context_epoch clears protocol directly (no manual proto.store(0)).
        clear_epoch.fetch_add(1, Ordering::AcqRel);
        cmd_tx.send(SessionCommand::RefreshScreen).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(proto.load(Ordering::Acquire), 0);

        // 3. VT100 query reply is suppressed while Protected write-lock is active.
        let _lease = lease_mgr
            .acquire("dut-r", &duthub_core::lease::LeaseHolder::Gui, None)
            .expect("acquire lease");
        lease_mgr
            .enter_protected("dut-r", "flash")
            .expect("enter protected");
        device.write_all(b"\x1b[5n").await.unwrap();
        let mut reply_buf = [0u8; 16];
        assert!(
            tokio::time::timeout(Duration::from_millis(80), device.read(&mut reply_buf))
                .await
                .is_err(),
            "VT reply must be suppressed under Protected write lock"
        );
        lease_mgr.exit_protected("dut-r").expect("exit protected");

        // 4. Once unlocked, VT100 query reply forwarding resumes normally.
        device.write_all(b"\x1b[5n").await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(2), device.read(&mut reply_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply_buf[..n], b"\x1b[0n");

        // 5. ResetTerminal resets semantic protocol back to 0.
        device
            .write_all(b"\x1b]3008;start=s2;type=shell\x07")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            SemanticProtocol::from_u8(proto.load(Ordering::Acquire)),
            Some(SemanticProtocol::Osc3008)
        );
        cmd_tx.send(SessionCommand::ResetTerminal).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(proto.load(Ordering::Acquire), 0);

        // 6. Simulated TX write error deterministically cancels pending_agent before close.
        device
            .write_all(b"\x1b]3008;start=s3;type=shell\x07")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        fail_writes.store(true, Ordering::Release);
        cmd_tx
            .send(SessionCommand::Write {
                text: "uname -a".into(),
                lease: None,
                annotate: true,
                osc_highlight: true,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        cmd_tx.send(SessionCommand::Close).await.unwrap();
        let (final_clear, final_pending) = task.await.unwrap();
        assert_eq!(final_clear, 1);
        assert!(!final_pending);
    }

    #[tokio::test]
    async fn ut_sync_clear_if_needed_drains_queued_vt_reply_and_returns_changed() {
        let bus = Arc::new(EventBus::new(16));
        let ctx = SessionCtx::new("dut-d", "sess-d", bus);
        let proto = Arc::new(AtomicU8::new(1));
        let clear_epoch = Arc::new(AtomicU64::new(0));
        let (vt, _) = VtActor::spawn_with_replies_and_protocol(100, &proto, &clear_epoch);
        let (_cmd_tx, mut cmd_rx) = mpsc::channel(4);
        let (reply_tx, mut reply_rx) = mpsc::channel(4);
        reply_tx.try_send(b"\x1b[0n".to_vec()).unwrap();

        let mut budget = VtReplyBudget::new();
        let mut last_clear = 0;
        let mut shadow_osc = OscContextTracker::new();
        shadow_osc.feed_with_events(b"\x1b]3008;start=s1;type=shell\x07", false, |_| {});
        let mut shadow_pending = true;
        let mut ending = LineEnding::Lf;
        let mut last_key_note = None;
        let mut screen_dirty = false;
        let mut state = ConnectedState {
            ctx: &ctx,
            cmd_rx: &mut cmd_rx,
            vt: &vt,
            vt_reply_rx: &mut reply_rx,
            vt_reply_budget: &mut budget,
            clear_context_epoch: &clear_epoch,
            last_clear_epoch: &mut last_clear,
            shadow_osc: &mut shadow_osc,
            shadow_pending_agent: &mut shadow_pending,
            ending: &mut ending,
            last_key_note: &mut last_key_note,
            screen_dirty: &mut screen_dirty,
            snapshot_max_rows: 100,
            port: "DUPLEX",
            current_baud: 115_200,
        };

        // Unchanged epoch returns false and preserves the queued reply.
        assert!(!super::sync_clear_if_needed(&mut state).await);
        assert!(state.shadow_osc.is_semantic_shell_ready());
        assert!(*state.shadow_pending_agent);

        // Advancing epoch returns true, resets shadow state, and drains the queued reply.
        clear_epoch.fetch_add(1, Ordering::AcqRel);
        assert!(super::sync_clear_if_needed(&mut state).await);
        assert!(!state.shadow_osc.is_semantic_shell_ready());
        assert!(!*state.shadow_pending_agent);
        assert!(
            state.vt_reply_rx.try_recv().is_err(),
            "sync_clear_if_needed must drain queued VT replies when epoch advances"
        );
    }

    /// A key a repeat loop keeps sending is shown once per interval, while a
    /// different key is shown at once.
    #[test]
    fn repeated_key_is_annotated_once_per_interval() {
        let now = Instant::now();
        assert!(
            due_key_note(None, b"\x03", now),
            "the first press is always shown"
        );
        let ctrl_c = (b"\x03".to_vec(), now);
        assert!(!due_key_note(
            Some(&ctrl_c),
            b"\x03",
            now + KEY_NOTE_INTERVAL.saturating_sub(Duration::from_millis(1))
        ));
        assert!(due_key_note(
            Some(&ctrl_c),
            b"\x03",
            now + KEY_NOTE_INTERVAL
        ));
        assert!(
            due_key_note(Some(&ctrl_c), b"s", now + Duration::from_millis(10)),
            "another key is shown at once"
        );
        assert!(
            due_key_note(Some(&(b"s".to_vec(), now)), b"s\x03", now),
            "a longer key sequence is another key"
        );
    }

    #[test]
    fn console_notices_keep_the_documented_shape() {
        assert_eq!(
            connecting_notice("COM8", 115_200),
            "Connecting to COM8 @ 115200..."
        );
        assert!(connecting_notice("COM8", 115_200).starts_with(SERIAL_CONNECTING_PREFIX));
        assert_eq!(SERIAL_CONNECTED_NOTICE, "Connected.");
        assert_eq!(
            connect_failed_notice("COM8", &"Access is denied"),
            "Could not connect to COM8: Access is denied"
        );
        assert!(connect_failed_notice("COM8", &"busy").starts_with(SERIAL_CONNECT_FAILED_PREFIX));
        assert_eq!(
            format!("{SERIAL_OPEN_FAILED_REASON_PREFIX}busy"),
            "open failed: busy"
        );
    }
}

#[cfg(all(test, feature = "real-hardware"))]
mod live_tests {
    use super::*;
    use duthub_core::ipc::EventEnvelope;

    #[test]
    #[ignore = "requires exclusive access to DUTHUB_TEST_SERIAL_PORT"]
    fn enumerate_and_open_configured_serial_port() {
        let port = std::env::var("DUTHUB_TEST_SERIAL_PORT").unwrap();
        let dir = std::env::temp_dir().join(format!("duthub-serial-probe-{}", std::process::id()));
        let service = crate::DeviceService::custom(256, dir, 0).with_log_archives(false);
        assert!(
            service
                .list_ports()
                .iter()
                .any(|candidate| candidate.port.eq_ignore_ascii_case(&port))
        );
        let session = service
            .open_session("serial-probe", &port, 115_200, crate::SessionKind::Real)
            .unwrap();
        let expected = SERIAL_CONNECTED_NOTICE;
        let started = (0..30).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            service.read_log(&session, 0, 256).iter().any(|event| {
                matches!(&event.event, duthub_core::UiEvent::SerialChunk { text, .. } if text.contains(expected))
            })
        });
        service.close_session("serial-probe").unwrap();
        assert!(started, "{port} was enumerated but did not open");
    }

    /// Collect serial text from live events and the session buffer, using the buffer as the source of truth.
    fn collect(
        service: &crate::DeviceService,
        rx: &mut crate::broadcast::Receiver<EventEnvelope>,
    ) -> Vec<String> {
        while rx.try_recv().is_ok() {}
        service
            .read_log("sess-com30-live", 0, usize::MAX)
            .iter()
            .filter_map(|e| match &e.event {
                duthub_core::ipc::UiEvent::SerialChunk { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Poll the session log for the requested number of occurrences, every 100 ms.
    fn wait_for(
        service: &crate::DeviceService,
        rx: &mut crate::broadcast::Receiver<EventEnvelope>,
        needle: &str,
        min: usize,
        rounds: u32,
    ) -> bool {
        for _ in 0..rounds {
            if collect(service, rx)
                .iter()
                .filter(|t| t.contains(needle))
                .count()
                >= min
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Exercise baud switching on a real serial device.
    ///
    /// Use a serial shell on a real DUT. The original check used a root shell on COM30 at 115,200 baud.
    /// Open at 115,200 and confirm an echo command reached the device.
    /// Reopen at 9,600 without sending bytes and confirm the connection reports the new baud.
    /// Reopen at 115,200 and confirm the shell responds again.
    ///
    /// The serial chunk stream contains both the device echo and the command output.
    /// A response from the device verifies the write without relying on local TX echo.
    #[test]
    #[ignore = "live serial test on COM30: run manually with exclusive port access"]
    fn com30_baud_hotswitch_live() {
        const PORT: &str = "COM30";
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/device/live-hotswitch")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        let service = crate::DeviceService::custom(256, dir, 0);
        let mut rx = service.subscribe();
        service
            .open_session("com30-live", PORT, 115_200, crate::SessionKind::Real)
            .expect("failed to open COM30 (port busy or missing)");

        // Verify the initial 115,200-baud connection.
        assert!(
            wait_for(&service, &mut rx, &connecting_notice(PORT, 115_200), 1, 50),
            "did not observe 115200 connecting notice"
        );
        assert!(
            wait_for(&service, &mut rx, SERIAL_CONNECTED_NOTICE, 1, 50),
            "did not observe 115200 connected notice"
        );
        // Check the target shell's echo and output.
        service
            .write_line(
                "com30-live",
                duthub_core::lease::WriteIdentity::gui(),
                "echo duthub-hotsw-1",
            )
            .unwrap();
        assert!(
            wait_for(&service, &mut rx, "duthub-hotsw-1", 2, 50),
            "peer did not echo/output command result (requires interactive shell; no local TX echo)"
        );
        // Reopen at 9,600 without writing to the target.
        service.set_baud("com30-live", 9600).unwrap();
        assert!(
            wait_for(&service, &mut rx, &connecting_notice(PORT, 9600), 1, 60),
            "did not observe reconnect notice after SetBaud 9600"
        );
        // Verify the second 115,200-baud open and confirm the target responds again.
        service.set_baud("com30-live", 115_200).unwrap();
        assert!(
            wait_for(&service, &mut rx, &connecting_notice(PORT, 115_200), 2, 60),
            "did not observe second reconnect notice after SetBaud 115200"
        );
        service
            .write_line(
                "com30-live",
                duthub_core::lease::WriteIdentity::gui(),
                "echo duthub-hotsw-2",
            )
            .unwrap();
        assert!(
            wait_for(&service, &mut rx, "duthub-hotsw-2", 2, 50),
            "peer did not echo/output command result after switching baud back"
        );
        service.close_session("com30-live").ok();
    }
}
