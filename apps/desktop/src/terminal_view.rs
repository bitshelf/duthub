//! Colored ANSI serial terminal buffer & GPUI rendering helpers.
//!
//! Renders full 24-bit RGB [`ScreenSnapshot`] rows alongside live
//! [`SerialChunkDto`] status/error lines (such as `[serial] COM8 @ 115200 已打开`
//! or open failure messages) so both real hardware UART streams and initial
//! open diagnostics are always immediately visible.

use duthub_core::ipc::{ChunkStyle, ScreenRow, ScreenSnapshot};
use duthub_proto::dto::SerialChunkDto;
use gpui_kit::{IntoElement, ParentElement, SharedString, Styled, div, px};

use crate::theme::{self, Palette};

/// Maximum buffered status/RX fallback chunks retained per DUT tab.
const MAX_CHUNKS: usize = 300;

/// Per-DUT live terminal state tracked on the thin client.
#[derive(Debug, Clone, Default)]
pub struct TerminalBuffer {
    pub snapshot: Option<ScreenSnapshot>,
    pub screen_text: String,
    pub chunks: Vec<SerialChunkDto>,
    pub seq: u64,
    pub line_ending: &'static str,
    pub find_open: bool,
    pub find_query: String,
    pub find_index: usize,
    pub disconnected_reason: Option<String>,
}

impl TerminalBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            line_ending: "lf",
            ..Self::default()
        }
    }

    /// Push one live `UiEvent::SerialChunk` without duplicating sequence numbers.
    pub fn push_chunk(&mut self, seq: u64, text: String, style: ChunkStyle) {
        if seq > 0 && self.chunks.iter().any(|c| c.seq == seq) {
            return;
        }
        if seq > self.seq {
            self.seq = seq;
        }
        self.chunks.push(SerialChunkDto {
            seq,
            text,
            style: format!("{style:?}").to_ascii_lowercase(),
        });
        if self.chunks.len() > MAX_CHUNKS {
            let drain = self.chunks.len() - MAX_CHUNKS;
            self.chunks.drain(0..drain);
        }
    }

    /// Merge recent chunks returned by `session.screen`.
    pub fn merge_chunks(&mut self, incoming: Vec<SerialChunkDto>) {
        for item in incoming {
            if item.seq == 0 || !self.chunks.iter().any(|c| c.seq == item.seq) {
                if item.seq > self.seq {
                    self.seq = item.seq;
                }
                self.chunks.push(item);
            }
        }
        if self.chunks.len() > MAX_CHUNKS {
            let drain = self.chunks.len() - MAX_CHUNKS;
            self.chunks.drain(0..drain);
        }
    }

    /// Replace the live VT100 [`ScreenSnapshot`].
    pub fn update_snapshot(&mut self, seq: u64, snapshot: ScreenSnapshot) {
        if seq > self.seq {
            self.seq = seq;
        }
        self.snapshot = Some(snapshot);
    }

    /// Plain-text representation for `Ctrl+Shift+C` clipboard copy and find match counting.
    #[must_use]
    pub fn plain_text(&self) -> String {
        if let Some(snap) = &self.snapshot {
            let out = snap
                .rows
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if !out.trim().is_empty() {
                return out;
            }
        }
        if !self.screen_text.trim().is_empty() {
            return self.screen_text.clone();
        }
        self.chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Count case-insensitive occurrences of `self.find_query` in the terminal text.
    #[must_use]
    pub fn find_match_count(&self) -> usize {
        let q = self.find_query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return 0;
        }
        self.plain_text().to_ascii_lowercase().matches(&q).count()
    }
}

/// Normalize clipboard paste text (`CRLF` and bare `LF` -> `CR`) for serial UART shells.
#[must_use]
pub fn normalize_paste_bytes(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// Render all rows of a [`ScreenSnapshot`] with 24-bit ANSI colors, cursor highlight,
/// and optional search highlighting.
#[must_use]
pub fn render_snapshot_rows(
    snap: &ScreenSnapshot,
    p: &Palette,
    font_size: f32,
    find_query: &str,
) -> Vec<gpui_kit::AnyElement> {
    let needle = find_query.trim().to_ascii_lowercase();
    let cursor_row = snap.cursor_row.and_then(|r| usize::try_from(r).ok());
    let cursor_char = snap.cursor_char.and_then(|c| usize::try_from(c).ok());

    snap.rows
        .iter()
        .enumerate()
        .map(|(row_idx, row)| {
            let cursor_col = if cursor_row == Some(row_idx) {
                cursor_char
            } else {
                None
            };
            render_single_row(row, p, font_size, cursor_col, &needle).into_any_element()
        })
        .collect()
}

fn render_single_row(
    row: &ScreenRow,
    p: &Palette,
    font_size: f32,
    cursor_col: Option<usize>,
    needle: &str,
) -> gpui_kit::Div {
    let line_height = (font_size * 1.42).max(16.0);
    let fg = row.fg.map_or(p.term_fg, theme::rgba_hex);
    let bg = row.bg.map(theme::rgba_hex);
    let is_match = !needle.is_empty() && row.text.to_ascii_lowercase().contains(needle);

    let mut line = div()
        .w_full()
        .min_h(px(line_height))
        .flex()
        .flex_row()
        .items_center();

    if let Some(bg_col) = bg {
        line = line.bg(bg_col);
    }

    let Some(col) = cursor_col else {
        let mut text_div =
            div()
                .text_size(px(font_size))
                .text_color(if is_match { p.match_fg } else { fg });
        if is_match {
            text_div = text_div.bg(p.match_);
        }
        return line.child(text_div.child(SharedString::from(if row.text.is_empty() {
            " ".to_owned()
        } else {
            row.text.clone()
        })));
    };

    let chars: Vec<char> = row.text.chars().collect();
    let before: String = chars.iter().take(col).collect();
    let cursor_ch: String = chars
        .get(col)
        .map_or_else(|| " ".to_owned(), std::string::ToString::to_string);
    let after: String = chars.iter().skip(col.saturating_add(1)).collect();

    if !before.is_empty() {
        line = line.child(
            div()
                .text_size(px(font_size))
                .text_color(fg)
                .child(SharedString::from(before)),
        );
    }
    line = line.child(
        div()
            .text_size(px(font_size))
            .bg(p.accent)
            .text_color(p.term)
            .child(SharedString::from(cursor_ch)),
    );
    if !after.is_empty() {
        line = line.child(
            div()
                .text_size(px(font_size))
                .text_color(fg)
                .child(SharedString::from(after)),
        );
    }
    line
}

/// Render status / diagnostic / raw fallback [`SerialChunkDto`] lines.
#[must_use]
pub fn render_chunk_lines(
    chunks: &[SerialChunkDto],
    p: &Palette,
    font_size: f32,
) -> Vec<gpui_kit::AnyElement> {
    let line_height = (font_size * 1.42).max(16.0);
    chunks
        .iter()
        .map(|chunk| {
            let color = match chunk.style.as_str() {
                "error" => p.red,
                "mark" => p.warn,
                "good" | "prompt" => p.accent,
                "dim" => p.muted,
                _ => p.term_fg,
            };
            div()
                .w_full()
                .min_h(px(line_height))
                .text_size(px(font_size))
                .text_color(color)
                .child(SharedString::from(chunk.text.clone()))
                .into_any_element()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_normalization_collapses_crlf_and_lf_to_cr() {
        assert_eq!(normalize_paste_bytes("a\r\nb\nc"), b"a\rb\rc");
    }

    #[test]
    fn buffer_deduplicates_chunks_and_counts_find_matches() {
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(1, "[serial] COM8 @ 115200 opened".into(), ChunkStyle::Dim);
        buf.push_chunk(1, "duplicate".into(), ChunkStyle::Dim);
        buf.push_chunk(2, "U-Boot SPL ready on COM8".into(), ChunkStyle::Normal);
        assert_eq!(buf.chunks.len(), 2);
        buf.find_query = "com8".into();
        assert_eq!(buf.find_match_count(), 2);
    }
}
