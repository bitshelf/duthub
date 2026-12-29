//! Terminal emulation for the serial viewport backed by `libghostty-vt`.
//!
//! Real sessions feed raw bytes to the terminal emulator's VT processor.
//! The device controls echo, prompts, and cursor movement.
//! The desktop does not synthesize local TX echo.
//! Extract visible rows and a bounded history from the terminal grid.
//! The UI replaces its previous snapshot with the one published on the event bus.
//! - Scrollback defaults to 500,000 rows and grows lazily as output arrives.
//!   Live snapshots use a separate row budget.

use std::collections::VecDeque;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::render::{CellIterator, CursorVisualStyle, Overscan, RenderState, RowIterator};
use ghostty_vt::screen::{Cell as VtCell, CellWide, Screen, TrackedGridRef};
use ghostty_vt::style::{Palette, RgbColor};
use ghostty_vt::terminal::{
    ClipboardWritePolicy, Event, Mode, Options as TerminalOptions, Point, PointCoordinate,
    PointSpace, ScrollViewport, Terminal,
};
use tokio::sync::{mpsc, oneshot};

use duthub_core::ipc::{ScreenRow, ScreenSnapshot};
use duthub_core::model::TerminalCursorStyle;

use crate::osc_context::{OscSemanticEvent, SemanticProtocol};

/// Maximum snapshot rows, including visible rows and history.
pub const SNAPSHOT_MAX_ROWS: usize = 400;
/// The live frame budget is independent of stored history.
pub const LIVE_SNAPSHOT_ROW_CAP: usize = 1_000;
/// Default scrollback capacity. The grid allocates rows lazily as they are needed.
pub const SCROLLBACK_HISTORY: usize = duthub_core::model::DEFAULT_SCROLLBACK_ROWS as usize;
pub const MIN_SCROLLBACK_ROWS: usize = duthub_core::model::MIN_SCROLLBACK_ROWS as usize;
/// The terminal engine indexes rows with signed 32-bit line offsets.
pub const MAX_SCROLLBACK_ROWS: usize = i32::MAX as usize;
/// Older rows are read on demand, independently of live frame publication.
pub const HISTORY_PAGE_ROWS: usize = 4_000;
/// Initial session grid. The UI sends a resize after measuring the viewport.
pub const DEFAULT_COLS: usize = 100;
pub const DEFAULT_ROWS: usize = 30;
/// Maximum duration to hold frame publication during Mode 2026 synchronized output.
pub const SYNC_UPDATE_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum continuation bytes saved to preserve an unfinished device sequence across annotations.
const CONTINUATION_MAX_BYTES: usize = 64 * 1024;
/// Maximum bytes buffered by the APC handler for untrusted streams.
const APC_MAX_BYTES: usize = 4 * 1024;
/// Bounded command queue depth for [`VtActor`].
const VT_ACTOR_QUEUE_CAPACITY: usize = 256;
/// Maximum queued VT100 query replies buffered before dropping extras.
const MAX_PENDING_PTY_WRITES: usize = 16;
/// Hard byte cap on any single allowlisted VT100 query reply.
const MAX_VT_REPLY_BYTES: usize = 32;
/// Maximum tracked OSC 3008 / OSC 133 Agent command spans retained per terminal.
const MAX_TRACKED_AGENT_SPANS: usize = 64;
/// Fixed window for rate-limiting allowlisted VT100 query replies.
pub(crate) const VT_REPLY_WINDOW: Duration = Duration::from_secs(1);
/// Maximum allowlisted VT100 query replies emitted per `VT_REPLY_WINDOW`.
pub(crate) const VT_REPLY_MAX_PER_WINDOW: u32 = 8;

/// Simple fixed-window rate limiter preventing malformed RX floods from saturating PTY/serial TX.
pub(crate) struct VtReplyBudget {
    window_start: Instant,
    used: u32,
}

impl VtReplyBudget {
    pub(crate) fn new() -> Self {
        Self {
            window_start: Instant::now(),
            used: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_start(window_start: Instant) -> Self {
        Self {
            window_start,
            used: 0,
        }
    }

    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= VT_REPLY_WINDOW {
            self.window_start = now;
            self.used = 0;
        }
        if self.used >= VT_REPLY_MAX_PER_WINDOW {
            return false;
        }
        self.used = self.used.saturating_add(1);
        true
    }
}

struct AgentCommandSpan {
    start: TrackedGridRef,
    end: TrackedGridRef,
    /// `true` only when last-row right-edge recovery anchors `end` on `cols - 1` inclusively.
    end_inclusive: bool,
}

struct PendingAgentCommand {
    start: TrackedGridRef,
    /// First non-empty line of the dispatched Agent command, used to tighten
    /// `start` past any late-arriving prompt prefix and to preserve Command #1 highlight
    /// safely if `PS0` / `133;C` never fires.
    expected_first_line: String,
    /// Number of logical lines in the dispatched command (`>= 1`).
    expected_lines: usize,
}

#[derive(Debug, Clone, Copy)]
struct ResolvedAgentSpan {
    start_y: u32,
    start_x: u16,
    end_y: u32,
    end_x: u16,
    end_inclusive: bool,
}

fn row_agent_col_range(
    abs_row: u32,
    spans: &[ResolvedAgentSpan],
) -> Option<(u32, usize, Option<usize>)> {
    // Latest span wins if a row is overwritten in place via CR or cursor repositioning.
    spans.iter().rev().find_map(|span| {
        if abs_row < span.start_y {
            return None;
        }
        if abs_row > span.end_y {
            return None;
        }
        if abs_row == span.end_y && span.end_x == 0 && !span.end_inclusive {
            return None;
        }
        let start_col = if abs_row == span.start_y {
            usize::from(span.start_x)
        } else {
            0
        };
        let end_col = (abs_row == span.end_y).then(|| {
            if span.end_inclusive {
                usize::from(span.end_x).saturating_add(1)
            } else {
                usize::from(span.end_x)
            }
        });
        Some((span.start_y, start_col, end_col))
    })
}

/// Split a dispatched command string on `\r\n`, bare `\r`, or `\n` (dropping one trailing ending).
fn split_command_lines(text: &str) -> Vec<&str> {
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\r'))
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let mut lines = Vec::new();
    let bytes = body.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            lines.push(&body[start..i]);
            i += if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            lines.push(&body[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start <= body.len() {
        lines.push(&body[start..]);
    }
    lines
}

/// Allow only bounded, purely numeric VT100/xterm size and status query replies:
/// - `CSI 0 n` (DSR operating status, response to `CSI 5 n`)
/// - `CSI <rows>;<cols> R` (CPR, response to `CSI 6 n`)
/// - `CSI ?<rows>;<cols> R` (DECXCPR, response to `CSI ? 6 n`)
/// - `CSI 8;<rows>;<cols> t` (XTWINOPS 18 text area size, response to `CSI 18 t`)
fn is_allowed_vt_reply(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes.len() > MAX_VT_REPLY_BYTES {
        return false;
    }
    let Some(body) = bytes.strip_prefix(b"\x1b[") else {
        return false;
    };
    if body == b"0n" {
        return true;
    }
    let is_pos_u16 = |part: &[u8]| -> bool {
        !part.is_empty()
            && part.len() <= 5
            && part[0] != b'0'
            && part.iter().all(u8::is_ascii_digit)
            && std::str::from_utf8(part)
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .is_some_and(|n| n > 0)
    };
    let is_two_u16s = |slice: &[u8]| -> bool {
        let Some(semi) = slice.iter().position(|&c| c == b';') else {
            return false;
        };
        let a = &slice[..semi];
        let b = &slice[semi + 1..];
        is_pos_u16(a) && is_pos_u16(b)
    };
    if let Some(coords) = body.strip_suffix(b"R") {
        let coords = coords.strip_prefix(b"?").unwrap_or(coords);
        return is_two_u16s(coords);
    }
    if let Some(rest) = body.strip_prefix(b"8;").and_then(|s| s.strip_suffix(b"t")) {
        return is_two_u16s(rest);
    }
    false
}

/// Grid dimensions supplied to the terminal constructor and resize operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermGrid {
    pub cols: usize,
    pub rows: usize,
}

impl TermGrid {
    #[must_use]
    pub fn new(cols: usize, rows: usize) -> Self {
        Self { cols, rows }
    }
}

/// Bounded scrollback history page returned by history read operations.
#[derive(Debug)]
pub struct TerminalHistoryPage {
    pub screen: ScreenSnapshot,
    pub skip: usize,
    pub earlier: usize,
}

/// The first 16 colors in the standard palette.
const BASE16: [RgbColor; 16] = [
    RgbColor {
        r: 0x2e,
        g: 0x34,
        b: 0x36,
    }, // black
    RgbColor {
        r: 0xcc,
        g: 0x66,
        b: 0x66,
    }, // red
    RgbColor {
        r: 0xb5,
        g: 0xbd,
        b: 0x68,
    }, // green
    RgbColor {
        r: 0xf0,
        g: 0xc6,
        b: 0x74,
    }, // yellow
    RgbColor {
        r: 0x81,
        g: 0xa2,
        b: 0xbe,
    }, // blue
    RgbColor {
        r: 0xb2,
        g: 0x94,
        b: 0xbb,
    }, // magenta
    RgbColor {
        r: 0x8a,
        g: 0xbe,
        b: 0xb7,
    }, // cyan
    RgbColor {
        r: 0xc5,
        g: 0xc8,
        b: 0xc6,
    }, // white
    RgbColor {
        r: 0x66,
        g: 0x5e,
        b: 0x54,
    }, // bright black
    RgbColor {
        r: 0xd5,
        g: 0x4e,
        b: 0x53,
    }, // bright red
    RgbColor {
        r: 0xb9,
        g: 0xca,
        b: 0x4a,
    }, // bright green
    RgbColor {
        r: 0xe7,
        g: 0xc5,
        b: 0x47,
    }, // bright yellow
    RgbColor {
        r: 0x7a,
        g: 0xa6,
        b: 0xda,
    }, // bright blue
    RgbColor {
        r: 0xc3,
        g: 0x97,
        b: 0xd8,
    }, // bright magenta
    RgbColor {
        r: 0x70,
        g: 0xc0,
        b: 0xb1,
    }, // bright cyan
    RgbColor {
        r: 0xf4,
        g: 0xf5,
        b: 0xf5,
    }, // bright white
];

fn base16_palette() -> Palette {
    let mut palette = Palette::default();
    palette.0[..16].copy_from_slice(&BASE16);
    palette
}

fn clamp_dim(dim: usize) -> u16 {
    u16::try_from(dim.max(1)).unwrap_or(u16::MAX)
}

fn rgb_to_u32(rgb: RgbColor) -> u32 {
    (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)
}

fn configure_terminal_defaults(term: &mut Terminal, scrollback_rows: usize) {
    term.set_scrollback_max_bytes(None)
        .expect("clearing scrollback byte cap is valid");
    term.set_scrollback_max_lines(Some(scrollback_rows))
        .expect("setting clamped scrollback line cap is valid");
    term.set_continuation_max_bytes(CONTINUATION_MAX_BYTES)
        .expect("setting continuation buffer limit is valid");
    term.set_default_color_palette(Some(base16_palette()))
        .expect("setting base16 default palette is valid");

    // Security hardening for untrusted serial and PTY streams: disable all
    // local-file, shared-memory, graphics, glyph, clipboard, and query reports.
    term.set_kitty_image_storage_limit(0)
        .expect("disabling kitty graphics storage is valid");
    term.set_kitty_image_from_file_allowed(false)
        .expect("disabling kitty file medium is valid");
    term.set_kitty_image_temp_file_dir(None)
        .expect("disabling kitty temp file medium is valid");
    term.set_kitty_image_from_shared_mem_allowed(false)
        .expect("disabling kitty shared memory medium is valid");
    term.set_glyph_protocol_enabled(false)
        .expect("disabling glyph protocol is valid");
    term.set_clipboard_write_policy(ClipboardWritePolicy::Deny);
    term.set_apc_max_bytes(Some(APC_MAX_BYTES))
        .expect("setting APC buffer cap is valid");
    term.set_title_report(false)
        .expect("disabling title reports is valid");
    // Enable size query responses so `resize -s` (`CSI 18 t`) can read the grid.
    // `is_allowed_vt_reply` strictly drops pixel-size and unsolicited Mode 2048 reports.
    term.set_size_reports(true);
}

/// Engine-agnostic terminal emulator wrapping `libghostty-vt`.
///
/// The underlying C handles are `!Send` and `!Sync`. For async multi-threaded
/// Tokio sessions, wrap this in [`VtActor`].
pub struct TerminalEmulator {
    term: Terminal,
    render_state: RenderState,
    row_iter: RowIterator,
    cell_iter: CellIterator,
    scrollback_rows: usize,
    sync_started: Option<Instant>,
    pty_writes: Vec<Vec<u8>>,
    osc_context: crate::osc_context::OscContextTracker,
    agent_spans: VecDeque<AgentCommandSpan>,
    pending_agent: Option<PendingAgentCommand>,
}

impl fmt::Debug for TerminalEmulator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalEmulator")
            .field("cols", &self.columns())
            .field("rows", &self.screen_lines())
            .field("scrollback_rows", &self.scrollback_rows)
            .field("sync_active", &self.is_sync_active())
            .finish_non_exhaustive()
    }
}

impl Default for TerminalEmulator {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalEmulator {
    /// Create a terminal emulator with the default grid and scrollback capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_scrollback(SCROLLBACK_HISTORY)
    }

    /// Create a terminal emulator with the configured number of scrollback rows.
    #[must_use]
    pub fn with_scrollback(scrollback_rows: usize) -> Self {
        Self::with_grid(TermGrid::new(DEFAULT_COLS, DEFAULT_ROWS), scrollback_rows)
    }

    /// Create a terminal emulator with explicit grid dimensions and scrollback capacity.
    #[must_use]
    pub fn with_grid(grid: TermGrid, scrollback_rows: usize) -> Self {
        let history = scrollback_rows.clamp(MIN_SCROLLBACK_ROWS, MAX_SCROLLBACK_ROWS);
        let mut term = Terminal::new(TerminalOptions {
            cols: clamp_dim(grid.cols),
            rows: clamp_dim(grid.rows),
            max_scrollback: 0,
        })
        .expect("initializing libghostty-vt terminal succeeds");
        configure_terminal_defaults(&mut term, history);
        // Populate `libghostty-vt`'s cached size report geometry immediately so
        // `CSI 18 t` works even before the first UI viewport resize arrives.
        if let Err(err) = term.resize(clamp_dim(grid.cols), clamp_dim(grid.rows), 0, 0) {
            tracing::debug!(%err, "libghostty-vt initial resize failed");
        }
        let render_state = RenderState::new().expect("creating render state succeeds");
        let row_iter = RowIterator::new().expect("creating row iterator succeeds");
        let cell_iter = CellIterator::new().expect("creating cell iterator succeeds");
        Self {
            term,
            render_state,
            row_iter,
            cell_iter,
            scrollback_rows: history,
            sync_started: None,
            pty_writes: Vec::new(),
            osc_context: crate::osc_context::OscContextTracker::new(),
            agent_spans: VecDeque::new(),
            pending_agent: None,
        }
    }

    /// Return the active semantic shell protocol (`Osc3008` | `Osc133`) when healthy.
    #[must_use]
    pub fn semantic_shell_protocol(&self) -> Option<SemanticProtocol> {
        self.osc_context.semantic_shell_protocol()
    }

    /// Whether the active console is at a healthy OSC 3008 / OSC 133 shell prompt.
    #[must_use]
    pub fn is_semantic_shell_ready(&self) -> bool {
        self.osc_context.is_semantic_shell_ready()
    }

    /// Anchor the start of a newly dispatched Agent command at the current cursor
    /// when a semantic OSC 3008 / OSC 133 shell prompt is active on the primary screen.
    pub fn begin_agent_command(&mut self, command_text: &str) {
        if !self.osc_context.is_semantic_shell_ready() || self.in_alt_screen() {
            self.pending_agent = None;
            return;
        }
        let lines = split_command_lines(command_text);
        let expected_first_line = lines
            .iter()
            .copied()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .to_owned();
        if expected_first_line.is_empty() {
            self.pending_agent = None;
            return;
        }
        let expected_lines = lines.len().max(1);
        self.pending_agent = self.track_active_cursor().map(|start| PendingAgentCommand {
            start,
            expected_first_line,
            expected_lines,
        });
    }

    /// Cancel an open pending Agent command span without tripping the fallback breaker
    /// (for example on human input or Agent control keys such as `Ctrl+C`).
    pub fn cancel_pending_agent_command(&mut self) {
        self.pending_agent = None;
    }

    fn track_active_cursor(&self) -> Option<TrackedGridRef> {
        let cols = self.term.cols().ok()?;
        let rows = self.term.rows().ok()?;
        if cols == 0 || rows == 0 {
            return None;
        }
        let x = self.term.cursor_x().ok()?.min(cols.saturating_sub(1));
        let y = u32::from(self.term.cursor_y().ok()?.min(rows.saturating_sub(1)));
        self.term
            .track_grid_ref(Point::Active(PointCoordinate { x, y }))
            .ok()
    }

    fn push_agent_span(&mut self, start: TrackedGridRef, end: TrackedGridRef, end_inclusive: bool) {
        self.agent_spans
            .retain(|s| s.start.has_value() && s.end.has_value());
        while self.agent_spans.len() >= MAX_TRACKED_AGENT_SPANS {
            self.agent_spans.pop_front();
        }
        self.agent_spans.push_back(AgentCommandSpan {
            start,
            end,
            end_inclusive,
        });
    }

    /// Read one row in `PointSpace::Screen` returning `(text, col_for_char_plus_sentinel)`.
    fn read_screen_row_with_col_map(&self, screen_y: u32) -> Option<(String, Vec<u16>)> {
        let cols = self.term.cols().ok()?;
        if cols == 0 {
            return None;
        }
        let mut text = String::with_capacity(usize::from(cols));
        let mut col_map = Vec::with_capacity(usize::from(cols) + 1);
        let mut grapheme_buf = ['\0'; 16];
        for col in 0..cols {
            let Ok(grid_ref) = self.term.grid_ref(Point::Screen(PointCoordinate {
                x: col,
                y: screen_y,
            })) else {
                break;
            };
            let wide = grid_ref
                .cell()
                .ok()
                .and_then(|c| c.wide().ok())
                .unwrap_or(CellWide::Narrow);
            if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                continue;
            }
            let len = grid_ref.graphemes(&mut grapheme_buf).unwrap_or(0);
            if len == 0 {
                text.push(' ');
                col_map.push(col);
            } else {
                for &ch in &grapheme_buf[..len] {
                    text.push(ch);
                    col_map.push(col);
                }
            }
        }
        col_map.push(cols);
        Some((text, col_map))
    }

    /// Locate `expected_first_line` at or after `min_col` on `screen_y`, returning
    /// `(start_col, end_col_exclusive)`.
    fn find_command_cols_on_row(
        &self,
        screen_y: u32,
        min_col: u16,
        expected_first_line: &str,
    ) -> Option<(u16, u16)> {
        if expected_first_line.is_empty() {
            return None;
        }
        let (row_text, col_map) = self.read_screen_row_with_col_map(screen_y)?;
        let search_char_start = col_map
            .iter()
            .position(|&col| col >= min_col)
            .unwrap_or(col_map.len().saturating_sub(1));
        let search_byte_start = row_text
            .char_indices()
            .nth(search_char_start)
            .map_or(row_text.len(), |(idx, _)| idx);
        let rel_byte = row_text[search_byte_start..].find(expected_first_line)?;
        let match_char_start = search_char_start
            + row_text[search_byte_start..search_byte_start + rel_byte]
                .chars()
                .count();
        let match_char_end = (match_char_start + expected_first_line.chars().count())
            .min(col_map.len().saturating_sub(1));
        let start_col = *col_map.get(match_char_start)?;
        let end_col = *col_map.get(match_char_end)?;
        (start_col < end_col).then_some((start_col, end_col))
    }

    fn resolve_agent_spans(&self) -> Vec<ResolvedAgentSpan> {
        if self.in_alt_screen() {
            return Vec::new();
        }
        let mut resolved = Vec::with_capacity(self.agent_spans.len() + 1);
        for span in &self.agent_spans {
            if let (Ok(Some(start)), Ok(Some(end))) = (
                span.start.point(PointSpace::Screen),
                span.end.point(PointSpace::Screen),
            ) && (start.y < end.y
                || (start.y == end.y
                    && if span.end_inclusive {
                        start.x <= end.x
                    } else {
                        start.x < end.x
                    }))
            {
                resolved.push(ResolvedAgentSpan {
                    start_y: start.y,
                    start_x: start.x,
                    end_y: end.y,
                    end_x: end.x,
                    end_inclusive: span.end_inclusive,
                });
            }
        }
        if let Some(pending) = &self.pending_agent
            && let Ok(Some(start)) = pending.start.point(PointSpace::Screen)
            && let (Ok(sb), Ok(cy), Ok(cx)) = (
                self.term.scrollback_rows(),
                self.term.cursor_y(),
                self.term.cursor_x(),
            )
        {
            let start_x = self
                .find_command_cols_on_row(start.y, start.x, &pending.expected_first_line)
                .map_or(start.x, |(sc, _)| sc);
            let end_y = u32::try_from(sb)
                .unwrap_or(u32::MAX)
                .saturating_add(u32::from(cy));
            let end_x = cx;
            if start.y < end_y || (start.y == end_y && start_x < end_x) {
                resolved.push(ResolvedAgentSpan {
                    start_y: start.y,
                    start_x,
                    end_y,
                    end_x,
                    end_inclusive: false,
                });
            }
        }
        resolved
    }

    /// Feed raw device/PTY bytes into the terminal emulator and drain queued events.
    #[optimize(speed)]
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.osc_context.is_idle_ground() && !bytes.contains(&0x1b) {
            self.term.vt_write(bytes);
            self.drain_events(Instant::now(), true);
            return;
        }
        let mut events = Vec::new();
        let in_pending = self.pending_agent.is_some();
        self.osc_context
            .feed_with_events(bytes, in_pending, |event| events.push(event));
        if events.is_empty() {
            self.term.vt_write(bytes);
            self.drain_events(Instant::now(), true);
            return;
        }
        let mut fed = 0usize;
        for event in events {
            let offset = match event {
                OscSemanticEvent::PromptStart { end_offset }
                | OscSemanticEvent::ShellPrompt { end_offset }
                | OscSemanticEvent::CommandStart { end_offset }
                | OscSemanticEvent::ContextEnd { end_offset }
                | OscSemanticEvent::TerminalReset { end_offset } => end_offset,
            };
            if offset > fed {
                self.term.vt_write(&bytes[fed..offset]);
                fed = offset;
            }
            match event {
                OscSemanticEvent::CommandStart { .. } => {
                    if let Some(pending) = self.pending_agent.take()
                        && !self.in_alt_screen()
                        && let Some(end) = self.track_active_cursor()
                    {
                        // Tighten `start` past any late-arriving prompt prefix on fragmented UARTs.
                        let tightened_start = pending
                            .start
                            .point(PointSpace::Screen)
                            .ok()
                            .flatten()
                            .and_then(|pt| {
                                let (sc, _) = self.find_command_cols_on_row(
                                    pt.y,
                                    pt.x,
                                    &pending.expected_first_line,
                                )?;
                                if sc == pt.x {
                                    return None;
                                }
                                self.term
                                    .track_grid_ref(Point::Screen(PointCoordinate {
                                        x: sc,
                                        y: pt.y,
                                    }))
                                    .ok()
                            })
                            .unwrap_or(pending.start);
                        self.push_agent_span(tightened_start, end, false);
                    }
                }
                OscSemanticEvent::PromptStart { .. } | OscSemanticEvent::ShellPrompt { .. } => {
                    if let Some(pending) = self.pending_agent.take()
                        && !self.in_alt_screen()
                    {
                        self.osc_context.note_missed_command_boundary();
                        // Recover exact echoed span for single-line commands when PS0/133;C
                        // was missed (e.g. Command #1 on a broken-PS0 shell or a syntax error).
                        if pending.expected_lines == 1
                            && let Ok(Some(pt)) = pending.start.point(PointSpace::Screen)
                            && let Some((sc, ec)) = self.find_command_cols_on_row(
                                pt.y,
                                pt.x,
                                &pending.expected_first_line,
                            )
                            && let Ok(cols) = self.term.cols()
                        {
                            let (end_coord, end_inclusive) = if ec >= cols {
                                let max_row = u32::try_from(
                                    self.term.total_rows().unwrap_or(1).saturating_sub(1),
                                )
                                .unwrap_or(0);
                                if pt.y < max_row {
                                    (PointCoordinate { x: 0, y: pt.y + 1 }, false)
                                } else {
                                    (
                                        PointCoordinate {
                                            x: cols.saturating_sub(1),
                                            y: pt.y,
                                        },
                                        true,
                                    )
                                }
                            } else {
                                (PointCoordinate { x: ec, y: pt.y }, false)
                            };
                            if let (Ok(start), Ok(end)) = (
                                self.term.track_grid_ref(Point::Screen(PointCoordinate {
                                    x: sc,
                                    y: pt.y,
                                })),
                                self.term.track_grid_ref(Point::Screen(end_coord)),
                            ) {
                                self.push_agent_span(start, end, end_inclusive);
                            }
                        }
                    }
                }
                OscSemanticEvent::TerminalReset { .. } => {
                    self.agent_spans.clear();
                    self.pending_agent = None;
                }
                OscSemanticEvent::ContextEnd { .. } => {}
            }
        }
        if fed < bytes.len() {
            self.term.vt_write(&bytes[fed..]);
        }
        self.drain_events(Instant::now(), true);
    }

    /// Drain allowlisted VT100 query replies generated by [`Self::feed`].
    #[must_use]
    pub fn take_pty_writes(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.pty_writes)
    }

    /// Clear tracked OSC 3008 / OSC 133 semantic context without clearing visible screen contents.
    pub fn clear_context(&mut self) {
        self.osc_context.reset();
        self.pending_agent = None;
    }

    /// Resize the terminal grid, reflowing primary screen content.
    #[optimize(speed)]
    pub fn resize(&mut self, grid: TermGrid) {
        if let Err(err) = self
            .term
            .resize(clamp_dim(grid.cols), clamp_dim(grid.rows), 0, 0)
        {
            tracing::debug!(%err, "libghostty-vt resize failed");
        }
        self.sync_started = None;
        self.drain_events(Instant::now(), false);
    }

    /// Perform a full terminal reset (RIS), preserving dimensions, scrollback cap,
    /// default palette, and security hardening.
    pub fn reset(&mut self) {
        // Cancel any unfinished escape/OSC/DCS/UTF-8 sequence back to ground first.
        self.term.vt_write(b"\x18");
        self.term.reset();
        self.pty_writes.clear();
        self.osc_context.reset();
        self.agent_spans.clear();
        self.pending_agent = None;
        configure_terminal_defaults(&mut self.term, self.scrollback_rows);
        if let Err(err) = self.term.resize(
            clamp_dim(self.columns()),
            clamp_dim(self.screen_lines()),
            0,
            0,
        ) {
            tracing::debug!(%err, "libghostty-vt resize after reset failed");
        }
        self.sync_started = None;
        self.drain_events(Instant::now(), false);
    }

    /// Put a line of duthub's own text on the screen the way the device prints
    /// one, so an annotation shares the device's order and scrollback.
    ///
    /// Saves and replays any unfinished VT continuation bytes so an in-progress
    /// escape sequence from the device is never corrupted, and sanitizes control
    /// characters before writing to the grid.
    pub fn print_annotation(&mut self, text: &str) {
        let saved_cont = self.term.continuation().unwrap_or_default();
        if !saved_cont.is_empty() {
            // Cancel an active CSI/OSC/DCS/UTF-8 sequence back to ground without emitting text.
            self.term.vt_write(b"\x18");
        }
        self.term.vt_write(b"\x1b[0m");
        if self.term.cursor_x().unwrap_or(0) > 0 {
            self.term.vt_write(b"\r\n");
        }
        let sanitized = crate::demo::single_line_tx(text);
        self.term.vt_write(sanitized.as_bytes());
        self.term.vt_write(b"\r\n");
        if !saved_cont.is_empty() {
            self.term.vt_write(&saved_cont);
        }
        self.drain_events(Instant::now(), false);
    }

    /// Whether Mode 2026 synchronized output is currently holding frame publication.
    #[must_use]
    pub fn is_sync_active(&self) -> bool {
        self.sync_started.is_some()
    }

    /// Deadline at which an unclosed Mode 2026 render hold will be forcibly released.
    #[must_use]
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.sync_started.map(|start| start + SYNC_UPDATE_TIMEOUT)
    }

    /// Release a pending synchronized output hold once its deadline expires.
    pub fn flush_expired_sync(&mut self, now: Instant) -> bool {
        if self.sync_deadline().is_some_and(|deadline| now >= deadline) {
            let _ = self.term.set_mode(Mode::SYNC_OUTPUT, false);
            self.sync_started = None;
            return true;
        }
        false
    }

    /// Terminal width in columns.
    #[must_use]
    pub fn columns(&self) -> usize {
        usize::from(self.term.cols().unwrap_or(0))
    }

    /// Visible viewport height in rows.
    #[must_use]
    pub fn screen_lines(&self) -> usize {
        usize::from(self.term.rows().unwrap_or(0))
    }

    /// Whether the alternate screen buffer is currently active.
    #[must_use]
    pub fn in_alt_screen(&self) -> bool {
        matches!(self.term.active_screen(), Ok(Screen::Alternate))
    }

    /// Export active screen state formatted as replayable VT sequences.
    #[must_use]
    pub fn contents_formatted(&self) -> Vec<u8> {
        let opts = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_cursor(true)
            .with_modes(true)
            .with_style(true);
        Formatter::new(&self.term, opts)
            .and_then(|mut fmt| fmt.format_alloc())
            .map_or_default(|bytes| bytes.to_vec())
    }

    /// Export active screen contents as unwrapped, right-trimmed plain text.
    #[must_use]
    pub fn contents_plain(&self) -> String {
        let opts = FormatterOptions::new()
            .with_format(Format::Plain)
            .with_unwrap(true)
            .with_trim(true);
        Formatter::new(&self.term, opts)
            .and_then(|mut fmt| fmt.format_alloc())
            .map_or_default(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Capture a live snapshot using the default row budget.
    #[tracing::instrument(name = "serial.snapshot", skip_all)]
    pub fn snapshot(&mut self) -> ScreenSnapshot {
        self.snapshot_scrollback(SNAPSHOT_MAX_ROWS)
    }

    /// Capture a live snapshot with a caller-supplied row limit.
    #[optimize(speed)]
    #[tracing::instrument(name = "serial.snapshot", skip_all)]
    pub fn snapshot_scrollback(&mut self, max_rows: usize) -> ScreenSnapshot {
        self.term.scroll_viewport(ScrollViewport::Bottom);
        let screen_rows = self.screen_lines();
        let above = u16::try_from(max_rows.saturating_sub(screen_rows)).unwrap_or(u16::MAX);
        let _ = self.render_state.set_overscan(Overscan { above, below: 0 });
        let vp_top = self.term.scrollback_rows().unwrap_or(0);
        let agent_spans = self.resolve_agent_spans();
        let mut snap = extract_snapshot(
            &self.term,
            &mut self.render_state,
            &mut self.row_iter,
            &mut self.cell_iter,
            true,
            None,
            vp_top,
            &agent_spans,
        );
        snap.terminal_context = self.osc_context.snapshot().map(Box::new);
        snap
    }

    /// Read a bounded history page ending `skip` grid rows before the live screen tail.
    pub fn snapshot_history(&mut self, skip: usize) -> TerminalHistoryPage {
        let total = self.term.total_rows().unwrap_or(0);
        let scrollback = self.term.scrollback_rows().unwrap_or(0);
        let screen_rows = self.screen_lines();
        let total_span = total.saturating_sub(1);
        if total == 0 || skip > total_span {
            return TerminalHistoryPage {
                screen: ScreenSnapshot::default(),
                skip,
                earlier: 0,
            };
        }
        let end_idx = total_span - skip;
        let start_idx = end_idx.saturating_add(1).saturating_sub(HISTORY_PAGE_ROWS);
        let earlier = start_idx;
        let vp_top = end_idx
            .saturating_add(1)
            .saturating_sub(screen_rows)
            .min(scrollback);
        let above = u16::try_from(vp_top.saturating_sub(start_idx)).unwrap_or(u16::MAX);
        let agent_spans = self.resolve_agent_spans();

        self.term.scroll_viewport(ScrollViewport::Row(vp_top));
        let _ = self.render_state.set_overscan(Overscan { above, below: 0 });
        let screen = extract_snapshot(
            &self.term,
            &mut self.render_state,
            &mut self.row_iter,
            &mut self.cell_iter,
            false,
            Some(&(vp_top, start_idx..=end_idx)),
            vp_top,
            &agent_spans,
        );
        self.term.scroll_viewport(ScrollViewport::Bottom);
        let _ = self.render_state.set_overscan(Overscan::default());

        TerminalHistoryPage {
            screen,
            skip,
            earlier,
        }
    }

    fn drain_events(&mut self, now: Instant, collect_replies: bool) {
        for event in self.term.events() {
            match event {
                Event::RenderHold(true) => {
                    self.sync_started.get_or_insert(now);
                }
                Event::RenderHold(false) => {
                    self.sync_started = None;
                }
                Event::PtyWrite(bytes) => {
                    if collect_replies
                        && is_allowed_vt_reply(&bytes)
                        && self.pty_writes.len() < MAX_PENDING_PTY_WRITES
                    {
                        self.pty_writes.push(bytes);
                    }
                }
                // Discard all other side-effect events so the queue stays bounded.
                Event::Bell
                | Event::TitleChanged(_)
                | Event::PwdChanged(_)
                | Event::ClipboardWrite(_)
                | Event::DesktopNotification { .. }
                | Event::ProgressReport { .. } => {}
            }
        }
        if self.term.mode(Mode::SYNC_OUTPUT).unwrap_or(false) {
            self.sync_started.get_or_insert(now);
        } else {
            self.sync_started = None;
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal snapshot helper borrows preallocated iterators and resolved span slices"
)]
fn extract_snapshot(
    term: &Terminal,
    render_state: &mut RenderState,
    row_iter: &mut RowIterator,
    cell_iter: &mut CellIterator,
    live: bool,
    abs_filter: Option<&(usize, RangeInclusive<usize>)>,
    vp_top: usize,
    agent_spans: &[ResolvedAgentSpan],
) -> ScreenSnapshot {
    let osc_fore = term.fg_color().ok().flatten();
    let osc_back = term.bg_color().ok().flatten();
    let application_cursor = term.mode(Mode::DECCKM).unwrap_or(false);
    let bracketed_paste = term.mode(Mode::BRACKETED_PASTE).unwrap_or(false);

    let Ok(snapshot) = render_state.update(term) else {
        return ScreenSnapshot {
            application_cursor,
            bracketed_paste,
            ..ScreenSnapshot::default()
        };
    };

    let cols = usize::from(snapshot.cols().unwrap_or(0));
    let (cursor_vp, cursor_style) = if live {
        match snapshot.cursor().ok().filter(|c| c.visible) {
            Some(cursor) => {
                let style = match cursor.visual_style {
                    CursorVisualStyle::Bar => Some(TerminalCursorStyle::Bar),
                    CursorVisualStyle::Underline => Some(TerminalCursorStyle::Underline),
                    CursorVisualStyle::BlockHollow => Some(TerminalCursorStyle::Hollow),
                    _ => None,
                };
                (cursor.viewport, style)
            }
            None => (None, None),
        }
    } else {
        (None, None)
    };

    let mut rows: Vec<ScreenRow> = Vec::new();
    let mut cursor_row: Option<u32> = None;
    let mut cursor_char: Option<u32> = None;

    if let Ok(mut row_it) = row_iter.update(&snapshot) {
        while let Some(row) = row_it.next() {
            let vy = row.viewport_y().unwrap_or(0);
            let abs_row_i64 = i64::try_from(vp_top).unwrap_or(i64::MAX) + i64::from(vy);
            if let Some((_, wanted)) = abs_filter
                && (abs_row_i64 < 0
                    || !wanted.contains(&usize::try_from(abs_row_i64).unwrap_or(usize::MAX)))
            {
                continue;
            }
            let screen_row = u32::try_from(abs_row_i64.max(0)).unwrap_or(u32::MAX);
            let raw_row = row.raw_row().ok();
            let row_agent = row_agent_col_range(screen_row, agent_spans);

            let row_idx = u32::try_from(rows.len()).unwrap_or(u32::MAX);
            let wrapped = raw_row.and_then(|r| r.is_wrapped().ok()).unwrap_or(false);
            let is_wrap_continuation = raw_row
                .and_then(|r| r.is_wrap_continuation().ok())
                .unwrap_or(false);
            let mut cursor_here = cursor_vp.is_some_and(|cv| i32::from(cv.y) == vy);
            let cursor_col = cursor_vp.map_or(0, |cv| usize::from(cv.x));

            let mut text = String::with_capacity(cols);
            let mut fg: Option<u32> = None;
            let mut bg: Option<u32> = None;
            let mut char_count: u32 = 0;
            let mut trimmed_bytes: usize = 0;
            let mut trimmed_chars: u32 = 0;
            let mut span_start_char: Option<u32> = None;
            let mut span_end_char: Option<u32> = None;

            if let Ok(mut cell_it) = cell_iter.update(row) {
                let mut col = 0usize;
                while let Some(cell) = cell_it.next() {
                    if let Some((_, start_col, end_col)) = row_agent {
                        if span_start_char.is_none() && col >= start_col {
                            span_start_char = Some(char_count);
                        }
                        if let Some(ec) = end_col
                            && span_end_char.is_none()
                            && col >= ec
                        {
                            span_end_char = Some(char_count);
                        }
                    }
                    if cursor_here && col == cursor_col {
                        cursor_char = Some(char_count);
                        cursor_row = Some(row_idx);
                        cursor_here = false;
                    }
                    let wide = cell
                        .raw_cell()
                        .and_then(VtCell::wide)
                        .unwrap_or(CellWide::Narrow);
                    col += 1;
                    if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                        continue;
                    }

                    let before = text.len();
                    let _ = cell.graphemes_utf8(&mut text);
                    if text.len() == before {
                        text.push(' ');
                        char_count = char_count.saturating_add(1);
                        continue;
                    }

                    let added = &text[before..];
                    let added_chars = u32::try_from(added.chars().count()).unwrap_or(u32::MAX);
                    let is_non_space = added != " ";
                    let has_visible = added.chars().any(|c| !c.is_whitespace());

                    if (fg.is_none() || bg.is_none()) && is_non_space {
                        let has_styling = cell.has_styling().unwrap_or(false);
                        if has_styling || osc_fore.is_some() || osc_back.is_some() {
                            let inverse = has_styling && cell.style().is_ok_and(|s| s.inverse);
                            let cell_fore = cell.fg_color().ok().flatten().or(osc_fore);
                            let cell_back = cell.bg_color().ok().flatten().or(osc_back);
                            if fg.is_none() {
                                fg = if inverse { cell_back } else { cell_fore }.map(rgb_to_u32);
                            }
                            if bg.is_none() {
                                bg = if inverse { cell_fore } else { cell_back }.map(rgb_to_u32);
                            }
                        }
                    }

                    char_count = char_count.saturating_add(added_chars);
                    if has_visible {
                        trimmed_bytes = text.len();
                        trimmed_chars = char_count;
                    }
                }
                if cursor_here && cursor_col >= col {
                    cursor_char = Some(char_count);
                    cursor_row = Some(row_idx);
                }
            }

            if !wrapped && trimmed_bytes < text.len() {
                let tail_cursor = if cursor_row == Some(row_idx) {
                    cursor_char
                } else {
                    None
                };
                text.truncate(trimmed_bytes);
                // Preserve trailing spaces up to the cursor column so space/backspace
                // echoes remain visible across frames.
                if let Some(cc) = tail_cursor
                    && cc > trimmed_chars
                {
                    for _ in 0..(cc - trimmed_chars) {
                        text.push(' ');
                    }
                }
            }

            // Skip leading blank history rows in live snapshots.
            if live && rows.is_empty() && text.is_empty() {
                continue;
            }
            let agent_span = row_agent.and_then(|(span_start_y, _, _)| {
                let final_chars = u32::try_from(text.chars().count()).unwrap_or(u32::MAX);
                let mut start_ch = span_start_char.unwrap_or(final_chars).min(final_chars);
                let end_ch = span_end_char.unwrap_or(final_chars).min(final_chars);
                // Keep PS2 continuation prompts (`> `) uncolored on multi-line / heredoc rows.
                if screen_row > span_start_y && !is_wrap_continuation && text.starts_with("> ") {
                    start_ch = start_ch.max(2);
                }
                (start_ch < end_ch).then_some((start_ch, end_ch))
            });
            rows.push(ScreenRow {
                text,
                fg,
                bg,
                wrapped,
                agent_span,
            });
        }
    }

    let _ = snapshot.clean();
    if rows.is_empty() {
        cursor_row = None;
        cursor_char = None;
    }

    ScreenSnapshot {
        rows,
        cursor_row,
        cursor_char,
        cursor_style,
        application_cursor,
        bracketed_paste,
        // Filled by `SessionCtx::emit_screen` from the raw-byte meter; the
        // snapshot builder itself knows nothing about garbled detection.
        garbled: duthub_core::ipc::GarbledStats::default(),
        baud_override: None,
        // Filled by `TerminalEmulator::snapshot_scrollback` for live snapshots.
        terminal_context: None,
    }
}

/// Format a rendered VT100 [`ScreenSnapshot`] as plain text for Agent screen inspection.
///
/// Trims trailing horizontal whitespace from each row and removes trailing blank lines
/// while preserving internal vertical spacing.
#[must_use]
#[optimize(speed)]
pub fn render_screen_text(screen: &ScreenSnapshot) -> String {
    let mut lines: Vec<&str> = screen.rows.iter().map(|row| row.text.trim_end()).collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

enum VtCmd {
    Feed {
        bytes: Vec<u8>,
    },
    FeedSync {
        bytes: Vec<u8>,
        reply: oneshot::Sender<()>,
    },
    FeedAndSnapshot {
        bytes: Vec<u8>,
        max_rows: usize,
        reply: oneshot::Sender<Option<ScreenSnapshot>>,
    },
    TickSnapshot {
        now: Instant,
        dirty: bool,
        max_rows: usize,
        reply: oneshot::Sender<Option<ScreenSnapshot>>,
    },
    Resize {
        grid: TermGrid,
    },
    ResetAndSnapshot {
        max_rows: usize,
        reply: oneshot::Sender<ScreenSnapshot>,
    },
    PrintAnnotation {
        text: String,
    },
    ClearContext,
    BeginAgentCommand {
        command_text: String,
    },
    CancelPendingAgentCommand,
    ReadHistory {
        skip: usize,
        reply: oneshot::Sender<TerminalHistoryPage>,
    },
}

/// `Send` handle owning a [`TerminalEmulator`] on a dedicated OS thread.
///
/// Dropping this handle closes the command channel so the worker thread exits
/// deterministically without blocking an async executor.
pub struct VtActor {
    tx: Option<mpsc::Sender<VtCmd>>,
    #[cfg(test)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl fmt::Debug for VtActor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VtActor")
            .field("active", &self.tx.is_some())
            .finish_non_exhaustive()
    }
}

impl VtActor {
    /// Spawn a dedicated worker thread owning a [`TerminalEmulator`].
    #[must_use]
    pub fn spawn(scrollback_rows: usize) -> Self {
        Self::spawn_inner(
            scrollback_rows,
            None,
            &Arc::new(AtomicU8::new(0)),
            &Arc::new(AtomicU64::new(0)),
        )
    }

    /// Spawn a dedicated worker thread and return a bounded receiver for
    /// allowlisted VT100 query replies (e.g., CPR for `resize`).
    #[must_use]
    pub fn spawn_with_replies(scrollback_rows: usize) -> (Self, mpsc::Receiver<Vec<u8>>) {
        Self::spawn_with_replies_and_protocol(
            scrollback_rows,
            &Arc::new(AtomicU8::new(0)),
            &Arc::new(AtomicU64::new(0)),
        )
    }

    /// Spawn a dedicated worker thread sharing `semantic_shell_protocol` and
    /// `clear_context_epoch` with the session handle.
    #[must_use]
    pub(crate) fn spawn_with_replies_and_protocol(
        scrollback_rows: usize,
        semantic_shell_protocol: &Arc<AtomicU8>,
        clear_context_epoch: &Arc<AtomicU64>,
    ) -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (reply_tx, reply_rx) = mpsc::channel(MAX_PENDING_PTY_WRITES);
        (
            Self::spawn_inner(
                scrollback_rows,
                Some(reply_tx),
                semantic_shell_protocol,
                clear_context_epoch,
            ),
            reply_rx,
        )
    }

    fn spawn_inner(
        scrollback_rows: usize,
        pty_reply_tx: Option<mpsc::Sender<Vec<u8>>>,
        semantic_shell_protocol: &Arc<AtomicU8>,
        clear_context_epoch: &Arc<AtomicU64>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<VtCmd>(VT_ACTOR_QUEUE_CAPACITY);
        let proto_for_thread = Arc::clone(semantic_shell_protocol);
        let clear_epoch_for_thread = Arc::clone(clear_context_epoch);
        let thread = std::thread::Builder::new()
            .name("duthub-vt".to_owned())
            .spawn(move || {
                let mut emu = TerminalEmulator::with_scrollback(scrollback_rows);
                let mut applied_clear_epoch = clear_epoch_for_thread.load(Ordering::Acquire);
                let sync_clear_epoch = |emu: &mut TerminalEmulator, applied: &mut u64| {
                    let latest = clear_epoch_for_thread.load(Ordering::Acquire);
                    if latest != *applied {
                        emu.clear_context();
                        let _ = emu.take_pty_writes();
                        proto_for_thread.store(0, Ordering::Release);
                        *applied = latest;
                    }
                };
                let publish_proto = |emu: &mut TerminalEmulator, applied: &mut u64| {
                    let latest = clear_epoch_for_thread.load(Ordering::Acquire);
                    if latest != *applied {
                        emu.clear_context();
                        let _ = emu.take_pty_writes();
                        proto_for_thread.store(0, Ordering::Release);
                        *applied = latest;
                        return;
                    }
                    let encoded = emu
                        .semantic_shell_protocol()
                        .map_or(0, SemanticProtocol::to_u8);
                    proto_for_thread.store(encoded, Ordering::Release);
                };
                let forward_pty_writes = |emu: &mut TerminalEmulator| {
                    if let Some(reply_tx) = &pty_reply_tx {
                        for reply_bytes in emu.take_pty_writes() {
                            match reply_tx.try_send(reply_bytes) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    tracing::debug!("VT100 reply queue full; dropped query reply");
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            }
                        }
                    }
                };
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        VtCmd::Feed { bytes } => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            emu.feed(&bytes);
                            publish_proto(&mut emu, &mut applied_clear_epoch);
                            forward_pty_writes(&mut emu);
                        }
                        VtCmd::FeedSync { bytes, reply } => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            emu.feed(&bytes);
                            publish_proto(&mut emu, &mut applied_clear_epoch);
                            forward_pty_writes(&mut emu);
                            // Receiver may already be dropped if caller cancelled.
                            let _ = reply.send(());
                        }
                        VtCmd::FeedAndSnapshot {
                            bytes,
                            max_rows,
                            reply,
                        } => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            emu.feed(&bytes);
                            publish_proto(&mut emu, &mut applied_clear_epoch);
                            forward_pty_writes(&mut emu);
                            let snap =
                                (!emu.is_sync_active()).then(|| emu.snapshot_scrollback(max_rows));
                            // Receiver may already be dropped if caller cancelled.
                            drop(reply.send(snap));
                        }
                        VtCmd::TickSnapshot {
                            now,
                            dirty,
                            max_rows,
                            reply,
                        } => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            let flushed = emu.flush_expired_sync(now);
                            let snap = ((dirty || flushed) && !emu.is_sync_active())
                                .then(|| emu.snapshot_scrollback(max_rows));
                            // Receiver may already be dropped if caller cancelled.
                            drop(reply.send(snap));
                        }
                        VtCmd::Resize { grid } => emu.resize(grid),
                        VtCmd::ResetAndSnapshot { max_rows, reply } => {
                            emu.reset();
                            applied_clear_epoch = clear_epoch_for_thread.load(Ordering::Acquire);
                            proto_for_thread.store(0, Ordering::Release);
                            // Receiver may already be dropped if caller cancelled.
                            drop(reply.send(emu.snapshot_scrollback(max_rows)));
                        }
                        VtCmd::PrintAnnotation { text } => emu.print_annotation(&text),
                        VtCmd::ClearContext => {
                            emu.clear_context();
                            let _ = emu.take_pty_writes();
                            applied_clear_epoch = clear_epoch_for_thread.load(Ordering::Acquire);
                            proto_for_thread.store(0, Ordering::Release);
                        }
                        VtCmd::BeginAgentCommand { command_text } => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            emu.begin_agent_command(&command_text);
                            publish_proto(&mut emu, &mut applied_clear_epoch);
                        }
                        VtCmd::CancelPendingAgentCommand => {
                            sync_clear_epoch(&mut emu, &mut applied_clear_epoch);
                            emu.cancel_pending_agent_command();
                        }
                        VtCmd::ReadHistory { skip, reply } => {
                            if !reply.is_closed() {
                                // Receiver may already be dropped if caller cancelled.
                                drop(reply.send(emu.snapshot_history(skip)));
                            }
                        }
                    }
                }
            })
            .expect("spawning duthub-vt worker thread succeeds");
        #[cfg(not(test))]
        drop(thread);
        Self {
            tx: Some(tx),
            #[cfg(test)]
            thread: Some(thread),
        }
    }

    async fn send(&self, cmd: VtCmd) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        if tx.send(cmd).await.is_ok() {
            true
        } else {
            tracing::debug!("duthub-vt worker channel closed");
            false
        }
    }

    /// Feed raw bytes without capturing a snapshot.
    pub async fn feed(&self, bytes: Vec<u8>) {
        if !self.send(VtCmd::Feed { bytes }).await {
            tracing::debug!("Dropped VtCmd::Feed after worker shutdown");
        }
    }

    /// Feed raw bytes and wait until the VT thread has updated `semantic_shell_protocol`.
    pub async fn feed_sync(&self, bytes: Vec<u8>) {
        let (reply, rx) = oneshot::channel();
        if self.send(VtCmd::FeedSync { bytes, reply }).await && rx.await.is_err() {
            tracing::debug!("VtCmd::FeedSync reply dropped by worker");
        }
    }

    /// Feed raw bytes and capture a snapshot unless Mode 2026 is holding output.
    pub async fn feed_and_snapshot(
        &self,
        bytes: Vec<u8>,
        max_rows: usize,
    ) -> Option<ScreenSnapshot> {
        let (reply, rx) = oneshot::channel();
        if !self
            .send(VtCmd::FeedAndSnapshot {
                bytes,
                max_rows,
                reply,
            })
            .await
        {
            return None;
        }
        rx.await.ok().flatten()
    }

    /// Flush expired Mode 2026 holds and emit a snapshot when dirty or newly released.
    pub async fn tick_snapshot(
        &self,
        now: Instant,
        dirty: bool,
        max_rows: usize,
    ) -> Option<ScreenSnapshot> {
        let (reply, rx) = oneshot::channel();
        if !self
            .send(VtCmd::TickSnapshot {
                now,
                dirty,
                max_rows,
                reply,
            })
            .await
        {
            return None;
        }
        rx.await.ok().flatten()
    }

    /// Resize the emulator grid.
    pub async fn resize(&self, grid: TermGrid) {
        if !self.send(VtCmd::Resize { grid }).await {
            tracing::debug!("Dropped VtCmd::Resize after worker shutdown");
        }
    }

    /// Reset the emulator and return a fresh snapshot.
    pub async fn reset_and_snapshot(&self, max_rows: usize) -> ScreenSnapshot {
        let (reply, rx) = oneshot::channel();
        if !self.send(VtCmd::ResetAndSnapshot { max_rows, reply }).await {
            return ScreenSnapshot::default();
        }
        rx.await.unwrap_or_default()
    }

    /// Print a sanitized local annotation line on the emulator grid.
    pub async fn print_annotation(&self, text: String) {
        if !self.send(VtCmd::PrintAnnotation { text }).await {
            tracing::debug!("Dropped VtCmd::PrintAnnotation after worker shutdown");
        }
    }

    /// Clear tracked OSC 3008 / OSC 133 semantic context without clearing visible screen contents.
    pub async fn clear_context(&self) {
        if !self.send(VtCmd::ClearContext).await {
            tracing::debug!("Dropped VtCmd::ClearContext after worker shutdown");
        }
    }

    /// Anchor the start of a newly dispatched Agent command at the current cursor.
    pub async fn begin_agent_command(&self, command_text: String) {
        if !self.send(VtCmd::BeginAgentCommand { command_text }).await {
            tracing::debug!("Dropped VtCmd::BeginAgentCommand after worker shutdown");
        }
    }

    /// Cancel an open pending Agent command span without tripping the fallback breaker.
    pub async fn cancel_pending_agent_command(&self) {
        if !self.send(VtCmd::CancelPendingAgentCommand).await {
            tracing::debug!("Dropped VtCmd::CancelPendingAgentCommand after worker shutdown");
        }
    }

    /// Request a bounded scrollback history page.
    pub async fn read_history(&self, skip: usize, reply: oneshot::Sender<TerminalHistoryPage>) {
        if !self.send(VtCmd::ReadHistory { skip, reply }).await {
            tracing::debug!("Dropped VtCmd::ReadHistory after worker shutdown");
        }
    }

    /// Close the channel and wait for the worker thread to exit.
    #[cfg(test)]
    pub fn shutdown(mut self) {
        self.tx = None;
        if let Some(handle) = self.thread.take() {
            handle.join().expect("duthub-vt thread exits cleanly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn history_pages_reach_rows_older_than_the_live_frame() {
        let mut term = TerminalEmulator::with_scrollback(SCROLLBACK_HISTORY);
        for line in 0..(2 * HISTORY_PAGE_ROWS + 17) {
            term.feed(format!("{line:05}\r\n").as_bytes());
        }

        let live = term.snapshot_scrollback(HISTORY_PAGE_ROWS);
        assert_eq!(live.rows.len(), HISTORY_PAGE_ROWS);
        assert!(!live.rows.iter().any(|row| row.text == "00000"));

        let first = term.snapshot_history(live.rows.len());
        assert_eq!(first.screen.rows.len(), HISTORY_PAGE_ROWS);
        assert!(first.earlier > 0);
        assert_eq!(first.screen.cursor_row, None);

        let oldest = term.snapshot_history(first.skip + first.screen.rows.len());
        assert_eq!(oldest.screen.rows[0].text, "00000");
        assert_eq!(oldest.earlier, 0);
        assert_eq!(
            term.snapshot_history(SCROLLBACK_HISTORY).screen.rows,
            [] as [ScreenRow; 0]
        );
    }

    #[test]
    fn serial_prompt_replay_keeps_spaces_and_erases_at_the_cursor() {
        let mut terminal = TerminalEmulator::with_scrollback(SCROLLBACK_HISTORY);
        for _ in 0..(HISTORY_PAGE_ROWS + 32) {
            terminal.feed(b"previous serial output\r\n");
        }
        for chunk in [
            b"\r\n\x1b[?2004l\r".as_slice(),
            b"\x1b[?2004hroot@fixture:~# ",
            b"ab",
        ] {
            terminal.feed(chunk);
        }
        for (key_echo, expected) in [
            (b" ".as_slice(), "root@fixture:~# ab "),
            (b"\x08 \x08".as_slice(), "root@fixture:~# ab"),
        ] {
            terminal.feed(key_echo);
            let frame = terminal.snapshot_scrollback(LIVE_SNAPSHOT_ROW_CAP);
            assert_eq!(frame.rows.len(), LIVE_SNAPSHOT_ROW_CAP);
            assert_eq!(
                frame.rows[frame.cursor_row.unwrap() as usize].text,
                expected
            );
            assert_eq!(
                frame.cursor_char,
                Some(u32::try_from(expected.len()).unwrap())
            );
            assert!(frame.bracketed_paste);
        }
    }

    #[test]
    #[ignore = "manual comparison of snapshot budgets on the local machine"]
    fn measure_snapshot_cost_with_long_scrollback() {
        let mut terminal = TerminalEmulator::with_scrollback(SCROLLBACK_HISTORY);
        for line in 0..10_000 {
            terminal.feed(format!("serial output {line:05}\r\n").as_bytes());
        }
        for rows in [HISTORY_PAGE_ROWS, LIVE_SNAPSHOT_ROW_CAP] {
            let mut samples: Vec<_> = (0..64)
                .map(|_| {
                    let started = Instant::now();
                    std::hint::black_box(terminal.snapshot_scrollback(rows));
                    started.elapsed()
                })
                .collect();
            samples.sort_unstable();
            println!(
                "{rows} rows: median {:.2} ms, p95 {:.2} ms",
                samples[32].as_secs_f64() * 1000.0,
                samples[60].as_secs_f64() * 1000.0
            );
        }
    }

    #[test]
    fn reset_recovers_from_fullscreen_state_and_an_unfinished_escape_sequence() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(82, 19), SCROLLBACK_HISTORY);
        term.feed(b"old shell\r\n\x1b[?1049h\x1b[?25l\x1b[?1h\x1b[?2004h\x1b[31mtop");
        assert!(term.in_alt_screen());
        let before = term.snapshot();
        assert!(before.application_cursor && before.bracketed_paste);
        assert!(before.cursor_row.is_none());
        term.feed(b"\x1b]0;unfinished title");

        term.reset();
        assert_eq!((term.columns(), term.screen_lines()), (82, 19));
        assert!(!term.in_alt_screen());
        assert_eq!(term.snapshot().rows, [] as [ScreenRow; 0]);

        term.feed(b"fresh shell");
        let after = term.snapshot();
        assert!(!after.application_cursor && !after.bracketed_paste);
        assert_eq!(after.rows[0].text, "fresh shell");
        assert_eq!(after.rows[0].fg, None);
        assert_eq!(after.cursor_row, Some(0));
        assert_eq!(after.cursor_char, Some(11));
    }

    #[test]
    fn annotation_takes_its_own_line_and_leaves_the_cursor_at_column_zero() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 6), SCROLLBACK_HISTORY);
        term.feed(b"root@board:~# ");
        term.print_annotation("[TX] uname -a\\r");
        let first = term.snapshot();
        assert_eq!(first.rows[0].text, "root@board:~#");
        assert_eq!(first.rows[1].text, "[TX] uname -a\\r");
        assert_eq!((first.cursor_row, first.cursor_char), (Some(2), Some(0)));

        term.feed(b"uname -a\r\nLinux board\r\n");
        term.print_annotation("[TX] ^C");
        let second = term.snapshot();
        assert_eq!(
            second
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            [
                "root@board:~#",
                "[TX] uname -a\\r",
                "uname -a",
                "Linux board",
                "[TX] ^C",
                "",
            ]
        );
        assert_eq!((second.cursor_row, second.cursor_char), (Some(5), Some(0)));
    }

    #[test]
    fn annotation_does_not_corrupt_in_progress_device_csi() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 6), SCROLLBACK_HISTORY);
        term.feed(b"\x1b[31");
        term.print_annotation("[TX] help\\r");
        term.feed(b"mred\r\n");

        let screen = term.snapshot();
        assert_eq!(screen.rows[0].text, "[TX] help\\r");
        assert_eq!(screen.rows[1].text, "red");
        assert!(screen.rows[1].fg.is_some());
    }

    #[test]
    fn annotation_does_not_corrupt_in_progress_device_osc() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 6), SCROLLBACK_HISTORY);
        term.feed(b"\x1b]0;win");
        term.print_annotation("[TX] ls");
        term.feed(b"title\x07ok\r\n");

        let screen = term.snapshot();
        let texts: Vec<&str> = screen
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(texts, ["[TX] ls", "ok"]);
    }

    #[test]
    fn annotation_cannot_inject_ansi_clear_screen() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 6), SCROLLBACK_HISTORY);
        term.feed(b"boot ok\r\n");
        term.print_annotation("[TX] \x1b[2J");

        let screen = term.snapshot();
        assert_eq!(screen.rows[0].text, "boot ok");
        assert_eq!(screen.rows[1].text, "[TX] ^[[2J");
    }

    #[test]
    fn synchronized_output_recovers_when_the_end_sequence_is_missing() {
        let mut term = TerminalEmulator::new();
        term.feed(b"first\r\n\x1b[?2026hbuffered");
        assert!(term.is_sync_active());
        let deadline = term.sync_deadline().expect("sync deadline is armed");
        assert!(
            !term.flush_expired_sync(
                deadline
                    .checked_sub(Duration::from_millis(1))
                    .expect("sub 1ms")
            )
        );
        assert!(term.is_sync_active());

        assert!(term.flush_expired_sync(deadline));
        assert!(!term.is_sync_active());
        assert!(!term.flush_expired_sync(deadline));
        term.feed(b"\r\nnext");
        let snapshot = term.snapshot();
        let lines: Vec<_> = snapshot.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(&lines[..3], ["first", "buffered", "next"]);

        // ESU clears sync hold immediately.
        term.feed(b"\x1b[?2026hhold");
        assert!(term.is_sync_active());
        term.feed(b"\x1b[?2026l");
        assert!(!term.is_sync_active());
    }

    #[test]
    fn snapshots_include_terminal_input_modes() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b[?1h\x1b[?2004h");
        let screen = term.snapshot();
        assert!(screen.application_cursor && screen.bracketed_paste);
        term.feed(b"\x1b[?1l\x1b[?2004l");
        let screen = term.snapshot();
        assert!(!screen.application_cursor && !screen.bracketed_paste);
    }

    #[test]
    fn term_simulator_renders_remote_echo_and_sgr_colors() {
        let mut term = TerminalEmulator::new();
        term.feed(b"root@rk3576:~# echo hi\r\nhi\r\n\x1b[31mred\x1b[0m");
        let snap = term.snapshot();
        assert!(
            snap.rows
                .iter()
                .any(|r| r.text.contains("root@rk3576:~# echo hi")),
            "echoed line must be present in grid: {:?}",
            snap.rows
        );
        assert!(snap.rows.iter().any(|r| r.text.contains("hi")));
        let red = snap
            .rows
            .iter()
            .find(|r| r.text.contains("red"))
            .expect("ANSI output row should exist");
        assert_eq!(
            red.fg,
            Some(0x00cc_6666),
            "SGR 31 must map to red foreground"
        );
        assert!(
            snap.cursor_row.is_some() && snap.cursor_char.is_some(),
            "cursor must be positioned at prompt"
        );
    }

    #[test]
    fn term_simulator_handles_clear_and_cursor_positioning() {
        let mut term = TerminalEmulator::new();
        term.feed(b"line-one\r\nline-two\r\n\x1b[2J\x1b[Hfresh");
        let snap = term.snapshot();
        let fresh_idx = snap
            .rows
            .iter()
            .position(|r| r.text.contains("fresh"))
            .expect("new text must be visible after clear");
        assert_eq!(snap.cursor_row, Some(u32::try_from(fresh_idx).unwrap()));
        assert_eq!(snap.cursor_char, Some(5), "cursor should follow \"fresh\"");
    }

    #[test]
    fn term_simulator_keeps_scrollback_history() {
        let mut term = TerminalEmulator::new();
        let mut stream = Vec::new();
        for i in 0..DEFAULT_ROWS + 20 {
            stream.extend_from_slice(format!("row-{i:04}\r\n").as_bytes());
        }
        term.feed(&stream);
        let snap = term.snapshot();
        assert!(
            snap.rows.len() > DEFAULT_ROWS,
            "snapshot must include scrollback history rows"
        );
        assert!(
            snap.rows.iter().any(|r| r.text.contains("row-0000")),
            "earliest row must remain within history limit: {:?}",
            snap.rows.first()
        );
        assert!(
            snap.rows
                .iter()
                .any(|r| r.text.contains(&format!("row-{:04}", DEFAULT_ROWS + 19))),
            "latest row must be present"
        );
    }

    #[test]
    fn indexed_and_spec_colors_resolve() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b[38;5;196mA\x1b[0m\r\n\x1b[38;2;18;255;52mB");
        let snap = term.snapshot();
        let row = snap.rows.iter().find(|r| r.text.contains('A')).unwrap();
        assert_eq!(row.fg, Some(0x00ff_0000), "indexed 196 -> color cube red");
        let row = snap.rows.iter().find(|r| r.text.contains('B')).unwrap();
        assert_eq!(row.fg, Some(0x0012_ff34), "SGR 38;2 direct RGB");
    }

    #[test]
    fn hidden_cursor_is_absent() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b[?25lhide");
        let snap = term.snapshot();
        assert!(
            snap.cursor_row.is_none(),
            "hidden cursor must not report coordinates"
        );
        assert!(snap.rows.iter().any(|r| r.text.contains("hide")));
    }

    #[test]
    fn trailing_space_before_cursor_stays_in_snapshot() {
        let mut term = TerminalEmulator::new();
        term.feed(b"abc");
        term.feed(b" ");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "abc ", "trailing space preserved");
        assert_eq!(
            snap.cursor_char,
            Some(4),
            "cursor advances past trailing space"
        );
    }

    #[test]
    fn backspace_echo_keeps_cursor_on_erased_cell() {
        let mut term = TerminalEmulator::new();
        term.feed(b"abc\x08 \x08");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "ab");
        assert_eq!(snap.cursor_char, Some(2));
    }

    #[test]
    fn rows_without_cursor_tail_are_trimmed() {
        let mut term = TerminalEmulator::new();
        term.feed(b"line1  \r\nabc  \x1b[2D");
        let snap = term.snapshot();
        assert_eq!(
            snap.rows[0].text, "line1",
            "non-cursor row trims trailing blanks"
        );
        assert_eq!(snap.rows[1].text, "abc");
        assert_eq!(
            snap.cursor_char,
            Some(3),
            "mid-line cursor offset unchanged"
        );
    }

    #[test]
    fn multibyte_tail_boundary_uses_char_offsets() {
        let mut term = TerminalEmulator::new();
        term.feed("中文".as_bytes());
        term.feed(b" ");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "中文 ");
        assert_eq!(
            snap.cursor_char,
            Some(3),
            "wide chars count as 1 char per offset"
        );
    }

    #[test]
    fn snapshot_carries_only_device_bytes_without_local_fabrication() {
        let mut term = TerminalEmulator::new();
        assert!(
            term.snapshot().rows.is_empty(),
            "snapshot must be empty before the device sends any bytes"
        );
        term.feed(b"\x1b[32mroot@board:~#\x1b[0m ");
        let snap = term.snapshot();
        let texts: Vec<&str> = snap
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(
            &texts[..],
            ["root@board:~# "],
            "snapshot must carry only device bytes (trailing space kept at cursor): {:?}",
            snap.rows
        );
        assert_eq!(
            snap.rows[0].fg,
            Some(0x00b5_bd68),
            "SGR 32 -> palette green"
        );
        assert_eq!(snap.cursor_row, Some(0));
        assert_eq!(
            snap.cursor_char,
            Some(14),
            "cursor stops after prompt space"
        );
    }

    #[test]
    fn device_echo_prompt_color_and_cursor_are_carried_by_simulator() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b[32mroot@rk3576:~#\x1b[0m ");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@rk3576:~# ");
        assert_eq!(
            snap.rows[0].fg,
            Some(0x00b5_bd68),
            "prompt SGR 32 -> palette green"
        );
        assert_eq!(snap.cursor_row, Some(0));
        assert_eq!(
            snap.cursor_char,
            Some(15),
            "cursor stops after prompt space"
        );

        term.feed(b"l");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@rk3576:~# l");
        term.feed(b"s");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@rk3576:~# ls");
        assert_eq!(
            snap.cursor_char,
            Some(17),
            "cursor advances with device echo"
        );

        term.feed(b"\r\n\x1b[31mERR: not found\x1b[0m\r\n\x1b[32mroot@rk3576:~#\x1b[0m ");
        let snap = term.snapshot();
        let texts: Vec<&str> = snap
            .rows
            .iter()
            .map(|r| r.text.as_str())
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(
            &texts[..],
            ["root@rk3576:~# ls", "ERR: not found", "root@rk3576:~# "],
            "echo row, output row, and new prompt must appear in order: {:?}",
            snap.rows
        );
        assert_eq!(snap.rows[1].fg, Some(0x00cc_6666), "SGR 31 -> palette red");
        let cursor_row = snap
            .cursor_row
            .expect("cursor must be visible at input prompt") as usize;
        assert!(
            snap.rows[cursor_row].text.contains("root@rk3576:~#"),
            "cursor row must be the prompt row in the snapshot: {:?}",
            snap.rows[cursor_row]
        );
        assert_eq!(
            snap.cursor_char,
            Some(15),
            "cursor waits for input after prompt"
        );
    }

    #[test]
    fn space_and_backspace_keystroke_frames_differ_in_snapshot() {
        let mut term = TerminalEmulator::new();
        term.feed(b"abc");
        let before_space = term.snapshot();
        assert_eq!(before_space.rows[0].text, "abc");
        assert_eq!(before_space.cursor_char, Some(3));
        term.feed(b" ");
        let after_space = term.snapshot();
        assert_eq!(
            after_space.rows[0].text, "abc ",
            "trailing space must be kept up to cursor column"
        );
        assert_eq!(after_space.cursor_char, Some(4));
        assert_ne!(before_space.rows[0].text, after_space.rows[0].text);
        assert_ne!(before_space.cursor_char, after_space.cursor_char);

        term.feed(b"\x08 \x08");
        term.feed(b"d");
        let before_backspace = term.snapshot();
        assert_eq!(before_backspace.rows[0].text, "abcd");
        term.feed(b"\x08 \x08");
        let after_backspace = term.snapshot();
        assert_eq!(after_backspace.rows[0].text, "abc");
        assert_eq!(after_backspace.cursor_char, Some(3));
        assert_ne!(before_backspace.rows[0].text, after_backspace.rows[0].text);
    }

    #[test]
    fn cursor_inside_trailing_whitespace_keeps_up_to_cursor_and_trims_beyond() {
        let mut term = TerminalEmulator::new();
        term.feed(b"ab    ");
        term.feed(b"\x1b[2D");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "ab  ");
        assert_eq!(snap.cursor_char, Some(4));
    }

    #[test]
    fn only_cursor_row_keeps_trailing_whitespace() {
        let mut term = TerminalEmulator::new();
        term.feed(b"aa  \r\nbb  ");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "aa");
        assert_eq!(snap.rows[1].text, "bb  ");
        assert_eq!(snap.cursor_row, Some(1));
        assert_eq!(snap.cursor_char, Some(4));
    }

    #[test]
    fn wide_char_row_cursor_deep_in_whitespace_uses_char_offsets() {
        let mut term = TerminalEmulator::new();
        term.feed("中文".as_bytes());
        term.feed(b"\x1b[2C");
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "中文  ");
        assert_eq!(snap.cursor_char, Some(4));
    }

    #[test]
    fn vt_actor_is_send_and_drops_cleanly() {
        fn assert_send<T: Send>() {}
        assert_send::<VtActor>();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");
        rt.block_on(async {
            let actor = VtActor::spawn(1_000);
            let snap = actor
                .feed_and_snapshot(b"\x1b[32mhello\x1b[0m\r\n".to_vec(), SNAPSHOT_MAX_ROWS)
                .await
                .expect("snapshot emitted when sync inactive");
            assert_eq!(snap.rows[0].text, "hello");
            assert_eq!(snap.rows[0].fg, Some(0x00b5_bd68));

            let (tx, rx) = oneshot::channel();
            actor.read_history(0, tx).await;
            let page = rx.await.expect("history reply received");
            assert_ne!(page.screen.rows, [] as [ScreenRow; 0]);

            actor.shutdown();
        });
    }

    #[test]
    fn kitty_graphics_file_and_temp_file_are_disabled() {
        let mut term = TerminalEmulator::new();
        assert_eq!(term.term.kitty_image_storage_limit(), Ok(0));
        assert_eq!(term.term.is_kitty_image_from_file_allowed(), Ok(false));
        assert_eq!(term.term.kitty_image_temp_file_dir(), Ok(None));
        assert_eq!(
            term.term.is_kitty_image_from_shared_mem_allowed(),
            Ok(false)
        );

        let temp = tempfile::NamedTempFile::new().expect("create temp file");
        let path_bytes = temp.path().to_string_lossy();
        let encoded = base64::engine::general_purpose::STANDARD.encode(path_bytes.as_bytes());
        let apc_temp = format!("\x1b_Ga=T,f=100,t=t;{encoded}\x1b\\");
        let apc_file = format!("\x1b_Ga=T,f=100,t=f;{encoded}\x1b\\");
        term.feed(apc_temp.as_bytes());
        term.feed(apc_file.as_bytes());

        assert!(
            temp.path().exists(),
            "disabled Kitty graphics temp-file medium must not delete local files"
        );
        assert_eq!(term.term.kitty_image_storage_limit(), Ok(0));
    }

    #[test]
    fn osc_dynamic_palette_overrides_and_resets() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b]4;1;rgb:12/34/56\x1b\\\x1b[31mX");
        let overridden = term.snapshot();
        assert_eq!(overridden.rows[0].fg, Some(0x0012_3456));

        term.reset();
        term.feed(b"\x1b[31mY");
        let restored = term.snapshot();
        assert_eq!(restored.rows[0].fg, Some(0x00cc_6666));
    }

    #[test]
    fn combining_marks_preserve_char_offset_and_cursor() {
        let mut term = TerminalEmulator::new();
        let input = "e\u{0301}x ";
        term.feed(input.as_bytes());
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, input);
        assert_eq!(
            snap.cursor_char,
            Some(u32::try_from(input.chars().count()).unwrap())
        );
    }

    #[test]
    fn contents_formatted_and_plain_roundtrip() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(12, 6), 100);
        term.feed(b"\x1b[31mhello world!\x1b[0m");
        let plain = term.contents_plain();
        assert!(
            plain.contains("hello world!"),
            "plain export should unwrap soft-wrapped line: {plain:?}"
        );

        let vt = term.contents_formatted();
        let mut replay = TerminalEmulator::with_grid(TermGrid::new(12, 6), 100);
        replay.feed(&vt);
        let snap = replay.snapshot();
        assert!(snap.rows.iter().any(|r| r.text.contains("hello")));
        assert_eq!(snap.rows[0].fg, Some(0x00cc_6666));
    }

    #[test]
    fn decscusr_sequences_report_non_block_cursor_style() {
        let mut term = TerminalEmulator::new();
        term.feed(b"\x1b[5 q$ ");
        assert_eq!(term.snapshot().cursor_style, Some(TerminalCursorStyle::Bar));

        term.feed(b"\x1b[3 q");
        assert_eq!(
            term.snapshot().cursor_style,
            Some(TerminalCursorStyle::Underline)
        );

        term.feed(b"\x1b[0 q");
        assert_eq!(term.snapshot().cursor_style, None);
    }

    #[test]
    fn ut_snapshot_preserves_wrapped_flag_and_boundary_spaces() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(12, 6), 100);
        term.feed(b"12345678901 # [agent]");
        let snap = term.snapshot();
        assert!(
            snap.rows.len() >= 2,
            "expected soft-wrapped rows: {:?}",
            snap.rows
        );
        assert!(
            snap.rows[0].wrapped,
            "first physical row should be marked wrapped: {:?}",
            snap.rows
        );
        assert!(
            snap.rows[0].text.ends_with(' '),
            "boundary space before wrap must be preserved: {:?}",
            snap.rows[0]
        );
        assert!(
            !snap.rows[1].wrapped,
            "final physical row must not be marked wrapped: {:?}",
            snap.rows
        );
        let joined = format!("{}{}", snap.rows[0].text, snap.rows[1].text);
        assert_eq!(joined, "12345678901 # [agent]");
    }

    #[test]
    fn ut_vt_resize_cpr_and_xtwinops18_replies() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(173, 42), 100);
        term.feed(b"\x1b7\x1b[r\x1b[999;999H\x1b[6n\x1b8");
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[42;173R".to_vec()]);

        term.feed(b"\x1b[18t");
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[8;42;173t".to_vec()]);

        term.feed(b"\x1b[5n");
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[0n".to_vec()]);

        // Verify allowlist accepts well-formed DECXCPR replies when a terminal emits them.
        assert!(is_allowed_vt_reply(b"\x1b[?1;1R"));
        assert!(!is_allowed_vt_reply(b"\x1b[48;42;173;0;0t"));
        assert!(!is_allowed_vt_reply(b"\x1b]10;rgb:ff/ff/ff\x1b\\"));
        assert!(!is_allowed_vt_reply(b"\x1b[?62;22c"));

        term.resize(TermGrid::new(140, 38));
        assert!(
            term.take_pty_writes().is_empty(),
            "local resize must not emit unsolicited replies"
        );
        term.feed(b"\x1b7\x1b[r\x1b[999;999H\x1b[6n\x1b8");
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[38;140R".to_vec()]);
        term.feed(b"\x1b[18t");
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[8;38;140t".to_vec()]);
    }

    #[test]
    fn ut_vt_reply_allowlist_blocks_untrusted_queries() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(120, 36), 100);
        // Title query, DA1, XTVERSION, OSC color query, pixel size, ENQ.
        term.feed(b"\x1b[21t\x1b[c\x1b[>q\x1b]10;?\x1b\\\x1b[14t\x05");
        assert_eq!(term.take_pty_writes(), [] as [Vec<u8>; 0]);

        // Mode 2048 unsolicited resize report must remain blocked.
        term.feed(b"\x1b[?2048h");
        term.resize(TermGrid::new(100, 30));
        assert_eq!(term.take_pty_writes(), [] as [Vec<u8>; 0]);
    }

    #[test]
    fn ut_vt_actor_streams_resize_replies_nonblocking() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");
        rt.block_on(async {
            let (actor, mut replies) = VtActor::spawn_with_replies(1_000);
            actor
                .feed(b"\x1b7\x1b[r\x1b[999;999H\x1b[6n\x1b8".to_vec())
                .await;
            let got = tokio::time::timeout(Duration::from_secs(2), replies.recv())
                .await
                .expect("reply arrives promptly")
                .expect("channel open");
            assert_eq!(got, b"\x1b[30;100R");

            let _ = actor.reset_and_snapshot(SNAPSHOT_MAX_ROWS).await;
            assert!(replies.try_recv().is_err(), "reset must not emit replies");
            actor.shutdown();
        });
    }

    #[test]
    fn ut_osc3008_is_consumed_cleanly_and_stamped_on_snapshot() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(
            b"\x1b]3008;start=s1;type=shell;user=root;hostname=d13;cwd=/etc;bootid=b-1\x1b\\",
        );
        term.feed(b"hello\x1b]3008;start=c1;type=command;comm=ls\x07\r\n");
        let snap = term.snapshot();
        let text = render_screen_text(&snap);
        assert_eq!(text, "hello", "libghostty-vt must consume OSC 3008 cleanly");
        let ctx = snap
            .terminal_context
            .expect("OSC 3008 context stamped on snapshot");
        assert_eq!(ctx.kind.as_deref(), Some("command"));
        assert_eq!(ctx.user.as_deref(), Some("root"));
        assert_eq!(ctx.hostname.as_deref(), Some("d13"));
        assert_eq!(ctx.cwd.as_deref(), Some("/etc"));
        assert_eq!(ctx.boot_id.as_deref(), Some("b-1"));

        term.reset();
        assert_eq!(term.snapshot().terminal_context, None);
    }

    #[test]
    fn ut_osc3008_single_chunk_agent_command_highlights_exact_span_not_prompt_or_output() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell;user=root;hostname=d13\x1b\\root@d13:~# ");
        assert!(term.is_semantic_shell_ready());

        term.begin_agent_command("uname -a");
        // Single chunk carries echo, PS0 type=command, output, end, and next prompt.
        term.feed(
            b"uname -a\r\n\x1b]3008;start=c1;type=command;comm=uname\x1b\\Linux d13\r\n\x1b]3008;end=c1;exit=success\x1b\\root@d13:~# ",
        );
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@d13:~# uname -a");
        assert_eq!(snap.rows[0].agent_span, Some((12, 20)));
        assert_eq!(snap.rows[1].text, "Linux d13");
        assert_eq!(snap.rows[1].agent_span, None);
        assert_eq!(snap.rows[2].text, "root@d13:~# ");
        assert_eq!(snap.rows[2].agent_span, None);
        assert!(term.is_semantic_shell_ready());
    }

    #[test]
    fn ut_osc3008_late_prompt_arrival_never_highlights_prompt_prefix() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell;user=root;hostname=d13\x1b\\");
        assert!(term.is_semantic_shell_ready());

        // Agent command anchored before fragmented prompt text finished arriving.
        term.begin_agent_command("uname -a");
        term.feed(
            b"root@d13:~# uname -a\r\n\x1b]3008;start=c1;type=command\x1b\\Linux\r\n\x1b]3008;end=c1;exit=success\x1b\\",
        );
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@d13:~# uname -a");
        assert_eq!(snap.rows[0].agent_span, Some((12, 20)));
        assert_eq!(snap.rows[1].agent_span, None);
    }

    #[test]
    fn ut_osc3008_human_command_never_gets_agent_span() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell;user=root;hostname=d13\x1b\\root@d13:~# ");
        term.feed(
            b"ls -la\r\n\x1b]3008;start=c1;type=command;comm=ls\x1b\\total 0\r\n\x1b]3008;end=c1;exit=success\x1b\\root@d13:~# ",
        );
        let snap = term.snapshot();
        assert!(snap.rows.iter().all(|row| row.agent_span.is_none()));
    }

    #[test]
    fn ut_osc3008_heredoc_multiline_wide_chars_resize_and_history_preserve_agent_span() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(40, 8), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\root@d13:~# ");
        term.begin_agent_command("cat <<'EOF'\nhello 中文\nEOF");
        term.feed(
            "cat <<'EOF'\r\n> hello 中文\r\n> EOF\r\n\x1b]3008;start=c1;type=command\x1b\\hello 中文\r\n\x1b]3008;end=c1;exit=success\x1b\\"
                .as_bytes(),
        );
        // Push lines into scrollback history so the command scrolls off the live screen.
        for i in 0..20 {
            term.feed(format!("line-{i}\r\n").as_bytes());
        }
        term.resize(TermGrid::new(60, 8));
        let hist = term.snapshot_history(0);
        let r0 = hist
            .screen
            .rows
            .iter()
            .find(|r| r.text.contains("cat <<'EOF'"))
            .expect("heredoc start in history");
        assert_eq!(r0.agent_span, Some((12, 23)));
        let r1 = hist
            .screen
            .rows
            .iter()
            .find(|r| r.text.starts_with("> hello"))
            .expect("heredoc body in history");
        assert_eq!(r1.agent_span, Some((2, 10)));
        let out = hist
            .screen
            .rows
            .iter()
            .find(|r| r.text == "hello 中文")
            .expect("heredoc output in history");
        assert_eq!(out.agent_span, None);
    }

    #[test]
    fn ut_osc133_semantic_prompt_highlights_agent_command_without_osc3008_context() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]133;A\x07user@host:~$ \x1b]133;B\x07");
        assert_eq!(
            term.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc133)
        );
        assert_eq!(term.snapshot().terminal_context, None);

        term.begin_agent_command("echo ok");
        term.feed(b"echo ok\r\n\x1b]133;C\x07ok\r\n\x1b]133;D;0\x07\x1b]133;A\x07user@host:~$ \x1b]133;B\x07");
        let snap = term.snapshot();
        assert_eq!(snap.terminal_context, None);
        assert_eq!(snap.rows[0].text, "user@host:~$ echo ok");
        assert_eq!(snap.rows[0].agent_span, Some((13, 20)));
        assert_eq!(snap.rows[1].text, "ok");
        assert_eq!(snap.rows[1].agent_span, None);
    }

    #[test]
    fn ut_missing_command_start_preserves_command_highlight_without_highlighting_error_output() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\root@d13:~# ");
        assert!(term.is_semantic_shell_ready());

        term.begin_agent_command("if then");
        // Shell emits a new prompt without ever firing `type=command` (missing PS0 / syntax error).
        term.feed(
            b"if then\r\nbash: syntax error\r\n\x1b]3008;start=s1;type=shell;cwd=/root\x1b\\root@d13:~# ",
        );
        assert!(!term.is_semantic_shell_ready());
        let snap = term.snapshot();
        assert_eq!(snap.rows[0].text, "root@d13:~# if then");
        assert_eq!(snap.rows[0].agent_span, Some((12, 19)));
        assert_eq!(snap.rows[1].text, "bash: syntax error");
        assert_eq!(snap.rows[1].agent_span, None);
    }

    #[test]
    fn ut_begin_agent_command_splits_bare_cr_multiline_commands() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(80, 12), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\root@d13:~# ");
        term.begin_agent_command("echo one\recho two\r");
        let pending = term.pending_agent.as_ref().expect("pending set");
        assert_eq!(pending.expected_first_line, "echo one");
        assert_eq!(pending.expected_lines, 2);

        // Missing PS0 on multi-line command must NOT fall back to single-line span recovery.
        term.feed(b"echo one\r\n> echo two\r\none\r\ntwo\r\n\x1b]3008;start=s1;type=shell\x1b\\root@d13:~# ");
        assert!(!term.is_semantic_shell_ready());
        assert!(term.snapshot().rows.iter().all(|r| r.agent_span.is_none()));
    }

    #[test]
    fn ut_alt_screen_suppresses_agent_spans_and_ris_clears_them() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(40, 8), 100);
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\root@d13:~# ");
        term.begin_agent_command("vim a.txt");
        term.feed(b"vim a.txt\r\n\x1b]3008;start=c1;type=command\x1b\\");
        assert_eq!(term.snapshot().rows[0].agent_span, Some((12, 21)));

        // Enter alt-screen: primary-screen agent spans must not bleed onto alt-screen rows.
        term.feed(b"\x1b[?1049halt row 0");
        assert!(term.in_alt_screen());
        assert!(term.snapshot().rows.iter().all(|r| r.agent_span.is_none()));

        // Semantic events emitted while in alt-screen must not record cross-screen spans.
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\");
        term.begin_agent_command("ignored");
        assert!(term.pending_agent.is_none());

        // Leave alt-screen: primary span returns cleanly.
        term.feed(b"\x1b[?1049l");
        assert!(!term.in_alt_screen());
        assert_eq!(term.snapshot().rows[0].agent_span, Some((12, 21)));

        // RIS clears all tracked spans and pending state.
        term.feed(b"\x1bc");
        assert!(term.agent_spans.is_empty());
        assert!(term.pending_agent.is_none());
    }

    #[test]
    fn ut_agent_spans_evict_past_cap_and_handle_split_ps0_and_last_row_edge() {
        let mut term = TerminalEmulator::with_grid(TermGrid::new(20, 4), 200);
        term.feed(b"\x1b]3008;start=s1;type=shell\x1b\\");
        for i in 0..(MAX_TRACKED_AGENT_SPANS + 6) {
            let cmd = format!("c{i}");
            term.begin_agent_command(&cmd);
            // Split OSC 133;C across chunks to exercise split boundary handling.
            term.feed(format!("{cmd}\r\n\x1b]133").as_bytes());
            term.feed(b";C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        }
        assert!(term.agent_spans.len() <= MAX_TRACKED_AGENT_SPANS);

        // Last-row right-edge missed-CommandStart recovery must include the final column char.
        let mut edge = TerminalEmulator::with_grid(TermGrid::new(10, 2), 0);
        edge.feed(b"\x1b]3008;start=s1;type=shell\x1b\\$ ");
        edge.feed(b"\r\n$ ");
        edge.begin_agent_command("12345678");
        edge.feed(b"12345678\x1b]3008;start=s1;type=shell;cwd=/\x1b\\");
        let snap = edge.snapshot();
        assert_eq!(snap.rows[1].text, "$ 12345678");
        assert_eq!(snap.rows[1].agent_span, Some((2, 10)));
    }

    #[test]
    fn ut_is_allowed_vt_reply_rejects_overflow_zero_and_leading_zeros() {
        for bad in [
            b"\x1b[99999;99999R".as_slice(),
            b"\x1b[65536;1R",
            b"\x1b[0;0R",
            b"\x1b[00001;80R",
            b"\x1b[8;0;80t",
            b"\x1b[8;24;65536t",
        ] {
            assert!(!is_allowed_vt_reply(bad), "expected rejection for {bad:?}");
        }
        for good in [
            b"\x1b[0n".as_slice(),
            b"\x1b[1;1R",
            b"\x1b[65535;65535R",
            b"\x1b[?24;80R",
            b"\x1b[8;24;80t",
        ] {
            assert!(is_allowed_vt_reply(good), "expected accept for {good:?}");
        }
    }
}
