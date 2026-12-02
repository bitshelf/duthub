//! Async terminal find state and regex match navigation.
//!
//! Computes search matches on GPUI's background executor and cancels stale
//! scans via a downgraded request token whenever the active buffer, query,
//! regex toggle, or active tab changes.

use std::sync::Arc;

use gpui_kit::Context;

use crate::highlight::{RowMatches, SearchHit, search_row, terminal_search};
use crate::terminal_view::TerminalBuffer;

#[derive(Debug, PartialEq, Eq)]
struct FindRequest {
    dut: String,
    query: String,
    regex: bool,
    seq: u64,
    rows: usize,
}

impl FindRequest {
    fn matches(&self, dut_id: &str, query: &str, regex: bool, seq: u64, rows: usize) -> bool {
        self.dut == dut_id
            && self.query == query
            && self.regex == regex
            && self.seq == seq
            && self.rows == rows
    }
}

/// Active terminal find bar state shared across tabs and re-evaluated on output.
#[derive(Debug, Default)]
pub struct TerminalFind {
    pub open: bool,
    pub query: String,
    pub regex: bool,
    request: Option<Arc<FindRequest>>,
    hits: Vec<SearchHit>,
    current: usize,
    pub error: Option<String>,
    pending: bool,
}

impl TerminalFind {
    /// Return all search hits overlapping a single rendered row.
    #[must_use]
    pub fn row(&self, row: usize) -> RowMatches<'_> {
        let start = self.hits.partition_point(|hit| hit.row < row);
        let end = start + self.hits[start..].partition_point(|hit| hit.row == row);
        RowMatches {
            hits: &self.hits[start..end],
            current: (start..end)
                .contains(&self.current)
                .then(|| self.current - start),
        }
    }

    /// Total match count across the searched rows.
    #[must_use]
    pub fn count(&self) -> usize {
        self.hits.len()
    }

    /// Row index of the currently highlighted match, if any.
    #[must_use]
    pub fn current_row(&self) -> Option<usize> {
        self.hits.get(self.current).map(|hit| hit.row)
    }

    /// Compact `current / total` counter for the find bar UI.
    #[must_use]
    pub fn status(&self) -> String {
        if self.pending {
            return "…".into();
        }
        if self.hits.is_empty() {
            return "0 / 0".into();
        }
        format!("{} / {}", self.current + 1, self.hits.len())
    }

    /// Close the find bar and discard active hits while preserving regex preference.
    pub fn close(&mut self) {
        self.open = false;
        self.request = None;
        self.hits.clear();
        self.current = 0;
        self.error = None;
        self.pending = false;
    }

    /// Clear hits when query is empty or the active tab changed without a buffer.
    pub fn reset_results(&mut self) {
        self.request = None;
        self.hits.clear();
        self.current = 0;
        self.error = None;
        self.pending = false;
    }

    /// Advance to the next or previous match and return its target row to scroll into view.
    pub fn step(&mut self, previous: bool) -> Option<usize> {
        let count = self.hits.len();
        if count == 0 {
            return None;
        }
        self.current = (self.current + if previous { count - 1 } else { 1 }) % count;
        self.current_row()
    }
}

/// Extract searchable plain row strings aligned with [`TerminalBuffer`] row rendering.
#[must_use]
pub fn extract_searchable_rows(buf: &TerminalBuffer) -> Vec<String> {
    if let Some(snap) = buf.snapshot.as_ref() {
        snap.rows.iter().map(|r| r.text.clone()).collect()
    } else {
        buf.chunks.iter().map(|c| c.text.clone()).collect()
    }
}

/// Spawn an async search over `rows` and apply results back into `T`'s [`TerminalFind`]
/// only if the request still matches the currently active DUT, query, and buffer state.
pub fn refresh_find<T: 'static>(
    find: &mut TerminalFind,
    dut_id: Option<&str>,
    buf: Option<&TerminalBuffer>,
    cx: &mut Context<T>,
    access: impl Fn(&T) -> (&TerminalFind, Option<(String, u64, usize)>) + Clone + 'static,
    access_mut: impl Fn(&mut T) -> &mut TerminalFind + Clone + 'static,
    on_scroll_to_row: impl Fn(&mut T, usize) + Clone + 'static,
) {
    let (Some(dut_id), Some(buf)) = (dut_id, buf) else {
        find.reset_results();
        return;
    };
    if !find.open || find.query.is_empty() {
        find.reset_results();
        return;
    }

    let rows = extract_searchable_rows(buf);
    let rows_len = rows.len();
    if find
        .request
        .as_ref()
        .is_some_and(|old| old.matches(dut_id, &find.query, find.regex, buf.seq, rows_len))
    {
        return;
    }

    let same_query = find
        .request
        .as_ref()
        .is_some_and(|old| old.dut == dut_id && old.query == find.query && old.regex == find.regex);
    let previous = same_query
        .then(|| find.hits.get(find.current).cloned())
        .flatten();

    find.error = None;
    find.hits.clear();
    find.current = 0;
    find.pending = true;

    let request = Arc::new(FindRequest {
        dut: dut_id.to_owned(),
        query: find.query.clone(),
        regex: find.regex,
        seq: buf.seq,
        rows: rows_len,
    });
    let token = Arc::downgrade(&request);
    let query = request.query.clone();
    let regex = request.regex;
    find.request = Some(request);

    let work_token = token.clone();
    let task = cx.background_executor().spawn(async move {
        let pattern =
            terminal_search(&query, regex).map_err(|err| ("regexInvalid", err.to_string()))?;
        let mut hits = Vec::new();
        for (row, text) in rows.iter().enumerate() {
            if work_token.strong_count() == 0 {
                break;
            }
            search_row(&pattern, text, row, &mut hits)
                .map_err(|err| ("regexMatchError", err.to_string()))?;
        }
        Ok::<_, (&'static str, String)>(hits)
    });

    cx.spawn(async move |this, cx| {
        let result = task.await;
        let _ = this.update(cx, |this, cx| {
            let Some(request) = token.upgrade() else {
                return;
            };
            let (current_find, active_state) = access(this);
            let Some((cur_dut, cur_seq, cur_rows)) = active_state else {
                return;
            };
            if !current_find.open
                || !request.matches(
                    &cur_dut,
                    &current_find.query,
                    current_find.regex,
                    cur_seq,
                    cur_rows,
                )
            {
                return;
            }
            let scroll_row = {
                let find = access_mut(this);
                find.pending = false;
                match result {
                    Ok(hits) => {
                        find.current = previous
                            .and_then(|prev| hits.iter().position(|hit| *hit == prev))
                            .unwrap_or(0);
                        let scroll = (!same_query).then(|| hits.first().map(|h| h.row)).flatten();
                        find.hits = hits;
                        scroll
                    }
                    Err((key, error)) => {
                        find.error = Some(crate::i18n::message(key, &[("error", &error)]));
                        None
                    }
                }
            };
            if let Some(row) = scroll_row {
                on_scroll_to_row(this, row);
            }
            cx.notify();
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_step_wraps_and_reports_status() {
        let mut find = TerminalFind {
            open: true,
            query: "err".into(),
            hits: vec![
                SearchHit {
                    row: 1,
                    bytes: 0..3,
                },
                SearchHit {
                    row: 4,
                    bytes: 2..5,
                },
            ],
            ..TerminalFind::default()
        };
        assert_eq!(find.status(), "1 / 2");
        assert_eq!(find.row(1).current, Some(0));
        assert_eq!(find.row(4).current, None);

        assert_eq!(find.step(false), Some(4));
        assert_eq!(find.status(), "2 / 2");
        assert_eq!(find.step(false), Some(1));
        assert_eq!(find.step(true), Some(4));
        assert_eq!(find.status(), "2 / 2");

        find.close();
        assert!(!find.open);
        assert_eq!(find.status(), "0 / 0");
    }
}
