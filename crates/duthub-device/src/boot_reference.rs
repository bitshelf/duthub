use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use duthub_core::ipc::{ChunkStyle, EventEnvelope, UiEvent};
use fancy_regex::Regex;
use tokio::sync::{Notify, broadcast, oneshot};

const MAX_REFERENCE_BYTES: u64 = 256 * 1024;
const MAX_ANCHOR_BYTES: usize = 256;
const LEARN_CYCLES: usize = 3;
// Compare the first 150 non-empty boot lines to include deterministic SPL/BL31/U-Boot output.
const COMPARE_LINES: usize = 150;
const COMPARE_BYTES: usize = 64 * 1024;
const REFERENCE_LINES: usize = 150;
const ANCHOR_SEARCH_LINES: usize = 10;
const MIN_LEARNED_LINES: usize = 5;
const HOLD_SETTLE_DELAY: Duration = Duration::from_secs(2);
const QUIET_WINDOW: Duration = Duration::from_millis(1_200);
const QUIET_WAIT_CAP: Duration = Duration::from_secs(8);
const SHORT_BOOT_QUIET_WINDOW: Duration = Duration::from_secs(5);
const CAPTURE_WINDOW: Duration = Duration::from_secs(45);

/// Owner-scoped brand-new temporary file backing one boot learning cycle.
///
/// Implementations remove the file on `Drop` after the writer has closed it.
pub trait BootCycleFile {
    /// Read up to `max_bytes` from the closed cycle file.
    fn read_bytes(&self, max_bytes: u64) -> io::Result<Vec<u8>>;
}

struct TempDirCycleFile {
    path: std::path::PathBuf,
}

impl BootCycleFile for TempDirCycleFile {
    fn read_bytes(&self, max_bytes: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(&self.path)?
            .take(max_bytes)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

impl Drop for TempDirCycleFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn create_temp_cycle_file(cycle: usize) -> io::Result<(TempDirCycleFile, File)> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "duthub-boot-learn-{cycle}-{}-{stamp}-{seq}.log",
        std::process::id()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((TempDirCycleFile { path }, file))
}

#[derive(Clone, Copy)]
struct LearnTimings {
    hold_settle: Duration,
    quiet_window: Duration,
    quiet_wait_cap: Duration,
    capture_window: Duration,
    short_boot_quiet: Duration,
}

impl Default for LearnTimings {
    fn default() -> Self {
        Self {
            hold_settle: HOLD_SETTLE_DELAY,
            quiet_window: QUIET_WINDOW,
            quiet_wait_cap: QUIET_WAIT_CAP,
            capture_window: CAPTURE_WINDOW,
            short_boot_quiet: SHORT_BOOT_QUIET_WINDOW,
        }
    }
}

struct BootCaptureGuard<'a> {
    device: &'a crate::DeviceService,
    dut_id: &'a str,
    active: bool,
}

impl<'a> BootCaptureGuard<'a> {
    fn begin(
        device: &'a crate::DeviceService,
        dut_id: &'a str,
        capture: crate::logs::BootCycleCapture,
        garble_abort: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self, String> {
        device.install_boot_garble_abort(dut_id, garble_abort);
        if let Err(err) = device.begin_boot_capture(dut_id, capture) {
            device.clear_boot_garble_abort(dut_id);
            return Err(err.to_string());
        }
        Ok(Self {
            device,
            dut_id,
            active: true,
        })
    }

    fn finish(mut self) -> Result<(), String> {
        self.active = false;
        self.device.clear_boot_garble_abort(self.dut_id);
        self.device
            .end_boot_capture(self.dut_id)
            .map_err(|err| err.to_string())
    }
}

impl Drop for BootCaptureGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.device.clear_boot_garble_abort(self.dut_id);
            let _ = self.device.end_boot_capture(self.dut_id);
        }
    }
}

static ANSI_CSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").expect("static ANSI regex literal is valid")
});

static ANSI_OSC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\][^\x07\x1b\u{9c}\r\n]*(?:\x07|\x1b\\|\u{9c})?")
        .expect("static ANSI OSC regex literal is valid")
});

fn strip_boot_ansi(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return std::borrow::Cow::Borrowed(input);
    }
    let without_osc = ANSI_OSC.replace_all(input, "");
    let without_csi = ANSI_CSI.replace_all(&without_osc, "");
    std::borrow::Cow::Owned(without_csi.into_owned())
}

static ROCKCHIP_DDR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(DDR [[:xdigit:]]{8,})\b[^\r\n]*\bfwver:")
        .expect("static Rockchip DDR banner regex is valid")
});

/// Learn from GUI-confirmed reboot cycles (Power Supply preferred, or Reset).
///
/// Temporary per-cycle files are created in the OS temp directory and deleted on drop.
/// Prefer [`learn_with_cycle_files`] when an owner-scoped DUT `references/` directory is
/// available.
pub fn learn(
    device: &crate::DeviceService,
    control: &crate::control::ControlService,
    dut_id: &str,
    minimum_percent: u8,
) -> Result<(String, f64), String> {
    learn_with_cycle_files(
        device,
        control,
        dut_id,
        minimum_percent,
        create_temp_cycle_file,
    )
}

/// Learn from three press-hold -> silence -> brand-new file -> release reboot cycles.
///
/// All relay actions go through [`crate::control::ControlService`] so ownership, approval,
/// lease, and audit rules apply.
pub fn learn_with_cycle_files<F, C>(
    device: &crate::DeviceService,
    control: &crate::control::ControlService,
    dut_id: &str,
    minimum_percent: u8,
    create_cycle_file: F,
) -> Result<(String, f64), String>
where
    F: FnMut(usize) -> io::Result<(C, File)>,
    C: BootCycleFile,
{
    learn_with_timings(
        device,
        control,
        dut_id,
        minimum_percent,
        LearnTimings::default(),
        true,
        create_cycle_file,
    )
}

fn learn_with_timings<F, C>(
    device: &crate::DeviceService,
    control: &crate::control::ControlService,
    dut_id: &str,
    minimum_percent: u8,
    timings: LearnTimings,
    require_real_session: bool,
    mut create_cycle_file: F,
) -> Result<(String, f64), String>
where
    F: FnMut(usize) -> io::Result<(C, File)>,
    C: BootCycleFile,
{
    if !(1..=100).contains(&minimum_percent) {
        return Err("Minimum similarity must be an integer between 1 and 100".into());
    }
    if !control.reboot_configured(dut_id) {
        return Err("Power or reset control is required for boot learning".into());
    }
    if require_real_session && !device.real_session_opened(dut_id) {
        return Err("The serial connection is closed".into());
    }
    let max_bytes = usize::try_from(MAX_REFERENCE_BYTES).unwrap_or(usize::MAX);
    let mut samples = Vec::with_capacity(LEARN_CYCLES);
    for cycle in 1..=LEARN_CYCLES {
        if require_real_session && !device.real_session_opened(dut_id) {
            return Err("The serial connection is closed".into());
        }
        let hold_guard = control
            .acquire_boot_hold(dut_id)
            .map_err(|error| error.to_string())?;
        if !timings.hold_settle.is_zero() {
            std::thread::sleep(timings.hold_settle);
        }
        let mut off_events = device.subscribe();
        let became_quiet = device.runtime.block_on(wait_serial_quiet(
            &mut off_events,
            dut_id,
            timings.quiet_window,
            timings.quiet_wait_cap,
        ));
        if !became_quiet {
            let kind_label = hold_guard.kind().label();
            drop(hold_guard);
            return Err(format!(
                "Cycle {cycle}: serial output did not stop while holding {kind_label} relay"
            ));
        }
        device.flush_session_logs(dut_id);

        // Declare `cycle_file` before `capture_guard` so on any early exit the writer closes
        // its OS handle before `cycle_file` deletes the temporary file.
        let (cycle_file, writer_file) = create_cycle_file(cycle)
            .map_err(|error| format!("Cycle {cycle}: failed to create capture file: {error}"))?;
        let (done_tx, done_rx) = oneshot::channel();
        let rx_activity = Arc::new(AtomicU64::new(0));
        let line_count = Arc::new(AtomicUsize::new(0));
        let rx_notify = Arc::new(Notify::new());
        let capture = crate::logs::BootCycleCapture::new(
            writer_file,
            REFERENCE_LINES,
            max_bytes,
            done_tx,
            Arc::clone(&rx_activity),
            Arc::clone(&line_count),
            Arc::clone(&rx_notify),
        );
        let garble_abort = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let capture_guard =
            BootCaptureGuard::begin(device, dut_id, capture, Arc::clone(&garble_abort))
                .map_err(|error| format!("Cycle {cycle}: failed to start capture: {error}"))?;
        let mut boot_events = device.subscribe();
        hold_guard
            .release()
            .map_err(|error| format!("Cycle {cycle}: failed to release relay: {error}"))?;

        let disconnect_reason = device.runtime.block_on(wait_boot_capture(
            done_rx,
            &rx_activity,
            &rx_notify,
            &line_count,
            &garble_abort,
            &mut boot_events,
            dut_id,
            timings.capture_window,
            timings.short_boot_quiet,
        ));
        capture_guard
            .finish()
            .map_err(|error| format!("Cycle {cycle}: failed to finalize capture file: {error}"))?;

        if garble_abort.load(Ordering::Acquire) {
            let baud = device.active_baud(dut_id).unwrap_or(115_200);
            return Err(format!(
                "Cycle {cycle}: garbled serial output detected at {baud} baud (possible baud mismatch); fix the baud rate before learning boot logs"
            ));
        }

        let raw_bytes = cycle_file
            .read_bytes(MAX_REFERENCE_BYTES)
            .map_err(|error| format!("Cycle {cycle}: failed to read capture file: {error}"))?;
        let normalized_endings = String::from_utf8_lossy(&raw_bytes)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let complete = if normalized_endings.ends_with('\n') {
            normalized_endings.as_str()
        } else {
            match normalized_endings.rsplit_once('\n') {
                Some((lines, _))
                    if lines.lines().filter(|line| !line.trim().is_empty()).count()
                        >= MIN_LEARNED_LINES =>
                {
                    lines
                }
                _ => normalized_endings.as_str(),
            }
        };
        let sample = reference_window(complete);
        let non_empty = sample
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        if non_empty < MIN_LEARNED_LINES {
            if let Some(reason) = disconnect_reason {
                return Err(reason);
            }
            return Err(format!(
                "Cycle {cycle}: not enough serial boot text to calculate similarity"
            ));
        }
        samples.push(sample);
    }
    evaluate(samples, minimum_percent)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates capture completion, activity tracking, and disconnect notices"
)]
async fn wait_boot_capture(
    mut done_rx: oneshot::Receiver<()>,
    rx_activity: &AtomicU64,
    rx_notify: &Notify,
    line_count: &AtomicUsize,
    garble_abort: &std::sync::atomic::AtomicBool,
    events: &mut broadcast::Receiver<EventEnvelope>,
    dut_id: &str,
    window: Duration,
    short_boot_quiet: Duration,
) -> Option<String> {
    let overall_deadline = tokio::time::Instant::now() + window;
    let mut seen_activity = rx_activity.load(Ordering::Acquire);
    let mut quiet_deadline: Option<tokio::time::Instant> = (line_count.load(Ordering::Acquire)
        >= MIN_LEARNED_LINES)
        .then(|| tokio::time::Instant::now() + short_boot_quiet);
    let mut disconnect_reason: Option<String> = None;
    let mut events_open = true;

    loop {
        if garble_abort.load(Ordering::Acquire) {
            break;
        }
        let now = tokio::time::Instant::now();
        let target = quiet_deadline.map_or(overall_deadline, |q| overall_deadline.min(q));
        let remaining = target
            .saturating_duration_since(now)
            .min(Duration::from_millis(100));
        if remaining.is_zero() {
            break;
        }
        let sleep = tokio::time::sleep(remaining);
        tokio::pin!(sleep);
        tokio::select! {
            _ = &mut done_rx => break,
            () = rx_notify.notified() => {
                let current = rx_activity.load(Ordering::Acquire);
                if current != seen_activity {
                    seen_activity = current;
                    if line_count.load(Ordering::Acquire) >= MIN_LEARNED_LINES {
                        quiet_deadline = Some(tokio::time::Instant::now() + short_boot_quiet);
                    }
                }
            }
            recv = events.recv(), if events_open => {
                match recv {
                    Ok(event) if event.dut_id.as_deref() == Some(dut_id) => {
                        if let UiEvent::SerialDisconnected { reason } = event.event {
                            disconnect_reason = Some(reason);
                        }
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        events_open = false;
                    }
                }
            }
            () = &mut sleep => {
                if garble_abort.load(Ordering::Acquire) {
                    break;
                }
                let now = tokio::time::Instant::now();
                let current = rx_activity.load(Ordering::Acquire);
                if current != seen_activity {
                    seen_activity = current;
                    if line_count.load(Ordering::Acquire) >= MIN_LEARNED_LINES {
                        quiet_deadline = Some(now + short_boot_quiet);
                        continue;
                    }
                }
                if now >= target {
                    break;
                }
            }
        }
    }
    disconnect_reason
}

async fn wait_serial_quiet(
    events: &mut broadcast::Receiver<EventEnvelope>,
    dut_id: &str,
    quiet_window: Duration,
    max_wait: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + max_wait;
    let mut quiet_deadline = tokio::time::Instant::now() + quiet_window;
    loop {
        let now = tokio::time::Instant::now();
        if now >= quiet_deadline {
            return true;
        }
        if now >= deadline {
            return false;
        }
        let target = deadline.min(quiet_deadline);
        let step = target.saturating_duration_since(now);
        match tokio::time::timeout(step, events.recv()).await {
            Ok(Ok(event)) => {
                if event.dut_id.as_deref() == Some(dut_id)
                    && matches!(
                        event.event,
                        UiEvent::SerialChunk {
                            style: ChunkStyle::Normal,
                            ..
                        }
                    )
                {
                    quiet_deadline = tokio::time::Instant::now() + quiet_window;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                quiet_deadline = tokio::time::Instant::now() + quiet_window;
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => return false,
            Err(_) => {
                if tokio::time::Instant::now() >= quiet_deadline {
                    return true;
                }
                return false;
            }
        }
    }
}

fn reference_window(text: &str) -> String {
    // Only inspect the first few non-empty lines for an early-boot anchor so a transient
    // power-on glitch or trailing byte from before silence is skipped without discarding
    // custom bootloaders that emit a later anchor line.
    let mut remaining = text;
    let mut boot = text;
    let mut seen_non_empty = 0usize;
    for line in text.split_inclusive('\n') {
        if !line.trim().is_empty() {
            if let Some(start) = early_boot_anchor(line).and_then(|anchor| line.find(anchor)) {
                boot = &remaining[start..];
                break;
            }
            seen_non_empty += 1;
            if seen_non_empty >= ANCHOR_SEARCH_LINES {
                break;
            }
        }
        remaining = &remaining[line.len()..];
    }
    let mut lines = Vec::new();
    let mut non_empty = 0usize;
    for line in boot.trim().lines() {
        lines.push(line);
        if !line.trim().is_empty() {
            non_empty += 1;
            if non_empty >= REFERENCE_LINES {
                break;
            }
        }
    }
    lines.join("\n")
}

fn early_boot_anchor(line: &str) -> Option<&str> {
    const EARLY_BOOT: [&str; 16] = [
        "BootROM",
        "Boot ROM",
        "DDR Version",
        "DDR Init",
        "U-Boot TPL",
        "U-Boot SPL",
        "SPL board init",
        "U-Boot ",
        "NOTICE:  BL31",
        "BL2:",
        "OpenSBI",
        "BROM",
        "ESP-ROM",
        "*** Booting Zephyr",
        "Starting kernel",
        "Linux version",
    ];
    let trimmed = line
        .trim_start_matches(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '\u{feff}');
    EARLY_BOOT
        .into_iter()
        .find(|prefix| trimmed.starts_with(prefix))
        .or_else(|| {
            ROCKCHIP_DDR
                .captures(line)
                .expect("static DDR pattern uses only delegated matching")
                .and_then(|captures| captures.get(1))
                .map(|anchor| anchor.as_str())
        })
}

fn evaluate(samples: Vec<String>, minimum_percent: u8) -> Result<(String, f64), String> {
    if samples.len() < 2 {
        return Err("At least two valid boot samples are required".into());
    }
    let normalized: Vec<_> = samples.iter().map(|sample| normalize(sample)).collect();
    if normalized.iter().any(String::is_empty) {
        return Err("At least one boot sample is empty".into());
    }
    let mut weakest = 1.0_f64;
    for (index, sample) in normalized.iter().enumerate() {
        for other in &normalized[index + 1..] {
            weakest = weakest.min(similarity(sample, other));
        }
    }
    if weakest < f64::from(minimum_percent) / 100.0 {
        return Err(format!(
            "Lowest similarity {:.2}% is below the required {minimum_percent}%",
            weakest * 100.0
        ));
    }
    Ok((
        samples.into_iter().last().expect("validated sample count"),
        weakest,
    ))
}

fn normalize(sample: &str) -> String {
    static VOLATILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\[\s*\d+\.\d+\](?:\[\s*T\d+\])?|\b0x[0-9a-f]+\b|\b[0-9a-f]{8,}\b|\b\d+(?:\.\d+)?\b")
            .expect("static volatile-token regex literal is valid")
    });
    static DDR_TRAINING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(DQ roc:|DQ rds:|DQS roc:|DQS rds:)[\s,\x08]*(?:[pnhl][ \t\r\n]*\d+[\s,\x08]*)+",
        )
        .expect("static DDR training regex is valid")
    });
    let prefix = &sample[..sample.floor_char_boundary(sample.len().min(COMPARE_BYTES))];
    let prefix = strip_boot_ansi(prefix).replace('\0', "");
    let prefix = if prefix.lines().next().is_some_and(|line| {
        ROCKCHIP_DDR
            .is_match(line)
            .expect("static DDR pattern uses only delegated matching")
    }) {
        // The training measurements and their line wraps can vary on every boot.
        DDR_TRAINING.replace_all(&prefix, "${1} #\n")
    } else {
        std::borrow::Cow::Borrowed(prefix.as_str())
    };
    let prefix = prefix
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(COMPARE_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let normalized = VOLATILE.replace_all(&prefix, "#");
    normalized
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn similarity(left: &str, right: &str) -> f64 {
    use std::collections::HashSet;
    let set = |text: &str| {
        let bytes = text.as_bytes();
        bytes
            .windows(3)
            .map(|s| [s[0], s[1], s[2]])
            .collect::<HashSet<_>>()
    };
    let left_grams = set(left);
    let right_grams = set(right);
    let union = left_grams.union(&right_grams).count();
    let jaccard = if union == 0 {
        if left == right { 1.0 } else { 0.0 }
    } else {
        #[expect(
            clippy::cast_precision_loss,
            reason = "trigram counts over bounded 64 KiB prefix fit in f64 mantissa"
        )]
        let ratio = left_grams.intersection(&right_grams).count() as f64 / union as f64;
        ratio
    };
    0.6 * strsim::jaro_winkler(left, right) + 0.4 * jaccard
}

#[derive(Debug, Clone, Copy, Default)]
enum BootAnsiState {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc {
        bytes: usize,
        prev_esc: bool,
        prev_c2: bool,
    },
}

/// A boot prefix extracted from a DUT's known-good serial capture.
pub(crate) struct BootReference {
    anchor: Vec<u8>,
    /// KMP longest-proper-prefix-suffix table for linear-time overlapping matches.
    lps: Vec<usize>,
    matched: usize,
    line_start: bool,
    ansi: BootAnsiState,
}

fn build_lps(pattern: &[u8]) -> Vec<usize> {
    let mut lps = vec![0usize; pattern.len()];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < pattern.len() {
        if pattern[i] == pattern[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len > 0 {
            len = lps[len - 1];
        } else {
            lps[i] = 0;
            i += 1;
        }
    }
    lps
}

impl BootReference {
    pub(crate) fn same_anchor(&self, other: &Self) -> bool {
        self.anchor == other.anchor
    }

    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        if !path.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_REFERENCE_BYTES)
            .read_to_end(&mut bytes)?;
        Self::from_capture(&bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "reference contains no boot text",
            )
        })
    }

    pub(crate) fn from_capture(bytes: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(bytes);
        let mut first: Option<String> = None;
        let mut stage: Option<String> = None;
        for line in text.split(['\r', '\n']) {
            let stripped = strip_boot_ansi(line);
            let line = stripped
                .trim_matches(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '\u{feff}');
            if !line.chars().any(char::is_alphanumeric) {
                continue;
            }
            if first.is_none() {
                first = Some(line.to_owned());
            }
            if let Some(prefix) = early_boot_anchor(line) {
                stage = Some(prefix.to_owned());
                break;
            }
        }
        let anchor = stage.or(first)?;
        let mut end = anchor.len().min(MAX_ANCHOR_BYTES);
        while !anchor.is_char_boundary(end) {
            end -= 1;
        }
        let anchor = anchor.as_bytes()[..end].to_vec();
        let lps = build_lps(&anchor);
        Some(Self {
            anchor,
            lps,
            matched: 0,
            line_start: true,
            ansi: BootAnsiState::Ground,
        })
    }

    /// Return the bytes ready for disk and the offsets at which new cycles begin.
    /// The only delayed bytes are a possible suffix of the boot prefix.
    pub(crate) fn partition(&mut self, incoming: Vec<u8>) -> (Vec<u8>, Vec<usize>) {
        const MAX_BOOT_OSC_BYTES: usize = 8 * 1024;
        let prefix = self.matched;
        let mut data = if prefix == 0 {
            incoming
        } else {
            let mut data = Vec::with_capacity(prefix + incoming.len());
            data.extend_from_slice(&self.anchor[..prefix]);
            data.extend_from_slice(&incoming);
            data
        };
        let mut boundaries = Vec::new();
        for (index, &byte) in data.iter().enumerate().skip(prefix) {
            if self.matched == 0 {
                match self.ansi {
                    BootAnsiState::Osc {
                        bytes,
                        prev_esc,
                        prev_c2,
                    } => {
                        let next_bytes = bytes.saturating_add(1);
                        if byte == 0x07
                            || (prev_esc && byte == b'\\')
                            || (prev_c2 && byte == 0x9c)
                            || matches!(byte, b'\r' | b'\n' | 0x18 | 0x1a)
                            || next_bytes > MAX_BOOT_OSC_BYTES
                        {
                            self.ansi = BootAnsiState::Ground;
                            if matches!(byte, b'\r' | b'\n') {
                                self.line_start = true;
                            }
                        } else {
                            self.ansi = BootAnsiState::Osc {
                                bytes: next_bytes,
                                prev_esc: byte == 0x1b,
                                prev_c2: byte == 0xc2,
                            };
                        }
                        continue;
                    }
                    BootAnsiState::Csi => {
                        if (0x40..=0x7e).contains(&byte) {
                            self.ansi = BootAnsiState::Ground;
                        }
                        continue;
                    }
                    BootAnsiState::Esc => {
                        self.ansi = BootAnsiState::Ground;
                        if byte == b'[' {
                            self.ansi = BootAnsiState::Csi;
                            continue;
                        }
                        if byte == b']' {
                            self.ansi = BootAnsiState::Osc {
                                bytes: 0,
                                prev_esc: false,
                                prev_c2: false,
                            };
                            continue;
                        }
                    }
                    BootAnsiState::Ground => {
                        if byte == 0x1b {
                            self.ansi = BootAnsiState::Esc;
                            continue;
                        }
                    }
                }
            }

            if self.matched > 0 {
                while self.matched > 0 && byte != self.anchor[self.matched] {
                    self.matched = self.lps[self.matched - 1];
                }
                if byte == self.anchor[self.matched] {
                    self.matched += 1;
                    if self.matched == self.anchor.len() {
                        boundaries.push(index + 1 - self.anchor.len());
                        self.matched = 0;
                    }
                }
            } else if self.line_start && byte == self.anchor[0] {
                self.matched = 1;
                if self.matched == self.anchor.len() {
                    boundaries.push(index);
                    self.matched = 0;
                }
            }

            if matches!(byte, b'\n' | b'\r') {
                self.line_start = true;
            } else if byte.is_ascii_graphic() || !byte.is_ascii() {
                self.line_start = false;
            }
        }
        data.truncate(data.len() - self.matched);
        (data, boundaries)
    }

    pub(crate) fn take_pending(&mut self) -> Vec<u8> {
        self.anchor[..std::mem::take(&mut self.matched)].to_vec()
    }

    pub(crate) fn expect_new_line(&mut self) {
        self.line_start = true;
        self.ansi = BootAnsiState::Ground;
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn firmware_prefix_survives_chunking_and_ignores_later_boot_stages() {
        let mut matcher = BootReference::from_capture(
            b"\r\nDDR Version 1.00\r\nU-Boot SPL build\r\nU-Boot 2025.01\nLinux version x\n",
        )
        .unwrap();
        assert_eq!(
            matcher.partition(b"previous\r\nDDR Ver".to_vec()),
            (b"previous\r\n".to_vec(), vec![])
        );
        assert_eq!(
            matcher.partition(b"sion 2.00\r\nU-Boot SPL\nDDR Version new\nD".to_vec()),
            (
                b"DDR Version 2.00\r\nU-Boot SPL\nDDR Version new\n".to_vec(),
                vec![0, 29]
            ),
        );
        assert_eq!(matcher.take_pending(), b"D");
    }

    #[test]
    fn learning_requires_every_pair_to_reach_ninety_five_percent() {
        let first =
            "DDR Version 1.01\nDDR training 0x011111aa\nU-Boot SPL\nBL31: entry\nStarting kernel";
        let second =
            "DDR Version 2.04\nDDR training 0x784343bb\nU-Boot SPL\nBL31: entry\nStarting kernel";
        let (reference, score) = evaluate(vec![first.into(), second.into()], 95).unwrap();
        assert_eq!(reference, second);
        assert_eq!(score, 1.0);
        let changed = vec![
            first.into(),
            second.into(),
            format!("{second}\nOther logged content"),
        ];
        assert!(evaluate(changed.clone(), 95).is_err());
        assert!(evaluate(changed, 50).is_ok());
    }

    #[test]
    fn learning_aligns_rockchip_samples_after_a_previous_boot_tail() {
        let banner = "DDR 2f85f4b2d4 cym 25/02/05-15:01.44,fwver: v1.09";
        let firmware = format!("{banner}\nIn\nDRAM init\nU-Boot\nStarting kernel ...\n");
        let first = reference_window(&firmware);
        let second = reference_window(&format!(
            "SPL: A/B-slot: _a\r\nChecking image ... OK\u{fffd}{firmware}"
        ));
        assert_eq!(first, second);
        let (reference, score) = evaluate(vec![first, second], 95).unwrap();
        assert_eq!(score, 1.0);
        let mut matcher = BootReference::from_capture(reference.as_bytes()).unwrap();
        let (_, boundaries) = matcher.partition(format!("prior output\n{firmware}").into_bytes());
        assert_eq!(boundaries, vec!["prior output\n".len()]);
    }

    #[test]
    fn reference_learned_at_ninety_percent_finds_each_boot_boundary() {
        let first = "DDR Version 1.01\nDDR training 0x011111aa\nU-Boot SPL\nBL31: entry\nBoot mode: normal\nStarting kernel ...\n";
        let second = first.replace("normal", "manual");
        let (reference, score) = evaluate(vec![first.into(), second.clone()], 90).unwrap();
        assert!((0.90..0.95).contains(&score), "Similarity was {score}");

        let mut matcher = BootReference::from_capture(reference.as_bytes()).unwrap();
        let raw = format!("{first}{second}").into_bytes();
        let (partitioned, boundaries) = matcher.partition(raw.clone());
        assert_eq!(boundaries, vec![0, first.len()]);
        assert_eq!(partitioned, raw);
    }

    #[test]
    fn learning_ignores_rockchip_training_values_and_retains_boot_diagnostics() {
        let banner = "DDR 2f85f4b2d4 cym 25/02/05-15:01.44,fwver: v1.09";
        let first = format!(
            "{banner}\nDQ roc:\np0 n7, p2 n0,\nDQ rds:h2 l0\x08, l0\nDQS roc: p1, n0\nDRAM diagnostic"
        );
        let second = format!(
            "{banner}\nDQ roc:\np1 n\n2, p0 n3,\nDQ rds:l0 h1 l0\nDQS roc: p3, n0\nDRAM diagnostic"
        );
        assert!(normalize(&first).ends_with("dram diagnostic"));
        let (reference, score) = evaluate(vec![first, second.clone()], 95).unwrap();
        assert_eq!(reference, second);
        assert_eq!(score, 1.0);
    }

    #[test]
    fn diagnostic_messages_with_the_prefix_mid_line_do_not_rotate() {
        let mut matcher = BootReference::from_capture(b"DDR Version 1\nU-Boot SPL\n").unwrap();
        let (data, boundaries) = matcher.partition(b"echo DDR Version 1\nDDR Version 2\n".to_vec());
        assert_eq!(data, b"echo DDR Version 1\nDDR Version 2\n");
        assert_eq!(boundaries, vec![19]);
    }

    #[test]
    fn reference_window_keeps_first_one_hundred_fifty_non_empty_lines_past_kernel_marker() {
        let mut raw = String::from("trailing noise\nDDR Version 1.0\nU-Boot SPL\n");
        raw.push_str("Starting kernel ...\n");
        for idx in 0..170 {
            writeln!(raw, "[  0.{idx:06}] early kernel line {idx}").unwrap();
        }
        let sample = reference_window(&raw);
        let non_empty: Vec<_> = sample
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(non_empty.len(), REFERENCE_LINES);
        assert_eq!(non_empty[0], "DDR Version 1.0");
        assert!(sample.contains("Starting kernel ..."));
        assert!(non_empty.last().unwrap().contains("early kernel line 146"));
    }

    #[test]
    fn boot_learn_rpc_timeout_exceeds_worst_case_cycle_budget() {
        let worst_case_cycle = HOLD_SETTLE_DELAY + QUIET_WAIT_CAP + CAPTURE_WINDOW;
        let worst_case_total =
            worst_case_cycle * u32::try_from(LEARN_CYCLES).expect("small cycle count");
        let rpc_timeout = Duration::from_secs(duthub_core::model::BOOT_LEARN_RPC_TIMEOUT_SECS);
        assert!(
            rpc_timeout >= worst_case_total + Duration::from_secs(60),
            "RPC timeout {rpc_timeout:?} must leave >= 60s headroom over worst-case cycle total {worst_case_total:?}"
        );
    }

    #[test]
    fn kmp_and_ansi_csi_prefixes_are_matched_reliably_across_chunks() {
        let mut matcher = BootReference::from_capture(b"\x1b[0;32mDDR Version 1.0\r\n").unwrap();
        let (first, b1) = matcher.partition(b"noise\r\n\x1b[1;33mDD".to_vec());
        assert_eq!(first, b"noise\r\n\x1b[1;33m");
        assert_eq!(b1, [] as [usize; 0]);
        let (second, b2) = matcher.partition(b"DR Version 2.0\r\n".to_vec());
        assert_eq!(second, b"DDDR Version 2.0\r\n");
        assert_eq!(b2, vec![1]);

        let mut uboot = BootReference::from_capture(b"\x1b[0mU-Boot 2025.01\r\n").unwrap();
        let (out, bounds) = uboot.partition(b"prev\r\n\x1b[0mU-Boot 2025.04\r\n".to_vec());
        assert_eq!(out, b"prev\r\n\x1b[0mU-Boot 2025.04\r\n");
        assert_eq!(bounds, vec![10]);
    }

    #[test]
    fn rockchip_yr3588_150_line_samples_normalize_dqs_rds_to_high_similarity() {
        let make_sample = |dqs: &str, dq: &str, rx_vref: &str, total: &str| {
            let mut out = String::from(
                "DDR a4be73facc cym 26/11/24-22:01.25,fwver: v1.24\n\
                 ch0 ttot6\n\
                 LPDDR5, 2400MHz\n\
                 Manufacturer ID:0xff\n",
            );
            writeln!(out, "DQS rds:{dqs}").unwrap();
            writeln!(out, "CH0 RX Vref:{rx_vref}%, TX Vref:23.0%,0.0%").unwrap();
            writeln!(out, "DQ rds:{dq}\n").unwrap();
            out.push_str("U-Boot SPL board init\n");
            writeln!(out, "Total: {total} ms").unwrap();
            out.push_str("NOTICE:  BL31: v2.3():fwver: v1.57\n");
            out.push_str("I/TC: OP-TEE version: 3.13.0\n");
            for i in 0..145 {
                writeln!(out, "INFO:    boot stage line {i}").unwrap();
            }
            out
        };
        let s1 = reference_window(&make_sample(
            "h1,l0,  ",
            "l0 h1 h1 h1 l1 h3 l0 , h2 h7",
            "26.6",
            "459.887/830.156",
        ));
        let s2 = reference_window(&make_sample(
            "h2,h3,  ",
            "l0 h2 h1 l2 h4 h5 l0 , h1 h6",
            "25.7",
            "459.833/829.155",
        ));
        let s3 = reference_window(&make_sample(
            "l0,h1,  ",
            "h7 h1 h3 h2 h2 h5 h7 , h5 h4",
            "27.4",
            "459.839/829.748",
        ));
        let (reference, score) = evaluate(vec![s1, s2, s3], 99).unwrap();
        assert!(score >= 0.99, "expected >= 99% similarity, got {score}");
        assert!(reference.starts_with("DDR a4be73facc"));
        let matcher = BootReference::from_capture(reference.as_bytes()).unwrap();
        assert_eq!(matcher.anchor, b"DDR a4be73facc");
    }

    struct MockRelayBackend {
        calls: std::sync::Mutex<Vec<String>>,
        on_release: Option<Box<dyn Fn(usize) + Send + Sync>>,
        release_count: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl duthub_core::ControlBackend for MockRelayBackend {
        async fn power(
            &self,
            target: &duthub_core::ControlTarget,
            on: bool,
        ) -> duthub_core::DeviceResult<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("ch={} on={on}", target.channel));
            if !on {
                let idx = self.release_count.fetch_add(1, Ordering::AcqRel) + 1;
                if let Some(cb) = &self.on_release {
                    cb(idx);
                }
            }
            Ok(())
        }

        async fn reset(
            &self,
            _target: &duthub_core::ControlTarget,
        ) -> duthub_core::DeviceResult<()> {
            Ok(())
        }

        async fn power_key(
            &self,
            _target: &duthub_core::ControlTarget,
            _long_press: bool,
        ) -> duthub_core::DeviceResult<()> {
            Ok(())
        }
    }

    fn test_dut_with_channels(
        id: &str,
        power: Option<u8>,
        reset: Option<u8>,
    ) -> duthub_core::model::DutConfig {
        duthub_core::model::DutConfig {
            id: id.into(),
            name: id.into(),
            domain_id: None,
            serial: duthub_core::model::SerialConfig {
                host: "local".into(),
                port: "DEMO".into(),
                baud: 115_200,
                format: "8N1".into(),
                disable_log_persistence: false,
                reference_log: None,
                reference_similarity: None,
                split_logs: false,
                highlight_agent_commands: true,
                garble_guard: true,
            },
            adb: duthub_core::model::AdbConfig::default(),
            relay: duthub_core::model::RelayConfig::UsbSerial {
                host: "local".into(),
                node: "COM99".into(),
                driver: "CH340".into(),
                channels: duthub_core::model::RelayChannels {
                    power,
                    reset,
                    ..duthub_core::model::RelayChannels::default()
                },
            },
            mcp: duthub_core::model::McpConfig::StreamableHttp { url: String::new() },
            a2a: duthub_core::model::DutA2aConfig::default(),
            flash: duthub_core::model::FlashConfig::default(),
            media: duthub_core::model::DutMediaConfig::default(),
            heartbeat: duthub_core::HeartbeatConfig::default(),
            openocd: duthub_core::model::OpenOcdConfig::default(),
            hid: duthub_core::model::HidConfig::default(),
        }
    }

    fn make_boot_bytes(cycle: usize, total_lines: usize) -> Vec<u8> {
        let mut out = format!(
            "DDR a4be73facc cym 26/11/24-22:01.25,fwver: v1.24\r\n\
             DQS rds:h{cycle},l0,\r\n\
             CH0 RX Vref:26.{cycle}%, TX Vref:23.0%,0.0%\r\n\
             DQ rds:l0 h{cycle} h1 h2\r\n"
        );
        for i in 4..total_lines {
            write!(out, "U-Boot init step {i}\r\n").unwrap();
        }
        out.into_bytes()
    }

    fn open_mock_session(device: &crate::DeviceService, dut_id: &str) {
        let logs = Arc::new(std::sync::Mutex::new(
            crate::logs::SessionLogWriter::new(&device.logs_dir, dut_id).unwrap(),
        ));
        let (log_tx, log_rx) = std::sync::mpsc::channel::<crate::demo::LogMsg>();
        let logs_bg = Arc::clone(&logs);
        std::thread::spawn(move || {
            while let Ok(msg) = log_rx.recv() {
                match msg {
                    crate::demo::LogMsg::Raw { bytes, text } => {
                        let _ = logs_bg.lock().unwrap().append_rx(bytes, &text);
                    }
                    crate::demo::LogMsg::BeginBootCapture { capture, ack } => {
                        let _ = ack.send(logs_bg.lock().unwrap().begin_boot_capture(capture));
                    }
                    crate::demo::LogMsg::EndBootCapture { ack } => {
                        let _ = ack.send(logs_bg.lock().unwrap().end_boot_capture());
                    }
                    crate::demo::LogMsg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                    _ => {}
                }
            }
        });
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(4);
        let idle = device.runtime.spawn(std::future::pending::<()>());
        let abort = idle.abort_handle();
        duthub_core::util::lock_unpoisoned(&device.registry).insert(
            crate::session::SessionHandle {
                logs,
                log_tx: Some(log_tx),
                dut_id: dut_id.to_owned(),
                session_id: format!("sess-{dut_id}"),
                kind: crate::SessionKind::Real,
                host: "local".to_owned(),
                port: "DEMO".to_owned(),
                cmd_tx,
                abort,
                join: Some(idle),
                opened_flag: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                active_baud: Arc::new(std::sync::atomic::AtomicU32::new(115_200)),
                semantic_shell_protocol: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                clear_context_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                reconnect_notify: Arc::new(Notify::new()),
            },
        );
    }

    fn feed_raw_to_session(device: &crate::DeviceService, dut_id: &str, bytes: Vec<u8>) {
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let tx = duthub_core::util::lock_unpoisoned(&device.registry)
            .get(dut_id)
            .and_then(|h| h.log_tx.clone())
            .unwrap();
        tx.send(crate::demo::LogMsg::Raw {
            bytes,
            text: text.clone(),
        })
        .unwrap();
        device.bus.publish(
            &format!("sess-{dut_id}"),
            dut_id,
            crate::bus::chunk(text, ChunkStyle::Normal),
        );
    }

    #[test]
    fn learn_exits_immediately_when_neither_power_nor_reset_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let device = Arc::new(crate::DeviceService::custom(
            64,
            dir.path().to_path_buf(),
            0,
        ));
        let backend = Arc::new(MockRelayBackend {
            calls: std::sync::Mutex::new(Vec::new()),
            on_release: None,
            release_count: std::sync::atomic::AtomicUsize::new(0),
        });
        let control = crate::control::ControlService::new(
            Some(backend.clone()),
            Arc::new(duthub_core::ApprovalManager::new()),
        );
        control.register_dut(test_dut_with_channels("dut-none", None, None));
        let mut created = 0usize;
        let err = learn_with_timings(
            &device,
            &control,
            "dut-none",
            95,
            LearnTimings {
                hold_settle: Duration::ZERO,
                quiet_window: Duration::from_millis(20),
                quiet_wait_cap: Duration::from_millis(80),
                capture_window: Duration::from_millis(200),
                short_boot_quiet: Duration::from_millis(40),
            },
            false,
            |_| {
                created += 1;
                create_temp_cycle_file(created)
            },
        )
        .unwrap_err();
        assert!(err.contains("Power or reset"), "{err}");
        assert_eq!(created, 0);
        assert!(backend.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn learn_runs_three_hold_silence_new_file_release_cycles_and_cleans_temp_files() {
        for (name, power, reset, expected_ch) in [
            ("power-preferred", Some(4), Some(2), 4u8),
            ("reset-fallback", None, Some(2), 2u8),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let device = Arc::new(crate::DeviceService::custom(
                64,
                dir.path().to_path_buf(),
                0,
            ));
            open_mock_session(&device, name);
            let dev_for_cb = Arc::clone(&device);
            let dut_for_cb = name.to_owned();
            let backend = Arc::new(MockRelayBackend {
                calls: std::sync::Mutex::new(Vec::new()),
                on_release: Some(Box::new(move |cycle| {
                    let bytes = make_boot_bytes(cycle, 160);
                    feed_raw_to_session(&dev_for_cb, &dut_for_cb, bytes);
                })),
                release_count: std::sync::atomic::AtomicUsize::new(0),
            });
            let control = crate::control::ControlService::new(
                Some(backend.clone()),
                Arc::new(duthub_core::ApprovalManager::new()),
            );
            control.register_dut(test_dut_with_channels(name, power, reset));

            let tracked_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
            let tracked_for_cb = Arc::clone(&tracked_paths);
            let cycle_dir = dir.path().join("cycles");
            std::fs::create_dir_all(&cycle_dir).unwrap();

            let (reference, score) = learn_with_timings(
                &device,
                &control,
                name,
                95,
                LearnTimings {
                    hold_settle: Duration::ZERO,
                    quiet_window: Duration::from_millis(25),
                    quiet_wait_cap: Duration::from_millis(200),
                    capture_window: Duration::from_secs(2),
                    short_boot_quiet: Duration::from_millis(80),
                },
                true,
                |cycle| {
                    let path = cycle_dir.join(format!("cycle-{cycle}.log"));
                    assert!(!path.exists(), "cycle file must be brand-new");
                    let file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    tracked_for_cb.lock().unwrap().push(path.clone());
                    Ok((TempDirCycleFile { path }, file))
                },
            )
            .unwrap();

            assert!(score >= 0.99, "{name}: score={score}");
            assert!(reference.starts_with("DDR a4be73facc"));
            assert_eq!(
                reference.lines().filter(|l| !l.trim().is_empty()).count(),
                REFERENCE_LINES
            );
            let expected_calls = vec![
                format!("ch={expected_ch} on=true"),
                format!("ch={expected_ch} on=false"),
                format!("ch={expected_ch} on=true"),
                format!("ch={expected_ch} on=false"),
                format!("ch={expected_ch} on=true"),
                format!("ch={expected_ch} on=false"),
            ];
            assert_eq!(*backend.calls.lock().unwrap(), expected_calls);
            let paths = tracked_paths.lock().unwrap();
            assert_eq!(paths.len(), 3);
            for path in paths.iter() {
                assert!(!path.exists(), "temp file must be deleted: {path:?}");
            }
        }
    }

    #[test]
    fn learn_fails_and_releases_relay_when_serial_never_goes_silent() {
        let dir = tempfile::tempdir().unwrap();
        let device = Arc::new(crate::DeviceService::custom(
            64,
            dir.path().to_path_buf(),
            0,
        ));
        open_mock_session(&device, "dut-noisy");
        let backend = Arc::new(MockRelayBackend {
            calls: std::sync::Mutex::new(Vec::new()),
            on_release: None,
            release_count: std::sync::atomic::AtomicUsize::new(0),
        });
        let control = crate::control::ControlService::new(
            Some(backend.clone()),
            Arc::new(duthub_core::ApprovalManager::new()),
        );
        control.register_dut(test_dut_with_channels("dut-noisy", Some(4), None));

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let dev_bg = Arc::clone(&device);
        let noise_thread = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                dev_bg.bus.publish(
                    "sess-dut-noisy",
                    "dut-noisy",
                    crate::bus::chunk("still running\r\n", ChunkStyle::Normal),
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let err = learn_with_timings(
            &device,
            &control,
            "dut-noisy",
            95,
            LearnTimings {
                hold_settle: Duration::ZERO,
                quiet_window: Duration::from_millis(40),
                quiet_wait_cap: Duration::from_millis(120),
                capture_window: Duration::from_millis(200),
                short_boot_quiet: Duration::from_millis(40),
            },
            true,
            create_temp_cycle_file,
        )
        .unwrap_err();
        stop.store(true, Ordering::Release);
        noise_thread.join().unwrap();

        assert!(err.contains("did not stop"), "{err}");
        assert_eq!(
            *backend.calls.lock().unwrap(),
            ["ch=4 on=true", "ch=4 on=false"],
            "relay must be released immediately after silence timeout"
        );
    }

    #[test]
    fn learn_short_boot_exits_after_quiet_window() {
        let dir = tempfile::tempdir().unwrap();
        let device = Arc::new(crate::DeviceService::custom(
            64,
            dir.path().to_path_buf(),
            0,
        ));
        open_mock_session(&device, "dut-short");
        let dev_for_cb = Arc::clone(&device);
        let backend = Arc::new(MockRelayBackend {
            calls: std::sync::Mutex::new(Vec::new()),
            on_release: Some(Box::new(move |cycle| {
                let bytes = make_boot_bytes(cycle, 12);
                feed_raw_to_session(&dev_for_cb, "dut-short", bytes);
            })),
            release_count: std::sync::atomic::AtomicUsize::new(0),
        });
        let control = crate::control::ControlService::new(
            Some(backend),
            Arc::new(duthub_core::ApprovalManager::new()),
        );
        control.register_dut(test_dut_with_channels("dut-short", Some(1), None));

        let started = std::time::Instant::now();
        let (reference, score) = learn_with_timings(
            &device,
            &control,
            "dut-short",
            95,
            LearnTimings {
                hold_settle: Duration::ZERO,
                quiet_window: Duration::from_millis(25),
                quiet_wait_cap: Duration::from_millis(200),
                capture_window: Duration::from_secs(5),
                short_boot_quiet: Duration::from_millis(80),
            },
            true,
            create_temp_cycle_file,
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(score >= 0.99, "score={score}");
        assert_eq!(
            reference.lines().filter(|l| !l.trim().is_empty()).count(),
            12
        );
    }

    #[tokio::test]
    async fn learn_runs_inside_spawn_blocking_without_nested_runtime_panic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let handle = tokio::runtime::Handle::current();
        let device =
            crate::DeviceService::with_runtime(handle.clone(), 64, dir.path().to_path_buf(), 0);
        open_mock_session(&device, "dut-a");
        let dev_bus = device.bus.clone();
        let approval = std::sync::Arc::new(duthub_core::ApprovalManager::new());
        let control = crate::control::ControlService::with_runtime(None, approval, handle);

        let rx_activity = Arc::new(AtomicU64::new(0));
        let line_count = Arc::new(AtomicUsize::new(0));
        let rx_notify = Arc::new(Notify::new());
        let (done_tx, done_rx) = oneshot::channel();
        let _ = done_tx.send(());
        let mut events = device.subscribe();
        dev_bus.publish(
            "session",
            "dut-a",
            crate::bus::chunk(
                "DDR Version 1.0\r\nU-Boot SPL\r\nBL31: ready\r\nStarting kernel ...\r\n",
                ChunkStyle::Normal,
            ),
        );
        let (learn_result, wait_result) = tokio::task::spawn_blocking(move || {
            let learn_res = learn(&device, &control, "dut-a", 95);
            let garble_abort = std::sync::atomic::AtomicBool::new(false);
            let cap_res = device.runtime.block_on(wait_boot_capture(
                done_rx,
                &rx_activity,
                &rx_notify,
                &line_count,
                &garble_abort,
                &mut events,
                "dut-a",
                Duration::from_secs(2),
                Duration::from_millis(20),
            ));
            (learn_res, cap_res)
        })
        .await
        .expect("learn and wait must not panic inside spawn_blocking");
        assert!(learn_result.is_err());
        assert!(wait_result.is_none());
    }

    #[test]
    fn wait_boot_capture_exits_promptly_on_garble_abort() {
        let device = crate::DeviceService::custom(64, std::env::temp_dir(), 0);
        let (_done_tx, done_rx) = oneshot::channel();
        let rx_activity = AtomicU64::new(0);
        let line_count = AtomicUsize::new(0);
        let rx_notify = Notify::new();
        let garble_abort = std::sync::atomic::AtomicBool::new(true);
        let mut events = device.subscribe();

        let started = std::time::Instant::now();
        let reason = device.runtime.block_on(wait_boot_capture(
            done_rx,
            &rx_activity,
            &rx_notify,
            &line_count,
            &garble_abort,
            &mut events,
            "dut-a",
            Duration::from_secs(30),
            Duration::from_secs(5),
        ));
        assert!(reason.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "garble_abort must exit capture immediately"
        );
    }

    #[test]
    fn ut_osc3008_does_not_affect_boot_reference_normalize_or_partition() {
        let clean = concat!(
            "DDR Version 1.0\r\n",
            "U-Boot SPL 2024.01\r\n",
            "BL31: v2.10 ready\r\n",
            "Starting kernel ...\r\n",
        );
        let with_osc = concat!(
            "\x1b]3008;start=s1;type=shell;user=root;hostname=rk3588\x1b\\",
            "DDR Version 1.0\r\n",
            "U-Boot SPL 2024.01\x1b]3008;end=s1\x07\r\n",
            "\x1b]3008;start=s2;type=command;comm=boot\x1b\\",
            "BL31: v2.10 ready\r\n",
            "Starting kernel ...\x1b]3008;end=s2;exit=success\x07\r\n",
        );
        assert_eq!(normalize(clean), normalize(with_osc));

        let mut clean_ref = BootReference::from_capture(clean.as_bytes()).expect("clean anchor");
        let mut osc_ref = BootReference::from_capture(with_osc.as_bytes()).expect("osc anchor");
        assert_eq!(clean_ref.anchor, osc_ref.anchor);

        let (_out_clean, bounds_clean) = clean_ref.partition(clean.as_bytes().to_vec());
        let (_out_osc, bounds_osc) = osc_ref.partition(with_osc.as_bytes().to_vec());
        assert_eq!(bounds_clean.len(), bounds_osc.len());
        assert_ne!(bounds_clean, [] as [usize; 0]);
    }

    #[test]
    fn ut_osc_c1_st_preserves_boot_banner_in_strip_and_partition() {
        let stripped = strip_boot_ansi("\x1b]3008;start=s1;type=shell\u{9c}DDR Version 1.0\r\n");
        assert_eq!(stripped, "DDR Version 1.0\r\n");

        let clean = "DDR Version 1.0\r\nU-Boot SPL 2024.01\r\n";
        let with_c1_st =
            "\x1b]3008;start=s1;type=shell\u{9c}DDR Version 1.0\r\nU-Boot SPL 2024.01\r\n";
        let mut clean_ref = BootReference::from_capture(clean.as_bytes()).expect("clean anchor");
        let mut c1_ref = BootReference::from_capture(with_c1_st.as_bytes()).expect("c1 anchor");
        assert_eq!(clean_ref.anchor, c1_ref.anchor);

        let (_clean_out, clean_bounds) = clean_ref.partition(clean.as_bytes().to_vec());
        let (_c1_out, c1_bounds) = c1_ref.partition(with_c1_st.as_bytes().to_vec());
        assert_eq!(clean_bounds.len(), c1_bounds.len());
        assert_ne!(c1_bounds, [] as [usize; 0]);
    }
}
