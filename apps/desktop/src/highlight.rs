//! Prompt regular expression highlighting for "serial port" log segmentation consumption side ——
//! sermcp-style rendering overlay layer:
//! Read-only snapshot row text, returning segmented styles. The rendering layer processes the
//! segments into internal children.
//! Does not interfere with RX/TX data streams, and does not enter.log/audit (pit #22 hierarchical
//! red line).
//!
//! Rule semantics: Rules take effect in the order they are configured. The one that arrives first
//! will be processed first (matches overlapping with already occupied intervals will be discarded).
//! The style of the cursor unit always takes precedence over others (inverted blocks cannot be
//! overwritten by other styles).

use std::ops::Range;

/// A configured foreground rule compiled once for the terminal renderer.
#[derive(Debug)]
pub struct CompiledRule {
    pub regex: fancy_regex::Regex,
    pub color: String,
    /// Unescaped literal marker when this rule is the built-in Agent command highlight rule.
    pub agent_marker: Option<String>,
}

/// Return the `(marker, color)` of the first enabled built-in Agent command highlight rule.
#[must_use]
pub fn active_agent_highlight(rules: &[CompiledRule]) -> Option<(&str, &str)> {
    rules.iter().find_map(|rule| {
        rule.agent_marker
            .as_deref()
            .map(|marker| (marker, rule.color.as_str()))
    })
}

/// Context computed across physical snapshot rows to keep wrapped and multi-line commands
/// highlighted consistently without altering cursor, selection, or search coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogicalLineHighlight {
    /// Native OSC 3008 / OSC 133 Agent command span on a single physical row.
    /// Keeps prompt prefix rules intact on `0..start_char` and highlights `start_char..end_char`.
    AgentSpan {
        start_char: usize,
        end_char: usize,
        color: String,
    },
    /// Soft-wrapped or hard-wrapped command reconstructed into a single logical string.
    Joined {
        logical_text: String,
        row_char_range: Range<usize>,
    },
    /// Continuation row of a multi-line Agent command (such as PS2 `>   bar \`).
    /// Keeps the first `prefix_chars` characters uncolored and highlights the remainder.
    Continuation { prefix_chars: usize, color: String },
}

/// Byte ranges within one displayed terminal row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    pub row: usize,
    pub bytes: Range<usize>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RowMatches<'a> {
    pub hits: &'a [SearchHit],
    pub current: Option<usize>,
}

/// Compile configured prompt highlight rules, falling back to the built-in
/// default prompt rules when the user has not configured custom entries.
#[must_use]
pub fn compile_prompt_rules(rules: &[duthub_core::model::PromptRule]) -> Vec<CompiledRule> {
    let defaults;
    let source = if rules.is_empty() {
        defaults = duthub_core::model::default_highlight_rules();
        defaults.as_slice()
    } else {
        rules
    };
    source
        .iter()
        .filter(|rule| rule.enabled && !rule.regex.trim().is_empty())
        .filter_map(|rule| {
            fancy_regex::RegexBuilder::new(&rule.regex)
                .backtrack_limit(100_000)
                .build()
                .ok()
                .map(|regex| CompiledRule {
                    agent_marker: duthub_core::model::PromptRule::extract_builtin_agent_marker(
                        &rule.regex,
                    ),
                    regex,
                    color: rule.color.clone(),
                })
        })
        .collect()
}

pub fn terminal_search(query: &str, regex_mode: bool) -> fancy_regex::Result<fancy_regex::Regex> {
    let pattern = if regex_mode {
        std::borrow::Cow::Borrowed(query)
    } else {
        fancy_regex::escape(query)
    };
    fancy_regex::RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .backtrack_limit(100_000)
        .build()
}

pub fn search_row(
    pattern: &fancy_regex::Regex,
    text: &str,
    row: usize,
    hits: &mut Vec<SearchHit>,
) -> fancy_regex::Result<()> {
    for found in pattern.find_iter(text) {
        let bytes = found?.range();
        if !bytes.is_empty() {
            hits.push(SearchHit { row, bytes });
        }
    }
    Ok(())
}

/// Both the preview and terminal honor the optional named highlight group.
pub fn rule_matches<'a>(
    pattern: &'a fancy_regex::Regex,
    text: &'a str,
) -> impl Iterator<Item = fancy_regex::Result<fancy_regex::Match<'a>>> {
    let named = pattern
        .capture_names()
        .any(|name| name == Some("highlight"));
    pattern
        .captures_iter(text)
        .filter_map(move |result| match result {
            Ok(captures) => if named {
                captures.name("highlight")
            } else {
                captures.get(0)
            }
            .map(Ok),
            Err(error) => Some(Err(error)),
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchStyle {
    Ordinary,
    Current,
}

/// A single styled rendering segment: text + optional foreground override +
/// cursor/selection flags.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Segment {
    pub text: String,
    /// None = row default foreground; Some(hex) = rule color; cursor segment
    /// uses inverted colors in the renderer.
    pub color: Option<String>,
    /// This segment contains the terminal cursor cell.
    pub is_cursor: bool,
    /// This segment falls inside the active mouse text selection.
    pub selected: bool,
    pub search_match: Option<SearchStyle>,
}

/// Splits a row into styled segments according to highlight rules and cursor.
/// `cursor_char` is the cursor character offset (`None` if not on this row;
/// beyond `text.chars().count()` appends a virtual trailing space cursor).
#[cfg(test)]
#[must_use]
pub fn row_segments(text: &str, rules: &[CompiledRule], cursor_char: Option<u32>) -> Vec<Segment> {
    row_segments_with_selection(text, rules, cursor_char, None, RowMatches::default())
}

fn collect_highlight_colors<'a>(
    text: &str,
    byte_offsets: &[usize],
    len: usize,
    rules: &'a [CompiledRule],
) -> Vec<Option<&'a str>> {
    let byte_to_char = |byte_pos: usize| -> usize {
        if byte_pos >= text.len() {
            len
        } else {
            byte_offsets.binary_search(&byte_pos).unwrap_or(len)
        }
    };

    // 1) Collect non-overlapping highlight spans in rule priority order.
    let mut ranges: Vec<(usize, usize, &str)> = Vec::new();
    for rule in rules {
        let before = ranges.len();
        let mut add_match = |m: fancy_regex::Match<'_>| {
            let start = byte_to_char(m.start());
            let end = byte_to_char(m.end());
            if start >= end || end > len {
                return;
            }
            if ranges.iter().any(|(s, e, _)| start < *e && *s < end) {
                return;
            }
            ranges.push((start, end, rule.color.as_str()));
        };
        for found in rule_matches(&rule.regex, text) {
            let Ok(hit) = found else {
                ranges.truncate(before);
                break;
            };
            add_match(hit);
        }
    }
    let mut colors: Vec<Option<&str>> = vec![None; len];
    for (start, end, color) in ranges {
        for cell in colors.iter_mut().take(end).skip(start) {
            *cell = Some(color);
        }
    }
    colors
}

fn build_segments(
    chars: Vec<char>,
    char_byte_offsets: &[usize],
    colors: &[Option<&str>],
    cursor_char: Option<u32>,
    selection: Option<(usize, usize)>,
    search: RowMatches<'_>,
) -> Vec<Segment> {
    let len = chars.len();
    let mut hits = search.hits.iter().enumerate().peekable();
    let cursor_idx = cursor_char.map(|cc| (cc as usize).min(len));

    // Merge adjacent characters with matching style; append virtual cursor
    // space when cursor lies at or past the trimmed line end.
    let mut segments: Vec<Segment> = Vec::new();
    for (idx, ch) in chars.into_iter().enumerate() {
        let byte = char_byte_offsets[idx];
        while hits.peek().is_some_and(|(_, hit)| hit.bytes.end <= byte) {
            hits.next();
        }
        let is_cursor = Some(idx) == cursor_idx;
        let selected = selection.is_some_and(|(start, end)| idx >= start && idx < end);
        let search_match = hits
            .peek()
            .filter(|(_, hit)| !is_cursor && !selected && hit.bytes.start <= byte)
            .map(|(index, _)| {
                if Some(*index) == search.current {
                    SearchStyle::Current
                } else {
                    SearchStyle::Ordinary
                }
            });
        let color = if is_cursor {
            None
        } else {
            colors.get(idx).copied().flatten()
        };
        if let Some(last) = segments.last_mut()
            && !is_cursor
            && !last.is_cursor
            && last.color.as_deref() == color
            && last.selected == selected
            && last.search_match == search_match
        {
            last.text.push(ch);
        } else {
            segments.push(Segment {
                text: ch.to_string(),
                color: color.map(str::to_owned),
                is_cursor,
                selected,
                search_match,
            });
        }
    }
    if cursor_idx.is_some_and(|ci| ci >= len) {
        segments.push(Segment {
            text: " ".to_string(),
            color: None,
            is_cursor: true,
            selected: false,
            search_match: None,
        });
    }
    segments
}

/// Splits a row into styled segments with an optional character-offset selection
/// range `(start, end)`.
#[must_use]
pub fn row_segments_with_selection(
    text: &str,
    rules: &[CompiledRule],
    cursor_char: Option<u32>,
    selection: Option<(usize, usize)>,
    search: RowMatches,
) -> Vec<Segment> {
    // Fast path: plain text with no highlight rules, cursor, selection, or search hits.
    if rules.is_empty() && cursor_char.is_none() && selection.is_none() && search.hits.is_empty() {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![Segment {
            text: text.to_owned(),
            color: None,
            is_cursor: false,
            selected: false,
            search_match: None,
        }];
    }

    let mut char_byte_offsets: Vec<usize> = Vec::with_capacity(text.len());
    let mut chars: Vec<char> = Vec::with_capacity(text.len());
    for (byte_idx, ch) in text.char_indices() {
        char_byte_offsets.push(byte_idx);
        chars.push(ch);
    }
    let len = chars.len();
    let colors = collect_highlight_colors(text, &char_byte_offsets, len, rules);
    if colors.iter().all(Option::is_none)
        && cursor_char.is_none()
        && selection.is_none()
        && search.hits.is_empty()
    {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![Segment {
            text: text.to_owned(),
            color: None,
            is_cursor: false,
            selected: false,
            search_match: None,
        }];
    }
    build_segments(
        chars,
        &char_byte_offsets,
        &colors,
        cursor_char,
        selection,
        search,
    )
}

/// Splits a physical row into styled segments using highlight rules evaluated against
/// its unwrapped `logical_text`, slicing `row_char_range` for foreground colors while
/// keeping cursor, selection, and search coordinates row-local.
#[must_use]
pub fn logical_row_segments_with_selection(
    logical_text: &str,
    row_text: &str,
    row_char_range: Range<usize>,
    rules: &[CompiledRule],
    cursor_char: Option<u32>,
    selection: Option<(usize, usize)>,
    search: RowMatches,
) -> Vec<Segment> {
    if rules.is_empty() {
        return row_segments_with_selection(row_text, rules, cursor_char, selection, search);
    }
    let mut logical_offsets: Vec<usize> = Vec::with_capacity(logical_text.len());
    for (byte_idx, _) in logical_text.char_indices() {
        logical_offsets.push(byte_idx);
    }
    let logical_colors =
        collect_highlight_colors(logical_text, &logical_offsets, logical_offsets.len(), rules);
    let Some(row_colors) = logical_colors.get(row_char_range) else {
        return row_segments_with_selection(row_text, rules, cursor_char, selection, search);
    };
    if row_colors.iter().all(Option::is_none)
        && cursor_char.is_none()
        && selection.is_none()
        && search.hits.is_empty()
    {
        if row_text.is_empty() {
            return Vec::new();
        }
        return vec![Segment {
            text: row_text.to_owned(),
            color: None,
            is_cursor: false,
            selected: false,
            search_match: None,
        }];
    }
    let mut row_byte_offsets: Vec<usize> = Vec::with_capacity(row_text.len());
    let mut row_chars: Vec<char> = Vec::with_capacity(row_text.len());
    for (byte_idx, ch) in row_text.char_indices() {
        row_byte_offsets.push(byte_idx);
        row_chars.push(ch);
    }
    if row_colors.len() != row_chars.len() {
        return row_segments_with_selection(row_text, rules, cursor_char, selection, search);
    }
    build_segments(
        row_chars,
        &row_byte_offsets,
        row_colors,
        cursor_char,
        selection,
        search,
    )
}

/// Splits a row carrying a native OSC 3008 / OSC 133 Agent command span: keeps base prompt
/// rules on text outside `start_char..end_char` and colors the attributed command range.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "segment helper mirrors sibling row_segments_with_selection functions"
)]
pub fn agent_span_row_segments_with_selection(
    row_text: &str,
    start_char: usize,
    end_char: usize,
    agent_color: &str,
    rules: &[CompiledRule],
    cursor_char: Option<u32>,
    selection: Option<(usize, usize)>,
    search: RowMatches,
) -> Vec<Segment> {
    let mut row_byte_offsets: Vec<usize> = Vec::with_capacity(row_text.len());
    let mut row_chars: Vec<char> = Vec::with_capacity(row_text.len());
    for (byte_idx, ch) in row_text.char_indices() {
        row_byte_offsets.push(byte_idx);
        row_chars.push(ch);
    }
    let len = row_chars.len();
    let mut colors = collect_highlight_colors(row_text, &row_byte_offsets, len, rules);
    let s = start_char.min(len);
    let e = end_char.min(len);
    if s < e {
        colors[s..e].fill(Some(agent_color));
    }
    build_segments(
        row_chars,
        &row_byte_offsets,
        &colors,
        cursor_char,
        selection,
        search,
    )
}

/// Splits a multi-line Agent continuation row (e.g., PS2 `>   bar \`) leaving
/// the leading `prefix_chars` characters uncolored and highlighting the command body.
#[must_use]
pub fn continuation_row_segments_with_selection(
    row_text: &str,
    prefix_chars: usize,
    color: &str,
    cursor_char: Option<u32>,
    selection: Option<(usize, usize)>,
    search: RowMatches,
) -> Vec<Segment> {
    let mut row_byte_offsets: Vec<usize> = Vec::with_capacity(row_text.len());
    let mut row_chars: Vec<char> = Vec::with_capacity(row_text.len());
    for (byte_idx, ch) in row_text.char_indices() {
        row_byte_offsets.push(byte_idx);
        row_chars.push(ch);
    }
    let colors: Vec<Option<&str>> = (0..row_chars.len())
        .map(|idx| (idx >= prefix_chars).then_some(color))
        .collect();
    build_segments(
        row_chars,
        &row_byte_offsets,
        &colors,
        cursor_char,
        selection,
        search,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(patterns: &[(&str, &str)]) -> Vec<CompiledRule> {
        patterns
            .iter()
            .map(|(pattern, color)| CompiledRule {
                regex: fancy_regex::Regex::new(pattern).unwrap(),
                color: (*color).to_string(),
                agent_marker: duthub_core::model::PromptRule::extract_builtin_agent_marker(pattern),
            })
            .collect()
    }

    fn texts(segments: &[Segment]) -> Vec<&str> {
        segments.iter().map(|s| s.text.as_str()).collect()
    }

    /// Helper returning `(text, color, is_cursor)` tuples for table comparison.
    fn cells(segments: &[Segment]) -> Vec<(&str, Option<&str>, bool)> {
        segments
            .iter()
            .map(|s| (s.text.as_str(), s.color.as_deref(), s.is_cursor))
            .collect()
    }

    /// The `prompt` line is colored according to the specified rules. The `root@rk3576:~#` section
    /// uses a specific color scheme, while the command part remains unchanged.
    #[test]
    fn prompt_segment_gets_rule_color() {
        let compiled = rules(&[(r"[^ ]+@[^ :]+:.*[#\$]", "#edbe7a")]);
        let segments = row_segments("root@rk3576:~# dmesg | tail", &compiled, None);
        assert_eq!(texts(&segments), vec!["root@rk3576:~#", " dmesg | tail"]);
        assert_eq!(segments[0].color.as_deref(), Some("#edbe7a"));
        assert_eq!(segments[1].color, None);
        assert!(!segments.iter().any(|s| s.is_cursor));
    }

    /// No match found → The default color of the original text is used.
    #[test]
    fn no_match_keeps_single_normal_segment() {
        let compiled = rules(&[(r"panic", "#ec8291")]);
        let segments = row_segments("hello world", &compiled, None);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "hello world");
        assert_eq!(segments[0].color, None);
    }

    /// Multiple rules take effect in order, with the ones that arrive first taking precedence over
    /// those that arrive later.
    #[test]
    fn rules_apply_in_order_without_overlap() {
        let compiled = rules(&[(r"root@host", "#a"), (r"root", "#b")]);
        let segments = row_segments("root@host ok", &compiled, None);
        assert_eq!(texts(&segments), vec!["root@host", " ok"]);
        assert_eq!(segments[0].color.as_deref(), Some("#a"));
    }

    /// Priority for highlighting the cursor position: When the character is located within the
    /// highlighted area, it will not be colored.
    #[test]
    fn cursor_cell_wins_over_highlight() {
        let compiled = rules(&[(r"abcdef", "#a")]);
        // The cursor is located at idx=3 ('d')
        let segments = row_segments("abcdef", &compiled, Some(3));
        assert_eq!(texts(&segments), vec!["abc", "d", "ef"]);
        assert_eq!(segments[0].color.as_deref(), Some("#a"));
        assert!(segments[1].is_cursor);
        assert_eq!(segments[2].color.as_deref(), Some("#a"));
    }

    /// The cursor has crossed the boundary (fixed by row end virtual space in cell A1) → Add some
    /// spaces to fill in the empty space around the cursor.
    #[test]
    fn cursor_beyond_text_becomes_virtual_space() {
        let compiled = rules(&[(r"x", "#a")]);
        let segments = row_segments("x", &compiled, Some(2));
        assert_eq!(texts(&segments), vec!["x", " "]);
        assert!(segments[1].is_cursor);
    }

    /// Chinese wide characters are segmented by character (not byte).
    #[test]
    fn multibyte_text_splits_by_chars() {
        let compiled = rules(&[(r"中文", "#a")]);
        let segments = row_segments("中文ok", &compiled, None);
        assert_eq!(texts(&segments), vec!["中文", "ok"]);
    }

    // — Below is additional locking for the IO-7 invariants (behavioral aspects; no changes are
    // made to the existing six tests.) —

    /// "First come, first served" approach for "total discard": When subsequent rules overlap with
    /// the already processed areas, all matches are discarded. (No truncation or supplementary
    /// coloring is performed.) Text remaining outside these areas remains in its default color.
    #[test]
    fn later_rule_overlapping_match_discarded_entirely() {
        // Rule 1: The pattern "bcd" matches the range [1,4). Rule 2: The pattern "abcdef" matches
        // the range [0,6); both ranges overlap each other. Therefore, all matches are discarded.
        let compiled = rules(&[(r"bcd", "#b"), (r"abcdef", "#a")]);
        let segments = row_segments("abcdef", &compiled, None);
        assert_eq!(
            cells(&segments),
            vec![
                ("a", None, false),
                ("bcd", Some("#b"), false),
                ("ef", None, false),
            ]
        );
    }

    /// Colors every non-overlapping match of a single rule (`find_iter` semantics).
    #[test]
    fn single_rule_matches_everywhere() {
        let compiled = rules(&[(r"err", "#c")]);
        let segments = row_segments("err x err", &compiled, None);
        assert_eq!(
            cells(&segments),
            vec![
                ("err", Some("#c"), false),
                (" x ", None, false),
                ("err", Some("#c"), false),
            ]
        );
    }

    /// Adjacent regions of the same color are merged into a single segment. This occurs when there
    /// are no gaps between the two occurrences of the same color.
    #[test]
    fn adjacent_same_color_matches_merge() {
        let compiled = rules(&[(r"err", "#c")]);
        let segments = row_segments("errerr", &compiled, None);
        assert_eq!(cells(&segments), vec![("errerr", Some("#c"), false)]);
    }

    /// Zero-width matches (i.e., empty hits of the `x*` pattern) do not result in any highlighted
    /// regions. They also do not create any interruptions between actual hits. Empty segments or
    /// breaks are not considered as valid hits. Actual hits are still treated as valid hits.
    #[test]
    fn zero_width_matches_never_highlight() {
        // The find_iter function returns "x"@0..1, ""@1..1, "x"@2..3, ""@3..3 for the input "xax".
        let compiled = rules(&[(r"x*", "#a")]);
        let segments = row_segments("xax", &compiled, None);
        assert_eq!(
            cells(&segments),
            vec![
                ("x", Some("#a"), false),
                ("a", None, false),
                ("x", Some("#a"), false),
            ]
        );
    }

    /// The cursor is placed on the first/last character of the highlighted section: The
    /// non-highlighted parts remain in their original color, while the highlighted parts are
    /// displayed as separate segments without any specific color indication. The priority order for
    /// styling is as follows: Cursor > Highlight > Default.
    #[test]
    fn cursor_at_highlight_edges_splits_range() {
        let compiled = rules(&[(r"abcdef", "#a")]);
        let head = row_segments("abcdef", &compiled, Some(0));
        assert_eq!(
            cells(&head),
            vec![("a", None, true), ("bcdef", Some("#a"), false)]
        );
        let tail = row_segments("abcdef", &compiled, Some(5));
        assert_eq!(
            cells(&tail),
            vec![("abcde", Some("#a"), false), ("f", None, true)]
        );
    }

    /// The cursor rests on an ordinary character without any highlighting. There is exactly one
    /// inverted segment, which contains the character itself, along with segments of the same
    /// color. These segments will not merge together around the cursor. The inverted segments must
    /// be visible independently.
    #[test]
    fn cursor_on_plain_text_stays_isolated() {
        let compiled = rules(&[(r"nomatch", "#a")]);
        let segments = row_segments("hello", &compiled, Some(2));
        assert_eq!(
            cells(&segments),
            vec![("he", None, false), ("l", None, true), ("lo", None, false)]
        );
    }

    /// The cursor offset converges towards the end of the line based on the number of characters
    /// involved: `Some(len)` (one space away from the end of the line) and further beyond the
    /// boundary. This behavior remains consistent—the main text segment is retained as it is, with
    /// an additional single space added at the end to create a virtual space that can be visually
    /// distinguished.
    #[test]
    fn cursor_at_end_and_beyond_both_get_virtual_space() {
        let compiled = rules(&[(r"x", "#a")]);
        for cc in [1u32, 7] {
            let segments = row_segments("x", &compiled, Some(cc));
            assert_eq!(
                cells(&segments),
                vec![("x", Some("#a"), false), (" ", None, true)]
            );
        }
    }

    /// Blank lines: No cursor means zero log segmentation (no empty divs are drawn at the rendering
    /// layer); with a cursor, there is only one single space.
    /// Reverse display (blank line cursors also use virtual spaces at the end of the line).
    #[test]
    fn empty_line_segments() {
        let compiled = rules(&[(r".", "#a")]);
        assert_eq!(row_segments("", &compiled, None), Vec::<Segment>::new());
        assert_eq!(
            cells(&row_segments("", &compiled, Some(0))),
            vec![(" ", None, true)]
        );
    }

    /// Multi-byte segmentation by character (not byte-based) (enhanced version): A four-byte emoji
    /// represents a single cursor unit. If segmented by bytes, the emoji will be split into
    /// separate segments—the cursor segment must contain complete characters.
    #[test]
    fn multibyte_cursor_segment_keeps_whole_char() {
        let compiled = rules(&[(r"b", "#a")]);
        // "a🎉b" = 3 characters ('a', '🎉', 'b'); cursor_char is set to 1, indicating the emoji
        // itself.
        let segments = row_segments("a🎉b", &compiled, Some(1));
        assert_eq!(
            cells(&segments),
            vec![
                ("a", None, false),
                ("🎉", None, true),
                ("b", Some("#a"), false)
            ]
        );
    }

    /// Clamps out-of-range cursor columns on multibyte lines by character length
    /// (`cursor_char` is a char offset, not a byte offset).
    #[test]
    fn multibyte_beyond_clamps_to_char_len() {
        let compiled = rules(&[(r"中文", "#a")]);
        let segments = row_segments("中文ok", &compiled, Some(9));
        assert_eq!(
            cells(&segments),
            vec![
                ("中文", Some("#a"), false),
                ("ok", None, false),
                (" ", None, true),
            ]
        );
    }

    /// During the rendering period, the observable contract is achieved through pure function
    /// superposition:
    /// ① Repeated calls to the same input result in identical outputs (no hidden states, no side
    /// effects accumulating);
    /// ② The text within each segment is preserved—the cursor within a line is restored to its
    /// original text, and the cursor beyond the boundary is restored to its original text plus one
    /// additional virtual space at the end of the line. The overlay layer only reads snapshot text
    /// without modifying the content. This is precisely what is meant by "not touching RX/TX data
    /// streams, not entering .log/audit" (pit #22, hierarchical red line). In this document, it is
    /// possible to measure this: Pure function signatures (input &str, output Vec<Segment>, no I/O)
    /// structurally isolate the data stream from the logs, ensuring determinism while preserving
    /// the original text and locking the "superposition" semantics.
    #[test]
    fn overlay_is_deterministic_and_preserves_text() {
        let compiled = rules(&[
            (r"root@[^ :]+", "#a"),
            (r"中文", "#b"),
            (r"panic", "#c"),
            (r"err", "#d"),
        ]);
        let lines = [
            "root@rk3576:~# dmesg | tail",
            "中文ok 中文 errerr",
            "panic:oops err",
            "a🎉b",
            "",
        ];
        for line in lines {
            let char_len = line.chars().count();
            for cursor in [None, Some(0u32), Some(3u32)] {
                let segments = row_segments(line, &compiled, cursor);
                let again = row_segments(line, &compiled, cursor);
                assert_eq!(
                    cells(&segments),
                    cells(&again),
                    "The results of the two calls do not match: line={line:?} cursor={cursor:?}."
                );
                let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
                let expected = match cursor {
                    Some(cc) if (cc as usize) >= char_len => format!("{line} "),
                    _ => line.to_string(),
                };
                assert_eq!(
                    joined, expected,
                    "Log segmentation: concatenating segments without preserving the original text of the lines: line={line:?} cursor={cursor:?}"
                );
            }
        }
    }

    /// The mechanism-based relaxation upper bound for the rendering period: approximately 4.7k
    /// characters per row × 4 rules × 20 calls. This must be completed within 1 second. The actual
    /// cost is in milliseconds, and a budget of 100 times more is reserved—only catastrophic
    /// backtracking or unexpected non-linear complexity should be encountered (highlighted: each
    /// frame and each row requires processing, and rendering freezing occurs when the limit is
    /// exceeded). This is not a narrow timing assertion.
    #[test]
    fn long_line_rendering_stays_cheap() {
        let compiled = rules(&[
            (r"\[[ 0-9]+\.[0-9]+\]", "#a"),
            (r"[0-9a-f]{8}", "#b"),
            (r"panic|Oops", "#c"),
            (r"root@[^ :]+", "#d"),
        ]);
        let chunk = "[   12.345678] root@rk3576:~# deadbeef payload 你好 ";
        let mut line = String::new();
        for _ in 0..100 {
            line.push_str(chunk);
        }
        // Perform a correctness test outside of the scheduled time: The same process applies for
        // long-output scenarios.
        let probe = row_segments(&line, &compiled, None);
        let joined: String = probe.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, line);

        let start = std::time::Instant::now();
        for _ in 0..20 {
            let _ = row_segments(&line, &compiled, Some(3));
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "Long rendering operations exceed the allowed upper limit of 20 times. Time taken: {elapsed:?}"
        );
    }

    /// The built-in default rules must be compileable, and the prompt should be segmented according
    /// to the semantics of sermcp. The colors for user@host, paths, and prompt endings should be
    /// light gray.
    #[test]
    fn default_rules_compile_and_color_prompt_parts() {
        let compiled = compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let segments = row_segments("root@rk3576:/data# ls -l", &compiled, None);
        assert!(
            segments
                .iter()
                .any(|s| s.text == "root@rk3576" && s.color.as_deref() == Some("#7ec699")),
            "User@Host should be indicated in green: {:?}",
            cells(&segments)
        );
        assert!(
            segments
                .iter()
                .any(|s| s.text == ":/data" && s.color.as_deref() == Some("#56a8f5")),
            "The paths should be marked in blue: {:?}",
            cells(&segments)
        );
        // Android mksh prompt: The status is green, and the `$` symbol at the end of the line
        // indicates the prompt color.
        let android = row_segments("130|console:/ $ ", &compiled, None);
        assert!(
            android
                .iter()
                .any(|s| s.text.starts_with("130|console") && s.color.as_deref() == Some("#7ec699")),
            "The Android status should be displayed in green: {:?}",
            cells(&android)
        );
        assert!(
            android
                .iter()
                .any(|s| s.color.as_deref() == Some("#c8ccd4")),
            "The end-of-line prompt should be displayed in a light gray color: {:?}",
            cells(&android)
        );
    }

    #[test]
    fn bare_android_prompt_colors_host_and_path_but_not_a_plain_line() {
        let rules = compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let prompt = row_segments("console:/ $ ", &rules, Some(12));
        assert!(
            prompt
                .iter()
                .any(|s| s.text == "console" && s.color.as_deref() == Some("#7ec699"))
        );
        assert!(
            prompt
                .iter()
                .any(|s| s.text == ":/" && s.color.as_deref() == Some("#56a8f5"))
        );
        assert!(
            row_segments("console:/ boot complete", &rules, None)
                .iter()
                .all(|s| s.color.is_none())
        );
    }

    #[test]
    fn default_rules_ignore_non_prompt_at_paths_and_urls() {
        let rules = compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let non_prompts = [
            "none on /run/credentials/serial-getty@ttyFIQ0.service type tmpfs (ro,nosuid,nodev,noexec,relatime,nosymfollow,size=1024k)",
            "none            1.0M     0  1.0M   0% /run/credentials/serial-getty@ttyFIQ0.service",
            "serial-getty@ttyFIQ0.service: Started Serial Getty on ttyFIQ0.",
            "[   12.345678] uart@fe660000: ttyS0 at MMIO 0xfe660000",
            "eth0@if2: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500",
            "Linux version 6.1.75 (root@buildhost) (aarch64-linux-gnu-gcc)",
            "git@github.com:org/repo#123",
            "root@localhost # comment",
            "root@localhost:foo # comment",
            "https://example.com/foo",
            "https://example.com/ # comment",
            "file:///etc/hosts # comment",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin",
            "root:x:0:0:root:/root:/bin/bash",
            "#####",
            "==== #",
            "price: 100$",
            "// comment #",
            "some output ending with #",
            "/// #",
        ];
        for line in non_prompts {
            let segments = row_segments(line, &rules, None);
            assert!(
                segments.iter().all(|s| s.color.is_none()),
                "non-prompt line must not be highlighted: {line:?} -> {:?}",
                cells(&segments)
            );
        }
        for prompt in [
            "root@rk3576:/data# ",
            "130|console:/ $ ",
            "console:/ $ ",
            "/ # ",
            "~ $ ",
            "sh-5.2# ",
            "# ",
            "$ ",
        ] {
            let segments = row_segments(prompt, &rules, None);
            assert!(
                segments
                    .iter()
                    .any(|s| s.color.as_deref() == Some("#c8ccd4")
                        && (s.text.trim() == "#" || s.text.trim() == "$")),
                "prompt suffix must be highlighted for {prompt:?}: {:?}",
                cells(&segments)
            );
        }
    }

    #[test]
    fn default_rules_match_common_prompt_variants_and_ignore_command_args() {
        let rules = compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let cases = [
            ("root@localhost:~# ", "root@localhost", Some(":~")),
            ("root@localhost:~#", "root@localhost", Some(":~")),
            ("root@rk3588:~ # ", "root@rk3588", Some(":~")),
            ("root@imx8mp:tmp# ls", "root@imx8mp", None),
            ("root@localhost# ", "root@localhost", None),
            ("[root@localhost ~]# ", "root@localhost", None),
            ("[root@rk3576 /data/local]# ls", "root@rk3576", None),
            ("[root@localhost:~]# ls", "root@localhost", Some(":~")),
            (
                "(venv) root@localhost:~/app$ ",
                "root@localhost",
                Some(":~/app"),
            ),
            (
                "root@localhost:/run/credentials/serial-getty@ttyFIQ0.service# ls",
                "root@localhost",
                Some(":/run/credentials/serial-getty@ttyFIQ0.service"),
            ),
        ];
        for (line, expected_green, expected_blue) in cases {
            let segments = row_segments(line, &rules, None);
            let greens: Vec<&str> = segments
                .iter()
                .filter(|s| s.color.as_deref() == Some("#7ec699"))
                .map(|s| s.text.as_str())
                .collect();
            assert_eq!(
                greens,
                vec![expected_green],
                "unexpected green segments for {line:?}: {:?}",
                cells(&segments)
            );
            let blues: Vec<&str> = segments
                .iter()
                .filter(|s| s.color.as_deref() == Some("#56a8f5"))
                .map(|s| s.text.as_str())
                .collect();
            match expected_blue {
                Some(path) => assert_eq!(
                    blues,
                    vec![path],
                    "unexpected blue segments for {line:?}: {:?}",
                    cells(&segments)
                ),
                None => assert!(
                    blues.is_empty(),
                    "unexpected blue segments for {line:?}: {:?}",
                    cells(&segments)
                ),
            }
        }

        let cmd_at = row_segments(
            "root@localhost:~# systemctl status serial-getty@ttyFIQ0.service",
            &rules,
            None,
        );
        assert_eq!(
            cmd_at
                .iter()
                .filter(|s| s.color.as_deref() == Some("#7ec699"))
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            vec!["root@localhost"]
        );
        assert_eq!(
            cmd_at
                .iter()
                .filter(|s| s.color.as_deref() == Some("#56a8f5"))
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            vec![":~"]
        );
        assert!(
            cmd_at
                .iter()
                .filter(|s| s.text.contains("serial-getty"))
                .all(|s| s.color.is_none()),
            "command argument @ must not be highlighted: {:?}",
            cells(&cmd_at)
        );

        let cmd_url = row_segments(
            "root@localhost:~# curl https://example.com/foo",
            &rules,
            None,
        );
        assert_eq!(
            cmd_url
                .iter()
                .filter(|s| s.color.as_deref() == Some("#7ec699"))
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            vec!["root@localhost"]
        );
        assert_eq!(
            cmd_url
                .iter()
                .filter(|s| s.color.as_deref() == Some("#56a8f5"))
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            vec![":~"]
        );
        assert!(
            cmd_url
                .iter()
                .filter(|s| s.text.contains("example.com"))
                .all(|s| s.color.is_none()),
            "command argument URL must not be highlighted: {:?}",
            cells(&cmd_url)
        );
    }

    #[test]
    fn find_highlights_literal_matches_in_original_text() {
        let pattern = terminal_search("d.g", false).unwrap();
        let mut hits = Vec::new();
        search_row(&pattern, "中D.Gits d.g dig", 0, &mut hits).unwrap();
        let segments = row_segments_with_selection(
            "中D.Gits d.g dig",
            &[],
            None,
            None,
            RowMatches {
                hits: &hits,
                current: Some(0),
            },
        );
        assert_eq!(texts(&segments), ["中", "D.G", "its ", "d.g", " dig"]);
        assert_eq!(
            segments.iter().map(|s| s.search_match).collect::<Vec<_>>(),
            [
                None,
                Some(SearchStyle::Current),
                None,
                Some(SearchStyle::Ordinary),
                None
            ]
        );
    }

    #[test]
    fn regex_search_supports_backtracking_and_skips_empty_matches() {
        let text = "中ERR: 23 foo foo";
        for (query, expected) in [(r"(?<=ERR: )\d+", "23"), (r"\b(\w+)\s+\1\b", "foo foo")] {
            let mut hits = Vec::new();
            search_row(&terminal_search(query, true).unwrap(), text, 2, &mut hits).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(&text[hits[0].bytes.clone()], expected);
            assert_eq!(hits[0].row, 2);
        }
        let mut hits = Vec::new();
        search_row(
            &terminal_search(r"(?=foo)", true).unwrap(),
            text,
            0,
            &mut hits,
        )
        .unwrap();
        assert_eq!(hits.len(), 0);
        assert!(terminal_search("[", true).is_err());
    }

    #[test]
    fn find_respects_foreground_selection_and_cursor() {
        let mut hits = Vec::new();
        search_row(
            &terminal_search("DIG", false).unwrap(),
            "digits",
            0,
            &mut hits,
        )
        .unwrap();
        let compiled = rules(&[("dig", "#abc")]);
        let segments = row_segments_with_selection(
            "digits",
            &compiled,
            Some(2),
            Some((1, 2)),
            RowMatches {
                hits: &hits,
                current: Some(0),
            },
        );
        assert_eq!(texts(&segments), ["d", "i", "g", "its"]);
        assert_eq!(segments[0].search_match, Some(SearchStyle::Current));
        assert_eq!(segments[0].color.as_deref(), Some("#abc"));
        assert!(segments[1].selected && segments[1].search_match.is_none());
        assert!(segments[2].is_cursor && segments[2].search_match.is_none());
    }

    #[test]
    fn selection_splits_plain_and_highlighted_runs_while_preserving_text() {
        let compiled = rules(&[(r"root@KC", "#7ec699")]);
        let segments = row_segments_with_selection(
            "root@KC:~# ls",
            &compiled,
            None,
            Some((4, 10)),
            RowMatches::default(),
        );
        let summary: Vec<(&str, Option<&str>, bool)> = segments
            .iter()
            .map(|s| (s.text.as_str(), s.color.as_deref(), s.selected))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("root", Some("#7ec699"), false),
                ("@KC", Some("#7ec699"), true),
                (":~#", None, true),
                (" ls", None, false),
            ]
        );
    }

    /// UT for built-in Agent command highlighting across Linux, Android, U-Boot, and custom markers.
    /// # Brief
    /// 1. Verify default rules color Linux `user@host`, Android `status|host`, and path without
    ///    blocking the amber Agent command segment.
    /// 2. Verify U-Boot, standalone lines, internal `#`, and custom markers ending in `#`
    ///    highlight in amber while human commands stay uncolored.
    /// 3. Verify a 20,000-character non-matching line completes quickly with no backtracking stall.
    #[test]
    fn ut_agent_command_highlight_preserves_prompts_and_ignores_human_lines() {
        let compiled = compile_prompt_rules(&duthub_core::model::default_highlight_rules());

        let linux = row_segments("root@rk3576:/data# dmesg | tail # [agent]", &compiled, None);
        assert_eq!(
            cells(&linux),
            vec![
                ("root@rk3576", Some("#7ec699"), false),
                (":/data", Some("#56a8f5"), false),
                ("# ", None, false),
                ("dmesg | tail # [agent]", Some("#edbe7a"), false),
            ]
        );

        let android = row_segments("130|console:/ $ logcat -d # [agent]", &compiled, None);
        assert_eq!(
            cells(&android),
            vec![
                ("130|console", Some("#7ec699"), false),
                (":/", Some("#56a8f5"), false),
                (" $ ", None, false),
                ("logcat -d # [agent]", Some("#edbe7a"), false),
            ]
        );

        let uboot = row_segments("=> printenv # [agent]", &compiled, None);
        assert_eq!(
            cells(&uboot),
            vec![
                ("=> ", None, false),
                ("printenv # [agent]", Some("#edbe7a"), false),
            ]
        );

        let busybox = row_segments("/ # ls -la # [agent]", &compiled, None);
        assert_eq!(
            cells(&busybox),
            vec![
                ("/ # ", None, false),
                ("ls -la # [agent]", Some("#edbe7a"), false),
            ]
        );

        let overwritten = row_segments(
            "root@rk3576:/data# cat /proc/cmdline # [agent]old_tail",
            &compiled,
            None,
        );
        assert_eq!(
            cells(&overwritten),
            vec![
                ("root@rk3576", Some("#7ec699"), false),
                (":/data", Some("#56a8f5"), false),
                ("# ", None, false),
                (
                    "cat /proc/cmdline # [agent]old_tail",
                    Some("#edbe7a"),
                    false
                ),
            ]
        );

        let standalone = row_segments("ls # foo # [agent]", &compiled, None);
        assert_eq!(
            cells(&standalone),
            vec![("ls # foo # [agent]", Some("#edbe7a"), false)]
        );

        // Human commands, ordinary comments, and JSON/quoted marker literals must remain uncolored.
        for human in [
            "root@rk3576:/data# dmesg | tail",
            "root@rk3576:/data# ls # human note",
            "=> printenv bootargs",
            r##"{"marker": "# [agent]"}"##,
            r"root@rk3576:/data# echo '# [agent]'",
        ] {
            let segs = row_segments(human, &compiled, None);
            assert!(
                segs.iter().all(|s| s.color.as_deref() != Some("#edbe7a")),
                "human command must not be highlighted as agent: {human:?} -> {:?}",
                cells(&segs)
            );
        }

        // Custom marker ending with `#` must stay amber rather than being claimed by SUFFIX_PATTERN.
        let custom_rules = compile_prompt_rules(
            &duthub_core::model::default_highlight_rules_for_marker("# [bot]#"),
        );
        let custom_segs = row_segments("root@rk3576:/data# id # [bot]#", &custom_rules, None);
        assert_eq!(
            cells(&custom_segs),
            vec![
                ("root@rk3576", Some("#7ec699"), false),
                (":/data", Some("#56a8f5"), false),
                ("# ", None, false),
                ("id # [bot]#", Some("#edbe7a"), false),
            ]
        );

        let long_line = format!("root@rk3576:/data# {}", "a ".repeat(10_000));
        let start = std::time::Instant::now();
        let long_segs = row_segments(&long_line, &compiled, None);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "20k spaced non-matching line took {:?}",
            start.elapsed()
        );
        assert!(
            long_segs
                .iter()
                .all(|s| s.color.as_deref() != Some("#edbe7a"))
        );
    }

    /// UT for logical-line highlighting across soft-wrapped rows and split markers.
    /// # Brief
    /// 1. Concatenate a 3-row soft-wrapped Agent command whose marker splits across rows 1 and 2.
    /// 2. Verify prompt coloring stays on row 0 and all three rows highlight the command in amber.
    /// 3. Verify out-of-range slicing safely falls back to physical-row highlighting.
    #[test]
    fn ut_logical_row_segments_highlights_wrapped_and_split_agent_commands() {
        let compiled = compile_prompt_rules(&duthub_core::model::default_highlight_rules());
        let r0 = "root@rk3576:/data# for c in 0 1 2; do ";
        let r1 = "cat /sys/devices/system/cpu/cpu$c/cpufreq # [ag";
        let r2 = "ent]";
        let logical = format!("{r0}{r1}{r2}");
        let l0 = r0.chars().count();
        let l1 = r1.chars().count();
        let l2 = r2.chars().count();

        let seg0 = logical_row_segments_with_selection(
            &logical,
            r0,
            0..l0,
            &compiled,
            None,
            None,
            RowMatches::default(),
        );
        assert_eq!(
            cells(&seg0),
            vec![
                ("root@rk3576", Some("#7ec699"), false),
                (":/data", Some("#56a8f5"), false),
                ("# ", None, false),
                ("for c in 0 1 2; do ", Some("#edbe7a"), false),
            ]
        );

        let seg1 = logical_row_segments_with_selection(
            &logical,
            r1,
            l0..l0 + l1,
            &compiled,
            None,
            None,
            RowMatches::default(),
        );
        assert_eq!(cells(&seg1), vec![(r1, Some("#edbe7a"), false)]);

        let seg2 = logical_row_segments_with_selection(
            &logical,
            r2,
            l0 + l1..l0 + l1 + l2,
            &compiled,
            None,
            None,
            RowMatches::default(),
        );
        assert_eq!(cells(&seg2), vec![(r2, Some("#edbe7a"), false)]);

        // Out-of-range slice falls back safely without panicking.
        let fallback = logical_row_segments_with_selection(
            "short",
            "short",
            10..20,
            &compiled,
            None,
            None,
            RowMatches::default(),
        );
        assert_eq!(cells(&fallback), vec![("short", None, false)]);
    }
}
