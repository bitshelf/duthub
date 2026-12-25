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

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::Instrument as _;

use duthub_core::ipc::{
    ChunkStyle, SERIAL_CONNECT_FAILED_PREFIX, SERIAL_CONNECTED_NOTICE, SERIAL_CONNECTING_PREFIX,
    SERIAL_OPEN_FAILED_REASON_PREFIX,
};

use crate::demo::{SessionCommand, SessionCtx, absorb_keystrokes, tx_bytes_display};
use crate::session::{LineEnding, reconnect_backoff};
use crate::term::{self, TermGrid};

const READ_BUF: usize = 4096;
/// Continuous output shares a frame, while the first echo after idle publishes immediately.
const SNAPSHOT_TICK: Duration = Duration::from_millis(8);
/// A key that keeps being sent, such as Ctrl+C during a boot countdown, is
/// annotated on the screen this often instead of on every repeat.
const KEY_NOTE_INTERVAL: Duration = Duration::from_secs(1);
const RECONNECT_BASE: Duration = Duration::from_millis(300);
const RECONNECT_MAX: Duration = Duration::from_secs(8);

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
pub async fn run_real_session(
    ctx: SessionCtx,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    port: String,
    baud: u32,
    opened_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    active_baud: std::sync::Arc<std::sync::atomic::AtomicU32>,
    scrollback_rows: usize,
    snapshot_max_rows: usize,
) {
    // Keep the terminal emulator across reconnects.
    // A new session reads the configured history and snapshot limits. History covers at least the snapshot.
    let snapshot_max_rows = snapshot_max_rows.max(100);
    let vt = term::VtActor::spawn(scrollback_rows.max(snapshot_max_rows));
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
        let mut stream =
            match tokio_serial::SerialStream::open(&tokio_serial::new(&port, current_baud)) {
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
        if let Some(reply) = pending_baud_reply.take() {
            let _ = reply.send(Ok(()));
        }

        // Handle serial reads and snapshot ticks, and dispatch pending commands in order.
        // Batch consecutive keyboard input that shares the same lease.
        // If batching pulls another command from the queue, dispatch it from the pending list.
        let mut buf = vec![0u8; READ_BUF];
        let mut snapshot_tick = tokio::time::interval(SNAPSHOT_TICK);
        snapshot_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_snapshot = None::<Instant>;
        let mut pending = std::collections::VecDeque::new();
        'event: loop {
            let cmd = match pending.pop_front() {
                Some(c) => c,
                None => {
                    tokio::select! {
                        read = stream.read(&mut buf) => match read {
                            Ok(0) => {
                                ctx.emit_disconnected("device EOF");
                                break 'event;
                            }
                            Ok(n) => {
                                let span = tracing::info_span!("serial.receive", bytes = n);
                                // Filter RX bytes through the garble log guard before disk/bus/VT.
                                let raw = span.in_scope(|| ctx.emit_raw(&buf[..n]));
                                let now = Instant::now();
                                if let Some(vt_bytes) = raw.vt_bytes {
                                    if last_snapshot
                                        .is_none_or(|last| now.duration_since(last) >= SNAPSHOT_TICK)
                                    {
                                        if let Some(snap) = vt
                                            .feed_and_snapshot(vt_bytes, snapshot_max_rows)
                                            .instrument(span)
                                            .await
                                        {
                                            ctx.emit_screen(snap);
                                            screen_dirty = false;
                                            last_snapshot = Some(now);
                                            snapshot_tick.reset();
                                        } else {
                                            screen_dirty = true;
                                        }
                                    } else {
                                        vt.feed(vt_bytes).instrument(span).await;
                                        screen_dirty = true;
                                    }
                                } else if raw.force_snapshot {
                                    if let Some(snap) = vt
                                        .tick_snapshot(now, true, snapshot_max_rows)
                                        .await
                                    {
                                        ctx.emit_screen(snap);
                                        screen_dirty = false;
                                        last_snapshot = Some(now);
                                        snapshot_tick.reset();
                                    } else {
                                        screen_dirty = true;
                                    }
                                }
                                continue 'event;
                            }
                            Err(err) => {
                                ctx.emit_disconnected(&format!("read error: {err}"));
                                break 'event;
                            }
                        },
                        cmd = cmd_rx.recv() => match cmd {
                            None | Some(SessionCommand::Close) => {
                                let _ = stream.shutdown().await;
                                return;
                            }
                            Some(c) => c,
                        },
                        _ = snapshot_tick.tick() => {
                            if ctx.garble_needs_quiet_poll() {
                                let quiet = ctx.poll_garble_quiet();
                                if let Some(vt_bytes) = quiet.vt_bytes {
                                    vt.feed(vt_bytes).await;
                                    screen_dirty = true;
                                } else if quiet.force_snapshot {
                                    screen_dirty = true;
                                }
                            }
                            if let Some(snap) = vt
                                .tick_snapshot(Instant::now(), screen_dirty, snapshot_max_rows)
                                .await
                            {
                                screen_dirty = false;
                                ctx.emit_screen(snap);
                                last_snapshot = Some(Instant::now());
                                snapshot_tick.reset();
                            }
                            continue 'event;
                        }
                    }
                }
            };
            // Only an Agent's line is annotated: nobody typed it at the
            // keyboard, while the heartbeat is duthub's own traffic.
            let annotate = matches!(&cmd, SessionCommand::Write { annotate: true, .. });
            match cmd {
                // A close command pulled during batching follows the ordinary shutdown path.
                SessionCommand::Close => {
                    let _ = stream.shutdown().await;
                    return;
                }
                SessionCommand::Write { text, lease, .. }
                | SessionCommand::WriteHeartbeatBatch { text, lease, .. } => {
                    let _io = ctx.begin_actor_io().await;
                    // Confirm the lease generation immediately before writing to the UART.
                    // Record a rejected write without touching the serial handle.
                    if !ctx.admit_actor_write(&lease) {
                        continue 'event;
                    }
                    // Apply the session ending to line writes, including MCP and heartbeat commands.
                    let payload = ending.apply(&text);
                    match stream.write_all(payload.as_bytes()).await {
                        Ok(()) => {
                            if annotate {
                                // Record the Agent's line in `.log` and the event stream
                                // without printing a duplicate `[TX]` row onto the VT screen.
                                let _ = ctx.publish_tx(payload.as_bytes(), &text);
                            } else {
                                // Store the transmitted bytes and the TX note in the audit logs.
                                // Only the device produces terminal echo.
                                ctx.log_tx(payload.as_bytes(), &text);
                            }
                        }
                        Err(err) => {
                            ctx.emit_text(&format!("[serial] 写入失败: {err}"), ChunkStyle::Error);
                        }
                    }
                }
                SessionCommand::WriteBytes {
                    bytes,
                    lease,
                    annotate,
                } => {
                    // Batch consecutive input under one lease into a single write transaction.
                    // Each command already passed admission with the same lease context.
                    // Recheck that context once for the batch. Keep other leases and command types
                    // in the pending queue for ordered dispatch.
                    let (batch, deferred) =
                        absorb_keystrokes(&mut cmd_rx, bytes, lease.as_ref(), annotate);
                    if let Some(other) = deferred {
                        pending.push_back(other);
                    }
                    let merged = batch.concat();
                    let _io = ctx.begin_actor_io().await;
                    // Recheck the lease immediately before the combined write.
                    if !ctx.admit_actor_write(&lease) {
                        continue 'event;
                    }
                    // Write keyboard bytes as supplied, without an appended ending or local echo.
                    let write = stream
                        .write_all(&merged)
                        .instrument(tracing::info_span!(
                            "serial.key_write",
                            bytes = merged.len()
                        ))
                        .await;
                    match write {
                        Ok(()) => {
                            // Log original command boundaries even when the physical write is batched.
                            for piece in &batch {
                                ctx.log_keystrokes(piece);
                            }
                            // Record Agent control keys in `.log` and the event stream
                            // without injecting a duplicate `[TX]` row onto the VT screen.
                            if annotate && !merged.is_empty() {
                                let now = Instant::now();
                                if due_key_note(last_key_note.as_ref(), &merged, now) {
                                    let _ = ctx.publish_tx(&merged, &tx_bytes_display(&merged));
                                    last_key_note = Some((merged.clone(), now));
                                }
                            }
                        }
                        Err(err) => {
                            ctx.emit_text(&format!("[serial] 写入失败: {err}"), ChunkStyle::Error);
                        }
                    }
                }
                SessionCommand::Resize { cols, rows } => {
                    if cols > 0 && rows > 0 {
                        vt.resize(TermGrid::new(cols, rows)).await;
                        screen_dirty = true;
                    }
                }
                SessionCommand::ResetTerminal => {
                    let snap = vt.reset_and_snapshot(snapshot_max_rows).await;
                    // The detection window describes the byte stream, not the
                    // screen; a manual reset starts a fresh judgement too.
                    ctx.reset_garble();
                    screen_dirty = false;
                    ctx.emit_screen(snap);
                    last_snapshot = Some(Instant::now());
                    snapshot_tick.reset();
                }
                SessionCommand::ReadTerminalHistory { skip, reply } => {
                    if !reply.is_closed() {
                        vt.read_history(skip, reply).await;
                    }
                }
                SessionCommand::Mark(label) => {
                    // Record a segment marker in the logs and terminal stream without writing to the UART.
                    ctx.emit_mark(&label);
                }
                SessionCommand::SetEnding(new_ending) => {
                    // Apply line ending changes to line writes. The keyboard supplies its own Enter byte.
                    ending = new_ending;
                    ctx.emit_text(
                        &format!("[serial] 行尾策略 → {}", new_ending.label()),
                        ChunkStyle::Dim,
                    );
                }
                SessionCommand::RefreshScreen => {
                    let now = Instant::now();
                    if let Some(snap) = vt.tick_snapshot(now, true, snapshot_max_rows).await {
                        screen_dirty = false;
                        ctx.emit_screen(snap);
                        last_snapshot = Some(now);
                        snapshot_tick.reset();
                    } else {
                        screen_dirty = true;
                    }
                }
                SessionCommand::SetBaud {
                    baud: new_baud,
                    reply,
                } => {
                    let prev_baud = current_baud;
                    let _ = stream.shutdown().await;
                    drop(stream);
                    ctx.emit_text(&connecting_notice(&port, new_baud), ChunkStyle::Dim);
                    match tokio_serial::SerialStream::open(&tokio_serial::new(&port, new_baud)) {
                        Ok(reopened) => {
                            current_baud = new_baud;
                            active_baud.store(new_baud, std::sync::atomic::Ordering::Release);
                            ctx.reset_garble_for_baud(prev_baud, new_baud);
                            ctx.emit_text(SERIAL_CONNECTED_NOTICE, ChunkStyle::Dim);
                            stream = reopened;
                            let now = Instant::now();
                            if let Some(snap) = vt.tick_snapshot(now, true, snapshot_max_rows).await
                            {
                                screen_dirty = false;
                                ctx.emit_screen(snap);
                                last_snapshot = Some(now);
                                snapshot_tick.reset();
                            }
                            if let Some(tx) = reply {
                                let _ = tx.send(Ok(()));
                            }
                        }
                        Err(err) => {
                            ctx.emit_text(&connect_failed_notice(&port, &err), ChunkStyle::Error);
                            let open_err = duthub_core::DeviceError::Invalid(format!(
                                "failed to open {port} @ {new_baud}: {err}"
                            ));
                            // Restore the previous working handle when the adapter rejects `new_baud`.
                            if let Ok(restored) = tokio_serial::SerialStream::open(
                                &tokio_serial::new(&port, prev_baud),
                            ) {
                                ctx.emit_text(
                                    &format!(
                                        "[serial] reverted {port} back to {prev_baud} baud after reopen failure"
                                    ),
                                    ChunkStyle::Dim,
                                );
                                stream = restored;
                                if let Some(tx) = reply {
                                    let _ = tx.send(Err(open_err));
                                }
                            } else {
                                if let Some(tx) = reply {
                                    let _ = tx.send(Err(open_err));
                                }
                                continue 'reconnect;
                            }
                        }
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
        Duration, Instant, KEY_NOTE_INTERVAL, connect_failed_notice, connecting_notice,
        due_key_note,
    };
    use duthub_core::ipc::{
        SERIAL_CONNECT_FAILED_PREFIX, SERIAL_CONNECTED_NOTICE, SERIAL_CONNECTING_PREFIX,
        SERIAL_OPEN_FAILED_REASON_PREFIX,
    };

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
