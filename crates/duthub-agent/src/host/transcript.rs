//! Bounded asynchronous JSONL transcript writer for Agent sessions.
//!
//! The ACP worker loop must never block on disk I/O while draining events, so
//! every entry is queued to a dedicated writer thread over a bounded channel.
//! If disk I/O stalls and the queue fills, new disk entries are dropped rather
//! than growing memory unboundedly, and the drop count is tracked via
//! [`TranscriptWriter::dropped_count`].
//!
//! The 8 MiB file cap and write-failure notes are produced by the writer thread
//! itself and pushed back into the shared [`SessionView`] (once each).

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use duthub_core::util::lock_unpoisoned;

use super::session::{FILE_TRANSCRIPT_LIMIT, SessionView, TranscriptEntry, TranscriptKind};

/// Bounded capacity for pending transcript entries queued for disk persistence.
pub const TRANSCRIPT_QUEUE_CAPACITY: usize = 1024;

/// How long `finish`/`Drop` waits for the writer thread to drain its queue.
const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

enum WriterMessage {
    Entry(TranscriptEntry),
    Finish,
}

/// Handle to the background transcript writer.
pub struct TranscriptWriter {
    tx: Option<SyncSender<WriterMessage>>,
    join: Option<JoinHandle<()>>,
    view: Arc<SessionView>,
    dead_noted: Mutex<bool>,
    drop_noted: Mutex<bool>,
    dropped: AtomicU64,
}

impl std::fmt::Debug for TranscriptWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptWriter")
            .field("open", &self.tx.is_some())
            .field("dropped", &self.dropped_count())
            .finish_non_exhaustive()
    }
}

impl TranscriptWriter {
    /// Open (append) the transcript and start the writer thread with default capacity.
    ///
    /// I/O failures never block the session: they are reported once through the
    /// shared view while the in-memory transcript keeps working.
    #[must_use]
    pub fn open(path: &Path, view: Arc<SessionView>) -> Self {
        Self::open_with_capacity(path, view, TRANSCRIPT_QUEUE_CAPACITY)
    }

    /// Open the transcript writer with an explicit bounded queue capacity.
    #[must_use]
    pub fn open_with_capacity(path: &Path, view: Arc<SessionView>, capacity: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let writer_view = view.clone();
        let writer_path = path.to_path_buf();
        let join = std::thread::Builder::new()
            .name("duthub-transcript".into())
            .spawn(move || write_loop(&writer_path, &writer_view, rx))
            .ok();
        Self {
            tx: Some(tx),
            join,
            view,
            dead_noted: Mutex::new(false),
            drop_noted: Mutex::new(false),
            dropped: AtomicU64::new(0),
        }
    }

    /// Queue one entry without blocking the caller thread.
    pub fn push(&self, entry: TranscriptEntry) {
        let Some(tx) = self.tx.as_ref() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.note_writer_gone();
            return;
        };
        match tx.try_send(WriterMessage::Entry(entry)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.note_queue_full();
            }
            Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.note_writer_gone();
            }
        }
    }

    /// Number of entries dropped due to queue saturation or writer exit.
    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Flush the queue and join the writer thread (bounded).
    pub fn finish(mut self) {
        self.close();
    }

    fn note_writer_gone(&self) {
        let mut noted = lock_unpoisoned(&self.dead_noted);
        if *noted {
            return;
        }
        *noted = true;
        self.view.push_entry(TranscriptEntry::system(
            "transcript writer thread stopped; keeping subsequent entries in memory only",
        ));
    }

    fn note_queue_full(&self) {
        let mut noted = lock_unpoisoned(&self.drop_noted);
        if *noted {
            return;
        }
        *noted = true;
        self.view.push_entry(TranscriptEntry::system(
            "transcript disk queue full; dropping overflow disk writes while keeping in-memory log",
        ));
    }

    fn close(&mut self) {
        if let Some(tx) = self.tx.take() {
            // Try non-blocking finish first; if full, dropping `tx` still closes
            // the channel so the writer thread drains buffered entries and exits.
            let _ = tx.try_send(WriterMessage::Finish);
        }
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + WRITER_JOIN_TIMEOUT;
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if join.is_finished() {
            let _ = join.join();
        }
    }
}

impl Drop for TranscriptWriter {
    fn drop(&mut self) {
        // Covers early-return error paths in the worker loop.
        self.close();
    }
}

fn write_loop(path: &Path, view: &SessionView, rx: Receiver<WriterMessage>) {
    let mut state = WriterFile::open(path);
    for message in rx {
        match message {
            WriterMessage::Entry(entry) => state.append(&entry, view),
            WriterMessage::Finish => break,
        }
    }
    state.flush();
}

struct WriterFile {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    capped: bool,
    cap_noted: bool,
    failure_noted: bool,
    open_error: Option<String>,
}

impl WriterFile {
    fn open(path: &Path) -> Self {
        let (file, open_error) = match OpenOptions::new().create(true).append(true).open(path) {
            Ok(file) => (Some(file), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let written = file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map_or(0, |metadata| metadata.len());
        Self {
            path: path.to_path_buf(),
            file,
            written,
            capped: written >= FILE_TRANSCRIPT_LIMIT,
            cap_noted: written >= FILE_TRANSCRIPT_LIMIT,
            failure_noted: false,
            open_error,
        }
    }

    fn append(&mut self, entry: &TranscriptEntry, view: &SessionView) {
        if self.capped {
            return;
        }
        let Some(file) = self.file.as_mut() else {
            let reason = self
                .open_error
                .clone()
                .unwrap_or_else(|| "transcript file is not open".into());
            self.note_failure(view, &reason);
            return;
        };
        let line = serde_json::json!({
            "kind": entry.kind.as_str(),
            "text": entry.text,
            "atUnixMs": entry.at_unix_ms,
        })
        .to_string();
        let bytes = line.as_bytes();
        if self.written + bytes.len() as u64 + 1 > FILE_TRANSCRIPT_LIMIT {
            self.capped = true;
            if !self.cap_noted {
                self.cap_noted = true;
                view.push_entry(TranscriptEntry::new(
                    TranscriptKind::System,
                    "transcript file reached 8 MiB limit; stopping further disk writes",
                ));
            }
            return;
        }
        let result = file
            .write_all(bytes)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush());
        match result {
            Ok(()) => self.written += bytes.len() as u64 + 1,
            Err(error) => {
                self.file = None;
                self.note_failure(view, &error.to_string());
            }
        }
    }

    fn note_failure(&mut self, view: &SessionView, reason: &str) {
        if self.failure_noted {
            return;
        }
        self.failure_noted = true;
        view.push_entry(TranscriptEntry::new(
            TranscriptKind::System,
            format!(
                "transcript file write failed; keeping subsequent entries in memory only: {reason} ({})",
                self.path.display()
            ),
        ));
    }

    fn flush(&mut self) {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "duthub-transcript-writer-{tag}-{}.jsonl",
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn writes_jsonl_entries_without_blocking_the_caller() {
        let path = temp_file("jsonl");
        let view = Arc::new(SessionView::new());
        let writer = TranscriptWriter::open(&path, view.clone());
        writer.push(TranscriptEntry::new(TranscriptKind::User, "hello"));
        writer.push(TranscriptEntry::new(TranscriptKind::Agent, "world"));
        writer.finish();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "user");
        assert_eq!(lines[0]["text"], "hello");
        assert_eq!(lines[1]["kind"], "agent");
        assert_eq!(lines[1]["text"], "world");
        // The writer only mirrors to disk; the caller owns memory ordering.
        assert_eq!(view.transcript_snapshot().len(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cap_note_is_written_back_once_by_the_writer_thread() {
        let path = temp_file("cap");
        let view = Arc::new(SessionView::new());
        let writer = TranscriptWriter::open(&path, view.clone());
        let payload = "x".repeat(64 * 1024);
        for _ in 0..130 {
            writer.push(TranscriptEntry::new(TranscriptKind::Agent, &payload));
        }
        writer.finish();
        let metadata = std::fs::metadata(&path).unwrap();
        assert!(metadata.len() <= FILE_TRANSCRIPT_LIMIT);
        let notes = view
            .transcript_snapshot()
            .iter()
            .filter(|entry| entry.text.contains("8 MiB"))
            .count();
        assert_eq!(
            notes, 1,
            "the 8 MiB cap note must be written back by the writer thread once"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn open_failure_is_noted_once_on_first_entry() {
        let path = temp_file("open-fail")
            .join("missing")
            .join("transcript.jsonl");
        let view = Arc::new(SessionView::new());
        let writer = TranscriptWriter::open(&path, view.clone());
        writer.push(TranscriptEntry::new(TranscriptKind::User, "one"));
        writer.push(TranscriptEntry::new(TranscriptKind::User, "two"));
        writer.finish();
        let notes = view
            .transcript_snapshot()
            .iter()
            .filter(|entry| entry.text.contains("transcript file write failed"))
            .count();
        assert_eq!(notes, 1);
    }

    #[test]
    fn bounded_channel_tracks_drops_when_saturated() {
        let view = Arc::new(SessionView::new());
        let (tx, _rx) = mpsc::sync_channel::<WriterMessage>(2);
        let writer = TranscriptWriter {
            tx: Some(tx),
            join: None,
            view: view.clone(),
            dead_noted: Mutex::new(false),
            drop_noted: Mutex::new(false),
            dropped: AtomicU64::new(0),
        };
        for idx in 0..5 {
            writer.push(TranscriptEntry::new(
                TranscriptKind::Agent,
                format!("msg-{idx}"),
            ));
        }
        assert_eq!(writer.dropped_count(), 3);
        let drop_notes = view
            .transcript_snapshot()
            .iter()
            .filter(|entry| entry.text.contains("queue full"))
            .count();
        assert_eq!(drop_notes, 1);
    }
}
