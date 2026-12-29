//! Headless PTY host for USB debug shells (`adb shell` / `hdc shell`).
//!
//! Owns the PTY master, child process, and `libghostty-vt` emulator grid
//! inside `duthubd` so thin clients (GPUI / TUI) only receive [`ScreenSnapshot`]
//! updates and forward keystrokes.

use std::fmt;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use duthub_core::ipc::ScreenSnapshot;
use duthub_core::model::AdbConfig;
use duthub_core::util::lock_unpoisoned;
use duthub_core::{DeviceError, DeviceResult};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::term::{SCROLLBACK_HISTORY, TermGrid, TerminalEmulator};

/// Command arguments derived from a saved [`AdbConfig`] for spawning a USB shell.
#[must_use]
pub fn shell_command_args(binding: &AdbConfig) -> Option<(String, Vec<String>)> {
    if binding.mode == "disabled" {
        return None;
    }
    let target = binding.serial.trim();
    if target.is_empty() && !binding.auto_detect() {
        return None;
    }
    if binding.tool == "hdc" {
        let mut args = Vec::new();
        if !target.is_empty() {
            args.push("-t".to_owned());
            args.push(target.to_owned());
        }
        args.push("shell".to_owned());
        Some(("hdc".to_owned(), args))
    } else {
        let mut args = Vec::new();
        if !target.is_empty() {
            args.push("-s".to_owned());
            args.push(target.to_owned());
        }
        args.push("shell".to_owned());
        Some(("adb".to_owned(), args))
    }
}

/// Live headless PTY shell session managed by `DaemonCore`.
pub struct UsbShellSession {
    pty: Box<dyn MasterPty + Send>,
    child: Option<Box<dyn Child + Send + Sync>>,
    stopped: Arc<AtomicBool>,
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    dirty_screen: Arc<Mutex<Option<ScreenSnapshot>>>,
    current_screen: Arc<Mutex<Option<ScreenSnapshot>>>,
    grid: PtySize,
    resize: Arc<Mutex<PtySize>>,
}

impl fmt::Debug for UsbShellSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsbShellSession")
            .field("rows", &self.grid.rows)
            .field("cols", &self.grid.cols)
            .field("stopped", &self.stopped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl UsbShellSession {
    /// Spawn a new PTY session running `program` with `args`.
    pub fn spawn(program: &str, args: &[String], rows: u16, cols: u16) -> DeviceResult<Self> {
        let size = PtySize {
            rows: rows.max(4),
            cols: cols.max(20),
            pixel_width: 0,
            pixel_height: 0,
        };
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(size)
            .map_err(|err| DeviceError::Invalid(format!("openpty failed: {err}")))?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| DeviceError::Invalid(format!("spawn {program} failed: {err}")))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| DeviceError::Invalid(format!("clone PTY reader failed: {err}")))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|err| DeviceError::Invalid(format!("take PTY writer failed: {err}")))?;

        let stopped = Arc::new(AtomicBool::new(false));
        let dirty_screen = Arc::new(Mutex::new(None));
        let current_screen = Arc::new(Mutex::new(None));
        let resize = Arc::new(Mutex::new(size));

        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
        let write_stop = Arc::clone(&stopped);
        let _ = std::thread::Builder::new()
            .name("duthub-usb-shell-tx".to_owned())
            .spawn(move || {
                while let Ok(bytes) = rx.recv() {
                    if write_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                    let _ = writer.flush();
                }
            });

        let read_stop = Arc::clone(&stopped);
        let dirty_out = Arc::clone(&dirty_screen);
        let current_out = Arc::clone(&current_screen);
        let read_resize = Arc::clone(&resize);
        let reply_tx = tx.clone();
        let initial_rows = usize::from(size.rows);
        let initial_cols = usize::from(size.cols);
        let _ = std::thread::Builder::new()
            .name("duthub-usb-shell-rx".to_owned())
            .spawn(move || {
                let mut term = TerminalEmulator::with_grid(
                    TermGrid::new(initial_cols, initial_rows),
                    SCROLLBACK_HISTORY,
                );
                let mut applied = size;
                let mut reply_budget = crate::term::VtReplyBudget::new();
                let mut buf = [0u8; 4096];
                while !read_stop.load(Ordering::Relaxed) {
                    let desired = *lock_unpoisoned(&read_resize);
                    if desired.rows != applied.rows || desired.cols != applied.cols {
                        term.resize(TermGrid::new(
                            usize::from(desired.cols),
                            usize::from(desired.rows),
                        ));
                        applied = desired;
                        let snap = term.snapshot();
                        publish_screen_snapshot(&dirty_out, &current_out, snap);
                    }
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            term.feed(&buf[..n]);
                            for reply in term.take_pty_writes() {
                                if !reply_budget.allow(Instant::now()) {
                                    continue;
                                }
                                match reply_tx.try_send(reply) {
                                    Ok(()) => {}
                                    Err(mpsc::TrySendError::Full(_)) => {
                                        tracing::debug!(
                                            "USB shell PTY write queue full; dropped VT100 query reply"
                                        );
                                    }
                                    Err(mpsc::TrySendError::Disconnected(_)) => {
                                        read_stop.store(true, Ordering::Relaxed);
                                        return;
                                    }
                                }
                            }
                            term.flush_expired_sync(Instant::now());
                            if !term.is_sync_active() {
                                let snap = term.snapshot();
                                publish_screen_snapshot(&dirty_out, &current_out, snap);
                            }
                        }
                    }
                }
                read_stop.store(true, Ordering::Relaxed);
            });

        Ok(Self {
            pty: pair.master,
            child: Some(child),
            stopped,
            tx: Some(tx),
            dirty_screen,
            current_screen,
            grid: size,
            resize,
        })
    }

    /// Enqueue raw bytes to the PTY child stdin.
    pub fn write(&self, bytes: Vec<u8>) -> DeviceResult<()> {
        let Some(tx) = &self.tx else {
            return Err(DeviceError::Invalid("USB shell session is closed".into()));
        };
        tx.try_send(bytes)
            .map_err(|err| DeviceError::Invalid(format!("USB shell write queue error: {err}")))
    }

    /// Resize the PTY and emulator grid.
    pub fn resize(&mut self, rows: u16, cols: u16) -> DeviceResult<()> {
        let next = PtySize {
            rows: rows.max(4),
            cols: cols.max(20),
            pixel_width: 0,
            pixel_height: 0,
        };
        if next.rows == self.grid.rows && next.cols == self.grid.cols {
            return Ok(());
        }
        self.pty
            .resize(next)
            .map_err(|err| DeviceError::Invalid(format!("PTY resize failed: {err}")))?;
        self.grid = next;
        *lock_unpoisoned(&self.resize) = next;
        Ok(())
    }

    /// Take the latest pending screen delta if updated since the last event broadcast.
    #[must_use]
    pub fn take_screen(&self) -> Option<ScreenSnapshot> {
        lock_unpoisoned(&self.dirty_screen).take()
    }

    /// Return a non-destructive copy of the most recent screen snapshot for RPC queries.
    #[must_use]
    pub fn current_screen(&self) -> Option<ScreenSnapshot> {
        lock_unpoisoned(&self.current_screen).clone()
    }

    /// Whether the underlying PTY reader has exited.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Terminate the child process and mark the session stopped.
    pub fn close(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for UsbShellSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn publish_screen_snapshot(
    dirty: &Mutex<Option<ScreenSnapshot>>,
    current: &Mutex<Option<ScreenSnapshot>>,
    snapshot: ScreenSnapshot,
) {
    *lock_unpoisoned(current) = Some(snapshot.clone());
    *lock_unpoisoned(dirty) = Some(snapshot);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_screen_does_not_steal_dirty_screen_from_take_screen() {
        let dirty = Mutex::new(None);
        let current = Mutex::new(None);
        let snap = ScreenSnapshot::default();
        publish_screen_snapshot(&dirty, &current, snap);

        assert!(lock_unpoisoned(&current).clone().is_some());
        assert!(lock_unpoisoned(&dirty).take().is_some());
        assert!(lock_unpoisoned(&current).clone().is_some());
        assert!(lock_unpoisoned(&dirty).take().is_none());
    }

    #[test]
    fn shell_command_args_builds_adb_and_hdc_invocations() {
        let disabled = AdbConfig::default();
        assert_eq!(shell_command_args(&disabled), None);

        let adb = AdbConfig {
            mode: "manual".into(),
            host: "local".into(),
            serial: "0402101560".into(),
            tool: "adb".into(),
        };
        assert_eq!(
            shell_command_args(&adb),
            Some((
                "adb".into(),
                vec!["-s".into(), "0402101560".into(), "shell".into()]
            ))
        );

        let hdc = AdbConfig {
            mode: "manual".into(),
            host: "local".into(),
            serial: "HDC-01".into(),
            tool: "hdc".into(),
        };
        assert_eq!(
            shell_command_args(&hdc),
            Some((
                "hdc".into(),
                vec!["-t".into(), "HDC-01".into(), "shell".into()]
            ))
        );
    }
}
