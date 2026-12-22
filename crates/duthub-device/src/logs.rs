//! Serial session logging and segment rotation.
//!
//! Persist readable serial text and rotate it at session boundaries or size limits.

use std::fs::OpenOptions;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use duthub_core::{DeviceError, DeviceResult};

const TEXT_ROTATE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ROTATIONS: u32 = 20;
type LogFile = BufWriter<Box<dyn Write + Send>>;

/// Lossless raw-RX capture targeting a brand-new per-cycle boot learning file.
pub(crate) struct BootCycleCapture {
    file: BufWriter<std::fs::File>,
    bytes_written: usize,
    max_bytes: usize,
    target_lines: usize,
    non_empty_lines: usize,
    line_has_non_ws: bool,
    prev_cr: bool,
    done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    rx_activity: Arc<AtomicU64>,
    line_count: Arc<AtomicUsize>,
    rx_notify: Arc<tokio::sync::Notify>,
}

impl BootCycleCapture {
    pub(crate) fn new(
        file: std::fs::File,
        target_lines: usize,
        max_bytes: usize,
        done_tx: tokio::sync::oneshot::Sender<()>,
        rx_activity: Arc<AtomicU64>,
        line_count: Arc<AtomicUsize>,
        rx_notify: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            file: BufWriter::new(file),
            bytes_written: 0,
            max_bytes,
            target_lines,
            non_empty_lines: 0,
            line_has_non_ws: false,
            prev_cr: false,
            done_tx: Some(done_tx),
            rx_activity,
            line_count,
            rx_notify,
        }
    }

    pub(crate) fn append(&mut self, bytes: &[u8]) -> DeviceResult<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let remaining = self.max_bytes.saturating_sub(self.bytes_written);
        let write_len = bytes.len().min(remaining);
        if write_len > 0 {
            let slice = &bytes[..write_len];
            self.file
                .write_all(slice)
                .and_then(|()| self.file.flush())
                .map_err(|e| DeviceError::Invalid(format!("failed to write boot capture: {e}")))?;
            self.bytes_written += write_len;
            for &byte in slice {
                match byte {
                    b'\n' => {
                        if !self.prev_cr && self.line_has_non_ws {
                            self.non_empty_lines += 1;
                            self.line_has_non_ws = false;
                        }
                        self.prev_cr = false;
                    }
                    b'\r' => {
                        if self.line_has_non_ws {
                            self.non_empty_lines += 1;
                            self.line_has_non_ws = false;
                        }
                        self.prev_cr = true;
                    }
                    other => {
                        self.prev_cr = false;
                        if !other.is_ascii_whitespace() && other != 0 {
                            self.line_has_non_ws = true;
                        }
                    }
                }
            }
            self.line_count
                .store(self.non_empty_lines, Ordering::Release);
            self.rx_activity.fetch_add(1, Ordering::AcqRel);
            self.rx_notify.notify_one();
        }
        if (self.non_empty_lines >= self.target_lines || self.bytes_written >= self.max_bytes)
            && let Some(tx) = self.done_tx.take()
        {
            let _ = tx.send(());
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> DeviceResult<()> {
        self.file
            .flush()
            .map_err(|e| DeviceError::Invalid(format!("failed to flush boot capture: {e}")))
    }
}

pub struct SessionLogWriter {
    dir: PathBuf,
    session_id: String,
    text: Option<LogFile>,
    text_bytes: u64,
    has_wire_data: bool,
    text_rotation: u32,
    text_rotate_bytes: u64,
    saving: Option<Arc<AtomicBool>>,
    portable: Option<PortableArchive>,
    boot_reference: Option<crate::boot_reference::BootReference>,
    boot_capture: Option<BootCycleCapture>,
    split_logs: bool,
    /// Logging defaults to on. Disabling it leaves event delivery active.
    enabled: bool,
}

impl std::fmt::Debug for SessionLogWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLogWriter")
            .field("dir", &self.dir)
            .field("session_id", &self.session_id)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

struct PortableArchive {
    root: PathBuf,
    dut_id: String,
    name: String,
    quota: Arc<duthub_core::dut_quota::DutQuota>,
}

impl PortableArchive {
    fn continuous(&self) -> std::io::Result<LogFile> {
        let (_, owner) =
            duthub_core::dut_artifacts::open_dut_for_write(&self.root, &self.dut_id, &self.name)?;
        let text = self.quota.append_log(
            &self.dut_id,
            &owner,
            duthub_core::log_archive::CONTINUOUS_SERIAL_LOG,
        )?;
        Ok(BufWriter::new(Box::new(text)))
    }

    fn next_segment(&self) -> std::io::Result<LogFile> {
        use duthub_core::dut_artifacts::{
            OpenOptions, log_sequence, open_dut_for_write, open_logs_for_write,
        };

        let (name, owner) = open_dut_for_write(&self.root, &self.dut_id, &self.name)?;
        let logs = open_logs_for_write(&owner)?;
        let mut index = logs
            .open_with(
                ".log-sequence",
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true),
            )?
            .into_std();
        index.lock()?;
        let mut last = [0; 8];
        let mut sequence = match index.read_exact(&mut last) {
            Ok(()) => u64::from_le_bytes(last),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => logs
                .entries()?
                .flatten()
                .filter_map(|entry| entry.file_name().to_str().and_then(log_sequence))
                .max()
                .unwrap_or(0),
            Err(error) => return Err(error),
        };
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        loop {
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("log sequence exhausted"))?;
            let stem = format!(
                "{}/{name}-{sequence:03}_{stamp}",
                duthub_core::dut_artifacts::SERIAL_LOGS_DIR
            );
            let text_path = format!("{stem}.txt");
            let text = match self.quota.create(&self.dut_id, &owner, &text_path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            index.seek(SeekFrom::Start(0))?;
            index.write_all(&sequence.to_le_bytes())?;
            return Ok(BufWriter::new(Box::new(text)));
        }
    }
}

impl SessionLogWriter {
    pub fn new(dir: &Path, session_id: &str) -> DeviceResult<Self> {
        Self::with_limits(dir, session_id, TEXT_ROTATE_BYTES)
    }

    /// Override the rotation size for testing.
    pub fn with_limits(dir: &Path, session_id: &str, text_rotate_bytes: u64) -> DeviceResult<Self> {
        std::fs::create_dir_all(dir)
            .map_err(|e| DeviceError::Invalid(format!("failed to create log directory: {e}")))?;
        let mut writer = Self {
            dir: dir.to_path_buf(),
            session_id: session_id.to_string(),
            text: None,
            text_bytes: 0,
            has_wire_data: false,
            text_rotation: 0,
            text_rotate_bytes,
            saving: None,
            portable: None,
            boot_reference: None,
            boot_capture: None,
            split_logs: true,
            enabled: true,
        };
        writer.text = Some(writer.open_at(0)?);
        Ok(writer)
    }

    pub fn archive(root: &Path, dut_id: &str, name: &str, saving: Arc<AtomicBool>) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let prefix = duthub_core::log_archive::archive_prefix(dut_id);
        let process = std::process::id();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self {
            dir: root.join(duthub_core::log_archive::dut_folder(name)),
            session_id: format!("{prefix}{started:020}-{process:010}-{sequence:010}"),
            text: None,
            text_bytes: 0,
            has_wire_data: false,
            text_rotation: 0,
            text_rotate_bytes: u64::MAX,
            saving: Some(saving),
            portable: None,
            boot_reference: None,
            boot_capture: None,
            split_logs: true,
            enabled: true,
        }
    }

    pub fn portable_archive(
        root: &Path,
        dut_id: &str,
        name: &str,
        saving: Arc<AtomicBool>,
        quota: Arc<duthub_core::dut_quota::DutQuota>,
    ) -> Self {
        let mut writer = Self::archive(root, dut_id, name, saving);
        writer.portable = Some(PortableArchive {
            root: root.to_path_buf(),
            dut_id: dut_id.to_owned(),
            name: name.to_owned(),
            quota,
        });
        writer
    }

    /// Stop file writes while leaving event delivery active.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn set_log_mode(
        &mut self,
        enabled: bool,
        split: bool,
        reference: Option<crate::boot_reference::BootReference>,
    ) -> DeviceResult<()> {
        let effective_split = enabled && split;
        if self.enabled == enabled
            && self.split_logs == effective_split
            && match (&self.boot_reference, &reference) {
                (None, None) => true,
                (Some(current), Some(next)) => current.same_anchor(next),
                _ => false,
            }
        {
            return Ok(());
        }
        self.flush_rx_prefix()?;
        if !enabled {
            self.finish()?;
            self.text_bytes = 0;
            self.has_wire_data = false;
            self.enabled = false;
            self.split_logs = false;
            self.boot_reference = None;
            return Ok(());
        }
        if (self.enabled != enabled || self.split_logs != effective_split)
            && self.portable.is_some()
        {
            self.finish()?;
            self.text_bytes = 0;
            self.has_wire_data = false;
        }
        self.enabled = true;
        self.split_logs = effective_split;
        self.boot_reference = if effective_split { reference } else { None };
        Ok(())
    }

    pub(crate) fn begin_boot_capture(&mut self, capture: BootCycleCapture) -> DeviceResult<()> {
        self.flush_rx_prefix()?;
        if self.split_logs {
            self.split()?;
            if let Some(reference) = &mut self.boot_reference {
                reference.expect_new_line();
            }
        }
        self.boot_capture = Some(capture);
        Ok(())
    }

    pub(crate) fn end_boot_capture(&mut self) -> DeviceResult<()> {
        if let Some(mut capture) = self.boot_capture.take() {
            capture.finish()?;
        }
        Ok(())
    }

    pub(crate) fn append_rx(&mut self, bytes: Vec<u8>, text: &str) -> DeviceResult<()> {
        if let Some(capture) = &mut self.boot_capture {
            capture.append(&bytes)?;
        }
        if !self.enabled {
            return Ok(());
        }
        let Some(reference) = self.boot_reference.as_mut() else {
            return self.append_line(!bytes.is_empty(), text);
        };
        let (data, boundaries) = reference.partition(bytes);
        let mut start = 0;
        let mut split_error = None;
        for boundary in boundaries {
            self.write_rx_bytes(&data[start..boundary])?;
            if self.has_wire_data
                && let Err(error) = self.split()
            {
                split_error.get_or_insert(error);
            }
            start = boundary;
        }
        self.write_rx_bytes(&data[start..])?;
        split_error.map_or(Ok(()), Err)
    }

    pub(crate) fn flush_rx_prefix(&mut self) -> DeviceResult<()> {
        if let Some(reference) = &mut self.boot_reference {
            let pending = reference.take_pending();
            self.write_rx_bytes(&pending)?;
        }
        Ok(())
    }

    pub(crate) fn power_mark(&mut self, line: &str) -> DeviceResult<()> {
        self.flush_rx_prefix()?;
        if let Some(reference) = &mut self.boot_reference {
            // Some firmware starts printing immediately after a shell prompt
            // that never ended its line.
            reference.expect_new_line();
            self.append_text(line)
        } else {
            self.mark(line)
        }
    }

    fn write_rx_bytes(&mut self, bytes: &[u8]) -> DeviceResult<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.append_line(true, &String::from_utf8_lossy(bytes))
    }

    fn ensure_writing(&mut self) -> DeviceResult<bool> {
        if !self.enabled {
            return Ok(false);
        }
        if let Some(saving) = &self.saving
            && !saving.load(Ordering::Acquire)
        {
            if self.text.is_some() {
                self.finish()?;
                self.text_rotation += 1;
                self.text_bytes = 0;
                self.has_wire_data = false;
            }
            return Ok(false);
        }
        if self.text.is_none() {
            let text = if let Some(portable) = &self.portable {
                (if self.split_logs {
                    portable.next_segment()
                } else {
                    portable.continuous()
                })
                .map_err(|error| DeviceError::Invalid(error.to_string()))?
            } else {
                std::fs::create_dir_all(&self.dir).map_err(|e| {
                    DeviceError::Invalid(format!("failed to create log directory: {e}"))
                })?;
                self.open_at_mode(self.text_rotation, false)?
            };
            self.text = Some(text);
        }
        Ok(true)
    }

    fn open_at(&self, rotation: u32) -> DeviceResult<LogFile> {
        let truncate = self.saving.is_none() && rotation == 0;
        self.open_at_mode(rotation, truncate)
    }

    fn open_at_mode(&self, rotation: u32, truncate: bool) -> DeviceResult<LogFile> {
        let name = match (self.saving.is_some(), rotation) {
            (true, _) => format!("{}-{rotation:010}.log", self.session_id),
            (false, 0) => format!("{}.log", self.session_id),
            (false, _) => format!("{}.log.{rotation}", self.session_id),
        };
        let path = self.dir.join(name);
        let mut options = OpenOptions::new();
        options.create(true);
        if truncate {
            options.write(true).truncate(true);
        } else {
            options.append(true);
        }
        let file = options.open(&path).map_err(|e| {
            DeviceError::Invalid(format!("failed to open log {}: {e}", path.display()))
        })?;
        Ok(BufWriter::new(Box::new(file)))
    }

    /// Start a new text segment.
    pub fn split(&mut self) -> DeviceResult<()> {
        if !self.split_logs {
            return Ok(());
        }
        if self.saving.is_some() {
            if self.text.is_some() {
                self.finish()?;
                self.text_rotation += 1;
                self.text_bytes = 0;
                self.has_wire_data = false;
            }
            return Ok(());
        }
        self.rotate()
    }

    fn rotate(&mut self) -> DeviceResult<()> {
        if self.text_rotation >= MAX_ROTATIONS {
            return Err(DeviceError::Invalid(
                "Session log segment limit reached".into(),
            ));
        }
        let next = self.text_rotation + 1;
        self.text = Some(self.open_at(next)?);
        self.text_rotation = next;
        self.text_bytes = 0;
        self.has_wire_data = false;
        Ok(())
    }

    /// Append the display line and track wire activity for boot segmentation.
    pub(crate) fn append_line(&mut self, wire_activity: bool, text_line: &str) -> DeviceResult<()> {
        self.ensure_segment_space(text_line.len() + 1)?;
        if self.ensure_writing()? {
            self.has_wire_data |= wire_activity;
            self.write_text(text_line)?;
        }
        Ok(())
    }

    pub fn append_text(&mut self, text_line: &str) -> DeviceResult<()> {
        self.ensure_segment_space(text_line.len() + 1)?;
        if !self.ensure_writing()? {
            return Ok(());
        }
        self.write_text(text_line)
    }

    fn ensure_segment_space(&mut self, pending: usize) -> DeviceResult<()> {
        if self.split_logs
            && self.boot_reference.is_none()
            && let Some(portable) = &self.portable
        {
            let limit = (portable.quota.limit() / 8).min(16 * 1024 * 1024);
            let used = self.text_bytes;
            if used > 0 && used + pending as u64 > limit {
                self.split()?;
            }
        }
        Ok(())
    }

    pub fn note(&mut self, line: &str) -> DeviceResult<()> {
        if self.saving.is_some() {
            self.append_text(line)
        } else {
            self.append_line(!line.is_empty(), line)
        }
    }

    fn write_text(&mut self, text_line: &str) -> DeviceResult<()> {
        let text = self
            .text
            .as_mut()
            .expect("ensure_writing initialized text log writer");
        text.write_all(text_line.as_bytes())
            .and_then(|()| text.write_all(b"\n"))
            .and_then(|()| text.flush())
            .map_err(|e| DeviceError::Invalid(format!("failed to write text log: {e}")))?;
        self.text_bytes += text_line.len() as u64 + 1;
        if self.split_logs && self.text_bytes >= self.text_rotate_bytes {
            self.rotate()?;
        }
        Ok(())
    }

    pub fn mark(&mut self, line: &str) -> DeviceResult<()> {
        if !self.split_logs || self.boot_reference.is_some() {
            return self.append_text(line);
        }
        if self.saving.is_some() {
            self.split()?;
            self.append_text(line)
        } else {
            self.append_line(!line.is_empty(), line)?;
            self.split()
        }
    }

    /// Track keyboard activity for boot segmentation without persisting keystrokes.
    pub(crate) fn observe_keystrokes(&mut self, active: bool) -> DeviceResult<()> {
        if self.ensure_writing()? {
            self.has_wire_data |= active;
        }
        Ok(())
    }

    /// Flush and close the text stream.
    pub fn finish(&mut self) -> DeviceResult<()> {
        self.end_boot_capture()?;
        if let Some(mut text) = self.text.take() {
            text.flush()
                .map_err(|e| DeviceError::Invalid(e.to_string()))?;
        }
        Ok(())
    }
}

/// List text log segments for a session.
#[must_use]
pub fn list_segments(dir: &Path, session_id: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    let prefix = format!("{session_id}.");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        let family = suffix.split('.').next().unwrap_or_default();
        if family == "log" {
            found.push(entry.path());
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Create temporary test files inside the workspace target directory.
    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target/test-tmp/logs")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn portable_log_numbers_continue_across_splits_and_reopen() {
        let root = test_dir("portable-log-sequence");
        std::fs::create_dir_all(&root).unwrap();
        let enabled = Arc::new(AtomicBool::new(true));
        let quota = duthub_core::dut_quota::DutQuota::new(1024 * 1024);
        for value in 1..=3 {
            let mut log = SessionLogWriter::portable_archive(
                &root,
                "a",
                "RK3576",
                enabled.clone(),
                quota.clone(),
            );
            log.append_text(&format!("part {value}")).unwrap();
            log.split().unwrap();
        }
        let work = root.join(".duthub").join("data");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&work, &root);
        let logs = duthub_core::log_archive::list(&roots, "a", 0, 20);
        assert_eq!(logs.len(), 3);
        for (segment, number) in logs.iter().zip([3, 2, 1]) {
            assert!(segment.id.starts_with(&format!(
                "dut/RK3576/{}/RK3576-{number:03}_",
                duthub_core::dut_artifacts::SERIAL_LOGS_DIR
            )));
            assert!(
                Path::new(&segment.id)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dut_archive_is_live_split_and_discoverable_after_reopen() {
        let root = test_dir("dut-archive");
        let dir = root.join("logs");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&root, &root);
        let enabled = Arc::new(AtomicBool::new(true));
        let mut log = SessionLogWriter::archive(&dir, "board-a", "开发板 A", enabled.clone());
        log.append_line(true, "before").unwrap();
        let first = duthub_core::log_archive::list(&roots, "board-a", 0, 10);
        assert_eq!(first.len(), 1);
        assert!(first[0].id.starts_with("开发板 A/"));
        assert_eq!(
            duthub_core::log_archive::read(&roots, "board-a", &first[0].id, 0)
                .unwrap()
                .text,
            "before\n"
        );
        for (label, raw) in [
            ("Power OFF", "shutdown"),
            ("Power ON", "boot"),
            ("Agent", "ready"),
        ] {
            log.mark(&format!("[mark] {label}")).unwrap();
            log.append_line(true, raw).unwrap();
            let segments = duthub_core::log_archive::list(&roots, "board-a", 0, 10);
            let current = &segments[0].id;
            let page = duthub_core::log_archive::read(&roots, "board-a", current, 0).unwrap();
            assert_eq!(page.text, format!("[mark] {label}\n{raw}\n"));
            assert!(!dir.join(current).with_extension("bin").exists());
        }
        assert_eq!(
            duthub_core::log_archive::list(&roots, "board-a", 0, 10).len(),
            4
        );

        enabled.store(false, Ordering::Release);
        log.append_line(true, "offline").unwrap();
        log.mark("disabled").unwrap();
        assert_eq!(
            duthub_core::log_archive::list(&roots, "board-a", 0, 10).len(),
            4
        );
        enabled.store(true, Ordering::Release);
        log.append_line(true, "resumed").unwrap();
        drop(log);
        let mut renamed = SessionLogWriter::archive(&dir, "board-a", "新名称", enabled.clone());
        renamed.append_line(true, "reopened").unwrap();
        let mut other = SessionLogWriter::archive(&dir, "board-b", "新名称", enabled);
        other.append_line(true, "other").unwrap();
        let segments = duthub_core::log_archive::list(&roots, "board-a", 0, 10);
        assert_eq!(segments.len(), 6);
        assert!(segments[0].id.starts_with("新名称/"));
        assert!(duthub_core::log_archive::read(&roots, "board-b", &segments[0].id, 0).is_err());
        assert!(duthub_core::log_archive::read(&roots, "board-a", "../settings.json", 0).is_err());
    }

    #[test]
    fn writes_only_text() {
        let dir = test_dir("pairs");
        let mut writer = SessionLogWriter::new(&dir, "sess-a").unwrap();
        writer.append_line(true, "root@rk3576:~# uname").unwrap();
        writer.append_line(true, "Linux rk3576 6.1.118").unwrap();
        writer.finish().unwrap();
        let text = std::fs::read_to_string(dir.join("sess-a.log")).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn explicit_split_keeps_previous_text_segment() {
        let dir = test_dir("split");
        let mut writer = SessionLogWriter::new(&dir, "sess-split").unwrap();
        writer.append_line(true, "[mark] before reboot").unwrap();
        writer.split().unwrap();
        writer.append_line(true, "boot received").unwrap();
        writer.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-split.log")).unwrap(),
            "[mark] before reboot\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-split.log.1")).unwrap(),
            "boot received\n"
        );
    }

    #[test]
    fn rotates_when_threshold_reached() {
        let dir = test_dir("rotate");
        // Use a 64-byte threshold to exercise segment rotation.
        let mut writer = SessionLogWriter::with_limits(&dir, "sess-b", 64).unwrap();
        let line = "x".repeat(30);
        for i in 0..5 {
            writer.append_line(true, &format!("[{i}]{line}")).unwrap();
        }
        writer.finish().unwrap();
        // Five approximately 31-byte records force at least two rotations.
        let segments = list_segments(&dir, "sess-b");
        assert!(
            segments.len() >= 3,
            "expected base segment plus rotated segments, got {segments:?}"
        );
        // Reading oldest to newest must reproduce the original sequence.
        let seg0 = std::fs::read_to_string(dir.join("sess-b.log.1")).unwrap();
        assert!(seg0.lines().count() >= 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rotated_segments_are_listed() {
        let dir = test_dir("list");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sess-c.log"), "1\n").unwrap();
        std::fs::write(dir.join("sess-c.log.1"), "0\n").unwrap();
        std::fs::write(dir.join("sess-c.bin"), "raw").unwrap();
        std::fs::write(dir.join("other.log"), "no").unwrap();
        let segments = list_segments(&dir, "sess-c");
        assert_eq!(segments.len(), 2);
        assert!(segments[0].ends_with("sess-c.log"));
        assert!(segments[1].ends_with("sess-c.log.1"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Collect a stream in chronological order, with the base segment first.
    /// Both explicit splits and size rotation allocate the next number.
    fn chronological_segments(dir: &Path, session_id: &str) -> Vec<PathBuf> {
        let extension = "log";
        let mut found = Vec::new();
        let first = dir.join(format!("{session_id}.{extension}"));
        if first.exists() {
            found.push(first);
        }
        for index in 1..=MAX_ROTATIONS {
            let path = dir.join(format!("{session_id}.{extension}.{index}"));
            if !path.exists() {
                break;
            }
            found.push(path);
        }
        found
    }

    /// An acknowledged append, note, or marker must already be readable from disk.
    /// Each operation writes and flushes before it returns.
    /// The buffered writer therefore cannot defer records until session shutdown.
    /// Read the file after each operation without manually flushing it.
    /// Also check an uninterrupted run of 200 writes using a generous deadline.
    /// This detects batching or a stuck writer without imposing tight timing.
    #[test]
    fn log_writes_are_visible_on_disk_immediately() {
        let dir = test_dir("live-flush");
        let mut writer = SessionLogWriter::new(&dir, "sess-live").unwrap();
        // Read the matching text immediately after append returns.
        writer.append_line(true, "rx-1").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-live.log")).unwrap(),
            "rx-1\n"
        );
        writer.note("[note] hello").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-live.log")).unwrap(),
            "rx-1\n[note] hello\n"
        );
        // Read the marker without an additional flush.
        // A separate test covers the segment switch itself.
        writer.mark("[mark] seg-a").unwrap();
        assert!(
            std::fs::read_to_string(dir.join("sess-live.log"))
                .unwrap()
                .ends_with("[mark] seg-a\n")
        );
        // Complete 200 writes and inspect the file while the writer remains open.
        let started = std::time::Instant::now();
        for i in 0..200u32 {
            let line = format!("line-{i}");
            writer.append_line(true, &line).unwrap();
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "per-record flush must not batch or stall: {:?}",
            started.elapsed()
        );
        let tail = std::fs::read_to_string(dir.join("sess-live.log.1")).unwrap();
        for i in 0..200u32 {
            assert!(tail.contains(&format!("line-{i}\n")), "missing line-{i}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Different sessions can share a directory without mixing their log segments.
    /// Match the complete session ID followed by a dot.
    /// Exclude other sessions that only share part of the prefix.
    #[test]
    fn sessions_in_shared_dir_stay_separate_and_list_filters_prefix() {
        let dir = test_dir("shared-dir");
        let mut alice = SessionLogWriter::new(&dir, "sess-alice").unwrap();
        let mut bob = SessionLogWriter::new(&dir, "sess-bob").unwrap();
        alice.append_line(true, "alice-1").unwrap();
        bob.append_line(true, "bob-1").unwrap();
        alice.append_line(true, "alice-2").unwrap();
        alice.finish().unwrap();
        bob.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-alice.log")).unwrap(),
            "alice-1\nalice-2\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-bob.log")).unwrap(),
            "bob-1\n"
        );
        // Exclude all files for sessions with other IDs.
        std::fs::write(dir.join("sess-bob.log.1"), "no\n").unwrap();
        std::fs::write(dir.join("sess-alicia.log"), "no\n").unwrap();
        std::fs::write(dir.join("other.log"), "no\n").unwrap();
        let segments = list_segments(&dir, "sess-alice");
        assert_eq!(
            segments.len(),
            1,
            "must list only this session prefix: {segments:?}"
        );
        assert!(segments.iter().all(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("sess-alice.")
        }));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Reading rotated text segments in order reproduces the full stream.
    #[test]
    fn rotated_segments_preserve_text_continuity() {
        let dir = test_dir("rotate-continuity");
        let mut writer = SessionLogWriter::with_limits(&dir, "sess-cont", 96).unwrap();
        let mut expected_text = String::new();
        for i in 0..12u32 {
            let line = format!("[{i:02}] line payload {i:02}");
            writer.append_line(true, &line).unwrap();
            expected_text.push_str(&line);
            expected_text.push('\n');
        }
        writer.finish().unwrap();
        let text_segments = chronological_segments(&dir, "sess-cont");
        assert!(
            text_segments.len() > 1,
            "text stream should rotate: {text_segments:?}"
        );
        let mut text_all = String::new();
        for path in &text_segments {
            text_all.push_str(&std::fs::read_to_string(path).unwrap());
        }
        assert_eq!(
            text_all, expected_text,
            "concatenated text stream must be continuous"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Portable archives use the DUT directory and increasing segment numbers.
    /// Create a new segment when the current segment exceeds one eighth of the quota.
    /// Reading all segments must reproduce every line in its original order.
    /// A separate test covers numbering across reopens.
    #[test]
    fn portable_archive_splits_on_size_threshold_and_keeps_order() {
        let root = test_dir("portable-size");
        // The writable archive root must already exist.
        std::fs::create_dir_all(&root).unwrap();
        let saving = Arc::new(AtomicBool::new(true));
        // A 64 KB quota yields an 8 KB segment threshold.
        let quota = duthub_core::dut_quota::DutQuota::new(64 * 1024);
        let mut log = SessionLogWriter::portable_archive(&root, "sz", "SIZE-DUT", saving, quota);
        let mut lines = Vec::new();
        for i in 0..30u32 {
            let line = format!("seg-line-{i:02} {}", "x".repeat(560));
            log.note(&line).unwrap();
            lines.push(line);
        }
        let work = root.join(".duthub").join("data");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&work, &root);
        let segments = duthub_core::log_archive::list(&roots, "sz", 0, 20);
        let ids: Vec<&str> = segments.iter().map(|s| s.id.as_str()).collect();
        assert!(segments.len() >= 2, "should trigger auto-split: {ids:?}");
        // Reverse the newest-first listing before comparing the full chronological stream.
        let mut all_text = String::new();
        for segment in segments.iter().rev() {
            all_text.push_str(
                &duthub_core::log_archive::read(&roots, "sz", &segment.id, 0)
                    .unwrap()
                    .text,
            );
        }
        let mut expected = String::new();
        for line in &lines {
            expected.push_str(line);
            expected.push('\n');
        }
        assert_eq!(
            all_text, expected,
            "line order must remain continuous across segments"
        );
        drop(log);
        std::fs::remove_dir_all(root).ok();
    }

    /// Logging changes take effect immediately in ordinary mode.
    /// While disabled, existing file bytes must stay unchanged.
    /// Re-enabling appends to the same files without allocating a segment.
    /// The session actor separately tests that event delivery remains active.
    /// The session constructor sets the initial logging flag.
    /// These checks exercise only the writer.
    #[test]
    fn session_toggle_stops_file_writes_and_resumes_same_file() {
        let dir = test_dir("toggle");
        let mut writer = SessionLogWriter::new(&dir, "sess-toggle").unwrap();
        assert!(writer.enabled(), "new session defaults to enabled");
        writer.append_line(true, "before-off").unwrap();
        writer.observe_keystrokes(true).unwrap();
        let text_before = std::fs::read_to_string(dir.join("sess-toggle.log")).unwrap();

        writer.set_enabled(false);
        assert!(!writer.enabled());
        // All writes while disabled must leave the text file byte for byte unchanged.
        writer.append_line(true, "while-off").unwrap();
        writer.observe_keystrokes(true).unwrap();
        writer.note("[note] while-off").unwrap();
        writer.append_text("[text] while-off").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-toggle.log")).unwrap(),
            text_before
        );

        // Re-enable and confirm that writing continues in the original files.
        writer.set_enabled(true);
        writer.append_line(true, "after-on").unwrap();
        writer.observe_keystrokes(true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-toggle.log")).unwrap(),
            "before-off\nafter-on\n"
        );
        assert_eq!(
            chronological_segments(&dir, "sess-toggle").len(),
            1,
            "toggling in ordinary mode must not open a new segment"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Disabling portable logging finishes the current segment.
    /// Re-enabling opens a newly numbered segment and preserves earlier files.
    /// Discard writes queued while saving was disabled.
    /// The session actor separately tests draining queued writes at shutdown.
    #[test]
    fn archive_saving_toggle_finishes_segment_and_resumes_new_segment() {
        let root = test_dir("portable-saving");
        // Create the archive root before opening a portable segment.
        std::fs::create_dir_all(&root).unwrap();
        let saving = Arc::new(AtomicBool::new(true));
        let quota = duthub_core::dut_quota::DutQuota::new(1024 * 1024);
        let mut log =
            SessionLogWriter::portable_archive(&root, "sv", "SAVING-DUT", saving.clone(), quota);
        log.note("seg-a-1").unwrap();
        log.note("seg-a-2").unwrap();
        let work = root.join(".duthub").join("data");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&work, &root);
        let first = duthub_core::log_archive::list(&roots, "sv", 0, 10);
        assert_eq!(first.len(), 1);
        let first_id = first[0].id.clone();

        // Disable saving and retain the completed segment.
        saving.store(false, Ordering::Release);
        log.note("while-off").unwrap();
        log.mark("while-off").unwrap();
        assert_eq!(duthub_core::log_archive::list(&roots, "sv", 0, 10).len(), 1);
        assert_eq!(
            duthub_core::log_archive::read(&roots, "sv", &first_id, 0)
                .unwrap()
                .text,
            "seg-a-1\nseg-a-2\n"
        );

        // Re-enable to open segment 002 and preserve the old file.
        saving.store(true, Ordering::Release);
        log.note("seg-b-1").unwrap();
        let segments = duthub_core::log_archive::list(&roots, "sv", 0, 10);
        let ids: Vec<&str> = segments.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            segments.len(),
            2,
            "re-enabling should open a new segment: {ids:?}"
        );
        assert_ne!(segments[0].id, first_id);
        assert!(
            segments[0].id.contains("-002_"),
            "reopening must increment sequence number: {}",
            segments[0].id
        );
        assert_eq!(
            duthub_core::log_archive::read(&roots, "sv", &segments[0].id, 0)
                .unwrap()
                .text,
            "seg-b-1\n"
        );
        assert_eq!(
            duthub_core::log_archive::read(&roots, "sv", &first_id, 0)
                .unwrap()
                .text,
            "seg-a-1\nseg-a-2\n"
        );
        drop(log);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn continuous_mode_appends_across_sessions_and_keeps_numbered_history_readable() {
        use duthub_core::log_archive;

        let root = test_dir("continuous-serial");
        std::fs::create_dir_all(&root).unwrap();
        let quota = duthub_core::dut_quota::DutQuota::new(1024 * 1024);
        let writer = || {
            SessionLogWriter::portable_archive(
                &root,
                "continuous",
                "CONTINUOUS-DUT",
                Arc::new(AtomicBool::new(true)),
                quota.clone(),
            )
        };
        let mut first = writer();
        first.set_log_mode(true, false, None).unwrap();
        first
            .append_rx(b"first session\n".to_vec(), "first session")
            .unwrap();
        first.power_mark("[mark] Power ON").unwrap();
        first.mark("[mark] Agent").unwrap();
        first
            .append_rx(b"after markers\n".to_vec(), "after markers")
            .unwrap();
        first.finish().unwrap();

        let mut second = writer();
        second.set_log_mode(true, false, None).unwrap();
        second
            .append_rx(b"reopened\n".to_vec(), "reopened")
            .unwrap();
        second.set_log_mode(true, true, None).unwrap();
        second
            .append_rx(b"split mode\n".to_vec(), "split mode")
            .unwrap();
        second.set_log_mode(true, false, None).unwrap();
        second
            .append_rx(b"back to continuous\n".to_vec(), "back to continuous")
            .unwrap();
        second.finish().unwrap();
        let work = root.join(".duthub").join("data");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&work, &root);
        let segments = log_archive::list(&roots, "continuous", 0, 10);
        assert_eq!(segments.len(), 2);
        let continuous = segments
            .iter()
            .find(|segment| segment.id.ends_with("/serial.txt"))
            .unwrap();
        let text = log_archive::read(&roots, "continuous", &continuous.id, 0)
            .unwrap()
            .text;
        assert_eq!(
            text,
            "first session\n[mark] Power ON\n[mark] Agent\nafter markers\nreopened\nback to continuous\n"
        );
        let dir = root
            .join("CONTINUOUS-DUT")
            .join(duthub_core::dut_artifacts::SERIAL_LOGS_DIR);
        for ext in ["bin", "rec"] {
            assert!(!dir.join(format!("serial.{ext}")).exists());
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn boot_reference_splits_serial_files_at_the_observed_prefix() {
        let root = test_dir("boot-reference");
        std::fs::create_dir_all(&root).unwrap();
        let mut log = SessionLogWriter::portable_archive(
            &root,
            "boot-dut",
            "BOOT-DUT",
            Arc::new(AtomicBool::new(true)),
            duthub_core::dut_quota::DutQuota::new(1024 * 1024),
        );
        log.set_log_mode(
            true,
            true,
            crate::boot_reference::BootReference::from_capture(b"DDR Version 1\nU-Boot SPL\n"),
        )
        .unwrap();
        log.append_rx(b"DDR Version 1\nRunning\n".to_vec(), "")
            .unwrap();
        log.power_mark("[mark] Power off").unwrap();
        log.power_mark("[mark] Power on").unwrap();
        log.append_rx(b"Shutting down\nDDR Ver".to_vec(), "")
            .unwrap();
        log.append_rx(b"sion 2\nU-Boot SPL\n".to_vec(), "").unwrap();
        log.flush_rx_prefix().unwrap();
        log.finish().unwrap();

        let work = root.join(".duthub").join("data");
        let roots = duthub_core::log_archive::ArchiveRoots::new(&work, &root);
        let segments = duthub_core::log_archive::list(&roots, "boot-dut", 0, 10);
        assert_eq!(segments.len(), 2);
        for (segment, expected) in segments
            .iter()
            .rev()
            .zip(["DDR Version 1\nRunning", "DDR Version 2\nU-Boot SPL"])
        {
            let path = root.join(segment.id.strip_prefix("dut/").unwrap());
            assert!(!path.with_extension("bin").exists());
            assert!(!path.with_extension("rec").exists());
            assert!(std::fs::read_to_string(path).unwrap().starts_with(expected));
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// A marker is immediately visible at the end of the current segment.
    /// Later output goes to newly numbered text files.
    /// Pre-power markers must complete before control dispatch.
    /// The session actor's synchronous marker command drains earlier writes first.
    /// Those dispatch and queue checks live outside the writer tests.
    /// A separate test covers explicit splitting without a marker.
    #[test]
    fn mark_splits_text_and_preserves_previous_segment() {
        let dir = test_dir("mark-split");
        let mut writer = SessionLogWriter::new(&dir, "sess-mark").unwrap();
        writer.append_line(true, "boot ok").unwrap();
        writer.mark("[mark] power cycle").unwrap();
        writer.append_line(true, "post").unwrap();
        writer.finish().unwrap();
        // The old segment contains device output and the locally generated marker.
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-mark.log")).unwrap(),
            "boot ok\n[mark] power cycle\n"
        );
        // The new segment starts with output after the marker.
        assert_eq!(
            std::fs::read_to_string(dir.join("sess-mark.log.1")).unwrap(),
            "post\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Return a synchronous error when no further segments can be allocated.
    /// The writer thread returns that error to the control boundary.
    /// The boundary blocks dispatch and publishes an error annotation.
    /// This test checks the writer's synchronous failure.
    #[test]
    fn split_reports_error_after_rotation_cap() {
        let dir = test_dir("split-cap");
        let mut writer = SessionLogWriter::new(&dir, "sess-cap").unwrap();
        for _ in 0..MAX_ROTATIONS {
            writer.split().unwrap();
        }
        let error = writer.split().unwrap_err();
        assert!(
            error.to_string().contains("segment limit"),
            "expected segment cap error: {error}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn boot_capture_writes_verbatim_bytes_counts_mixed_line_endings_and_signals_at_target() {
        let dir = test_dir("boot-capture");
        std::fs::create_dir_all(&dir).unwrap();
        let mut writer = SessionLogWriter::new(&dir, "sess-cap-boot").unwrap();
        let cycle_path = dir.join("cycle-1.log");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cycle_path)
            .unwrap();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
        let rx_activity = Arc::new(AtomicU64::new(0));
        let line_count = Arc::new(AtomicUsize::new(0));
        let rx_notify = Arc::new(tokio::sync::Notify::new());

        writer
            .begin_boot_capture(BootCycleCapture::new(
                file,
                3,
                4096,
                done_tx,
                Arc::clone(&rx_activity),
                Arc::clone(&line_count),
                Arc::clone(&rx_notify),
            ))
            .unwrap();
        // Split a single line across chunks and mix CRLF, CR-only, blank lines, and LF.
        writer.append_rx(b"DDR Ver".to_vec(), "DDR Ver").unwrap();
        assert_eq!(line_count.load(Ordering::Acquire), 0);
        assert!(done_rx.try_recv().is_err());

        writer
            .append_rx(b"sion 1.0\r\n\r\nU-Boot SPL\r".to_vec(), "")
            .unwrap();
        assert_eq!(line_count.load(Ordering::Acquire), 2);
        assert!(done_rx.try_recv().is_err());

        writer
            .append_rx(b"   \nStarting kernel ...\n".to_vec(), "")
            .unwrap();
        assert_eq!(line_count.load(Ordering::Acquire), 3);
        assert!(done_rx.try_recv().is_ok());

        writer.end_boot_capture().unwrap();
        assert_eq!(
            std::fs::read(&cycle_path).unwrap(),
            b"DDR Version 1.0\r\n\r\nU-Boot SPL\r   \nStarting kernel ...\n"
        );
        assert_eq!(rx_activity.load(Ordering::Acquire), 3);
        // Deleting right after end_boot_capture confirms the file handle is closed.
        std::fs::remove_file(&cycle_path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
