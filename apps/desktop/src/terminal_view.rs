//! Serial terminal buffer, scrollback freeze/prepend, selection rendering, and ANSI key mapping.
//!
//! Renders rows virtualized inside `gpui_kit::uniform_list`, applies regex prompt highlight rules,
//! search match highlights, cursor cells, and mouse text selections without duplicating snapshots.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use duthub_core::ipc::{ChunkStyle, GarbleLevel, ScreenRow, ScreenSnapshot};
use duthub_core::model::{
    CursorBlinkSpeed, CursorShader, SerialBackspace, SerialEnterEnding, SerialSettings,
    TerminalCursorStyle,
};
use duthub_proto::dto::SerialChunkDto;
use gpui_kit::{
    Animation, AnimationExt, AnyElement, BoxShadow, Div, FontWeight, Hsla, IntoElement,
    ParentElement, Pixels, Rgba, SharedString, Styled, TextRun, Window, div, ease_out_quint, point,
    px,
};
use smallvec::SmallVec;

use crate::highlight::{
    CompiledRule, LogicalLineHighlight, RowMatches, SearchStyle, active_agent_highlight,
    agent_span_row_segments_with_selection, continuation_row_segments_with_selection,
    logical_row_segments_with_selection, row_segments_with_selection, search_row, terminal_search,
};
use crate::terminal_selection::{TerminalSelection, TextPoint};
use crate::theme::{self, Palette, ThemeMode};

pub const DEFAULT_TERMINAL_FONT_SIZE: f32 = 12.5;
pub const COPY_FLASH_DURATION: Duration = Duration::from_millis(260);
const MAX_CHUNKS: usize = 2_000;
const HISTORY_OVERLAP: usize = 128;
const MAX_WRAPPED_LOGICAL_ROWS: usize = 64;
const MAX_MULTILINE_COMMAND_ROWS: usize = 16;

/// Resolved selection foreground/background colors applied in terminal rendering and preview.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionColors {
    pub fg: Option<Rgba>,
    pub bg: Rgba,
}

/// Active one-shot copy pulse overlay stored on a terminal buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyFlash {
    pub selection: TerminalSelection,
    pub generation: u64,
}

/// Per-row copy flash animation descriptor passed into segment rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyFlashVisual {
    pub generation: u64,
    pub keep_selection: bool,
}

/// Selection styling bundle passed into virtualized terminal row builders.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionVisual {
    pub colors: SelectionColors,
    pub flash: Option<CopyFlashVisual>,
}

/// Resolved terminal cursor appearance and blink/shader parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorVisual {
    pub style: TerminalCursorStyle,
    pub blink_interval_ms: Option<u32>,
    pub thickness: f32,
    pub rounded_corners: bool,
    pub shader: CursorShader,
    pub typing_solid: bool,
}

impl Default for CursorVisual {
    fn default() -> Self {
        Self {
            style: TerminalCursorStyle::Block,
            blink_interval_ms: None,
            thickness: 1.0,
            rounded_corners: false,
            shader: CursorShader::Off,
            typing_solid: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierHistory {
    Unknown,
    Available(usize),
    Exhausted,
}

impl EarlierHistory {
    #[must_use]
    pub const fn from_remaining(remaining: usize) -> Self {
        if remaining > 0 {
            Self::Available(remaining)
        } else {
            Self::Exhausted
        }
    }
}

/// Pinned live tail plus lazily loaded older history rows while scrolled up or dragging.
#[derive(Debug)]
pub struct TerminalScrollback {
    pub older: VecDeque<ScreenRow>,
    pub tail: Arc<ScreenSnapshot>,
    pub oldest_from_tail: usize,
    pub earlier: EarlierHistory,
    pub just_prepended: bool,
}

/// Unified virtual-list entry rendered by the terminal viewport.
#[derive(Debug, Clone, Copy)]
pub enum TerminalListItem<'a> {
    SnapshotRow {
        row: &'a ScreenRow,
        cursor_char: Option<u32>,
    },
    Chunk(&'a SerialChunkDto),
    PlainLine(&'a str),
}

fn split_chunk_lines(text: &str) -> Vec<String> {
    if !text.contains('\n') && !text.contains('\r') {
        return vec![text.to_owned()];
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "");
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    if normalized.ends_with('\n') && lines.len() > 1 {
        lines.pop();
    }
    lines
}

fn sanitize_single_line(text: &str) -> Cow<'_, str> {
    if !text.contains('\n') && !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.replace("\r\n", " ")
            .replace('\n', " ")
            .replace('\r', ""),
    )
}

/// Per-DUT client-side terminal viewport state mirrored from `duthubd` events and RPCs.
#[derive(Debug, Default)]
pub struct TerminalBuffer {
    pub snapshot: Option<Arc<ScreenSnapshot>>,
    pub screen_text: String,
    pub chunks: Vec<SerialChunkDto>,
    pub seq: u64,
    /// Sequence watermark fencing stale events from a previously closed session.
    pub min_seq: u64,
    /// Sequence number of the currently stored VT100 snapshot.
    pub snapshot_seq: u64,
    /// Whether the current session has displayed non-empty VT100 snapshot rows.
    pub has_screen_output: bool,
    pub output_seq: u64,
    pub last_followed_seq: u64,
    pub scroll_to_bottom_pending: bool,
    pub scrollback: Option<TerminalScrollback>,
    pub scrollback_pending: Option<uuid::Uuid>,
    pub selection: Option<TerminalSelection>,
    pub selection_anchor: Option<TextPoint>,
    pub copy_flash: Option<CopyFlash>,
    pub line_ending: &'static str,
    pub baud_draft: Option<String>,
    pub last_garbled_level: GarbleLevel,
    pub disconnected_reason: Option<String>,
    // Legacy compatibility fields retained for unit tests
    pub find_open: bool,
    pub find_query: String,
    pub find_index: usize,
}

impl TerminalBuffer {
    /// Create an empty terminal buffer defaulting to LF line ending.
    #[must_use]
    pub fn new() -> Self {
        Self {
            line_ending: "lf",
            ..Self::default()
        }
    }

    /// Reset all viewport, snapshot, chunk, scrollback, and selection state for a
    /// new session while fencing events at or below `floor_seq`.
    pub fn reset_for_new_session(&mut self, floor_seq: u64) {
        let fence = floor_seq.max(self.seq);
        self.snapshot = None;
        self.screen_text.clear();
        self.chunks.clear();
        self.scrollback = None;
        self.scrollback_pending = None;
        self.selection = None;
        self.selection_anchor = None;
        self.copy_flash = None;
        self.disconnected_reason = None;
        self.min_seq = fence;
        self.seq = fence;
        self.snapshot_seq = 0;
        self.has_screen_output = false;
        self.last_garbled_level = GarbleLevel::Clean;
        self.last_followed_seq = 0;
        self.scroll_to_bottom_pending = true;
        self.output_seq = self.output_seq.wrapping_add(1);
    }

    /// Clear displayed rows and status lines for an explicit terminal reset without
    /// resurrecting raw RX chunks when a VT100 session is active.
    pub fn reset_display(&mut self) {
        self.chunks.clear();
        self.scrollback = None;
        self.scrollback_pending = None;
        self.selection = None;
        self.selection_anchor = None;
        self.copy_flash = None;
        self.screen_text.clear();
        self.last_garbled_level = GarbleLevel::Clean;
        self.scroll_to_bottom_pending = true;
        self.output_seq = self.output_seq.wrapping_add(1);
        if self.snapshot.is_some() || self.has_screen_output {
            self.snapshot = Some(Arc::new(ScreenSnapshot::default()));
            self.has_screen_output = true;
        }
    }

    /// Push a streaming status or raw fallback chunk, deduplicating by monotonic sequence number.
    pub fn push_chunk(&mut self, seq: u64, text: &str, style: ChunkStyle) {
        if self.min_seq > 0 && seq <= self.min_seq {
            return;
        }
        if seq <= self.seq && self.chunks.iter().any(|c| c.seq == seq) {
            return;
        }
        self.seq = self.seq.max(seq);
        if self.snapshot.is_some() && style == ChunkStyle::Normal {
            return;
        }
        self.output_seq = self.output_seq.wrapping_add(1);
        let style_str = match style {
            ChunkStyle::Normal => "normal",
            ChunkStyle::Error => "error",
            ChunkStyle::Mark => "mark",
            ChunkStyle::Good => "good",
            ChunkStyle::Prompt => "prompt",
            ChunkStyle::Dim => "dim",
        };
        for line in split_chunk_lines(text) {
            self.chunks.push(SerialChunkDto {
                seq,
                style: style_str.to_owned(),
                text: line,
            });
        }
        if self.chunks.len() > MAX_CHUNKS {
            let drain = self.chunks.len() - MAX_CHUNKS;
            self.chunks.drain(..drain);
        }
    }

    /// Merge initial or backlog chunks from `session.screenFull`.
    pub fn merge_chunks(&mut self, incoming: Vec<SerialChunkDto>) {
        let mut max_seq = self.seq;
        let mut added = false;
        for chunk in incoming {
            if self.min_seq > 0 && chunk.seq <= self.min_seq {
                continue;
            }
            max_seq = max_seq.max(chunk.seq);
            if self.snapshot.is_some() && chunk.style == "normal" {
                continue;
            }
            if !self.chunks.iter().any(|c| c.seq == chunk.seq) {
                for line in split_chunk_lines(&chunk.text) {
                    self.chunks.push(SerialChunkDto {
                        seq: chunk.seq,
                        style: chunk.style.clone(),
                        text: line,
                    });
                }
                added = true;
            }
        }
        self.seq = max_seq;
        if self.chunks.len() > MAX_CHUNKS {
            let drain = self.chunks.len() - MAX_CHUNKS;
            self.chunks.drain(..drain);
        }
        if added {
            self.output_seq = self.output_seq.wrapping_add(1);
        }
    }

    /// Absorb an updated ANSI screen snapshot from daemon RPC or event stream.
    pub fn update_snapshot(&mut self, seq: u64, snapshot: ScreenSnapshot) {
        if self.min_seq > 0 && seq <= self.min_seq {
            return;
        }
        if self.snapshot.is_some() && seq < self.snapshot_seq {
            return;
        }
        self.seq = self.seq.max(seq);
        self.snapshot_seq = seq;
        self.output_seq = self.output_seq.wrapping_add(1);
        self.last_garbled_level = snapshot.garbled.level;
        if !snapshot.rows.is_empty() {
            self.has_screen_output = true;
        }
        self.chunks.retain(|c| c.style != "normal");
        self.snapshot = Some(Arc::new(snapshot));
    }

    fn older_rows(&self) -> Option<&VecDeque<ScreenRow>> {
        self.scrollback.as_ref().map(|h| &h.older)
    }

    fn terminal_tail(&self) -> Option<&ScreenSnapshot> {
        self.scrollback
            .as_ref()
            .map_or(self.snapshot.as_deref(), |h| Some(h.tail.as_ref()))
    }

    /// Number of currently displayed snapshot + loaded scrollback rows.
    #[must_use]
    pub fn displayed_rows_len(&self) -> usize {
        self.older_rows().map_or(0, VecDeque::len)
            + self.terminal_tail().map_or(0, |screen| screen.rows.len())
    }

    /// Retrieve one displayed snapshot/history row by index.
    #[must_use]
    pub fn displayed_row(&self, index: usize) -> Option<&ScreenRow> {
        if let Some(older) = self.older_rows() {
            if index < older.len() {
                return older.get(index);
            }
            return self.terminal_tail()?.rows.get(index - older.len());
        }
        self.terminal_tail()?.rows.get(index)
    }

    /// Cursor column for `displayed_row(index)` when the cursor rests on that row.
    #[must_use]
    pub fn displayed_cursor(&self, index: usize) -> Option<u32> {
        let local_idx = index.checked_sub(self.older_rows().map_or(0, VecDeque::len))?;
        let screen = self.terminal_tail()?;
        let cursor_row = usize::try_from(screen.cursor_row?).ok()?;
        screen.cursor_char.filter(|_| cursor_row == local_idx)
    }

    /// Pin the currently displayed tail so incoming frames do not jump while scrolled up or dragging.
    pub fn freeze_displayed_tail(&mut self) {
        if self.scrollback.is_none()
            && let Some(tail) = self.snapshot.as_ref()
        {
            self.scrollback = Some(TerminalScrollback {
                older: VecDeque::new(),
                tail: Arc::clone(tail),
                oldest_from_tail: tail.rows.len().saturating_sub(1),
                earlier: EarlierHistory::Unknown,
                just_prepended: false,
            });
        }
    }

    /// Next scrollback `skip` offset to request when the user scrolls past the top of the buffer.
    #[must_use]
    pub fn next_history_skip(&self) -> Option<usize> {
        match &self.scrollback {
            Some(history) => match history.earlier {
                EarlierHistory::Available(_) => {
                    Some(history.oldest_from_tail.saturating_sub(HISTORY_OVERLAP - 1))
                }
                EarlierHistory::Unknown if !history.tail.rows.is_empty() => Some(0),
                EarlierHistory::Unknown | EarlierHistory::Exhausted => None,
            },
            None if self.snapshot.as_ref().is_some_and(|s| !s.rows.is_empty()) => Some(0),
            _ => None,
        }
    }

    /// Prepend an older history page returned from `session.history`, shifting any selection.
    pub fn prepend_terminal_history(
        &mut self,
        mut screen: ScreenSnapshot,
        skip: usize,
        earlier: usize,
    ) -> usize {
        let Some(tail) = self
            .scrollback
            .as_ref()
            .map(|h| Arc::clone(&h.tail))
            .or_else(|| self.snapshot.as_ref().map(Arc::clone))
        else {
            return 0;
        };
        let oldest_from_tail = self
            .scrollback
            .as_ref()
            .map_or(tail.rows.len().saturating_sub(1), |h| h.oldest_from_tail);
        let page_oldest = skip.saturating_add(screen.rows.len().saturating_sub(1));
        let expected = page_oldest.saturating_sub(oldest_from_tail);
        let added = {
            let mut anchor: SmallVec<[&ScreenRow; 3]> = SmallVec::new();
            for idx in 0..3 {
                if let Some(row) = self.displayed_row(idx) {
                    anchor.push(row);
                }
            }
            history_prefix_len(&screen.rows, &anchor, expected).unwrap_or(0)
        };
        if added == 0 {
            let next_earlier = if page_oldest > oldest_from_tail {
                EarlierHistory::from_remaining(earlier)
            } else {
                EarlierHistory::Exhausted
            };
            if let Some(history) = &mut self.scrollback {
                history.earlier = next_earlier;
                history.oldest_from_tail = history.oldest_from_tail.max(page_oldest);
            } else if page_oldest > oldest_from_tail
                && matches!(next_earlier, EarlierHistory::Available(_))
            {
                self.scrollback = Some(TerminalScrollback {
                    older: VecDeque::new(),
                    tail,
                    oldest_from_tail: page_oldest,
                    earlier: next_earlier,
                    just_prepended: false,
                });
            }
            return 0;
        }
        screen.rows.truncate(added);
        let earlier_state = EarlierHistory::from_remaining(earlier);
        let history = self.scrollback.get_or_insert_with(|| TerminalScrollback {
            older: VecDeque::new(),
            tail,
            oldest_from_tail: page_oldest,
            earlier: earlier_state,
            just_prepended: false,
        });
        history.older.reserve(added);
        for row in screen.rows.into_iter().rev() {
            history.older.push_front(row);
        }
        history.oldest_from_tail = page_oldest;
        history.earlier = earlier_state;
        history.just_prepended = true;
        if let Some(selection) = self.selection.as_mut() {
            selection.shift_rows(added);
        }
        if let Some(anchor) = self.selection_anchor.as_mut() {
            anchor.row = anchor.row.saturating_add(added);
        }
        if let Some(flash) = self.copy_flash.as_mut() {
            flash.selection.shift_rows(added);
        }
        added
    }

    /// Decide whether the viewport should scroll back to the bottom on new output.
    pub fn follow_terminal_tail(&mut self, near_bottom: bool, scroll_on_output: bool) -> bool {
        if self
            .scrollback
            .as_mut()
            .is_some_and(|history| std::mem::take(&mut history.just_prepended))
        {
            return false;
        }
        if self.selection.is_some_and(|sel| sel.dragging) {
            self.freeze_displayed_tail();
            return false;
        }
        let forced_jump = std::mem::take(&mut self.scroll_to_bottom_pending);
        if !forced_jump && self.selection.is_some_and(|sel| !sel.is_empty()) {
            self.freeze_displayed_tail();
            return false;
        }
        let has_new_output = self.output_seq != self.last_followed_seq;
        self.last_followed_seq = self.output_seq;

        let jump_for_output = scroll_on_output && has_new_output;
        if !forced_jump && !near_bottom && !jump_for_output {
            self.freeze_displayed_tail();
            return false;
        }
        let mut resumed_stale_tail = false;
        if let Some(history) = &self.scrollback {
            let tail_stale = self
                .snapshot
                .as_ref()
                .is_some_and(|screen| !Arc::ptr_eq(&history.tail, screen));
            if forced_jump || jump_for_output || tail_stale {
                let had_older = !history.older.is_empty();
                self.scrollback = None;
                self.scrollback_pending = None;
                if had_older || tail_stale {
                    self.selection = None;
                    self.selection_anchor = None;
                }
                resumed_stale_tail = tail_stale;
            } else if history.older.is_empty() {
                self.scrollback = None;
                self.scrollback_pending = None;
            }
        }
        forced_jump || jump_for_output || has_new_output || resumed_stale_tail
    }

    fn disconnect_prefix_len(&self) -> usize {
        if self.disconnected_reason.is_some() {
            self.chunks.len().min(4)
        } else {
            0
        }
    }

    /// Number of rendered items in the virtual list (`chunks` fallback or `snapshot` rows).
    #[must_use]
    pub fn list_item_count(&self) -> usize {
        let rows_len = self.displayed_rows_len();
        if rows_len > 0 {
            self.disconnect_prefix_len() + rows_len
        } else if self.has_screen_output {
            self.disconnect_prefix_len()
        } else if !self.chunks.is_empty() {
            self.chunks.len()
        } else if !self.screen_text.trim().is_empty() {
            self.screen_text.lines().count()
        } else {
            0
        }
    }

    /// Retrieve the typed entry corresponding to virtual list item `item_idx`.
    #[must_use]
    pub fn list_item(&self, item_idx: usize) -> Option<TerminalListItem<'_>> {
        let rows_len = self.displayed_rows_len();
        if rows_len > 0 {
            let tail_chunks = self.disconnect_prefix_len();
            if item_idx < tail_chunks {
                let start = self.chunks.len().saturating_sub(4);
                return self
                    .chunks
                    .get(start + item_idx)
                    .map(TerminalListItem::Chunk);
            }
            let row_idx = item_idx - tail_chunks;
            return self
                .displayed_row(row_idx)
                .map(|row| TerminalListItem::SnapshotRow {
                    row,
                    cursor_char: self.displayed_cursor(row_idx),
                });
        }
        if self.has_screen_output {
            let tail_chunks = self.disconnect_prefix_len();
            if item_idx < tail_chunks {
                let start = self.chunks.len().saturating_sub(4);
                return self
                    .chunks
                    .get(start + item_idx)
                    .map(TerminalListItem::Chunk);
            }
            return None;
        }
        if !self.chunks.is_empty() {
            return self.chunks.get(item_idx).map(TerminalListItem::Chunk);
        }
        if !self.screen_text.trim().is_empty() {
            return self
                .screen_text
                .lines()
                .nth(item_idx)
                .map(TerminalListItem::PlainLine);
        }
        None
    }

    /// Extract the plain line string corresponding to virtual list item `item_idx`.
    #[must_use]
    pub fn list_item_text(&self, item_idx: usize) -> Option<Cow<'_, str>> {
        match self.list_item(item_idx)? {
            TerminalListItem::SnapshotRow { row, .. } => Some(Cow::Borrowed(row.text.as_str())),
            TerminalListItem::Chunk(chunk) => Some(sanitize_single_line(&chunk.text)),
            TerminalListItem::PlainLine(line) => Some(Cow::Borrowed(line)),
        }
    }

    /// Reconstruct highlight context for the snapshot row at `item_idx` across
    /// soft-wrapped rows, shell/readline hard-wrapped Agent commands, and PS2 continuations.
    ///
    /// Returns `None` on the fast path when no wrapping or multi-line Agent command applies.
    #[must_use]
    pub fn snapshot_logical_line_for_item(
        &self,
        item_idx: usize,
        agent_highlight: Option<(&str, &str)>,
        viewport_cols: Option<usize>,
    ) -> Option<LogicalLineHighlight> {
        let tail_chunks = self.disconnect_prefix_len();
        let row_idx = item_idx.checked_sub(tail_chunks)?;
        let total = self.displayed_rows_len();
        resolve_logical_line_highlight(
            total,
            row_idx,
            |i| self.displayed_row(i),
            agent_highlight,
            viewport_cols,
        )
    }

    /// Plain text copy of all currently visible terminal rows or chunks.
    #[must_use]
    pub fn plain_text(&self) -> String {
        if self.displayed_rows_len() > 0 {
            let mut out = String::new();
            for idx in 0..self.displayed_rows_len() {
                if let Some(row) = self.displayed_row(idx) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&row.text);
                }
            }
            return out;
        }
        if self.has_screen_output {
            return String::new();
        }
        if !self.chunks.is_empty() {
            return self
                .chunks
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
        }
        self.screen_text.clone()
    }

    /// Count all regex/literal matches using the legacy per-buffer find query helper.
    #[must_use]
    pub fn find_match_count(&self) -> usize {
        if self.find_query.is_empty() {
            return 0;
        }
        let Ok(re) = terminal_search(&self.find_query, false) else {
            return 0;
        };
        let mut hits = Vec::new();
        for idx in 0..self.list_item_count() {
            if let Some(text) = self.list_item_text(idx) {
                let _ = search_row(&re, &text, idx, &mut hits);
            }
        }
        hits.len()
    }
}

fn history_prefix_len(rows: &[ScreenRow], anchor: &[&ScreenRow], expected: usize) -> Option<usize> {
    if anchor.is_empty() {
        return None;
    }
    rows.windows(anchor.len())
        .enumerate()
        .filter(|(_, slice)| slice.iter().eq(anchor.iter().copied()))
        .map(|(index, _)| index)
        .min_by_key(|index| index.abs_diff(expected))
}

/// Normalize CRLF/LF newlines to CR when pasting text directly into a serial line discipline.
#[must_use]
pub fn normalize_paste_bytes(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// Sanitize clipboard text for serial paste, optionally trimming trailing whitespace,
/// and wrap with bracketed paste escapes when active.
#[must_use]
pub fn prepare_paste_bytes(
    raw: &str,
    bracketed_paste: bool,
    trim_trailing_whitespace: bool,
) -> Option<Vec<u8>> {
    let mut text = raw.replace("\r\n", "\r").replace('\n', "\r");
    text.retain(|ch| !ch.is_control() || matches!(ch, '\r' | '\t'));
    if trim_trailing_whitespace {
        let mut trimmed = String::with_capacity(text.len());
        for (idx, line) in text.split('\r').enumerate() {
            if idx > 0 {
                trimmed.push('\r');
            }
            trimmed.push_str(line.trim_end_matches(|ch: char| ch.is_whitespace() && ch != '\r'));
        }
        let final_len = trimmed.trim_end().len();
        trimmed.truncate(final_len);
        text = trimmed;
    }
    if text.is_empty() {
        return None;
    }
    if bracketed_paste {
        text = format!("\x1b[200~{text}\x1b[201~");
    }
    Some(text.into_bytes())
}

/// Configured keyboard Enter sequence (`None` = CR, or LF / CRLF).
#[must_use]
pub const fn serial_enter_bytes(ending: Option<SerialEnterEnding>) -> &'static [u8] {
    match ending {
        Some(SerialEnterEnding::Lf) => b"\n",
        Some(SerialEnterEnding::Crlf) => b"\r\n",
        _ => b"\r",
    }
}

/// Configured keyboard Backspace byte (`None` = `0x7f` DEL, or `CtrlH` = `0x08`).
#[must_use]
pub const fn serial_backspace_byte(mode: Option<SerialBackspace>) -> u8 {
    match mode {
        Some(SerialBackspace::CtrlH) => 0x08,
        _ => 0x7f,
    }
}

/// Escape prefix for arrows / Home / End (`SS3` `'O'` in application cursor mode, else `'['`).
#[must_use]
pub const fn arrow_escape_prefix(application_cursor: bool) -> u8 {
    if application_cursor { b'O' } else { b'[' }
}

/// Snapped row height matching `legacy` `DEFAULT_TERMINAL_FONT_SIZE` proportions.
#[must_use]
pub fn terminal_row_height(font_size: Pixels, window: &Window) -> Pixels {
    window.pixel_snap(font_size * (20.6 / DEFAULT_TERMINAL_FONT_SIZE))
}

/// Measure available terminal column and row counts from the window viewport and open sidebars.
#[must_use]
pub fn terminal_grid_for(
    window: &Window,
    side_width: Pixels,
    cell_width: Pixels,
    row_height: Pixels,
) -> (usize, usize) {
    let size = window.viewport_size();
    let (w, h) = (f32::from(size.width), f32::from(size.height));
    let cols_f = ((w - f32::from(side_width) - 46.0) / f32::from(cell_width)).clamp(20.0, 500.0);
    let rows_f = ((h - 190.0) / f32::from(row_height)).clamp(8.0, 200.0);
    let mut cols = 80usize;
    let mut rows = 24usize;
    for candidate in 20..=500usize {
        if f32::from(u16::try_from(candidate).unwrap_or(u16::MAX)) <= cols_f {
            cols = candidate;
        }
    }
    for candidate in 8..=200usize {
        if f32::from(u16::try_from(candidate).unwrap_or(u16::MAX)) <= rows_f {
            rows = candidate;
        }
    }
    (cols, rows)
}

/// Returns `true` for codepoints covered by the bundled Symbols Nerd Font fallback face.
#[must_use]
pub const fn is_nerd_font_symbol(ch: char) -> bool {
    matches!(
        ch as u32,
        0x23FB..=0x23FE | 0x2B58 | 0xE000..=0xF8FF | 0xF0000..=0xFFFFD
    )
}

fn has_nerd_font_symbol(text: &str) -> bool {
    text.chars().any(is_nerd_font_symbol)
}

fn split_icon_fallback_runs(text: &str) -> Vec<(bool, &str)> {
    let mut runs = Vec::new();
    let mut chars = text.char_indices();
    let Some((first_idx, first_ch)) = chars.next() else {
        return runs;
    };
    let mut run_start = first_idx;
    let mut run_icon = is_nerd_font_symbol(first_ch);
    for (idx, ch) in chars {
        let icon = is_nerd_font_symbol(ch);
        if icon != run_icon {
            runs.push((run_icon, &text[run_start..idx]));
            run_start = idx;
            run_icon = icon;
        }
    }
    runs.push((run_icon, &text[run_start..]));
    runs
}

fn render_text_with_icon_fallback(text: String) -> AnyElement {
    if !has_nerd_font_symbol(&text) {
        return SharedString::from(text).into_any_element();
    }
    let runs = split_icon_fallback_runs(&text);
    div()
        .flex()
        .flex_shrink_0()
        .whitespace_nowrap()
        .children(runs.into_iter().map(|(is_icon, slice)| {
            let chunk = div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .child(SharedString::from(slice.to_owned()));
            if is_icon {
                chunk.font_family(crate::fonts::BUNDLED_ICON_FALLBACK_FAMILY)
            } else {
                chunk
            }
        }))
        .into_any_element()
}

/// Map a horizontal pixel coordinate inside a row to a character index via GPUI's shaper.
#[must_use]
pub fn terminal_col_for_x(
    row_text: &str,
    rel_x: Pixels,
    font_family: &SharedString,
    font_size: Pixels,
    closest: bool,
    window: &Window,
) -> usize {
    if row_text.is_empty() || rel_x <= px(0.) {
        return 0;
    }
    let clean: Cow<'_, str> = if row_text.contains('\n') {
        Cow::Owned(row_text.replace('\n', " "))
    } else {
        Cow::Borrowed(row_text)
    };
    let runs: Vec<TextRun> = split_icon_fallback_runs(clean.as_ref())
        .into_iter()
        .map(|(is_icon, slice)| {
            let family = if is_icon {
                crate::fonts::BUNDLED_ICON_FALLBACK_FAMILY.to_owned()
            } else {
                font_family.to_string()
            };
            TextRun {
                len: slice.len(),
                font: gpui_kit::font(family),
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            }
        })
        .collect();
    let shaped = window.text_system().shape_line(
        SharedString::from(clean.as_ref().to_owned()),
        font_size,
        &runs,
        None,
    );
    let byte_idx = if closest {
        shaped.closest_index_for_x(rel_x)
    } else {
        shaped.index_for_x(rel_x).unwrap_or(clean.len())
    };
    let clamped = byte_idx.min(clean.len());
    clean[..clamped].chars().count()
}

/// Active selection highlight color matching `legacy` dark/light contrast.
#[must_use]
pub fn terminal_selection_bg(p: &Palette, mode: ThemeMode) -> Rgba {
    let alpha = if mode.is_dark() { 0.36 } else { 0.24 };
    Rgba {
        r: p.blue.r,
        g: p.blue.g,
        b: p.blue.b,
        a: alpha,
    }
}

/// Resolve effective selection foreground and background colors from serial settings and theme.
#[must_use]
pub fn resolve_selection_colors(
    serial: &SerialSettings,
    p: &Palette,
    mode: ThemeMode,
) -> SelectionColors {
    let fg = serial
        .selection_foreground
        .as_deref()
        .and_then(theme::parse_hex_color);
    let bg = serial
        .selection_background
        .as_deref()
        .and_then(theme::parse_hex_color)
        .unwrap_or_else(|| terminal_selection_bg(p, mode));
    SelectionColors { fg, bg }
}

/// Resolve effective cursor shape, blink interval, thickness, corner rounding, and shader.
#[must_use]
pub fn resolve_cursor_visual(
    serial: &SerialSettings,
    device_style: Option<TerminalCursorStyle>,
    system_blink_ms: Option<u32>,
    typing_solid: bool,
) -> CursorVisual {
    let style = if serial.cursor_force_style {
        serial.cursor_style
    } else {
        device_style.unwrap_or(serial.cursor_style)
    };
    let blink_interval_ms = if serial.cursor_blink {
        match serial.cursor_blink_speed {
            CursorBlinkSpeed::System => system_blink_ms,
            CursorBlinkSpeed::Slow | CursorBlinkSpeed::Normal | CursorBlinkSpeed::Fast => {
                serial.cursor_blink_speed.preset_interval_ms()
            }
            CursorBlinkSpeed::Custom => Some(serial.effective_cursor_blink_interval_ms()),
        }
    } else {
        None
    };
    let thickness = serial.effective_cursor_thickness();
    CursorVisual {
        style,
        blink_interval_ms,
        thickness,
        rounded_corners: serial.cursor_rounded_corners,
        shader: serial.cursor_shader,
        typing_solid,
    }
}

fn lerp_rgba(from: Rgba, to: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    Rgba {
        r: from.r * inv + to.r * t,
        g: from.g * inv + to.g * t,
        b: from.b * inv + to.b * t,
        a: from.a * inv + to.a * t,
    }
}

fn cursor_glow_shadow(accent: Rgba, alpha: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color: Rgba { a: alpha, ..accent }.into(),
        offset: point(px(0.), px(0.)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    }
}

fn cursor_alpha_for_phase(cursor: CursorVisual, phase: f32) -> f32 {
    if cursor.typing_solid {
        return 1.0;
    }
    let blinking = cursor.blink_interval_ms.is_some();
    match (cursor.shader, blinking) {
        (CursorShader::SmoothFade, true) => {
            let wave = (phase * std::f32::consts::TAU).cos() * 0.5 + 0.5;
            0.15 + 0.85 * wave
        }
        (CursorShader::Pulse, true) => {
            if phase < 0.5 {
                let sub = phase * 2.0;
                let wave = (sub * std::f32::consts::TAU).cos() * 0.5 + 0.5;
                0.55 + 0.45 * wave
            } else {
                0.0
            }
        }
        (CursorShader::Pulse, false) => {
            let wave = (phase * std::f32::consts::TAU).cos() * 0.5 + 0.5;
            0.55 + 0.45 * wave
        }
        (CursorShader::Off | CursorShader::Glow, true) => {
            if phase < 0.5 {
                1.0
            } else {
                0.0
            }
        }
        (CursorShader::Off | CursorShader::Glow | CursorShader::SmoothFade, false) => 1.0,
    }
}

fn render_cursor_segment(
    text: String,
    default_fg: Rgba,
    row_height: Pixels,
    cursor: CursorVisual,
    p: &Palette,
    anim_id: SharedString,
) -> AnyElement {
    let accent = p.accent;
    let contrast = p.accent_contrast;
    let thickness = cursor.thickness;
    let rounded = cursor.rounded_corners;
    let shader = cursor.shader;
    let needs_anim = !cursor.typing_solid
        && (cursor.blink_interval_ms.is_some() || matches!(shader, CursorShader::Pulse));
    let cycle_ms = match cursor.blink_interval_ms {
        Some(ms) => u64::from(ms).saturating_mul(2).max(200),
        None => 1_200,
    };

    let build_cell = move |alpha: f32| -> Div {
        let fg = if cursor.style == TerminalCursorStyle::Block {
            lerp_rgba(default_fg, contrast, alpha)
        } else {
            default_fg
        };
        let mut cell = div()
            .relative()
            .flex_shrink_0()
            .whitespace_nowrap()
            .h(row_height)
            .text_color(fg);

        let indicator_color = Rgba {
            a: accent.a * alpha,
            ..accent
        };
        let apply_shader = |mut el: Div| -> Div {
            match shader {
                CursorShader::Glow => {
                    el = el.shadow(vec![cursor_glow_shadow(accent, 0.65 * alpha, 8.0, 1.0)]);
                }
                CursorShader::Pulse => {
                    el = el.shadow(vec![cursor_glow_shadow(
                        accent,
                        0.75 * alpha,
                        6.0 + 4.0 * alpha,
                        1.0,
                    )]);
                }
                CursorShader::SmoothFade => {
                    el = el.shadow(vec![cursor_glow_shadow(accent, 0.45 * alpha, 6.0, 0.5)]);
                }
                CursorShader::Off => {}
            }
            el
        };

        match cursor.style {
            TerminalCursorStyle::Block => {
                cell = cell.bg(indicator_color);
                if rounded {
                    cell = cell.rounded(px(2.5));
                }
                cell = apply_shader(cell);
                cell.child(render_text_with_icon_fallback(text.clone()))
            }
            TerminalCursorStyle::Bar => {
                let width = (2.0 * thickness).clamp(1.0, 8.0);
                let mut bar = div()
                    .absolute()
                    .left_0()
                    .top(px(1.0))
                    .bottom(px(1.0))
                    .w(px(width))
                    .bg(indicator_color);
                if rounded {
                    bar = bar.rounded(px(1.5));
                }
                bar = apply_shader(bar);
                cell.child(render_text_with_icon_fallback(text.clone()))
                    .child(bar)
            }
            TerminalCursorStyle::Underline => {
                let height = (2.0 * thickness).clamp(1.0, 8.0);
                let mut bar = div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(0.5))
                    .h(px(height))
                    .bg(indicator_color);
                if rounded {
                    bar = bar.rounded(px(1.5));
                }
                bar = apply_shader(bar);
                cell.child(render_text_with_icon_fallback(text.clone()))
                    .child(bar)
            }
            TerminalCursorStyle::Hollow => {
                let border = (1.0 * thickness).clamp(1.0, 4.0);
                let mut outline = div()
                    .absolute()
                    .inset_0()
                    .border(px(border))
                    .border_color(indicator_color);
                if rounded {
                    outline = outline.rounded(px(2.5));
                }
                outline = apply_shader(outline);
                cell.child(render_text_with_icon_fallback(text.clone()))
                    .child(outline)
            }
        }
    };

    if needs_anim {
        let animation = Animation::new(Duration::from_millis(cycle_ms)).repeat_synced();
        div()
            .flex_shrink_0()
            .child(build_cell(1.0))
            .with_animation(anim_id, animation, move |_, delta| {
                let alpha = cursor_alpha_for_phase(cursor, delta);
                div().flex_shrink_0().child(build_cell(alpha))
            })
            .into_any_element()
    } else {
        build_cell(1.0).into_any_element()
    }
}

fn render_selected_segment(
    text: String,
    base_fg: Rgba,
    selection_visual: SelectionVisual,
    p: &Palette,
    anim_id: SharedString,
) -> AnyElement {
    let rest_background = selection_visual.colors.bg;
    let rest_text = selection_visual.colors.fg.unwrap_or(base_fg);
    if let Some(flash) = selection_visual.flash {
        let pulse_background = Rgba {
            a: 0.82,
            ..p.accent
        };
        let pulse_text = p.accent_contrast;
        let (final_background, final_text) = if flash.keep_selection {
            (rest_background, rest_text)
        } else {
            (Rgba { a: 0.0, ..p.accent }, base_fg)
        };
        let animation = Animation::new(COPY_FLASH_DURATION).with_easing(ease_out_quint());
        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .bg(final_background)
            .text_color(final_text)
            .child(render_text_with_icon_fallback(text))
            .with_animation(anim_id, animation, move |el, delta| {
                el.bg(lerp_rgba(pulse_background, final_background, delta))
                    .text_color(lerp_rgba(pulse_text, final_text, delta))
            })
            .into_any_element()
    } else {
        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .bg(rest_background)
            .text_color(rest_text)
            .child(render_text_with_icon_fallback(text))
            .into_any_element()
    }
}

struct SoftLogicalLine {
    start: usize,
    end: usize,
    text: String,
    row_ranges: Vec<(usize, std::ops::Range<usize>)>,
}

fn soft_logical_line_at<'a>(
    total: usize,
    row_idx: usize,
    get_row: &impl Fn(usize) -> Option<&'a ScreenRow>,
) -> Option<SoftLogicalLine> {
    if row_idx >= total {
        return None;
    }
    let _row = get_row(row_idx)?;
    let mut start = row_idx;
    while start > 0 && row_idx - start < MAX_WRAPPED_LOGICAL_ROWS - 1 {
        let Some(prev) = get_row(start - 1) else {
            break;
        };
        if !prev.wrapped {
            break;
        }
        start -= 1;
    }
    let mut end = row_idx;
    while end + 1 < total && end - start + 1 < MAX_WRAPPED_LOGICAL_ROWS {
        let Some(cur) = get_row(end) else {
            break;
        };
        if !cur.wrapped {
            break;
        }
        end += 1;
    }
    let mut text = String::new();
    let mut row_ranges = Vec::with_capacity(end - start + 1);
    for i in start..=end {
        let Some(r) = get_row(i) else {
            break;
        };
        let s = text.chars().count();
        text.push_str(&r.text);
        let e = text.chars().count();
        row_ranges.push((i, s..e));
    }
    Some(SoftLogicalLine {
        start,
        end,
        text,
        row_ranges,
    })
}

impl SoftLogicalLine {
    fn range_for(&self, row_idx: usize) -> Option<std::ops::Range<usize>> {
        self.row_ranges
            .iter()
            .find(|(idx, _)| *idx == row_idx)
            .map(|(_, range)| range.clone())
    }

    fn joined_highlight(&self, row_idx: usize) -> Option<LogicalLineHighlight> {
        if self.start == self.end {
            return None;
        }
        Some(LogicalLineHighlight::Joined {
            logical_text: self.text.clone(),
            row_char_range: self.range_for(row_idx)?,
        })
    }
}

fn primary_prompt_prefix_end(text: &str) -> Option<usize> {
    static PROMPT_PREFIX_RE: std::sync::LazyLock<fancy_regex::Regex> = std::sync::LazyLock::new(
        || {
            fancy_regex::Regex::new(concat!(
                r"^(?:",
                r"(?:\([^)\s]+\)[ \t]+)?\[?[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)[$#][ \t]+",
                r"|(?:[0-9]+\|)?[A-Za-z0-9_.-]+:(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*[$#][ \t]+",
                r"|(?:~[^\s$#]*|/(?:[^\s$#]*)?)[ \t]*[$#][ \t]+",
                r"|[A-Za-z0-9_.-]+[$#][ \t]+",
                r"|[$#][ \t]+",
                r"|=>[ \t]+",
                r")"
            ))
            .expect("static prompt prefix regex is valid")
        },
    );
    let m = PROMPT_PREFIX_RE.find(text).ok()??;
    (m.start() == 0 && m.end() > 0).then_some(m.end())
}

fn ps2_prefix_chars(text: &str) -> Option<usize> {
    const PREFIXES: &[&str] = &[
        "cmdsubst> ",
        "dquote> ",
        "bquote> ",
        "quote> ",
        "while> ",
        "pipe> ",
        "for> ",
        "if> ",
        "> ",
    ];
    PREFIXES
        .iter()
        .find(|prefix| text.starts_with(**prefix))
        .map(|prefix| prefix.chars().count())
}

fn scan_shell_continuation(text: &str, in_single: &mut bool, in_double: &mut bool) -> bool {
    let mut escaped = false;
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            prev = Some(ch);
            continue;
        }
        if *in_single {
            if ch == '\'' {
                *in_single = false;
            }
            prev = Some(ch);
            continue;
        }
        if *in_double {
            match ch {
                '\\' => escaped = true,
                '"' => *in_double = false,
                _ => {}
            }
            prev = Some(ch);
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' => *in_single = true,
            '"' => *in_double = true,
            '#' if prev.is_none_or(|p| {
                p.is_ascii_whitespace() || matches!(p, ';' | '&' | '|' | '(' | ')')
            }) =>
            {
                break;
            }
            _ => {}
        }
        prev = Some(ch);
    }
    escaped && !*in_single
}

fn marker_split_across_seam(prev: &str, cur: &str, marker: &str) -> bool {
    if marker.len() < 2 {
        return false;
    }
    for (split, _) in marker.char_indices().skip(1) {
        if prev.ends_with(&marker[..split]) && cur.starts_with(&marker[split..]) {
            return true;
        }
    }
    false
}

fn marker_completed_across_seam(prev: &str, cur: &str, marker: &str) -> bool {
    cur.contains(marker) || marker_split_across_seam(prev, cur, marker)
}

/// Approximate terminal display column width (ASCII = 1, combining marks = 0, CJK/wide = 2).
fn terminal_display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            let c = u32::from(ch);
            if matches!(
                c,
                0x0300..=0x036F
                    | 0x1AB0..=0x1AFF
                    | 0x1DC0..=0x1DFF
                    | 0x200B..=0x200D
                    | 0x20D0..=0x20FF
                    | 0xFE20..=0xFE2F
                    | 0xFE00..=0xFE0F
                    | 0xFEFF
            ) {
                0
            } else if matches!(
                c,
                0x1100..=0x115F
                    | 0x2E80..=0x303E
                    | 0x3040..=0xA4CF
                    | 0xAC00..=0xD7A3
                    | 0xF900..=0xFAFF
                    | 0xFE10..=0xFE19
                    | 0xFE30..=0xFE6F
                    | 0xFF00..=0xFF60
                    | 0xFFE0..=0xFFE6
                    | 0x1F300..=0x1FAFF
                    | 0x20000..=0x3FFFD
            ) {
                2
            } else {
                1
            }
        })
        .sum()
}

fn is_plausible_hard_wrap_width(width: usize, viewport_cols: Option<usize>) -> bool {
    match viewport_cols {
        Some(vp) => {
            (vp >= 20 && (vp.saturating_sub(2)..=vp).contains(&width))
                || (vp >= 80 && (79..=80).contains(&width))
        }
        None => (79..=80).contains(&width),
    }
}

fn collect_nonempty_block<'a>(
    total: usize,
    cur: SoftLogicalLine,
    get_row: &impl Fn(usize) -> Option<&'a ScreenRow>,
) -> (Vec<SoftLogicalLine>, usize) {
    let mut before = Vec::new();
    let mut cursor = cur.start;
    let cur_end = cur.end;
    while cursor > 0 && before.len() < MAX_MULTILINE_COMMAND_ROWS - 1 {
        let Some(prev) = soft_logical_line_at(total, cursor - 1, get_row) else {
            break;
        };
        if prev.text.trim().is_empty() {
            break;
        }
        cursor = prev.start;
        before.push(prev);
    }
    before.reverse();
    let cur_pos = before.len();
    let mut block = before;
    block.push(cur);
    let mut next_idx = cur_end + 1;
    while next_idx < total && block.len() < MAX_MULTILINE_COMMAND_ROWS {
        let Some(next) = soft_logical_line_at(total, next_idx, get_row) else {
            break;
        };
        if next.text.trim().is_empty() {
            break;
        }
        next_idx = next.end + 1;
        block.push(next);
    }
    (block, cur_pos)
}

fn match_ps2_multiline(
    block: &[SoftLogicalLine],
    cur_pos: usize,
    row_idx: usize,
    marker: &str,
    color: &str,
) -> Option<LogicalLineHighlight> {
    // Branch 1: open backslash/quote continuation started on a primary prompt line
    // and closed on a later line carrying `marker`.
    for start in (0..=cur_pos).rev() {
        let Some(prompt_end) = primary_prompt_prefix_end(&block[start].text) else {
            continue;
        };
        let cmd_start = &block[start].text[prompt_end..];
        if cmd_start.trim().is_empty() || cmd_start.contains(marker) {
            break;
        }
        let mut in_single = false;
        let mut in_double = false;
        let mut needs_more = scan_shell_continuation(cmd_start, &mut in_single, &mut in_double);
        if !in_single && !in_double && !needs_more {
            break;
        }
        let mut end = start;
        for (idx, line) in block.iter().enumerate().skip(start + 1) {
            if is_primary_prompt_line(&line.text, marker) {
                break;
            }
            let Some(prefix_len) = ps2_prefix_chars(&line.text) else {
                break;
            };
            let byte_end = line
                .text
                .char_indices()
                .nth(prefix_len)
                .map_or(line.text.len(), |(b, _)| b);
            let body = &line.text[byte_end..];
            needs_more = scan_shell_continuation(body, &mut in_single, &mut in_double);
            end = idx;
            if !in_single && !in_double && !needs_more {
                break;
            }
        }
        if end > start
            && cur_pos <= end
            && !in_single
            && !in_double
            && !needs_more
            && block[end].text.contains(marker)
        {
            if cur_pos == start {
                let row_char_range = block[start].range_for(row_idx)?;
                return Some(LogicalLineHighlight::Joined {
                    logical_text: format!("{} {marker}", block[start].text),
                    row_char_range,
                });
            }
            let prefix_chars = if row_idx == block[cur_pos].start {
                ps2_prefix_chars(&block[cur_pos].text).unwrap_or(0)
            } else {
                0
            };
            return Some(LogicalLineHighlight::Continuation {
                prefix_chars,
                color: color.to_owned(),
            });
        }
        break;
    }

    // Branch 2: standalone PS2 line carrying `marker` (e.g., inside multi-line `for`/`if`
    // blocks where every complete statement line is individually tagged).
    let cur = &block[cur_pos];
    if primary_prompt_prefix_end(&cur.text).is_none()
        && let Some(ps2_len) = ps2_prefix_chars(&cur.text)
        && cur.text.contains(marker)
    {
        let mut preceded_by_tagged_cmd = false;
        for prev in block[..cur_pos].iter().rev() {
            let is_primary = primary_prompt_prefix_end(&prev.text).is_some();
            let is_ps2 = ps2_prefix_chars(&prev.text).is_some();
            if is_primary {
                preceded_by_tagged_cmd = prev.text.contains(marker);
                break;
            }
            if is_ps2 {
                if prev.text.contains(marker) {
                    preceded_by_tagged_cmd = true;
                    break;
                }
                continue;
            }
            // Stop on any plain non-PS2 output line so unrelated stdout never bridges.
            break;
        }
        if preceded_by_tagged_cmd {
            let prefix_chars = if row_idx == cur.start { ps2_len } else { 0 };
            return Some(LogicalLineHighlight::Continuation {
                prefix_chars,
                color: color.to_owned(),
            });
        }
    }
    None
}

fn is_primary_prompt_line(text: &str, marker: &str) -> bool {
    // A bare `# [agent]` marker starts with `# `, which overlaps the bare root prompt
    // alternative in `AGENT_COMMAND_PROMPT_PREFIX`. Treat marker lines as continuations.
    if text.starts_with(marker) {
        return false;
    }
    primary_prompt_prefix_end(text).is_some()
}

fn match_hard_wrapped_agent_command(
    block: &[SoftLogicalLine],
    cur_pos: usize,
    row_idx: usize,
    marker: &str,
    viewport_cols: Option<usize>,
) -> Option<LogicalLineHighlight> {
    let is_bare_split_marker_line = |idx: usize| -> bool {
        idx > 0
            && idx + 1 < block.len()
            && marker_split_across_seam(&block[idx].text, &block[idx + 1].text, marker)
            && (block[idx].text.starts_with("# ") || block[idx].text.starts_with("#\t"))
            && marker.starts_with(block[idx].text.as_str())
    };
    // Walk backward from `cur_pos` to find the nearest primary prompt start without crossing
    // another prompt or an already-terminated marker line.
    let mut start = None;
    for idx in (0..=cur_pos).rev() {
        let line = &block[idx];
        if !is_bare_split_marker_line(idx) && is_primary_prompt_line(&line.text, marker) {
            if idx < cur_pos && line.text.contains(marker) {
                return None;
            }
            if let Some(prompt_end) = primary_prompt_prefix_end(&line.text)
                && !line.text[prompt_end..].trim().is_empty()
                && !line.text.contains(marker)
            {
                start = Some(idx);
            }
            break;
        }
    }
    let start = start?;
    let mut end = None;
    for idx in (start + 1)..block.len() {
        if marker_completed_across_seam(&block[idx - 1].text, &block[idx].text, marker) {
            end = Some(idx);
            break;
        }
        if !is_bare_split_marker_line(idx) && is_primary_prompt_line(&block[idx].text, marker) {
            break;
        }
    }
    let end = end?;
    if cur_pos > end {
        return None;
    }

    // Strict anti-false-positive wrap-width guards using terminal display column width.
    let first_width = terminal_display_width(&block[start].text);
    if !is_plausible_hard_wrap_width(first_width, viewport_cols) {
        return None;
    }
    for prev in &block[start + 1..end] {
        let width = terminal_display_width(&prev.text);
        if !is_plausible_hard_wrap_width(width, viewport_cols) || width.abs_diff(first_width) > 2 {
            return None;
        }
    }

    let mut logical_text = String::new();
    let mut target_range = None;
    for (offset, line) in block[start..=end].iter().enumerate() {
        let idx = start + offset;
        if offset > 0 {
            let prev_text = &block[idx - 1].text;
            if line.text.trim_start().starts_with(marker) && !prev_text.ends_with([' ', '\t']) {
                logical_text.push(' ');
            }
        }
        let base_chars = logical_text.chars().count();
        logical_text.push_str(&line.text);
        if idx == cur_pos
            && let Some(local) = line.range_for(row_idx)
        {
            target_range = Some((base_chars + local.start)..(base_chars + local.end));
        }
    }
    Some(LogicalLineHighlight::Joined {
        logical_text,
        row_char_range: target_range?,
    })
}

/// Resolve cross-row highlight context for a physical snapshot row across soft-wraps,
/// PS2 multi-line continuations, and shell/readline hard-wraps.
#[must_use]
pub fn resolve_logical_line_highlight<'a>(
    total_rows: usize,
    row_idx: usize,
    get_row: impl Fn(usize) -> Option<&'a ScreenRow>,
    agent_highlight: Option<(&str, &str)>,
    viewport_cols: Option<usize>,
) -> Option<LogicalLineHighlight> {
    if let Some((start_char, end_char)) = get_row(row_idx).and_then(|row| row.agent_span)
        && let Some((_, color)) = agent_highlight
    {
        return Some(LogicalLineHighlight::AgentSpan {
            start_char: usize::try_from(start_char).unwrap_or(usize::MAX),
            end_char: usize::try_from(end_char).unwrap_or(usize::MAX),
            color: color.to_owned(),
        });
    }
    let row = get_row(row_idx)?;
    let prev_wrapped = row_idx > 0 && get_row(row_idx - 1).is_some_and(|prev| prev.wrapped);
    if !row.wrapped && !prev_wrapped {
        let (marker, _) = agent_highlight?;
        if row.text.trim().is_empty() {
            return None;
        }
        // Zero-allocation fast path when no row in the bounded non-empty window contains
        // `marker` or completes it across an adjacent row seam.
        let mut win_start = row_idx;
        let mut steps = 0usize;
        while win_start > 0 && steps < MAX_MULTILINE_COMMAND_ROWS - 1 {
            let Some(prev) = get_row(win_start - 1) else {
                break;
            };
            if prev.text.trim().is_empty() {
                break;
            }
            win_start -= 1;
            steps += 1;
        }
        let mut win_end = row_idx;
        steps = 0;
        while win_end + 1 < total_rows && steps < MAX_MULTILINE_COMMAND_ROWS - 1 {
            let Some(next) = get_row(win_end + 1) else {
                break;
            };
            if next.text.trim().is_empty() {
                break;
            }
            win_end += 1;
            steps += 1;
        }
        let mut saw_marker_or_wrapped = false;
        let mut prev_text: Option<&str> = None;
        for idx in win_start..=win_end {
            let Some(r) = get_row(idx) else {
                break;
            };
            if r.wrapped
                || r.text.contains(marker)
                || prev_text.is_some_and(|p| marker_split_across_seam(p, &r.text, marker))
            {
                saw_marker_or_wrapped = true;
                break;
            }
            prev_text = Some(&r.text);
        }
        if !saw_marker_or_wrapped {
            return None;
        }
    }
    let cur_soft = soft_logical_line_at(total_rows, row_idx, &get_row)?;
    let Some((marker, color)) = agent_highlight else {
        return cur_soft.joined_highlight(row_idx);
    };
    if cur_soft.text.trim().is_empty() {
        return cur_soft.joined_highlight(row_idx);
    }
    let (block, cur_pos) = collect_nonempty_block(total_rows, cur_soft, &get_row);
    if let Some(hl) = match_ps2_multiline(&block, cur_pos, row_idx, marker, color) {
        return Some(hl);
    }
    if block.len() >= 2
        && let Some(hl) =
            match_hard_wrapped_agent_command(&block, cur_pos, row_idx, marker, viewport_cols)
    {
        return Some(hl);
    }
    block[cur_pos].joined_highlight(row_idx)
}

/// Build one virtualized snapshot row item with prompt rules, cursor cell, search hits, and selection.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "virtualized row builder receives row metadata, match highlights, selection/cursor visuals, font metrics, and palette"
)]
pub fn render_snapshot_row_item(
    row_idx: usize,
    row: &ScreenRow,
    logical_line: Option<&LogicalLineHighlight>,
    cursor_char: Option<u32>,
    rules: &[CompiledRule],
    selection: Option<(usize, usize)>,
    selection_visual: SelectionVisual,
    cursor_visual: CursorVisual,
    search: RowMatches<'_>,
    row_height: Pixels,
    font_size: Pixels,
    p: &Palette,
) -> AnyElement {
    let default_fg = row.fg.map_or(p.term_fg, theme::rgba_hex);
    let mut el = div()
        .h(row_height)
        .overflow_hidden()
        .pr(px(19.))
        .line_height(row_height)
        .text_size(font_size)
        .whitespace_nowrap()
        .text_color(default_fg);
    if let Some(bg) = row.bg {
        el = el.bg(theme::rgba_hex(bg));
    }
    let segments = match logical_line {
        Some(LogicalLineHighlight::AgentSpan {
            start_char,
            end_char,
            color,
        }) => agent_span_row_segments_with_selection(
            &row.text,
            *start_char,
            *end_char,
            color,
            rules,
            cursor_char,
            selection,
            search,
        ),
        Some(LogicalLineHighlight::Joined {
            logical_text,
            row_char_range,
        }) => logical_row_segments_with_selection(
            logical_text,
            &row.text,
            row_char_range.clone(),
            rules,
            cursor_char,
            selection,
            search,
        ),
        Some(LogicalLineHighlight::Continuation {
            prefix_chars,
            color,
        }) => continuation_row_segments_with_selection(
            &row.text,
            *prefix_chars,
            color,
            cursor_char,
            selection,
            search,
        ),
        None => row_segments_with_selection(&row.text, rules, cursor_char, selection, search),
    };
    if segments.is_empty() {
        return el.child(" ").into_any_element();
    }
    if segments.len() == 1
        && !segments[0].is_cursor
        && segments[0].search_match.is_none()
        && !segments[0].selected
        && segments[0].color.is_none()
        && !has_nerd_font_symbol(&segments[0].text)
    {
        return el
            .child(SharedString::from(segments[0].text.clone()))
            .into_any_element();
    }
    el.flex()
        .children(segments.into_iter().enumerate().map(|(seg_idx, seg)| {
            let fg = seg
                .color
                .as_deref()
                .and_then(theme::parse_hex_color)
                .unwrap_or(default_fg);
            if seg.is_cursor {
                return render_cursor_segment(
                    seg.text,
                    fg,
                    row_height,
                    cursor_visual,
                    p,
                    SharedString::from(format!("term-cursor-{row_idx}-{seg_idx}")),
                );
            }
            if seg.selected {
                return render_selected_segment(
                    seg.text,
                    fg,
                    selection_visual,
                    p,
                    SharedString::from(format!(
                        "copy-flash-{}-{row_idx}-{seg_idx}",
                        selection_visual.flash.map_or(0, |f| f.generation)
                    )),
                );
            }
            let mut cell = div().flex_shrink_0().whitespace_nowrap().text_color(fg);
            if let Some(style) = seg.search_match {
                cell = match style {
                    SearchStyle::Current => cell
                        .bg(p.current_match)
                        .text_color(p.current_match_fg)
                        .underline(),
                    SearchStyle::Ordinary => cell.bg(p.match_).text_color(p.match_fg),
                };
            }
            cell.child(render_text_with_icon_fallback(seg.text))
                .into_any_element()
        }))
        .into_any_element()
}

/// Build one virtualized chunk/annotation row item supporting selection and search hits.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "virtualized chunk builder receives row index, chunk payload, selection visual, search matches, font metrics, and palette"
)]
pub fn render_chunk_line_item(
    row_idx: usize,
    chunk: &SerialChunkDto,
    selection: Option<(usize, usize)>,
    selection_visual: SelectionVisual,
    search: RowMatches<'_>,
    row_height: Pixels,
    font_size: Pixels,
    p: &Palette,
) -> AnyElement {
    let fg = match chunk.style.as_str() {
        "error" => p.red,
        "mark" => p.warn,
        "good" | "prompt" => p.accent,
        "dim" => p.muted,
        _ => p.term_fg,
    };
    let el = div()
        .h(row_height)
        .overflow_hidden()
        .pr(px(19.))
        .line_height(row_height)
        .text_size(font_size)
        .whitespace_nowrap()
        .text_color(fg);
    let clean_text = sanitize_single_line(&chunk.text);
    let segments = row_segments_with_selection(clean_text.as_ref(), &[], None, selection, search);
    if segments.is_empty() {
        return el.child(" ").into_any_element();
    }
    if segments.len() == 1
        && !segments[0].selected
        && segments[0].search_match.is_none()
        && !has_nerd_font_symbol(&segments[0].text)
    {
        return el
            .child(SharedString::from(segments[0].text.clone()))
            .into_any_element();
    }
    el.flex()
        .children(segments.into_iter().enumerate().map(|(seg_idx, seg)| {
            if seg.selected {
                return render_selected_segment(
                    seg.text,
                    fg,
                    selection_visual,
                    p,
                    SharedString::from(format!(
                        "copy-flash-chunk-{}-{row_idx}-{seg_idx}",
                        selection_visual.flash.map_or(0, |f| f.generation)
                    )),
                );
            }
            let mut cell = div().flex_shrink_0().whitespace_nowrap().text_color(fg);
            if let Some(style) = seg.search_match {
                cell = match style {
                    SearchStyle::Current => cell
                        .bg(p.current_match)
                        .text_color(p.current_match_fg)
                        .underline(),
                    SearchStyle::Ordinary => cell.bg(p.match_).text_color(p.match_fg),
                };
            }
            cell.child(render_text_with_icon_fallback(seg.text))
                .into_any_element()
        }))
        .into_any_element()
}

/// Build one plain-text terminal fallback line item supporting selection and copy flash.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "virtualized plain-line builder matches chunk row builder parameters"
)]
pub fn render_plain_line_item(
    row_idx: usize,
    line: &str,
    selection: Option<(usize, usize)>,
    selection_visual: SelectionVisual,
    search: RowMatches<'_>,
    row_height: Pixels,
    font_size: Pixels,
    p: &Palette,
) -> AnyElement {
    let fg = p.term_fg;
    let el = div()
        .h(row_height)
        .overflow_hidden()
        .pr(px(19.))
        .line_height(row_height)
        .text_size(font_size)
        .whitespace_nowrap()
        .text_color(fg);
    let segments = row_segments_with_selection(line, &[], None, selection, search);
    if segments.is_empty() {
        return el.child(" ").into_any_element();
    }
    if segments.len() == 1
        && !segments[0].selected
        && segments[0].search_match.is_none()
        && !has_nerd_font_symbol(&segments[0].text)
    {
        return el
            .child(SharedString::from(segments[0].text.clone()))
            .into_any_element();
    }
    el.flex()
        .children(segments.into_iter().enumerate().map(|(seg_idx, seg)| {
            if seg.selected {
                return render_selected_segment(
                    seg.text,
                    fg,
                    selection_visual,
                    p,
                    SharedString::from(format!(
                        "copy-flash-plain-{}-{row_idx}-{seg_idx}",
                        selection_visual.flash.map_or(0, |f| f.generation)
                    )),
                );
            }
            let mut cell = div().flex_shrink_0().whitespace_nowrap().text_color(fg);
            if let Some(style) = seg.search_match {
                cell = match style {
                    SearchStyle::Current => cell
                        .bg(p.current_match)
                        .text_color(p.current_match_fg)
                        .underline(),
                    SearchStyle::Ordinary => cell.bg(p.match_).text_color(p.match_fg),
                };
            }
            cell.child(render_text_with_icon_fallback(seg.text))
                .into_any_element()
        }))
        .into_any_element()
}

/// Render [`ScreenSnapshot`] rows directly as elements (helper used by compact previews).
#[must_use]
pub fn render_snapshot_rows(
    snapshot: &ScreenSnapshot,
    rules: &[CompiledRule],
    p: &Palette,
    font_size: f32,
    find_query: &str,
) -> Vec<AnyElement> {
    let search_re = (!find_query.is_empty())
        .then(|| terminal_search(find_query, false).ok())
        .flatten();
    let row_height = px((font_size * 1.42).max(16.0));
    let font_px = px(font_size);
    let default_selection = SelectionVisual {
        colors: SelectionColors {
            fg: None,
            bg: Rgba::default(),
        },
        flash: None,
    };

    let agent_highlight = active_agent_highlight(rules);
    snapshot
        .rows
        .iter()
        .enumerate()
        .map(|(row_idx, row)| {
            let cursor_char = snapshot
                .cursor_row
                .and_then(|r| usize::try_from(r).ok())
                .filter(|&r| r == row_idx)
                .and(snapshot.cursor_char);
            let mut hits = Vec::new();
            if let Some(re) = &search_re {
                let _ = search_row(re, &row.text, row_idx, &mut hits);
            }
            let matches = RowMatches {
                hits: &hits,
                current: None,
            };
            let logical = resolve_logical_line_highlight(
                snapshot.rows.len(),
                row_idx,
                |i| snapshot.rows.get(i),
                agent_highlight,
                None,
            );
            render_snapshot_row_item(
                row_idx,
                row,
                logical.as_ref(),
                cursor_char,
                rules,
                None,
                default_selection,
                CursorVisual::default(),
                matches,
                row_height,
                font_px,
                p,
            )
        })
        .collect()
}

/// Render status / diagnostic / raw fallback [`SerialChunkDto`] lines.
#[must_use]
pub fn render_chunk_lines(
    chunks: &[SerialChunkDto],
    p: &Palette,
    font_size: f32,
) -> Vec<AnyElement> {
    let row_height = px((font_size * 1.42).max(16.0));
    let font_px = px(font_size);
    let default_selection = SelectionVisual {
        colors: SelectionColors {
            fg: None,
            bg: Rgba::default(),
        },
        flash: None,
    };
    chunks
        .iter()
        .enumerate()
        .map(|(row_idx, chunk)| {
            render_chunk_line_item(
                row_idx,
                chunk,
                None,
                default_selection,
                RowMatches::default(),
                row_height,
                font_px,
                p,
            )
        })
        .collect()
}

/// Quick convenience builder for bold monospace terminal metric chips.
#[must_use]
pub fn mono_badge(label: &str, color: Rgba, bg: Rgba, border: Rgba) -> Div {
    div()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .font_family(theme::MONO_FONT)
        .text_color(color)
        .child(SharedString::from(label.to_owned()))
}

/// Track measured character cell width cache per font family + pixel size.
pub type CellWidthCache = HashMap<(String, u32), Pixels>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_selection::TextPoint;

    fn make_rows(range: std::ops::Range<usize>) -> Vec<ScreenRow> {
        range
            .map(|i| ScreenRow {
                text: format!("{i}"),
                fg: None,
                bg: None,
                wrapped: false,
                agent_span: None,
            })
            .collect()
    }

    #[test]
    fn paste_normalization_and_bracketed_sanitization() {
        assert_eq!(normalize_paste_bytes("a\r\nb\nc"), b"a\rb\rc");
        assert_eq!(
            prepare_paste_bytes("a\r\nb\nc", true, false).as_deref(),
            Some(&b"\x1b[200~a\rb\rc\x1b[201~"[..])
        );
        assert_eq!(
            prepare_paste_bytes("a\x07b\tc", false, false).as_deref(),
            Some(&b"ab\tc"[..])
        );
        assert_eq!(prepare_paste_bytes("\x07\x1b", true, false), None);

        // Trailing whitespace trimming strips per-line horizontal blanks AND final newlines.
        assert_eq!(
            prepare_paste_bytes("echo hi  \t\r\nls -la   \n\n  ", false, true).as_deref(),
            Some(&b"echo hi\rls -la"[..])
        );
        assert_eq!(
            prepare_paste_bytes("echo hi  \n", false, false).as_deref(),
            Some(&b"echo hi  \r"[..])
        );
        assert_eq!(prepare_paste_bytes("   \t\r\n  ", false, true), None);
    }

    #[test]
    fn selection_colors_and_cursor_visual_resolve_from_settings() {
        let p = ThemeMode::CatppuccinMocha.palette();
        let defaults = SerialSettings::default();
        let theme_colors = resolve_selection_colors(&defaults, p, ThemeMode::CatppuccinMocha);
        assert_eq!(theme_colors.fg, None);
        assert_eq!(
            theme_colors.bg,
            terminal_selection_bg(p, ThemeMode::CatppuccinMocha)
        );

        let custom = SerialSettings {
            selection_foreground: Some("#112233".into()),
            selection_background: Some("#44556680".into()),
            ..SerialSettings::default()
        };
        let custom_colors = resolve_selection_colors(&custom, p, ThemeMode::CatppuccinMocha);
        assert_eq!(custom_colors.fg, theme::parse_hex_color("#112233"));
        assert_eq!(
            custom_colors.bg,
            theme::parse_hex_color("#44556680").unwrap()
        );

        let invalid = SerialSettings {
            selection_foreground: Some("not-a-color".into()),
            selection_background: Some("#xyz".into()),
            ..SerialSettings::default()
        };
        let fallback_colors = resolve_selection_colors(&invalid, p, ThemeMode::CatppuccinMocha);
        assert_eq!(fallback_colors.fg, None);
        assert_eq!(
            fallback_colors.bg,
            terminal_selection_bg(p, ThemeMode::CatppuccinMocha)
        );

        // Device style respected unless force_style is enabled.
        let respecting = resolve_cursor_visual(
            &defaults,
            Some(TerminalCursorStyle::Underline),
            Some(620),
            false,
        );
        assert_eq!(respecting.style, TerminalCursorStyle::Underline);
        assert_eq!(respecting.blink_interval_ms, Some(620));

        let forced = SerialSettings {
            cursor_style: TerminalCursorStyle::Bar,
            cursor_force_style: true,
            cursor_blink_speed: CursorBlinkSpeed::Custom,
            cursor_blink_interval_ms: 9_999,
            cursor_thickness: 9.0,
            cursor_rounded_corners: true,
            cursor_shader: CursorShader::Glow,
            ..SerialSettings::default()
        };
        let resolved_forced = resolve_cursor_visual(
            &forced,
            Some(TerminalCursorStyle::Underline),
            Some(500),
            true,
        );
        assert_eq!(resolved_forced.style, TerminalCursorStyle::Bar);
        assert_eq!(resolved_forced.blink_interval_ms, Some(2_000));
        assert!((resolved_forced.thickness - 3.0).abs() < f32::EPSILON);
        assert!(resolved_forced.rounded_corners);
        assert_eq!(resolved_forced.shader, CursorShader::Glow);
        assert!(resolved_forced.typing_solid);
        assert_eq!(
            resolve_cursor_visual(
                &SerialSettings {
                    cursor_blink: false,
                    ..SerialSettings::default()
                },
                None,
                Some(500),
                false,
            )
            .blink_interval_ms,
            None
        );
    }

    #[test]
    fn ansi_key_modes_follow_settings_and_snapshot() {
        assert_eq!(serial_enter_bytes(None), b"\r");
        assert_eq!(serial_enter_bytes(Some(SerialEnterEnding::Lf)), b"\n");
        assert_eq!(serial_enter_bytes(Some(SerialEnterEnding::Crlf)), b"\r\n");
        assert_eq!(serial_backspace_byte(None), 0x7f);
        assert_eq!(serial_backspace_byte(Some(SerialBackspace::CtrlH)), 0x08);
        assert_eq!(arrow_escape_prefix(false), b'[');
        assert_eq!(arrow_escape_prefix(true), b'O');
    }

    #[test]
    fn prepend_scrollback_shifts_selection_and_follow_tail_honors_drag() {
        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: make_rows(100..180),
                cursor_row: Some(79),
                cursor_char: Some(2),
                ..ScreenSnapshot::default()
            },
        );
        let mut sel = TerminalSelection::start_char(TextPoint { row: 10, col: 0 });
        sel.update(TextPoint { row: 12, col: 2 }, "112");
        sel.dragging = false;
        buf.selection = Some(sel);
        buf.selection_anchor = Some(TextPoint { row: 10, col: 0 });
        buf.copy_flash = Some(CopyFlash {
            selection: sel,
            generation: 7,
        });

        let added = buf.prepend_terminal_history(
            ScreenSnapshot {
                rows: make_rows(50..190),
                ..ScreenSnapshot::default()
            },
            0,
            50,
        );
        assert_eq!(added, 50);
        assert_eq!(buf.displayed_rows_len(), 130);
        assert_eq!(
            buf.selection.unwrap().normalized(),
            (TextPoint { row: 60, col: 0 }, TextPoint { row: 62, col: 2 })
        );
        assert_eq!(buf.selection_anchor, Some(TextPoint { row: 60, col: 0 }));
        assert_eq!(
            buf.copy_flash.unwrap().selection.normalized(),
            (TextPoint { row: 60, col: 0 }, TextPoint { row: 62, col: 2 })
        );

        // Live output must preserve a completed non-empty selection even when near bottom.
        buf.update_snapshot(
            2,
            ScreenSnapshot {
                rows: make_rows(105..185),
                cursor_row: Some(79),
                cursor_char: Some(2),
                ..ScreenSnapshot::default()
            },
        );
        assert!(!buf.follow_terminal_tail(true, true));
        assert!(buf.selection.is_some());
        assert_eq!(
            buf.selection.unwrap().normalized(),
            (TextPoint { row: 60, col: 0 }, TextPoint { row: 62, col: 2 })
        );

        // Clearing selection resumes live tail on the next follow call.
        buf.selection = None;
        buf.selection_anchor = None;
        assert!(buf.follow_terminal_tail(true, true));
        assert!(buf.scrollback.is_none());

        buf.reset_display();
        assert!(buf.copy_flash.is_none());
        assert!(buf.selection_anchor.is_none());

        // New output does not snap while dragging
        let mut dragging = TerminalSelection::start_char(TextPoint { row: 5, col: 0 });
        dragging.dragging = true;
        buf.selection = Some(dragging);
        assert!(!buf.follow_terminal_tail(false, true));
    }

    #[test]
    fn next_history_skip_probes_short_snapshot_and_caches_exhausted() {
        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: make_rows(0..395),
                ..ScreenSnapshot::default()
            },
        );
        // Leading blank rows trimmed below 400 still probe history once.
        assert_eq!(buf.next_history_skip(), Some(0));
        buf.freeze_displayed_tail();
        assert_eq!(buf.next_history_skip(), Some(0));

        // Zero-addition page marks EarlierHistory::Exhausted so no repeated probes occur.
        let added = buf.prepend_terminal_history(
            ScreenSnapshot {
                rows: make_rows(0..395),
                ..ScreenSnapshot::default()
            },
            0,
            0,
        );
        assert_eq!(added, 0);
        assert_eq!(buf.next_history_skip(), None);
    }

    #[test]
    fn buffer_deduplicates_chunks_and_counts_find_matches() {
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(1, "Connecting to COM8 @ 115200...", ChunkStyle::Dim);
        buf.push_chunk(1, "duplicate", ChunkStyle::Dim);
        buf.push_chunk(2, "U-Boot SPL ready on COM8", ChunkStyle::Normal);
        assert_eq!(buf.chunks.len(), 2);
        buf.find_query = "com8".into();
        assert_eq!(buf.find_match_count(), 2);
    }

    #[test]
    fn reopen_resets_state_fences_stale_events_and_ignores_empty_resize_fallback() {
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(10, "p", ChunkStyle::Normal);
        buf.push_chunk(11, "line1\r\nline2\r\n", ChunkStyle::Normal);
        buf.update_snapshot(
            12,
            ScreenSnapshot {
                rows: make_rows(0..4),
                ..ScreenSnapshot::default()
            },
        );
        buf.disconnected_reason = Some("closed".into());

        buf.reset_for_new_session(12);
        assert!(buf.snapshot.is_none());
        assert_eq!(buf.chunks, [] as [SerialChunkDto; 0]);
        assert!(buf.disconnected_reason.is_none());
        assert!(!buf.has_screen_output);
        assert_eq!(buf.min_seq, 12);

        // Stale chunks and snapshots at or below min_seq must be dropped.
        buf.push_chunk(12, "stale chunk", ChunkStyle::Dim);
        buf.update_snapshot(
            11,
            ScreenSnapshot {
                rows: make_rows(0..2),
                ..ScreenSnapshot::default()
            },
        );
        assert_eq!(buf.list_item_count(), 0);

        buf.push_chunk(13, "Connecting to COM4 @ 115200...", ChunkStyle::Dim);
        buf.push_chunk(14, "Connected.", ChunkStyle::Dim);
        // Empty resize snapshot before any device rows arrived keeps status notices visible.
        buf.update_snapshot(15, ScreenSnapshot::default());
        assert_eq!(buf.list_item_count(), 2);
        assert_eq!(
            buf.list_item_text(0).as_deref(),
            Some("Connecting to COM4 @ 115200...")
        );
        assert_eq!(buf.list_item_text(1).as_deref(), Some("Connected."));
    }

    #[test]
    fn active_vt100_session_purges_raw_chunks_and_reset_keeps_viewport_empty() {
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(1, "Connecting to COM4 @ 115200...", ChunkStyle::Dim);
        buf.push_chunk(2, "raw-before-snapshot\r\nsecond\r\n", ChunkStyle::Normal);
        buf.update_snapshot(
            3,
            ScreenSnapshot {
                rows: make_rows(0..2),
                ..ScreenSnapshot::default()
            },
        );
        // Raw normal chunks are purged once VT100 snapshots take over.
        assert!(buf.chunks.iter().all(|c| c.style != "normal"));
        assert_eq!(buf.chunks.len(), 1);

        // Subsequent raw normal chunks are ignored for active VT100 sessions.
        buf.push_chunk(4, "raw-after-snapshot", ChunkStyle::Normal);
        assert_eq!(buf.chunks.len(), 1);

        // Empty snapshot after screen output (clear/reset) must render 0 rows, not raw chunks.
        buf.update_snapshot(5, ScreenSnapshot::default());
        assert_eq!(buf.list_item_count(), 0);
        assert_eq!(buf.plain_text(), "");

        // Disconnect prefix contains only status notices, never raw RX blobs.
        buf.disconnected_reason = Some("EOF".into());
        assert_eq!(buf.list_item_count(), 1);
        assert_eq!(
            buf.list_item_text(0).as_deref(),
            Some("Connecting to COM4 @ 115200...")
        );

        // Explicit terminal reset clears chunks and stays empty.
        buf.reset_display();
        buf.disconnected_reason = None;
        assert_eq!(buf.list_item_count(), 0);
    }

    #[test]
    fn multiline_chunks_split_to_single_line_items_and_demo_keeps_normal_chunks() {
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(1, "alpha\r\nbeta\ngamma\r\n", ChunkStyle::Normal);
        assert_eq!(buf.list_item_count(), 3);
        let lines: Vec<String> = (0..buf.list_item_count())
            .filter_map(|idx| buf.list_item_text(idx).map(Cow::into_owned))
            .collect();
        assert_eq!(lines, vec!["alpha", "beta", "gamma"]);
        assert!(
            lines
                .iter()
                .all(|line| !line.contains('\n') && !line.contains('\r'))
        );

        // Direct chunk sanitization fallback for callers constructing SerialChunkDto directly.
        let mut raw_buf = TerminalBuffer::new();
        raw_buf.chunks.push(SerialChunkDto {
            seq: 1,
            style: "normal".into(),
            text: "a\r\nb\nc".into(),
        });
        assert_eq!(raw_buf.list_item_text(0).as_deref(), Some("a b c"));
    }

    #[test]
    fn nerd_font_symbol_detection_and_run_splitting() {
        assert!(!is_nerd_font_symbol('A'));
        assert!(!is_nerd_font_symbol('中'));
        assert!(is_nerd_font_symbol('\u{23fb}'));
        assert!(is_nerd_font_symbol('\u{2b58}'));
        assert!(is_nerd_font_symbol('\u{e0b0}'));
        assert!(is_nerd_font_symbol('\u{f0001}'));

        assert_eq!(split_icon_fallback_runs(""), Vec::<(bool, &str)>::new());
        assert_eq!(
            split_icon_fallback_runs("plain ascii"),
            vec![(false, "plain ascii")]
        );

        let sample = "dir \u{e0b0}\u{f0001} ok \u{23fb}";
        let runs = split_icon_fallback_runs(sample);
        assert_eq!(
            runs,
            vec![
                (false, "dir "),
                (true, "\u{e0b0}\u{f0001}"),
                (false, " ok "),
                (true, "\u{23fb}"),
            ]
        );
        let total_bytes: usize = runs.iter().map(|(_, s)| s.len()).sum();
        assert_eq!(total_bytes, sample.len());
    }

    fn make_wrapped_rows(lines: &[(&str, bool)]) -> Vec<ScreenRow> {
        lines
            .iter()
            .map(|&(text, wrapped)| ScreenRow {
                text: text.to_owned(),
                fg: None,
                bg: None,
                wrapped,
                agent_span: None,
            })
            .collect()
    }

    fn highlight_row_cells(
        rows: &[ScreenRow],
        idx: usize,
        rules: &[CompiledRule],
        vp_cols: Option<usize>,
    ) -> Vec<(String, Option<String>)> {
        let logical = resolve_logical_line_highlight(
            rows.len(),
            idx,
            |i| rows.get(i),
            active_agent_highlight(rules),
            vp_cols,
        );
        let segs = match &logical {
            Some(LogicalLineHighlight::AgentSpan {
                start_char,
                end_char,
                color,
            }) => agent_span_row_segments_with_selection(
                &rows[idx].text,
                *start_char,
                *end_char,
                color,
                rules,
                None,
                None,
                RowMatches::default(),
            ),
            Some(LogicalLineHighlight::Joined {
                logical_text,
                row_char_range,
            }) => logical_row_segments_with_selection(
                logical_text,
                &rows[idx].text,
                row_char_range.clone(),
                rules,
                None,
                None,
                RowMatches::default(),
            ),
            Some(LogicalLineHighlight::Continuation {
                prefix_chars,
                color,
            }) => continuation_row_segments_with_selection(
                &rows[idx].text,
                *prefix_chars,
                color,
                None,
                None,
                RowMatches::default(),
            ),
            None => row_segments_with_selection(
                &rows[idx].text,
                rules,
                None,
                None,
                RowMatches::default(),
            ),
        };
        segs.into_iter().map(|s| (s.text, s.color)).collect()
    }

    #[test]
    fn ut_hard_wrapped_agent_command_highlights_all_rows() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        // Hard-wrapped 80-column readline layout matching the reported screenshot.
        let r0 = "root@myd-ym62x-emmc:~# echo 0 > /sys/class/rtc/rtc1/wakealarm; echo +25 > /sys/c";
        let r1 =
            "lass/rtc/rtc1/wakealarm; echo alarm=$(cat /sys/class/rtc/rtc1/wakealarm) # [agent]";
        let r2 = "alarm=218 now=193 cons=N";
        let rows = make_wrapped_rows(&[(r0, false), (r1, false), (r2, false)]);

        let c0 = highlight_row_cells(&rows, 0, &rules, Some(173));
        assert!(
            c0.iter()
                .any(|(t, c)| t == "root@myd-ym62x-emmc" && c.as_deref() == Some("#7ec699")),
            "row 0 must keep green user@host: {c0:?}"
        );
        assert!(
            c0.iter()
                .any(|(t, c)| t == ":~" && c.as_deref() == Some("#56a8f5")),
            "row 0 must keep blue path: {c0:?}"
        );
        assert!(
            c0.iter()
                .any(|(t, c)| t.starts_with("echo 0 >") && c.as_deref() == Some("#edbe7a")),
            "row 0 command must be amber: {c0:?}"
        );

        let c1 = highlight_row_cells(&rows, 1, &rules, Some(173));
        assert_eq!(c1, vec![(r1.to_owned(), Some("#edbe7a".to_owned()))]);

        let c2 = highlight_row_cells(&rows, 2, &rules, Some(173));
        assert!(
            c2.iter().all(|(_, c)| c.is_none()),
            "output row must stay uncolored: {c2:?}"
        );

        // Exact 173-column hard-wrap width where row 0 fills the full viewport width.
        let prompt = "root@myd-ym62x-emmc:~# ";
        let cmd_prefix = "echo 0 > /sys/class/rtc/rtc1/wakealarm; ";
        let pad_len = 173 - prompt.chars().count() - cmd_prefix.chars().count();
        let w0 = format!("{prompt}{cmd_prefix}{}", "a".repeat(pad_len));
        assert_eq!(w0.chars().count(), 173);
        let w1 = "bbbbb --done # [agent]";
        let w2 = "done-output";
        let wrows = make_wrapped_rows(&[(w0.as_str(), false), (w1, false), (w2, false)]);
        let wc0 = highlight_row_cells(&wrows, 0, &rules, Some(173));
        assert!(
            wc0.iter()
                .any(|(t, c)| t == "root@myd-ym62x-emmc" && c.as_deref() == Some("#7ec699")),
            "173-col row 0 must keep green user@host: {wc0:?}"
        );
        assert!(
            wc0.iter()
                .any(|(t, c)| t.starts_with(cmd_prefix) && c.as_deref() == Some("#edbe7a")),
            "173-col row 0 command must be amber: {wc0:?}"
        );
        let wc1 = highlight_row_cells(&wrows, 1, &rules, Some(173));
        assert_eq!(wc1, vec![(w1.to_owned(), Some("#edbe7a".to_owned()))]);
        let wc2 = highlight_row_cells(&wrows, 2, &rules, Some(173));
        assert!(
            wc2.iter().all(|(_, c)| c.is_none()),
            "173-col output row must stay uncolored: {wc2:?}"
        );
    }

    #[test]
    fn ut_hard_wrapped_split_marker_and_trimmed_boundary_space() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let r0 = format!("root@rk3588:~# {} # [ag", "a".repeat(59));
        let r1 = "ent]";
        let rows = make_wrapped_rows(&[(r0.as_str(), false), (r1, false)]);
        let c0 = highlight_row_cells(&rows, 0, &rules, Some(80));
        assert!(c0.iter().any(|(_, c)| c.as_deref() == Some("#edbe7a")));
        let c1 = highlight_row_cells(&rows, 1, &rules, Some(80));
        assert_eq!(c1, vec![("ent]".to_owned(), Some("#edbe7a".to_owned()))]);

        // Space trimmed before `# [agent]` at wrap boundary.
        let t0 = format!("root@rk3588:~# {}", "x".repeat(65));
        let t1 = "# [agent]";
        let trimmed_rows = make_wrapped_rows(&[(t0.as_str(), false), (t1, false)]);
        let tc0 = highlight_row_cells(&trimmed_rows, 0, &rules, Some(80));
        assert!(tc0.iter().any(|(_, c)| c.as_deref() == Some("#edbe7a")));
        let tc1 = highlight_row_cells(&trimmed_rows, 1, &rules, Some(80));
        assert_eq!(
            tc1,
            vec![("# [agent]".to_owned(), Some("#edbe7a".to_owned()))]
        );
    }

    #[test]
    fn ut_ps2_multiline_backslash_quote_and_loop_agent_commands() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        // Backslash continuation.
        let rows = make_wrapped_rows(&[
            ("root@rk3588:~# echo foo \\", false),
            (">   bar \\", false),
            (">   baz # [agent]", false),
            ("foo bar baz", false),
        ]);
        let c0 = highlight_row_cells(&rows, 0, &rules, Some(120));
        assert!(
            c0.iter()
                .any(|(t, c)| t == "echo foo \\" && c.as_deref() == Some("#edbe7a")),
            "start line command must be amber: {c0:?}"
        );
        let c1 = highlight_row_cells(&rows, 1, &rules, Some(120));
        assert_eq!(
            c1,
            vec![
                ("> ".to_owned(), None),
                ("  bar \\".to_owned(), Some("#edbe7a".to_owned()))
            ]
        );
        let c2 = highlight_row_cells(&rows, 2, &rules, Some(120));
        assert_eq!(
            c2,
            vec![
                ("> ".to_owned(), None),
                ("  baz # [agent]".to_owned(), Some("#edbe7a".to_owned()))
            ]
        );
        let c3 = highlight_row_cells(&rows, 3, &rules, Some(120));
        assert!(c3.iter().all(|(_, c)| c.is_none()));

        // Tagged multi-line loop block where every line carries `# [agent]`.
        let loop_rows = make_wrapped_rows(&[
            ("root@rk3588:~# for i in 1 2; do # [agent]", false),
            (">   echo $i # [agent]", false),
            ("> done # [agent]", false),
        ]);
        let lc1 = highlight_row_cells(&loop_rows, 1, &rules, Some(120));
        assert_eq!(
            lc1,
            vec![
                ("> ".to_owned(), None),
                ("  echo $i # [agent]".to_owned(), Some("#edbe7a".to_owned()))
            ]
        );
        let lc2 = highlight_row_cells(&loop_rows, 2, &rules, Some(120));
        assert_eq!(
            lc2,
            vec![
                ("> ".to_owned(), None),
                ("done # [agent]".to_owned(), Some("#edbe7a".to_owned()))
            ]
        );
    }

    #[test]
    fn ut_standalone_agent_line_never_highlights_preceding_short_output() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let rows = make_wrapped_rows(&[
            ("root@rk3588:~# cat /etc/hosts", false),
            ("127.0.0.1 localhost", false),
            ("echo hi # [agent]", false),
        ]);
        let c0 = highlight_row_cells(&rows, 0, &rules, Some(120));
        assert!(
            c0.iter().all(|(_, c)| c.as_deref() != Some("#edbe7a")),
            "short preceding command must not turn amber: {c0:?}"
        );
        let c1 = highlight_row_cells(&rows, 1, &rules, Some(120));
        assert!(
            c1.iter().all(|(_, c)| c.is_none()),
            "short output line must stay uncolored: {c1:?}"
        );
        let c2 = highlight_row_cells(&rows, 2, &rules, Some(120));
        assert_eq!(
            c2,
            vec![("echo hi # [agent]".to_owned(), Some("#edbe7a".to_owned()))]
        );
    }

    #[test]
    fn ut_osc_agent_span_preserves_prompt_colors_and_overrides_marker_fallback() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let rows = vec![
            ScreenRow {
                text: "root@debian13:~# uname -a".to_owned(),
                fg: None,
                bg: None,
                wrapped: false,
                agent_span: Some((17, 25)),
            },
            ScreenRow {
                text: "> echo heredoc".to_owned(),
                fg: None,
                bg: None,
                wrapped: false,
                agent_span: Some((2, 14)),
            },
            ScreenRow {
                text: "root@debian12:~# id # [agent]".to_owned(),
                fg: None,
                bg: None,
                wrapped: false,
                agent_span: None,
            },
        ];

        // Row 0: prompt keeps green/blue colors and command body turns amber with no `# [agent]`.
        let c0 = highlight_row_cells(&rows, 0, &rules, Some(120));
        assert_eq!(
            c0,
            vec![
                ("root@debian13".to_owned(), Some("#7ec699".to_owned())),
                (":~".to_owned(), Some("#56a8f5".to_owned())),
                ("# ".to_owned(), None),
                ("uname -a".to_owned(), Some("#edbe7a".to_owned())),
            ]
        );

        // Row 1: PS2 continuation keeps `> ` uncolored and body amber.
        let c1 = highlight_row_cells(&rows, 1, &rules, Some(120));
        assert_eq!(
            c1,
            vec![
                ("> ".to_owned(), None),
                ("echo heredoc".to_owned(), Some("#edbe7a".to_owned())),
            ]
        );

        // Row 2: without agent_span, falls back to `# [agent]`.
        let c2 = highlight_row_cells(&rows, 2, &rules, Some(120));
        assert!(
            c2.iter()
                .any(|(t, c)| t == "id # [agent]" && c.as_deref() == Some("#edbe7a"))
        );

        // Disabling the built-in Agent rule also disables native OSC agent_span coloring.
        let no_agent_rules: Vec<CompiledRule> = rules
            .into_iter()
            .filter(|r| r.agent_marker.is_none())
            .collect();
        let disabled = highlight_row_cells(&rows, 0, &no_agent_rules, Some(120));
        assert!(
            disabled
                .iter()
                .all(|(_, c)| c.as_deref() != Some("#edbe7a"))
        );
    }

    #[test]
    fn ut_negative_wrap_width_ps2_guards_and_three_line_split_marker() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());

        // 173-col viewport: 78-char human command followed by a marker line MUST NOT join.
        let human_78 = format!("root@rk3588:~# {}", "h".repeat(63));
        assert_eq!(terminal_display_width(&human_78), 78);
        let neg_rows =
            make_wrapped_rows(&[(human_78.as_str(), false), ("echo agent # [agent]", false)]);
        let hc = highlight_row_cells(&neg_rows, 0, &rules, Some(173));
        assert!(
            hc.iter().all(|(_, c)| c.as_deref() != Some("#edbe7a")),
            "78-col human command on 173-col viewport must not join: {hc:?}"
        );

        // PS2 Branch 1 must stop on non-PS2 plain output lines.
        let ps2_b1_neg = make_wrapped_rows(&[
            ("root@rk3588:~# echo \"unclosed", false),
            ("plain stdout # [agent]", false),
        ]);
        let b1c = highlight_row_cells(&ps2_b1_neg, 0, &rules, Some(120));
        assert!(
            b1c.iter().all(|(_, c)| c.as_deref() != Some("#edbe7a")),
            "non-PS2 line must not close Branch 1: {b1c:?}"
        );

        // PS2 Branch 2 must stop at an untagged primary prompt line.
        let ps2_b2_neg = make_wrapped_rows(&[
            ("root@rk3588:~# echo tagged # [agent]", false),
            ("root@rk3588:~# for i in 1; do", false),
            ("> echo $i # [agent]", false),
        ]);
        let b2_hl = resolve_logical_line_highlight(
            ps2_b2_neg.len(),
            2,
            |i| ps2_b2_neg.get(i),
            Some(("# [agent]", "#edbe7a")),
            Some(120),
        );
        assert!(
            b2_hl.is_none(),
            "untagged primary prompt must stop Branch 2 scan: {b2_hl:?}"
        );

        // 3-line hard-wrapped command splitting `# [agent]` across `# [ag` + `ent]`.
        let l0 = format!("root@rk3588:~# {}", "x".repeat(65));
        let l1 = format!("{} # [ag", "y".repeat(73));
        let l2 = "ent]";
        let split3 = make_wrapped_rows(&[(l0.as_str(), false), (l1.as_str(), false), (l2, false)]);
        for idx in 0..3 {
            let cells = highlight_row_cells(&split3, idx, &rules, Some(80));
            assert!(
                cells.iter().any(|(_, c)| c.as_deref() == Some("#edbe7a")),
                "row {idx} of 3-line split marker must highlight: {cells:?}"
            );
        }

        // Genuine bare root `# ` prompt at idx > 0 wrapping across `# [ag` + `ent]`
        // must remain recognized as a primary prompt start without highlighting row 0.
        let bare_prompt_row = format!("# echo {} # [ag", "a".repeat(67));
        assert_eq!(terminal_display_width(&bare_prompt_row), 80);
        let bare_split = make_wrapped_rows(&[
            ("prev output", false),
            (bare_prompt_row.as_str(), false),
            ("ent]", false),
        ]);
        let b0 = highlight_row_cells(&bare_split, 0, &rules, Some(80));
        assert!(
            b0.iter().all(|(_, c)| c.is_none()),
            "row 0 must stay uncolored: {b0:?}"
        );
        for idx in 1..3 {
            let cells = highlight_row_cells(&bare_split, idx, &rules, Some(80));
            assert!(
                cells.iter().any(|(_, c)| c.as_deref() == Some("#edbe7a")),
                "row {idx} of bare `# ` split-marker prompt must highlight: {cells:?}"
            );
        }
    }

    #[test]
    fn ut_agent_span_and_continuation_compose_with_cursor_selection_and_utf8_search() {
        let rules =
            crate::highlight::compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let text = "root@d13:~# echo 中文";
        let hit_start = text.find("中文").unwrap();
        let hit = crate::highlight::SearchHit {
            row: 0,
            bytes: hit_start..(hit_start + "中文".len()),
        };
        let search = RowMatches {
            hits: std::slice::from_ref(&hit),
            current: Some(0),
        };
        let segs = agent_span_row_segments_with_selection(
            text,
            12,
            text.chars().count(),
            "#edbe7a",
            &rules,
            Some(12),
            Some((12, 16)),
            search,
        );
        assert!(segs.iter().any(|s| s.is_cursor));
        assert!(segs.iter().any(|s| s.selected));
        assert!(
            segs.iter()
                .any(|s| s.text == "中文" && s.search_match.is_some())
        );
        assert!(
            segs.iter()
                .any(|s| s.text == "root@d13" && s.color.as_deref() == Some("#7ec699"))
        );
        assert!(
            segs.iter()
                .any(|s| !s.is_cursor && !s.selected && s.color.as_deref() == Some("#edbe7a"))
        );

        let cont = continuation_row_segments_with_selection(
            "> echo 中文",
            2,
            "#edbe7a",
            Some(2),
            Some((2, 6)),
            RowMatches::default(),
        );
        assert!(cont.iter().any(|s| s.is_cursor));
        assert!(cont.iter().any(|s| s.selected));
    }
}
