//! Garbled-byte detection and zero-pollution RX log guard for serial sessions.
//!
//! The detector runs on the raw RX byte stream, before lossy UTF-8 decoding and
//! before the terminal emulator (`vte` swallows most C0/C1 controls). It counts
//! both unexpected C0/DEL control bytes and invalid UTF-8 bytes across chunk
//! boundaries, so valid multi-byte UTF-8 (including split Chinese text) scores
//! 0‰ while `115200 <-> 1500000` framing noise trips rapidly.
//!
//! [`RxGarbleGuard`] wraps [`GarbleMeter`] with a bounded 4 KiB RAM staging
//! buffer and a circuit breaker that pauses disk logging, VT feeding, and
//! `EventBus` flooding with zero garbled bytes written to disk. Clean text
//! streams (0 bad bytes) bypass staging with zero added latency.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use duthub_core::ipc::{GarbleLevel, GarbledStats};

/// Sliding window size in bytes.
pub const WINDOW_BYTES: usize = 4096;
/// Enter `Watch` at this share of unexpected control/invalid bytes (per mille).
pub const WATCH_ENTER_PERMILLE: u16 = 30;
/// Enter `Garbled` at this share of unexpected control/invalid bytes (per mille).
pub const GARBLED_ENTER_PERMILLE: u16 = 60;
/// Drop from `Watch` back to `Clean` below this share (per mille).
pub const WATCH_EXIT_PERMILLE: u16 = 15;
/// Drop from `Garbled` back to `Watch` below this share (per mille).
pub const GARBLED_EXIT_PERMILLE: u16 = 30;
/// Windows shorter than this many bytes are not judged (counts still reported).
pub const MIN_WINDOW_BYTES: u32 = 512;

/// Maximum bytes held in RAM while classifying a suspect burst.
pub const STAGING_MAX_BYTES: usize = 4096;
/// Single-chunk bad-byte share that shifts `Healthy -> Staging` (per mille).
pub const SUSPECT_CHUNK_PERMILLE: u16 = 150;
/// Minimum staged bytes required for fast-trip before the 512-byte meter window.
pub const FAST_TRIP_BYTES: usize = 128;
/// Bad-byte share required for fast-trip into `PausedGarbled` (per mille).
pub const FAST_TRIP_PERMILLE: u16 = 250;
/// Contiguous clean bytes (with newline) required to immediately resume logging.
pub const CLEAN_RECOVERY_BYTES: usize = 64;
/// Minimum visible non-whitespace characters required for immediate recovery.
pub const CLEAN_RECOVERY_VISIBLE_CHARS: usize = 16;
/// Minimum contiguous clean bytes required for quiet prompt recovery.
pub const QUIET_RECOVERY_BYTES: usize = 12;
/// Minimum visible non-whitespace characters required for quiet prompt recovery.
pub const QUIET_RECOVERY_VISIBLE_CHARS: usize = 8;
/// Silence duration before a short clean prompt or trailing glitch resolves.
pub const QUIET_RECOVERY_DELAY: Duration = Duration::from_millis(500);
/// Minimum interval between periodic snapshot refreshes while paused.
pub const STATS_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Whether a byte counts as an "unexpected control byte": C0 controls except
/// the text/format controls a healthy terminal stream legitimately carries,
/// plus DEL (0x7F).
#[must_use]
pub fn is_control_byte(b: u8) -> bool {
    match b {
        // BEL, BS, HT, LF, CR and ESC are normal in text/terminal output.
        0x07 | 0x08 | 0x09 | 0x0a | 0x0d | 0x1b => false,
        0x00..=0x1f | 0x7f => true,
        _ => false,
    }
}

/// Streaming UTF-8 + control-byte scanner that handles multi-byte UTF-8
/// characters split across arbitrary `read()` chunk boundaries.
#[derive(Debug, Clone, Default)]
struct Utf8CarryScanner {
    pending: [u8; 4],
    pending_len: usize,
}

impl Utf8CarryScanner {
    fn reset(&mut self) {
        self.pending_len = 0;
    }

    /// Scan `bytes`, invoking `on_unit(slice, is_bad)` for each finalized byte
    /// or valid UTF-8 sequence. Valid incomplete UTF-8 prefixes at the end of
    /// `bytes` are carried to the next call.
    fn scan_bytes(&mut self, mut bytes: &[u8], mut on_unit: impl FnMut(&[u8], bool)) {
        while !bytes.is_empty() {
            if self.pending_len > 0 {
                let space = 4 - self.pending_len;
                let take = bytes.len().min(space);
                let prev_len = self.pending_len;
                self.pending[prev_len..prev_len + take].copy_from_slice(&bytes[..take]);
                self.pending_len += take;
                bytes = &bytes[take..];

                match std::str::from_utf8(&self.pending[..self.pending_len]) {
                    Ok(_) => {
                        let unit_len = self.pending_len;
                        let unit = self.pending;
                        self.pending_len = 0;
                        on_unit(&unit[..unit_len], false);
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to > 0 {
                            let unit = self.pending;
                            let remain = self.pending_len - valid_up_to;
                            self.pending.copy_within(valid_up_to..self.pending_len, 0);
                            self.pending_len = remain;
                            on_unit(&unit[..valid_up_to], false);
                        }
                        if let Some(bad_len) = err.error_len() {
                            let unit = self.pending;
                            let remain = self.pending_len - bad_len;
                            self.pending.copy_within(bad_len..self.pending_len, 0);
                            self.pending_len = remain;
                            on_unit(&unit[..bad_len], true);
                        }
                        // If pending still holds a partial valid sequence, keep draining `bytes`
                        // until either completion or an invalid continuation arrives.
                        if self.pending_len == 0 {
                            continue;
                        }
                        // When `bytes` is empty, keep the valid incomplete prefix for the next call.
                        if bytes.is_empty() {
                            break;
                        }
                    }
                }
                continue;
            }

            // Fast path: scan contiguous ASCII bytes.
            if bytes[0] < 0x80 {
                let first_bad = is_control_byte(bytes[0]);
                if first_bad {
                    let end = bytes
                        .iter()
                        .position(|&b| b >= 0x80 || !is_control_byte(b))
                        .unwrap_or(bytes.len());
                    on_unit(&bytes[..end], true);
                    bytes = &bytes[end..];
                } else {
                    let end = bytes
                        .iter()
                        .position(|&b| b >= 0x80 || is_control_byte(b))
                        .unwrap_or(bytes.len());
                    on_unit(&bytes[..end], false);
                    bytes = &bytes[end..];
                }
                continue;
            }

            // Leading non-ASCII byte: validate UTF-8 sequence starting at index 0.
            let probe_len = bytes.len().min(4);
            match std::str::from_utf8(&bytes[..probe_len]) {
                Ok(s) => {
                    let n = s.len();
                    on_unit(&bytes[..n], false);
                    bytes = &bytes[n..];
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        on_unit(&bytes[..valid_up_to], false);
                        bytes = &bytes[valid_up_to..];
                        continue;
                    }
                    if let Some(bad_len) = err.error_len() {
                        on_unit(&bytes[..bad_len], true);
                        bytes = &bytes[bad_len..];
                    } else {
                        // Incomplete valid UTF-8 prefix at end of chunk.
                        self.pending[..probe_len].copy_from_slice(&bytes[..probe_len]);
                        self.pending_len = probe_len;
                        bytes = &bytes[probe_len..];
                    }
                }
            }
        }
    }

    fn count_chunk(&mut self, bytes: &[u8]) -> (usize, usize) {
        let mut total = 0usize;
        let mut bad = 0usize;
        self.scan_bytes(bytes, |slice, is_bad| {
            total += slice.len();
            if is_bad {
                bad += slice.len();
            }
        });
        (total, bad)
    }
}

fn count_visible_chars(slice: &[u8]) -> usize {
    if slice.is_ascii() {
        slice
            .iter()
            .filter(|&&b| (0x21..=0x7e).contains(&b))
            .count()
    } else {
        std::str::from_utf8(slice).map_or(0, |s| s.chars().filter(|c| !c.is_whitespace()).count())
    }
}

fn permille_of(bad: usize, total: usize) -> u16 {
    if total == 0 {
        return 0;
    }
    u16::try_from((bad as u64 * 1000) / (total as u64)).unwrap_or(1000)
}

/// Sliding-window meter over raw RX bytes. Disabled by default: `observe` is a
/// no-op and `stats` reports `Clean`.
#[derive(Debug, Clone, Default)]
pub struct GarbleMeter {
    enabled: bool,
    scanner: Utf8CarryScanner,
    /// `(bytes, bad)` per observed block, oldest first.
    chunks: VecDeque<(u32, u32)>,
    bytes: u32,
    control: u32,
    level: GarbleLevel,
}

impl GarbleMeter {
    /// Turns detection on or off. Any change resets the window and the level.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.reset();
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Samples one RX block. No-op while disabled.
    #[optimize(speed)]
    pub fn observe(&mut self, bytes: &[u8]) {
        if !self.enabled || bytes.is_empty() {
            return;
        }
        // A single block larger than the window only contributes its tail;
        // everything older is already outside the window.
        let sample = if bytes.len() > WINDOW_BYTES {
            self.reset();
            &bytes[bytes.len() - WINDOW_BYTES..]
        } else {
            bytes
        };
        let (scanned_len, bad_len) = self.scanner.count_chunk(sample);
        if scanned_len == 0 {
            return;
        }
        self.push_counts(scanned_len, bad_len);
    }

    fn push_counts(&mut self, total: usize, bad: usize) {
        if total == 0 {
            return;
        }
        let sample_len = u32::try_from(total).unwrap_or(u32::MAX);
        let control = u32::try_from(bad).unwrap_or(u32::MAX);
        self.chunks.push_back((sample_len, control));
        self.bytes += sample_len;
        self.control += control;
        let max_window = u32::try_from(WINDOW_BYTES).unwrap_or(u32::MAX);
        while self.bytes > max_window {
            let Some((len, ctrl)) = self.chunks.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(len);
            self.control = self.control.saturating_sub(ctrl);
        }
        self.update_level();
    }

    /// Current statistics. A disabled meter reports the default (`Clean`).
    #[must_use]
    pub fn stats(&self) -> GarbledStats {
        if !self.enabled {
            return GarbledStats::default();
        }
        GarbledStats {
            level: self.level,
            control_permille: self.permille(),
            window_bytes: self.bytes,
            log_guard_paused: false,
            suppressed_log_bytes: 0,
        }
    }

    /// Clears the window and returns to `Clean` (keeps the enabled flag).
    pub fn reset(&mut self) {
        self.scanner.reset();
        self.chunks.clear();
        self.bytes = 0;
        self.control = 0;
        self.level = GarbleLevel::Clean;
    }

    fn permille(&self) -> u16 {
        if self.bytes == 0 {
            return 0;
        }
        // u64 intermediates keep the arithmetic overflow-free even if the
        // window size grows later.
        u16::try_from((u64::from(self.control) * 1000) / u64::from(self.bytes)).unwrap_or(1000)
    }

    fn update_level(&mut self) {
        if self.bytes < MIN_WINDOW_BYTES {
            self.level = GarbleLevel::Clean;
            return;
        }
        let p = self.permille();
        self.level = match (self.level, p) {
            (_, p) if p >= GARBLED_ENTER_PERMILLE => GarbleLevel::Garbled,
            // Hysteresis: a Garbled stream only leaves the level once the
            // share drops below `GARBLED_EXIT_PERMILLE` (30‰), so a share
            // hovering in the 30–60‰ band does not flap back to Watch (and
            // re-trigger the entry alert) on every observation.
            (GarbleLevel::Garbled, p) if p >= GARBLED_EXIT_PERMILLE => GarbleLevel::Garbled,
            (GarbleLevel::Garbled, _) => GarbleLevel::Watch,
            (_, p) if p >= WATCH_ENTER_PERMILLE => GarbleLevel::Watch,
            (GarbleLevel::Watch, p) if p < WATCH_EXIT_PERMILLE => GarbleLevel::Clean,
            (current, _) => current,
        };
    }
}

/// State-machine transition emitted by [`RxGarbleGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardTransition {
    /// Disk logging, VT feeding, and raw event flooding were paused.
    EnteredPause { permille: u16 },
    /// Clean output resumed; suppressed byte count covers the completed episode.
    Resumed { suppressed_bytes: u64 },
}

/// Decision returned after feeding a chunk or polling quiet recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardDecision {
    /// Approved bytes safe to emit to disk log, VT100, and `EventBus`.
    pub emit_bytes: Option<Vec<u8>>,
    /// State transition to announce once (if any).
    pub transition: Option<GuardTransition>,
    /// True when the caller should push a fresh `ScreenSnapshot` even without VT input.
    pub stats_dirty: bool,
}

#[derive(Debug, Clone)]
enum GuardState {
    Healthy,
    Staging {
        buf: Vec<u8>,
        total_bytes: usize,
        bad_bytes: usize,
        clean_tail_bytes: usize,
        clean_tail_newline: bool,
        clean_tail_visible: usize,
        last_rx_at: Instant,
    },
    PausedGarbled {
        recovery_buf: Vec<u8>,
        recovery_newline: bool,
        recovery_visible: usize,
        suppressed_bytes: u64,
        last_rx_at: Instant,
        last_stats_emit: Instant,
    },
}

/// Zero-pollution circuit breaker protecting disk logs, VT100, and `EventBus`
/// from wrong-baud garbled RX bursts while preserving clean streams losslessly.
#[derive(Debug, Clone)]
pub struct RxGarbleGuard {
    enabled: bool,
    meter: GarbleMeter,
    scanner: Utf8CarryScanner,
    state: GuardState,
    last_suppressed_bytes: u64,
}

impl Default for RxGarbleGuard {
    fn default() -> Self {
        Self {
            enabled: false,
            meter: GarbleMeter::default(),
            scanner: Utf8CarryScanner::default(),
            state: GuardState::Healthy,
            last_suppressed_bytes: 0,
        }
    }
}

impl RxGarbleGuard {
    /// Enable or disable the guard. Flipping resets buffered state cleanly.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.meter.set_enabled(enabled);
            self.scanner.reset();
            self.state = GuardState::Healthy;
            self.last_suppressed_bytes = 0;
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        matches!(self.state, GuardState::PausedGarbled { .. })
    }

    #[must_use]
    pub fn needs_quiet_poll(&self) -> bool {
        !matches!(self.state, GuardState::Healthy)
    }

    /// Clear staging/pause state and meter counts (used on baud switch or terminal reset).
    /// Returns the suppressed byte count from the cleared episode, if any.
    pub fn reset(&mut self) -> u64 {
        let suppressed = match &self.state {
            GuardState::PausedGarbled {
                suppressed_bytes, ..
            } => *suppressed_bytes,
            GuardState::Staging { buf, .. } => buf.len() as u64,
            GuardState::Healthy => 0,
        };
        self.meter.reset();
        self.scanner.reset();
        self.state = GuardState::Healthy;
        self.last_suppressed_bytes = 0;
        suppressed
    }

    /// Current garble statistics including log-guard pause state.
    #[must_use]
    pub fn stats(&self) -> GarbledStats {
        if !self.enabled {
            return GarbledStats::default();
        }
        let mut stats = self.meter.stats();
        match &self.state {
            GuardState::PausedGarbled {
                suppressed_bytes, ..
            } => {
                stats.level = GarbleLevel::Garbled;
                stats.log_guard_paused = true;
                stats.suppressed_log_bytes = *suppressed_bytes;
            }
            GuardState::Staging { .. } | GuardState::Healthy => {
                stats.suppressed_log_bytes = self.last_suppressed_bytes;
            }
        }
        stats
    }

    /// Ingest one raw RX chunk and decide what (if anything) may reach disk/VT/`EventBus`.
    pub fn ingest(&mut self, bytes: &[u8], now: Instant) -> GuardDecision {
        if bytes.is_empty() {
            return GuardDecision::default();
        }
        if !self.enabled {
            return GuardDecision {
                emit_bytes: Some(bytes.to_vec()),
                transition: None,
                stats_dirty: false,
            };
        }

        let mut chunk_total = 0usize;
        let mut chunk_bad = 0usize;
        let mut units: Vec<(Vec<u8>, bool)> = Vec::new();
        self.scanner.scan_bytes(bytes, |slice, is_bad| {
            chunk_total += slice.len();
            if is_bad {
                chunk_bad += slice.len();
            }
            units.push((slice.to_vec(), is_bad));
        });

        let prev_level = self.meter.level;
        self.meter.push_counts(chunk_total, chunk_bad);
        let chunk_permille = permille_of(chunk_bad, chunk_total);

        if matches!(self.state, GuardState::Healthy) {
            if chunk_bad == 0 && self.meter.level != GarbleLevel::Garbled {
                return GuardDecision {
                    emit_bytes: Some(bytes.to_vec()),
                    transition: None,
                    stats_dirty: self.meter.level != prev_level,
                };
            }
            if chunk_permille < SUSPECT_CHUNK_PERMILLE && self.meter.level != GarbleLevel::Garbled {
                return GuardDecision {
                    emit_bytes: Some(bytes.to_vec()),
                    transition: None,
                    stats_dirty: self.meter.level != prev_level,
                };
            }
            self.state = GuardState::Staging {
                buf: Vec::new(),
                total_bytes: 0,
                bad_bytes: 0,
                clean_tail_bytes: 0,
                clean_tail_newline: false,
                clean_tail_visible: 0,
                last_rx_at: now,
            };
        }

        let mut decision = GuardDecision::default();
        if self.meter.level != prev_level {
            decision.stats_dirty = true;
        }

        for (slice, is_bad) in units {
            match &mut self.state {
                GuardState::Healthy => {
                    decision
                        .emit_bytes
                        .get_or_insert_with(Vec::new)
                        .extend_from_slice(&slice);
                }
                GuardState::Staging {
                    buf,
                    total_bytes,
                    bad_bytes,
                    clean_tail_bytes,
                    clean_tail_newline,
                    clean_tail_visible,
                    last_rx_at,
                } => {
                    *last_rx_at = now;
                    *total_bytes += slice.len();
                    if is_bad {
                        *bad_bytes += slice.len();
                        *clean_tail_bytes = 0;
                        *clean_tail_newline = false;
                        *clean_tail_visible = 0;
                    } else {
                        *clean_tail_bytes += slice.len();
                        *clean_tail_newline |= slice.iter().any(|&b| matches!(b, b'\r' | b'\n'));
                        *clean_tail_visible += count_visible_chars(&slice);
                    }
                    if buf.len() + slice.len() <= STAGING_MAX_BYTES {
                        buf.extend_from_slice(&slice);
                    } else {
                        let space = STAGING_MAX_BYTES.saturating_sub(buf.len());
                        if space > 0 {
                            buf.extend_from_slice(&slice[..space]);
                        }
                    }

                    let staged_permille = permille_of(*bad_bytes, *total_bytes);
                    let fast_trip =
                        *total_bytes >= FAST_TRIP_BYTES && staged_permille >= FAST_TRIP_PERMILLE;
                    let meter_trip = self.meter.level == GarbleLevel::Garbled;
                    let overflow_trip = *total_bytes >= STAGING_MAX_BYTES
                        && staged_permille >= GARBLED_ENTER_PERMILLE;

                    if fast_trip || meter_trip || overflow_trip {
                        let suppressed = *total_bytes as u64;
                        self.last_suppressed_bytes = suppressed;
                        self.state = GuardState::PausedGarbled {
                            recovery_buf: Vec::new(),
                            recovery_newline: false,
                            recovery_visible: 0,
                            suppressed_bytes: suppressed,
                            last_rx_at: now,
                            last_stats_emit: now,
                        };
                        decision.transition = Some(GuardTransition::EnteredPause {
                            permille: staged_permille.max(self.meter.permille()),
                        });
                        decision.stats_dirty = true;
                        decision.emit_bytes = None;
                    } else if (*clean_tail_bytes >= CLEAN_RECOVERY_BYTES
                        && *clean_tail_newline
                        && *clean_tail_visible >= CLEAN_RECOVERY_VISIBLE_CHARS)
                        || (*clean_tail_bytes >= 128
                            && *clean_tail_visible >= CLEAN_RECOVERY_VISIBLE_CHARS)
                        || *total_bytes >= STAGING_MAX_BYTES
                    {
                        let flushed = std::mem::take(buf);
                        self.state = GuardState::Healthy;
                        decision
                            .emit_bytes
                            .get_or_insert_with(Vec::new)
                            .extend_from_slice(&flushed);
                    }
                }
                GuardState::PausedGarbled {
                    recovery_buf,
                    recovery_newline,
                    recovery_visible,
                    suppressed_bytes,
                    last_rx_at,
                    last_stats_emit,
                } => {
                    *last_rx_at = now;
                    if is_bad {
                        *suppressed_bytes = suppressed_bytes
                            .saturating_add(recovery_buf.len() as u64)
                            .saturating_add(slice.len() as u64);
                        recovery_buf.clear();
                        *recovery_newline = false;
                        *recovery_visible = 0;
                    } else {
                        if recovery_buf.len() + slice.len() <= STAGING_MAX_BYTES {
                            recovery_buf.extend_from_slice(&slice);
                        } else {
                            *suppressed_bytes =
                                suppressed_bytes.saturating_add(recovery_buf.len() as u64);
                            recovery_buf.clear();
                            *recovery_newline = false;
                            *recovery_visible = 0;
                            recovery_buf.extend_from_slice(&slice);
                        }
                        *recovery_newline |= slice.iter().any(|&b| matches!(b, b'\r' | b'\n'));
                        *recovery_visible += count_visible_chars(&slice);

                        if recovery_buf.len() >= CLEAN_RECOVERY_BYTES
                            && *recovery_newline
                            && *recovery_visible >= CLEAN_RECOVERY_VISIBLE_CHARS
                        {
                            let flushed = std::mem::take(recovery_buf);
                            let total_suppressed = *suppressed_bytes;
                            self.last_suppressed_bytes = total_suppressed;
                            self.meter.reset();
                            self.state = GuardState::Healthy;
                            decision.transition = Some(GuardTransition::Resumed {
                                suppressed_bytes: total_suppressed,
                            });
                            decision.stats_dirty = true;
                            decision
                                .emit_bytes
                                .get_or_insert_with(Vec::new)
                                .extend_from_slice(&flushed);
                            continue;
                        }
                    }
                    if now.duration_since(*last_stats_emit) >= STATS_REFRESH_INTERVAL {
                        *last_stats_emit = now;
                        decision.stats_dirty = true;
                    }
                }
            }
        }

        decision
    }

    /// Resolve short clean prompts or trailing power-off noise after silence.
    pub fn poll_quiet_recovery(&mut self, now: Instant) -> GuardDecision {
        if !self.enabled {
            return GuardDecision::default();
        }
        match &mut self.state {
            GuardState::Healthy => GuardDecision::default(),
            GuardState::Staging {
                buf,
                total_bytes,
                bad_bytes,
                last_rx_at,
                ..
            } => {
                if now.duration_since(*last_rx_at) < QUIET_RECOVERY_DELAY {
                    return GuardDecision::default();
                }
                let bad_permille = permille_of(*bad_bytes, *total_bytes);
                let flushed = if bad_permille < SUSPECT_CHUNK_PERMILLE && !buf.is_empty() {
                    Some(std::mem::take(buf))
                } else {
                    if bad_permille >= 500 {
                        self.last_suppressed_bytes = self
                            .last_suppressed_bytes
                            .saturating_add(*total_bytes as u64);
                    }
                    None
                };
                self.state = GuardState::Healthy;
                GuardDecision {
                    emit_bytes: flushed,
                    transition: None,
                    stats_dirty: false,
                }
            }
            GuardState::PausedGarbled {
                recovery_buf,
                recovery_visible,
                suppressed_bytes,
                last_rx_at,
                ..
            } => {
                if now.duration_since(*last_rx_at) < QUIET_RECOVERY_DELAY {
                    return GuardDecision::default();
                }
                if recovery_buf.len() >= QUIET_RECOVERY_BYTES
                    && *recovery_visible >= QUIET_RECOVERY_VISIBLE_CHARS
                {
                    let flushed = std::mem::take(recovery_buf);
                    let total_suppressed = *suppressed_bytes;
                    self.last_suppressed_bytes = total_suppressed;
                    self.meter.reset();
                    self.state = GuardState::Healthy;
                    return GuardDecision {
                        emit_bytes: Some(flushed),
                        transition: Some(GuardTransition::Resumed {
                            suppressed_bytes: total_suppressed,
                        }),
                        stats_dirty: true,
                    };
                }
                GuardDecision::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_meter() -> GarbleMeter {
        let mut meter = GarbleMeter::default();
        meter.set_enabled(true);
        meter
    }

    fn enabled_guard() -> RxGarbleGuard {
        let mut guard = RxGarbleGuard::default();
        guard.set_enabled(true);
        guard
    }

    /// `total` bytes: `control` counted NULs followed by `A` filler.
    fn chunk(total: usize, control: usize) -> Vec<u8> {
        let mut out = vec![0u8; control];
        out.resize(total, b'A');
        out
    }

    #[test]
    fn control_byte_classifier_excludes_text_controls() {
        for b in [0x07u8, 0x08, 0x09, 0x0a, 0x0d, 0x1b] {
            assert!(
                !is_control_byte(b),
                "0x{b:02x} is a normal text/terminal control byte"
            );
        }
        for b in [0x00u8, 0x01, 0x06, 0x0b, 0x0c, 0x0e, 0x1f, 0x7f] {
            assert!(is_control_byte(b), "0x{b:02x} must count as garbled");
        }
        for b in [b' ', b'0', b'A', b'~', 0x80, 0xff] {
            assert!(!is_control_byte(b), "0x{b:02x} is not a control byte");
        }
    }

    #[test]
    fn ascii_text_stays_clean() {
        let mut meter = enabled_meter();
        let line = b"Linux version 6.6.0 (builder@lab) #1 SMP PREEMPT\r\n";
        for _ in 0..40 {
            meter.observe(line);
        }
        let stats = meter.stats();
        assert_eq!(stats.level, GarbleLevel::Clean);
        assert_eq!(stats.control_permille, 0);
        assert!(stats.window_bytes >= MIN_WINDOW_BYTES);
    }

    #[test]
    fn excluded_control_bytes_stay_clean() {
        let mut meter = enabled_meter();
        let text = b"\x07\x08\t\r\n\x1b[0m";
        for _ in 0..100 {
            meter.observe(text);
        }
        let stats = meter.stats();
        assert_eq!(stats.control_permille, 0);
        assert_eq!(stats.level, GarbleLevel::Clean);
    }

    #[test]
    fn utf8_split_across_chunks_stays_clean() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let text = "系统启动完成：内核版本 6.1.118，串口控制台就绪\r\n".repeat(12);
        let bytes = text.as_bytes();
        for piece in bytes.chunks(2) {
            let decision = guard.ingest(piece, now);
            assert_eq!(decision.emit_bytes.as_deref(), Some(piece));
            assert!(decision.transition.is_none());
        }
        assert_eq!(guard.stats().control_permille, 0);
        assert_eq!(guard.stats().level, GarbleLevel::Clean);
        assert!(!guard.is_paused());
    }

    #[test]
    fn invalid_utf8_high_bytes_trigger_fast_pause_with_zero_emitted_bytes() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        // Simulated 1.5M U-Boot output sampled at 115200 baud (high bytes + NULs).
        let noise: Vec<u8> = [0x00u8, 0x80, 0xfe, 0xf8, 0xfc, 0x99, 0x81, 0xff]
            .iter()
            .copied()
            .cycle()
            .take(160)
            .collect();
        let decision = guard.ingest(&noise, now);
        assert_eq!(decision.emit_bytes, None);
        assert!(matches!(
            decision.transition,
            Some(GuardTransition::EnteredPause { .. })
        ));
        assert!(decision.stats_dirty);
        assert!(guard.is_paused());
        assert!(guard.stats().log_guard_paused);
        assert_eq!(guard.stats().level, GarbleLevel::Garbled);
        assert_eq!(guard.stats().suppressed_log_bytes, 160);
    }

    #[test]
    fn brief_power_on_glitch_flushes_clean_uboot_without_pausing() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let d1 = guard.ingest(b"\x00\xfe", now);
        assert_eq!(d1.emit_bytes, None);
        assert!(!guard.is_paused());

        let banner = b"U-Boot SPL 2017.09-armbian (May 10 2026 - 12:00:00)\r\nDDR Version 1.18\r\n";
        let d2 = guard.ingest(banner, now);
        assert!(!guard.is_paused());
        let emitted = d2.emit_bytes.expect("clean banner should flush");
        assert!(emitted.ends_with(banner));
    }

    #[test]
    fn trailing_power_off_glitch_is_dropped_after_quiet_delay() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let d1 = guard.ingest(&[0x00, 0xfe, 0xff, 0x80], now);
        assert_eq!(d1.emit_bytes, None);
        assert!(guard.needs_quiet_poll());

        let d2 = guard.poll_quiet_recovery(now + QUIET_RECOVERY_DELAY);
        assert_eq!(d2.emit_bytes, None);
        assert!(!guard.needs_quiet_poll());
        assert!(!guard.is_paused());
    }

    #[test]
    fn dual_baud_transition_recovers_losslessly_from_byte_zero_of_linux_line() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let noise: Vec<u8> = [0x00u8, 0xfe, 0x80, 0xfc]
            .iter()
            .copied()
            .cycle()
            .take(2048)
            .collect();
        let pause = guard.ingest(&noise, now);
        assert!(matches!(
            pause.transition,
            Some(GuardTransition::EnteredPause { .. })
        ));
        assert!(pause.emit_bytes.is_none());

        let linux = b"Linux version 6.1.118 (builder@lab) #1 SMP PREEMPT aarch64 GNU/Linux\r\n";
        let resumed = guard.ingest(linux, now + Duration::from_millis(100));
        assert!(matches!(
            resumed.transition,
            Some(GuardTransition::Resumed {
                suppressed_bytes: 2048
            })
        ));
        assert_eq!(resumed.emit_bytes.as_deref(), Some(linux.as_slice()));
        assert!(!guard.is_paused());
        assert_eq!(guard.stats().level, GarbleLevel::Clean);
    }

    #[test]
    fn quiet_prompt_recovers_after_silence() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let noise: Vec<u8> = [0x00u8, 0xfe, 0x80, 0xfc]
            .iter()
            .copied()
            .cycle()
            .take(256)
            .collect();
        let _ = guard.ingest(&noise, now);
        assert!(guard.is_paused());

        let prompt = b"root@rk3576:~# ";
        let d1 = guard.ingest(prompt, now + Duration::from_millis(10));
        assert_eq!(d1.emit_bytes, None);

        let d2 = guard.poll_quiet_recovery(now + Duration::from_millis(10) + QUIET_RECOVERY_DELAY);
        assert_eq!(d2.emit_bytes.as_deref(), Some(prompt.as_slice()));
        assert!(matches!(
            d2.transition,
            Some(GuardTransition::Resumed {
                suppressed_bytes: 256
            })
        ));
        assert!(!guard.is_paused());
    }

    #[test]
    fn del_counts_as_control() {
        let mut meter = enabled_meter();
        meter.observe(&[0x7f; MIN_WINDOW_BYTES as usize]);
        let stats = meter.stats();
        assert_eq!(stats.window_bytes, MIN_WINDOW_BYTES);
        assert_eq!(stats.control_permille, 1000);
        assert_eq!(stats.level, GarbleLevel::Garbled);
    }

    #[test]
    fn dense_control_bytes_reach_garbled() {
        let mut meter = enabled_meter();
        let pattern: Vec<u8> = (0x00u8..=0x1f)
            .filter(|b| is_control_byte(*b))
            .chain(std::iter::once(0x7f))
            .collect();
        let noisy: Vec<u8> = pattern.iter().copied().cycle().take(600).collect();
        meter.observe(&noisy);
        let stats = meter.stats();
        assert_eq!(stats.control_permille, 1000);
        assert_eq!(stats.level, GarbleLevel::Garbled);
    }

    #[test]
    fn thresholds_enter_watch_and_garbled_at_30_and_60() {
        let mut watch = enabled_meter();
        watch.observe(&chunk(1000, 30));
        assert_eq!(watch.stats().control_permille, 30);
        assert_eq!(watch.stats().level, GarbleLevel::Watch);

        let mut below = enabled_meter();
        below.observe(&chunk(1000, 29));
        assert_eq!(below.stats().control_permille, 29);
        assert_eq!(below.stats().level, GarbleLevel::Clean);

        let mut garbled = enabled_meter();
        garbled.observe(&chunk(1000, 60));
        assert_eq!(garbled.stats().control_permille, 60);
        assert_eq!(garbled.stats().level, GarbleLevel::Garbled);
    }

    #[test]
    fn hysteresis_exits_to_watch_then_clean() {
        let mut meter = enabled_meter();
        meter.observe(&chunk(600, 600));
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(WINDOW_BYTES, 0));
        assert_eq!(
            meter.stats().window_bytes,
            u32::try_from(WINDOW_BYTES).unwrap()
        );
        assert_eq!(meter.stats().control_permille, 0);
        assert_eq!(meter.stats().level, GarbleLevel::Watch);

        meter.observe(&chunk(WINDOW_BYTES, 0));
        assert_eq!(meter.stats().level, GarbleLevel::Clean);
    }

    #[test]
    fn garbled_stays_until_the_share_drops_below_30_permille() {
        let mut meter = enabled_meter();
        meter.observe(&chunk(1000, 60));
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(1000, 58));
        assert_eq!(meter.stats().control_permille, 59);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(1000, 2));
        assert_eq!(meter.stats().control_permille, 40);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(1000, 0));
        assert_eq!(meter.stats().control_permille, 30);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(1000, 0));
        assert_eq!(meter.stats().control_permille, 15);
        assert_eq!(meter.stats().level, GarbleLevel::Watch);

        meter.observe(&chunk(1000, 0));
        assert_eq!(meter.stats().control_permille, 0);
        assert_eq!(meter.stats().level, GarbleLevel::Clean);
    }

    #[test]
    fn watch_band_between_15_and_30_permille_does_not_oscillate() {
        let mut meter = enabled_meter();
        meter.observe(&chunk(1000, 30));
        assert_eq!(meter.stats().level, GarbleLevel::Watch);

        meter.observe(&chunk(1000, 20));
        assert_eq!(meter.stats().control_permille, 25);
        assert_eq!(meter.stats().level, GarbleLevel::Watch);

        meter.observe(&chunk(3000, 0));
        assert_eq!(meter.stats().window_bytes, 4000);
        assert_eq!(meter.stats().control_permille, 5);
        assert_eq!(meter.stats().level, GarbleLevel::Clean);
    }

    #[test]
    fn window_evicts_old_chunks() {
        let mut meter = enabled_meter();
        meter.observe(&chunk(2048, 2048));
        assert_eq!(meter.stats().control_permille, 1000);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.observe(&chunk(2048, 0));
        meter.observe(&chunk(2048, 0));
        let stats = meter.stats();
        assert_eq!(stats.window_bytes, u32::try_from(WINDOW_BYTES).unwrap());
        assert_eq!(stats.control_permille, 0);
        assert_eq!(stats.level, GarbleLevel::Watch);
    }

    #[test]
    fn window_smaller_than_512_is_not_judged() {
        let mut meter = enabled_meter();
        meter.observe(&[0x00; MIN_WINDOW_BYTES as usize - 1]);
        let stats = meter.stats();
        assert_eq!(stats.window_bytes, 511);
        assert_eq!(stats.control_permille, 1000);
        assert_eq!(stats.level, GarbleLevel::Clean);

        meter.observe(&[0x00; 1]);
        assert_eq!(meter.stats().window_bytes, MIN_WINDOW_BYTES);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);
    }

    #[test]
    fn oversized_chunk_keeps_only_the_tail() {
        let mut meter = enabled_meter();
        let mut payload = vec![0x00u8; WINDOW_BYTES];
        payload.extend_from_slice(&vec![b'A'; WINDOW_BYTES]);
        meter.observe(&payload);
        let stats = meter.stats();
        assert_eq!(stats.window_bytes, u32::try_from(WINDOW_BYTES).unwrap());
        assert_eq!(stats.control_permille, 0);
        assert_eq!(stats.level, GarbleLevel::Clean);
    }

    #[test]
    fn empty_blocks_are_ignored() {
        let mut meter = enabled_meter();
        meter.observe(b"");
        assert_eq!(meter.stats(), GarbledStats::default());
    }

    #[test]
    fn disabled_meter_returns_clean_after_reset() {
        let mut meter = enabled_meter();
        meter.observe(&[0x00; 600]);
        assert_eq!(meter.stats().level, GarbleLevel::Garbled);

        meter.set_enabled(false);
        assert!(!meter.enabled());
        assert_eq!(meter.stats(), GarbledStats::default());
        meter.observe(&[0x00; 600]);
        assert_eq!(meter.stats(), GarbledStats::default());

        meter.set_enabled(true);
        let stats = meter.stats();
        assert_eq!(stats.level, GarbleLevel::Clean);
        assert_eq!(stats.window_bytes, 0);
    }

    #[test]
    fn reset_clears_counts_and_guard_pause() {
        let mut guard = enabled_guard();
        let now = Instant::now();
        let _ = guard.ingest(&[0x00; 256], now);
        assert!(guard.is_paused());

        let suppressed = guard.reset();
        assert_eq!(suppressed, 256);
        assert!(!guard.is_paused());
        assert_eq!(guard.stats().level, GarbleLevel::Clean);
        assert_eq!(guard.stats().window_bytes, 0);
        assert!(guard.enabled());
    }
}
