//! Herdr-style Local / Remote target switcher state & filtering logic.

use duthub_remote::RemoteHostEntry;

/// One selectable target row inside the floating host switcher popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherItem {
    Local { hostname: String },
    Remote(RemoteHostEntry),
}

impl SwitcherItem {
    /// Stable target id (`"local"` or remote host id).
    #[must_use]
    pub fn target_id(&self) -> &str {
        match self {
            Self::Local { .. } => "local",
            Self::Remote(entry) => &entry.id,
        }
    }
}

/// Interactive state for the floating `Filter or create...` target switcher.
#[derive(Debug, Clone, Default)]
pub struct SwitcherState {
    pub open: bool,
    pub query: String,
    pub selected: usize,
}

impl SwitcherState {
    /// Toggle visibility and reset transient filter/selection state on open.
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.query.clear();
            self.selected = 0;
        }
    }

    /// Close the popover and clear the query string.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
    }

    /// Build the filtered list of local + remote host targets matching `self.query`.
    #[must_use]
    pub fn filtered_items(
        &self,
        local_hostname: &str,
        hosts: &[RemoteHostEntry],
    ) -> Vec<SwitcherItem> {
        let needle = self.query.trim().to_ascii_lowercase();
        let mut out = Vec::with_capacity(hosts.len() + 1);
        let local_matches = needle.is_empty()
            || "local".contains(&needle)
            || "this computer".contains(&needle)
            || local_hostname.to_ascii_lowercase().contains(&needle);
        if local_matches {
            out.push(SwitcherItem::Local {
                hostname: local_hostname.to_owned(),
            });
        }
        for entry in hosts {
            if needle.is_empty()
                || entry.label.to_ascii_lowercase().contains(&needle)
                || entry.address.to_ascii_lowercase().contains(&needle)
            {
                out.push(SwitcherItem::Remote(entry.clone()));
            }
        }
        out
    }

    /// Move selection cursor up/down with wrap-around.
    pub fn move_selection(&mut self, delta: isize, total: usize) {
        if total == 0 {
            self.selected = 0;
            return;
        }
        let current = self.selected.min(total - 1);
        self.selected = if delta < 0 {
            if current == 0 { total - 1 } else { current - 1 }
        } else {
            (current + 1) % total
        };
    }

    /// Apply a filter text edit (character or backspace).
    pub fn apply_text_key(&mut self, key: &str, key_char: Option<&str>) {
        if key == "backspace" {
            self.query.pop();
            self.selected = 0;
        } else if let Some(ch) = key_char
            && !ch.is_empty()
            && !ch.chars().any(char::is_control)
        {
            self.query.push_str(ch);
            self.selected = 0;
        }
    }
}

/// Resolve the local computer hostname for display in the Herdr switcher.
#[must_use]
pub fn local_computer_name() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "localhost".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_remote::{AuthPreference, RemoteShell};

    fn sample_hosts() -> Vec<RemoteHostEntry> {
        vec![
            RemoteHostEntry {
                id: "h-127".into(),
                label: "Ubuntu Lab".into(),
                address: "ssh://ubuntu@192.168.1.127".into(),
                auth: AuthPreference::Password,
                shell: RemoteShell::Posix,
                remote_binary: None,
                remote_workdir: None,
                remember_secret: false,
            },
            RemoteHostEntry {
                id: "h-105".into(),
                label: "Linaro ARM".into(),
                address: "ssh://linaro@192.168.1.105".into(),
                auth: AuthPreference::Agent,
                shell: RemoteShell::Posix,
                remote_binary: None,
                remote_workdir: None,
                remember_secret: false,
            },
        ]
    }

    #[test]
    fn filters_local_and_remote_entries_and_wraps_cursor() {
        let mut state = SwitcherState::default();
        let hosts = sample_hosts();
        let all = state.filtered_items("M0702", &hosts);
        assert_eq!(all.len(), 3);

        state.move_selection(-1, all.len());
        assert_eq!(state.selected, 2);
        state.move_selection(1, all.len());
        assert_eq!(state.selected, 0);

        state.query = "127".into();
        let filtered = state.filtered_items("M0702", &hosts);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].target_id(), "h-127");
    }
}
