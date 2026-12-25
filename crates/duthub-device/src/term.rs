//! Terminal emulation for the serial viewport backed by `libghostty-vt`.
//!
//! Real sessions feed raw bytes to the terminal emulator's VT processor.
//! The device controls echo, prompts, and cursor movement.
//! The desktop does not synthesize local TX echo.
//! Extract visible rows and a bounded history from the terminal grid.
//! The UI replaces its previous snapshot with the one published on the event bus.
//! - Scrollback defaults to 500,000 rows and grows lazily as output arrives.
//!   Live snapshots use a separate row budget.

use std::fmt;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::render::{CellIterator, CursorVisualStyle, Overscan, RenderState, RowIterator};
use ghostty_vt::screen::{Cell as VtCell, CellWide, Screen};
use ghostty_vt::style::{Palette, RgbColor};
use ghostty_vt::terminal::{
    ClipboardWritePolicy, Event, Mode, Options as TerminalOptions, ScrollViewport, Terminal,
};
use tokio::sync::{mpsc, oneshot};

use duthub_core::ipc::{ScreenRow, ScreenSnapshot};
use duthub_core::model::TerminalCursorStyle;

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
    term.set_size_reports(false);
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
        }
    }

    /// Feed raw device/PTY bytes into the terminal emulator and drain queued events.
    #[optimize(speed)]
    pub fn feed(&mut self, bytes: &[u8]) {
        self.term.vt_write(bytes);
        self.drain_events(Instant::now());
    }

    /// Resize the terminal grid, reflowing primary screen content.
    #[optimize(speed)]
    pub fn resize(&mut self, grid: TermGrid) {
        let _ = self
            .term
            .resize(clamp_dim(grid.cols), clamp_dim(grid.rows), 0, 0);
        self.sync_started = None;
        self.drain_events(Instant::now());
    }

    /// Perform a full terminal reset (RIS), preserving dimensions, scrollback cap,
    /// default palette, and security hardening.
    pub fn reset(&mut self) {
        // Cancel any unfinished escape/OSC/DCS/UTF-8 sequence back to ground first.
        self.term.vt_write(b"\x18");
        self.term.reset();
        configure_terminal_defaults(&mut self.term, self.scrollback_rows);
        self.sync_started = None;
        self.drain_events(Instant::now());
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
        self.drain_events(Instant::now());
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
    #[tracing::instrument(name = "serial.snapshot", skip_all)]
    #[optimize(speed)]
    pub fn snapshot_scrollback(&mut self, max_rows: usize) -> ScreenSnapshot {
        self.term.scroll_viewport(ScrollViewport::Bottom);
        let screen_rows = self.screen_lines();
        let above = u16::try_from(max_rows.saturating_sub(screen_rows)).unwrap_or(u16::MAX);
        let _ = self.render_state.set_overscan(Overscan { above, below: 0 });
        extract_snapshot(
            &self.term,
            &mut self.render_state,
            &mut self.row_iter,
            &mut self.cell_iter,
            true,
            None,
        )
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

        self.term.scroll_viewport(ScrollViewport::Row(vp_top));
        let _ = self.render_state.set_overscan(Overscan { above, below: 0 });
        let screen = extract_snapshot(
            &self.term,
            &mut self.render_state,
            &mut self.row_iter,
            &mut self.cell_iter,
            false,
            Some(&(vp_top, start_idx..=end_idx)),
        );
        self.term.scroll_viewport(ScrollViewport::Bottom);
        let _ = self.render_state.set_overscan(Overscan::default());

        TerminalHistoryPage {
            screen,
            skip,
            earlier,
        }
    }

    fn drain_events(&mut self, now: Instant) {
        for event in self.term.events() {
            match event {
                Event::RenderHold(true) => {
                    self.sync_started.get_or_insert(now);
                }
                Event::RenderHold(false) => {
                    self.sync_started = None;
                }
                // Discard all other side-effect events so the queue stays bounded.
                Event::PtyWrite(_)
                | Event::Bell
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

fn extract_snapshot(
    term: &Terminal,
    render_state: &mut RenderState,
    row_iter: &mut RowIterator,
    cell_iter: &mut CellIterator,
    live: bool,
    abs_filter: Option<&(usize, RangeInclusive<usize>)>,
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
            if let Some((vp_top, wanted)) = abs_filter {
                let abs_row = i64::try_from(*vp_top).unwrap_or(i64::MAX) + i64::from(vy);
                if abs_row < 0 || !wanted.contains(&usize::try_from(abs_row).unwrap_or(usize::MAX))
                {
                    continue;
                }
            }

            let row_idx = u32::try_from(rows.len()).unwrap_or(u32::MAX);
            let wrapped = row
                .raw_row()
                .and_then(ghostty_vt::screen::Row::is_wrapped)
                .unwrap_or(false);
            let mut cursor_here = cursor_vp.is_some_and(|cv| i32::from(cv.y) == vy);
            let cursor_col = cursor_vp.map_or(0, |cv| usize::from(cv.x));

            let mut text = String::with_capacity(cols);
            let mut fg: Option<u32> = None;
            let mut bg: Option<u32> = None;
            let mut char_count: u32 = 0;
            let mut trimmed_bytes: usize = 0;
            let mut trimmed_chars: u32 = 0;

            if let Ok(mut cell_it) = cell_iter.update(row) {
                let mut col = 0usize;
                while let Some(cell) = cell_it.next() {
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
            rows.push(ScreenRow {
                text,
                fg,
                bg,
                wrapped,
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
        let (tx, mut rx) = mpsc::channel::<VtCmd>(VT_ACTOR_QUEUE_CAPACITY);
        let thread = std::thread::Builder::new()
            .name("duthub-vt".to_owned())
            .spawn(move || {
                let mut emu = TerminalEmulator::with_scrollback(scrollback_rows);
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        VtCmd::Feed { bytes } => emu.feed(&bytes),
                        VtCmd::FeedAndSnapshot {
                            bytes,
                            max_rows,
                            reply,
                        } => {
                            emu.feed(&bytes);
                            let snap =
                                (!emu.is_sync_active()).then(|| emu.snapshot_scrollback(max_rows));
                            let _ = reply.send(snap);
                        }
                        VtCmd::TickSnapshot {
                            now,
                            dirty,
                            max_rows,
                            reply,
                        } => {
                            let flushed = emu.flush_expired_sync(now);
                            let snap = ((dirty || flushed) && !emu.is_sync_active())
                                .then(|| emu.snapshot_scrollback(max_rows));
                            let _ = reply.send(snap);
                        }
                        VtCmd::Resize { grid } => emu.resize(grid),
                        VtCmd::ResetAndSnapshot { max_rows, reply } => {
                            emu.reset();
                            let _ = reply.send(emu.snapshot_scrollback(max_rows));
                        }
                        VtCmd::PrintAnnotation { text } => emu.print_annotation(&text),
                        VtCmd::ReadHistory { skip, reply } => {
                            if !reply.is_closed() {
                                let _ = reply.send(emu.snapshot_history(skip));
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
        tx.send(cmd).await.is_ok()
    }

    /// Feed raw bytes without capturing a snapshot.
    pub async fn feed(&self, bytes: Vec<u8>) {
        let _ = self.send(VtCmd::Feed { bytes }).await;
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
        let _ = self.send(VtCmd::Resize { grid }).await;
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
        let _ = self.send(VtCmd::PrintAnnotation { text }).await;
    }

    /// Request a bounded scrollback history page.
    pub async fn read_history(&self, skip: usize, reply: oneshot::Sender<TerminalHistoryPage>) {
        let _ = self.send(VtCmd::ReadHistory { skip, reply }).await;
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
}
