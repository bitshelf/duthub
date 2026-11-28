use std::sync::Arc;

use super::{Context, SessionView, Workbench};
use crate::highlight::{RowMatches, SearchHit, search_row, terminal_search};

#[derive(PartialEq, Eq)]
struct FindRequest {
    dut: String,
    session: String,
    query: String,
    regex: bool,
    output_seq: u64,
    annotations: usize,
    rows: usize,
    frozen: bool,
}

impl FindRequest {
    fn matches(&self, view: &SessionView, query: &str, regex: bool) -> bool {
        self.dut == view.dut_id
            && self.session == view.session_id
            && self.query == query
            && self.regex == regex
            && self.output_seq == view.output_seq
            && self.annotations == view.lines.len()
            && self.rows == view.displayed_rows_len()
            && self.frozen == view.scrollback.is_some()
    }
}

#[derive(Default)]
pub(super) struct TerminalFind {
    pub(super) regex: bool,
    request: Option<Arc<FindRequest>>,
    hits: Vec<SearchHit>,
    current: usize,
    pub(super) error: Option<String>,
    pending: bool,
}

impl TerminalFind {
    pub(super) fn row(&self, row: usize) -> RowMatches<'_> {
        let start = self.hits.partition_point(|hit| hit.row < row);
        let end = start + self.hits[start..].partition_point(|hit| hit.row == row);
        RowMatches {
            hits: &self.hits[start..end],
            current: (start..end)
                .contains(&self.current)
                .then(|| self.current - start),
        }
    }

    pub(super) fn count(&self) -> usize {
        self.hits.len()
    }

    pub(super) fn status(&self) -> String {
        if self.pending {
            return "…".into();
        }
        if self.hits.is_empty() {
            return "0 / 0".into();
        }
        format!("{} / {}", self.current + 1, self.hits.len())
    }
}

impl Workbench {
    pub(super) fn close_find(&mut self) {
        self.find_open = false;
        self.find = TerminalFind::default();
        self.terminal_focus_pending = true;
    }

    pub(super) fn navigate_find(&mut self, previous: bool) {
        let count = self.find.hits.len();
        if count == 0 {
            return;
        }
        self.find.current = (self.find.current + if previous { count - 1 } else { 1 }) % count;
        self.terminal_scroll.scroll_to_item(
            self.find.hits[self.find.current].row,
            gpui_kit::ScrollStrategy::Nearest,
        );
    }

    pub(super) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self
            .sessions
            .get(self.active_session)
            .filter(|_| !self.find_query.is_empty())
        else {
            self.find = TerminalFind {
                regex: self.find.regex,
                ..Default::default()
            };
            return;
        };
        if self
            .find
            .request
            .as_ref()
            .is_some_and(|old| old.matches(view, &self.find_query, self.find.regex))
        {
            return;
        }
        let same_query = self.find.request.as_ref().is_some_and(|old| {
            old.session == view.session_id
                && old.dut == view.dut_id
                && old.query == self.find_query
                && old.regex == self.find.regex
        });
        let previous = same_query
            .then(|| self.find.hits.get(self.find.current).cloned())
            .flatten();
        self.find.error = None;
        self.find.hits.clear();
        self.find.current = 0;
        self.find.pending = true;
        let request = Arc::new(FindRequest {
            dut: view.dut_id.clone(),
            session: view.session_id.clone(),
            query: self.find_query.clone(),
            regex: self.find.regex,
            output_seq: view.output_seq,
            annotations: view.lines.len(),
            rows: view.displayed_rows_len(),
            frozen: view.scrollback.is_some(),
        });
        let token = Arc::downgrade(&request);
        let query = request.query.clone();
        let regex = request.regex;
        self.find.request = Some(request);
        let rows: Vec<_> = view
            .lines
            .iter()
            .map(|line| line.text.to_string())
            .chain(view.displayed_rows().map(|row| row.text.clone()))
            .collect();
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
            Ok::<_, (&str, String)>(hits)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(request) = token.upgrade() else {
                    return;
                };
                if !this.find_open
                    || !this.sessions.get(this.active_session).is_some_and(|view| {
                        request.matches(view, &this.find_query, this.find.regex)
                    })
                {
                    return;
                }
                this.find.pending = false;
                match result {
                    Ok(hits) => {
                        this.find.current = previous
                            .and_then(|previous| hits.iter().position(|hit| *hit == previous))
                            .unwrap_or(0);
                        if !same_query && let Some(hit) = hits.first() {
                            this.terminal_scroll
                                .scroll_to_item(hit.row, gpui_kit::ScrollStrategy::Nearest);
                        }
                        this.find.hits = hits;
                    }
                    Err((key, error)) => {
                        this.find.error = Some(crate::i18n::message(key, &[("error", &error)]));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
