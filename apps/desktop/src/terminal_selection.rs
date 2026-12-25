//! Pure terminal text selection model, hit-testing math, and text extraction.

use std::borrow::Cow;

/// A character boundary in a flattened list of terminal lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub row: usize,
    pub col: usize,
}

/// How mouse clicks and drags expand a terminal selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionGranularity {
    Char,
    Word,
    Line,
}

/// Vertical hit-test classification against a uniform-height row list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowHit {
    Above,
    Row(usize),
    Below,
}

/// Pointer vertical position relative to a scrollable terminal text viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DragEdge {
    /// Pointer is above the viewport top edge by `overshoot_px` (`> 0.0`).
    Above(f32),
    /// Pointer is vertically inside the viewport.
    Inside,
    /// Pointer is below the viewport bottom edge by `overshoot_px` (`> 0.0`).
    Below(f32),
}

const DRAG_AUTOSCROLL_MIN_PX_PER_60HZ: f32 = 8.0;
const DRAG_AUTOSCROLL_MAX_PX_PER_60HZ: f32 = 96.0;
const DRAG_AUTOSCROLL_RAMP_PX: f32 = 120.0;

/// Classify `pointer_y` against `[viewport_top, viewport_bottom]`.
#[must_use]
pub fn classify_drag_edge(pointer_y: f32, viewport_top: f32, viewport_bottom: f32) -> DragEdge {
    if !pointer_y.is_finite()
        || !viewport_top.is_finite()
        || !viewport_bottom.is_finite()
        || viewport_bottom <= viewport_top
    {
        return DragEdge::Inside;
    }
    if pointer_y < viewport_top {
        DragEdge::Above(viewport_top - pointer_y)
    } else if pointer_y > viewport_bottom {
        DragEdge::Below(pointer_y - viewport_bottom)
    } else {
        DragEdge::Inside
    }
}

/// Compute signed scroll offset delta in pixels for one frame tick.
///
/// Positive deltas scroll upward toward row 0; negative deltas scroll downward
/// toward the tail.
#[must_use]
pub fn drag_autoscroll_step(edge: DragEdge, dt_secs: f32, speed_multiplier: f32) -> Option<f32> {
    let (overshoot, sign) = match edge {
        DragEdge::Above(overshoot) => (overshoot, 1.0_f32),
        DragEdge::Below(overshoot) => (overshoot, -1.0_f32),
        DragEdge::Inside => return None,
    };
    let clean_overshoot = if overshoot.is_finite() {
        overshoot.max(0.0)
    } else {
        0.0
    };
    let t = (clean_overshoot / DRAG_AUTOSCROLL_RAMP_PX).clamp(0.0, 1.0);
    let eased = 0.4 * t + 0.6 * t * t;
    let base = DRAG_AUTOSCROLL_MIN_PX_PER_60HZ
        + (DRAG_AUTOSCROLL_MAX_PX_PER_60HZ - DRAG_AUTOSCROLL_MIN_PX_PER_60HZ) * eased;
    let dt_scale = if dt_secs.is_finite() && dt_secs > 0.0 {
        (dt_secs * 60.0).clamp(0.25, 3.0)
    } else {
        1.0
    };
    let mult = if speed_multiplier.is_finite() {
        speed_multiplier.clamp(0.25, 4.0)
    } else {
        1.0
    };
    Some(sign * base * dt_scale * mult)
}

/// Resolve the visible boundary row index when dragging above or below the viewport.
#[must_use]
pub fn edge_clamped_row(
    edge: DragEdge,
    offset_y: f32,
    viewport_height: f32,
    row_height: f32,
    item_count: usize,
) -> Option<usize> {
    if item_count == 0
        || row_height <= 0.0
        || !offset_y.is_finite()
        || !viewport_height.is_finite()
        || viewport_height <= 0.0
    {
        return None;
    }
    let rel_y = match edge {
        DragEdge::Above(_) => (-offset_y).max(0.0),
        DragEdge::Below(_) => ((viewport_height - 1.0).max(0.0) - offset_y).max(0.0),
        DragEdge::Inside => return None,
    };
    match hit_test_row(rel_y, row_height, item_count)? {
        RowHit::Above => Some(0),
        RowHit::Row(row) => Some(row),
        RowHit::Below => Some(item_count - 1),
    }
}

/// Active or dragging text selection in a terminal viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSelection {
    anchor_start: TextPoint,
    anchor_end: TextPoint,
    focus_start: TextPoint,
    focus_end: TextPoint,
    pub granularity: SelectionGranularity,
    pub dragging: bool,
}

impl TerminalSelection {
    /// Start a character selection at `point`.
    #[must_use]
    pub fn start_char(point: TextPoint) -> Self {
        Self {
            anchor_start: point,
            anchor_end: point,
            focus_start: point,
            focus_end: point,
            granularity: SelectionGranularity::Char,
            dragging: true,
        }
    }

    /// Start a word selection around `char_idx` on `row`.
    #[must_use]
    pub fn start_word(row: usize, char_idx: usize, row_text: &str) -> Self {
        let (start, end) = word_bounds_at(row_text, char_idx);
        let a = TextPoint { row, col: start };
        let b = TextPoint { row, col: end };
        Self {
            anchor_start: a,
            anchor_end: b,
            focus_start: a,
            focus_end: b,
            granularity: SelectionGranularity::Word,
            dragging: true,
        }
    }

    /// Start a full-line selection on `row`.
    #[must_use]
    pub fn start_line(row: usize, row_text: &str) -> Self {
        let end_col = row_text.chars().count();
        let a = TextPoint { row, col: 0 };
        let b = TextPoint { row, col: end_col };
        Self {
            anchor_start: a,
            anchor_end: b,
            focus_start: a,
            focus_end: b,
            granularity: SelectionGranularity::Line,
            dragging: true,
        }
    }

    /// Update the focus end while dragging, returning `true` when the span changes.
    pub fn update(&mut self, point: TextPoint, row_text: &str) -> bool {
        let (next_start, next_end) = match self.granularity {
            SelectionGranularity::Char => (point, point),
            SelectionGranularity::Word => {
                let (start, end) = word_bounds_at(row_text, point.col);
                (
                    TextPoint {
                        row: point.row,
                        col: start,
                    },
                    TextPoint {
                        row: point.row,
                        col: end,
                    },
                )
            }
            SelectionGranularity::Line => (
                TextPoint {
                    row: point.row,
                    col: 0,
                },
                TextPoint {
                    row: point.row,
                    col: row_text.chars().count(),
                },
            ),
        };
        if self.focus_start == next_start && self.focus_end == next_end {
            return false;
        }
        self.focus_start = next_start;
        self.focus_end = next_end;
        true
    }

    /// Ordered `(start, end)` endpoints.
    #[must_use]
    pub fn normalized(&self) -> (TextPoint, TextPoint) {
        (
            self.anchor_start.min(self.focus_start),
            self.anchor_end.max(self.focus_end),
        )
    }

    /// Whether the selection spans zero characters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let (start, end) = self.normalized();
        start >= end
    }

    /// Shift all row indices downward when earlier scrollback rows are prepended.
    pub fn shift_rows(&mut self, delta: usize) {
        self.anchor_start.row = self.anchor_start.row.saturating_add(delta);
        self.anchor_end.row = self.anchor_end.row.saturating_add(delta);
        self.focus_start.row = self.focus_start.row.saturating_add(delta);
        self.focus_end.row = self.focus_end.row.saturating_add(delta);
    }

    /// Selected character range `(start_col, end_col)` within `row`.
    #[must_use]
    pub fn row_range(&self, row: usize, row_char_len: usize) -> Option<(usize, usize)> {
        let (start, end) = self.normalized();
        if start >= end || row < start.row || row > end.row {
            return None;
        }
        let col_start = if row == start.row {
            start.col.min(row_char_len)
        } else {
            0
        };
        let col_end = if row == end.row {
            end.col.min(row_char_len)
        } else {
            row_char_len
        };
        (col_start < col_end).then_some((col_start, col_end))
    }

    /// Extract selected plain text across `0..item_count`, joined with `\n`.
    pub fn extract_text<'a>(
        &self,
        item_count: usize,
        row_text: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> Option<String> {
        if item_count == 0 {
            return None;
        }
        let (start, end) = self.normalized();
        if start >= end || start.row >= item_count {
            return None;
        }
        let last_row = end.row.min(item_count - 1);
        let mut lines = Vec::with_capacity(last_row - start.row + 1);
        for row in start.row..=last_row {
            let text = row_text(row).unwrap_or(Cow::Borrowed(""));
            let char_len = text.chars().count();
            let col_start = if row == start.row {
                start.col.min(char_len)
            } else {
                0
            };
            let col_end = if row == end.row {
                end.col.min(char_len)
            } else {
                char_len
            };
            lines.push(slice_chars(text.as_ref(), col_start, col_end).to_owned());
        }
        let joined = lines.join("\n");
        (!joined.is_empty()).then_some(joined)
    }
}

/// Classify a vertical coordinate relative to content top against uniform-height rows.
#[must_use]
pub fn hit_test_row(rel_y: f32, row_height: f32, item_count: usize) -> Option<RowHit> {
    if item_count == 0 || row_height <= 0.0 || !rel_y.is_finite() {
        return None;
    }
    if rel_y < 0.0 {
        return Some(RowHit::Above);
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rel_y >= 0.0 and row_height > 0.0 are guarded above; saturating cast is bounds-checked against item_count"
    )]
    let row = (rel_y / row_height).floor() as usize;
    if row >= item_count {
        Some(RowHit::Below)
    } else {
        Some(RowHit::Row(row))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Other,
}

fn char_class(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Space
    } else if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '~' | '+') {
        CharClass::Word
    } else {
        CharClass::Other
    }
}

/// Word/token character range `(start, end)` around `char_idx`.
#[must_use]
pub fn word_bounds_at(text: &str, char_idx: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len == 0 || char_idx >= len {
        return (len, len);
    }
    let target = char_class(chars[char_idx]);
    let mut start = char_idx;
    while start > 0 && char_class(chars[start - 1]) == target {
        start -= 1;
    }
    let mut end = char_idx + 1;
    while end < len && char_class(chars[end]) == target {
        end += 1;
    }
    (start, end)
}

/// Convert a UTF-8 byte index into a character offset safely.
#[must_use]
pub fn byte_to_char_index(text: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(text.len());
    let mut chars = 0;
    for (idx, _) in text.char_indices() {
        if idx >= clamped {
            return chars;
        }
        chars += 1;
    }
    chars
}

/// Slice `text` by character offsets `[start_char..end_char)`.
#[must_use]
pub fn slice_chars(text: &str, start_char: usize, end_char: usize) -> &str {
    if start_char >= end_char {
        return "";
    }
    let mut start_byte = text.len();
    let mut end_byte = text.len();
    for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
        if char_idx == start_char {
            start_byte = byte_idx;
        }
        if char_idx == end_char {
            end_byte = byte_idx;
            break;
        }
    }
    if start_byte >= end_byte {
        ""
    } else {
        &text[start_byte..end_byte]
    }
}

/// Split a plain line into `(slice, selected)` runs for highlighted selection rendering.
#[must_use]
pub fn split_plain_selection(text: &str, range: Option<(usize, usize)>) -> Vec<(&str, bool)> {
    let Some((start, end)) = range else {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![(text, false)]
        };
    };
    let char_len = text.chars().count();
    let start = start.min(char_len);
    let end = end.min(char_len);
    if start >= end {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![(text, false)]
        };
    }
    let mut out = Vec::with_capacity(3);
    let before = slice_chars(text, 0, start);
    if !before.is_empty() {
        out.push((before, false));
    }
    let mid = slice_chars(text, start, end);
    if !mid.is_empty() {
        out.push((mid, true));
    }
    let after = slice_chars(text, end, char_len);
    if !after.is_empty() {
        out.push((after, false));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows<'a>(items: &'a [&'a str]) -> impl Fn(usize) -> Option<Cow<'a, str>> {
        move |idx| items.get(idx).copied().map(Cow::Borrowed)
    }

    #[test]
    fn char_selection_handles_forward_backward_and_multiline_extraction() {
        let lines = [
            "root@KC:~# ls",
            "emmc_cp_test.sh   seq_write_multi.0.0   shutdown.sh",
            "",
            "root@KC:~# ",
        ];
        let mut sel = TerminalSelection::start_char(TextPoint { row: 1, col: 0 });
        assert!(sel.is_empty());
        assert_eq!(sel.extract_text(lines.len(), rows(&lines)), None);
        assert!(sel.update(TextPoint { row: 1, col: 15 }, lines[1]));
        assert_eq!(
            sel.extract_text(lines.len(), rows(&lines)).as_deref(),
            Some("emmc_cp_test.sh")
        );

        let mut back = TerminalSelection::start_char(TextPoint { row: 3, col: 4 });
        back.update(TextPoint { row: 1, col: 40 }, lines[1]);
        assert_eq!(back.row_range(0, lines[0].len()), None);
        assert_eq!(back.row_range(1, lines[1].len()), Some((40, 51)));
        assert_eq!(back.row_range(2, lines[2].len()), None);
        assert_eq!(back.row_range(3, lines[3].len()), Some((0, 4)));
        assert_eq!(
            back.extract_text(lines.len(), rows(&lines)).as_deref(),
            Some("shutdown.sh\n\nroot")
        );
    }

    #[test]
    fn word_and_line_selection_cover_terminal_filenames_and_drag_extension() {
        let line = "emmc_cp_test.sh   seq_write_multi.0.0   shutdown.sh";
        let mut word = TerminalSelection::start_word(0, 5, line);
        assert_eq!(
            word.extract_text(1, rows(&[line])).as_deref(),
            Some("emmc_cp_test.sh")
        );
        word.update(TextPoint { row: 0, col: 22 }, line);
        assert_eq!(
            word.extract_text(1, rows(&[line])).as_deref(),
            Some("emmc_cp_test.sh   seq_write_multi.0.0")
        );

        let past_eol = TerminalSelection::start_word(0, line.len(), line);
        assert!(past_eol.is_empty());

        let lines = ["first line", "second line", "third line"];
        let mut full = TerminalSelection::start_line(1, lines[1]);
        assert_eq!(
            full.extract_text(lines.len(), rows(&lines)).as_deref(),
            Some("second line")
        );
        full.update(TextPoint { row: 0, col: 2 }, lines[0]);
        assert_eq!(
            full.extract_text(lines.len(), rows(&lines)).as_deref(),
            Some("first line\nsecond line")
        );
    }

    #[test]
    fn multibyte_slicing_and_byte_to_char_conversion_are_utf8_safe() {
        let text = "abc🎉ok";
        assert_eq!(byte_to_char_index(text, 0), 0);
        assert_eq!(byte_to_char_index(text, 1), 1);
        assert_eq!(byte_to_char_index(text, 3), 3);
        assert_eq!(byte_to_char_index(text, 7), 4);
        assert_eq!(byte_to_char_index(text, text.len()), 6);
        assert_eq!(slice_chars(text, 1, 5), "bc🎉o");
        assert_eq!(
            split_plain_selection(text, Some((2, 4))),
            vec![("ab", false), ("c🎉", true), ("ok", false)]
        );
    }

    #[test]
    fn hit_test_row_and_shrunk_buffer_clamping_never_panic() {
        assert_eq!(hit_test_row(0.0, 20.0, 0), None);
        assert_eq!(hit_test_row(-5.0, 20.0, 3), Some(RowHit::Above));
        assert_eq!(hit_test_row(25.0, 20.0, 3), Some(RowHit::Row(1)));
        assert_eq!(hit_test_row(65.0, 20.0, 3), Some(RowHit::Below));

        let mut sel = TerminalSelection::start_char(TextPoint { row: 0, col: 0 });
        sel.update(TextPoint { row: 10, col: 50 }, "short");
        assert_eq!(
            sel.extract_text(2, rows(&["alpha", "beta"])).as_deref(),
            Some("alpha\nbeta")
        );
    }

    #[test]
    fn shift_rows_keeps_selection_aligned_after_history_prepend() {
        let mut sel = TerminalSelection::start_char(TextPoint { row: 2, col: 1 });
        sel.update(TextPoint { row: 4, col: 5 }, "123456");
        sel.shift_rows(3000);
        assert_eq!(
            sel.normalized(),
            (
                TextPoint { row: 3002, col: 1 },
                TextPoint { row: 3004, col: 5 }
            )
        );
    }

    #[test]
    fn hit_test_row_stays_accurate_deep_in_scrollback_with_snapped_row_height() {
        let snapped_row_height = 21.0_f32;
        let item_count = 4000;
        let target_row = 3950;
        let rel_y = 3950.0_f32 * snapped_row_height + 5.0;
        assert_eq!(
            hit_test_row(rel_y, snapped_row_height, item_count),
            Some(RowHit::Row(target_row))
        );
    }

    #[test]
    fn classify_drag_edge_handles_bounds_and_degenerate_inputs() {
        assert_eq!(
            classify_drag_edge(90.0, 100.0, 400.0),
            DragEdge::Above(10.0)
        );
        assert_eq!(classify_drag_edge(100.0, 100.0, 400.0), DragEdge::Inside);
        assert_eq!(classify_drag_edge(250.0, 100.0, 400.0), DragEdge::Inside);
        assert_eq!(classify_drag_edge(400.0, 100.0, 400.0), DragEdge::Inside);
        assert_eq!(
            classify_drag_edge(425.0, 100.0, 400.0),
            DragEdge::Below(25.0)
        );

        // Non-finite or inverted bounds degrade safely to Inside.
        assert_eq!(classify_drag_edge(f32::NAN, 100.0, 400.0), DragEdge::Inside);
        assert_eq!(
            classify_drag_edge(50.0, f32::INFINITY, 400.0),
            DragEdge::Inside
        );
        assert_eq!(classify_drag_edge(50.0, 400.0, 100.0), DragEdge::Inside);
        assert_eq!(classify_drag_edge(50.0, 200.0, 200.0), DragEdge::Inside);
    }

    #[test]
    fn drag_autoscroll_step_ramps_with_overshoot_dt_and_speed_multiplier() {
        assert_eq!(
            drag_autoscroll_step(DragEdge::Inside, 1.0 / 60.0, 1.0),
            None
        );

        let up_small = drag_autoscroll_step(DragEdge::Above(10.0), 1.0 / 60.0, 1.0).unwrap();
        let up_mid = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 60.0, 1.0).unwrap();
        let up_max = drag_autoscroll_step(DragEdge::Above(140.0), 1.0 / 60.0, 1.0).unwrap();
        let up_over = drag_autoscroll_step(DragEdge::Above(999.0), 1.0 / 60.0, 1.0).unwrap();
        assert!(up_small > 0.0);
        assert!(up_mid > up_small);
        assert!(up_max > up_mid);
        assert!((up_max - up_over).abs() < 1e-4);

        let down_mid = drag_autoscroll_step(DragEdge::Below(60.0), 1.0 / 60.0, 1.0).unwrap();
        assert!((up_mid + down_mid).abs() < 1e-4);

        // Higher refresh rates scale steps down proportionally (clamped at 0.25x..=3.0x).
        let at_120hz = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 120.0, 1.0).unwrap();
        assert!((at_120hz * 2.0 - up_mid).abs() < 1e-3);
        let at_240hz = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 240.0, 1.0).unwrap();
        assert!((at_240hz * 4.0 - up_mid).abs() < 1e-3);
        let tiny_dt = drag_autoscroll_step(DragEdge::Above(60.0), 1e-5, 1.0).unwrap();
        assert!((tiny_dt - at_240hz).abs() < 1e-4);
        let stalled_dt = drag_autoscroll_step(DragEdge::Above(60.0), 2.0, 1.0).unwrap();
        assert!((stalled_dt - up_mid * 3.0).abs() < 1e-3);

        // Speed multiplier is clamped to 0.25..=4.0 and NaN falls back to 1.0.
        let slow = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 60.0, 0.01).unwrap();
        let fast = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 60.0, 100.0).unwrap();
        let nan_mult = drag_autoscroll_step(DragEdge::Above(60.0), 1.0 / 60.0, f32::NAN).unwrap();
        assert!((slow - up_mid * 0.25).abs() < 1e-3);
        assert!((fast - up_mid * 4.0).abs() < 1e-3);
        assert!((nan_mult - up_mid).abs() < 1e-4);
    }

    #[test]
    fn edge_clamped_row_tracks_visible_boundaries_across_deep_scrollback() {
        let row_h = 20.0_f32;
        let vp_h = 200.0_f32;
        let count = 4000_usize;

        // At top (offset_y = 0.0): visible rows 0..10.
        assert_eq!(
            edge_clamped_row(DragEdge::Above(5.0), 0.0, vp_h, row_h, count),
            Some(0)
        );
        assert_eq!(
            edge_clamped_row(DragEdge::Below(5.0), 0.0, vp_h, row_h, count),
            Some(9)
        );
        assert_eq!(
            edge_clamped_row(DragEdge::Inside, 0.0, vp_h, row_h, count),
            None
        );

        // Scrolled deep in scrollback to row 3950..3960.
        let offset_y = -(3950.0 * row_h);
        assert_eq!(
            edge_clamped_row(DragEdge::Above(20.0), offset_y, vp_h, row_h, count),
            Some(3950)
        );
        assert_eq!(
            edge_clamped_row(DragEdge::Below(20.0), offset_y, vp_h, row_h, count),
            Some(3959)
        );

        // Bottom edge clamps to last valid item index (count = 4000, visible = 10 rows).
        let bottom_offset = -(3990.0_f32 * row_h);
        assert_eq!(
            edge_clamped_row(DragEdge::Below(10.0), bottom_offset, vp_h, row_h, count),
            Some(count - 1)
        );

        // Degenerate geometry returns None safely.
        assert_eq!(
            edge_clamped_row(DragEdge::Above(10.0), 0.0, vp_h, row_h, 0),
            None
        );
        assert_eq!(
            edge_clamped_row(DragEdge::Above(10.0), f32::NAN, vp_h, row_h, count),
            None
        );
        assert_eq!(
            edge_clamped_row(DragEdge::Below(10.0), 0.0, 0.0, row_h, count),
            None
        );
    }
}
