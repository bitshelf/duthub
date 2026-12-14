//! Pure TUI state machine, prefix keybinding decoder, and serial keystroke encoder.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use duthub_core::alerts::{AlertItem, AlertSource, AlertText};
use duthub_core::model::DutConfig;
use duthub_proto::dto::{HostRuntimeInfoDto, LeaseStatusDto, SessionSummaryDto};
use duthub_remote::ConnectionState;

/// Summary row shown in the left-hand DUT list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DutRow {
    pub id: String,
    pub name: String,
    pub port: String,
    pub baud: u32,
    pub open: bool,
    pub source: String,
}

/// Action produced by handling one terminal key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    /// No I/O action required (state updated locally).
    None,
    /// Detach cleanly from `duthubd` without stopping the daemon.
    Detach,
    /// Selection moved to a different DUT; fetch fresh `session.screen`.
    SelectChanged(String),
    /// Forward raw bytes to the currently selected DUT session.
    WriteBytes { dut_id: String, bytes: Vec<u8> },
    /// Open or attach the selected DUT session.
    OpenSession(String),
    /// Close the selected DUT session.
    CloseSession(String),
    /// Execute the `DutNode` reboot recipe on the selected DUT.
    RebootNode(String),
    /// Acknowledge the most recent pending alert.
    AckAlert { dut_id: String, source: AlertSource },
    /// Resolve a `needs_inspection` safety lock after operator inspection.
    ResolveInspection(String),
}

/// Complete client-side UI model rendered by [`crate::ui::render`].
#[derive(Debug, Clone)]
pub struct TuiState {
    pub target_label: String,
    pub connection: ConnectionState,
    pub host: Option<HostRuntimeInfoDto>,
    pub duts: Vec<DutRow>,
    pub selected: usize,
    pub screen_text: Option<String>,
    pub screen_seq: u64,
    pub alerts: Vec<AlertItem>,
    pub leases: HashMap<String, LeaseStatusDto>,
    pub status_line: String,
    pub prefix_armed: bool,
    pub show_help: bool,
}

impl TuiState {
    /// Construct a fresh TUI state for a local or remote target.
    #[must_use]
    pub fn new(target_label: impl Into<String>) -> Self {
        Self {
            target_label: target_label.into(),
            connection: ConnectionState::Connecting,
            host: None,
            duts: Vec::new(),
            selected: 0,
            screen_text: None,
            screen_seq: 0,
            alerts: Vec::new(),
            leases: HashMap::new(),
            status_line: "Connecting to duthubd...".to_owned(),
            prefix_armed: false,
            show_help: false,
        }
    }

    /// Return whether the connection is currently live.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self.connection, ConnectionState::Live { .. })
    }

    /// Return whether the connection is stale/disconnected.
    #[must_use]
    pub const fn is_stale(&self) -> bool {
        matches!(self.connection, ConnectionState::Stale { .. })
    }

    /// Merge configured DUTs and active daemon sessions into the sidebar model.
    pub fn sync_duts(
        &mut self,
        configured: &[DutConfig],
        sessions: &[SessionSummaryDto],
        preferred_dut: Option<&str>,
    ) {
        let prev_id = self
            .selected_dut()
            .map(|d| d.id.clone())
            .or_else(|| preferred_dut.map(str::to_owned));

        let mut rows: Vec<DutRow> = configured
            .iter()
            .map(|dut| {
                let sess = sessions.iter().find(|s| s.dut_id == dut.id);
                DutRow {
                    id: dut.id.clone(),
                    name: dut.name.clone(),
                    port: sess.map_or_else(|| dut.serial.port.clone(), |s| s.port.clone()),
                    baud: sess.map_or(dut.serial.baud, |s| s.baud),
                    open: sess.is_some(),
                    source: sess.map_or_else(|| "idle".to_owned(), |s| s.source.clone()),
                }
            })
            .collect();

        // Include any active daemon session whose DUT id is not in duts.json yet.
        for sess in sessions {
            if !rows.iter().any(|r| r.id == sess.dut_id) {
                rows.push(DutRow {
                    id: sess.dut_id.clone(),
                    name: sess.dut_id.clone(),
                    port: sess.port.clone(),
                    baud: sess.baud,
                    open: true,
                    source: sess.source.clone(),
                });
            }
        }

        self.duts = rows;
        if let Some(id) = prev_id
            && let Some(idx) = self.duts.iter().position(|d| d.id == id)
        {
            self.selected = idx;
        } else if self.selected >= self.duts.len() {
            self.selected = self.duts.len().saturating_sub(1);
        }
    }

    /// Return the currently selected DUT row, if any.
    #[must_use]
    pub fn selected_dut(&self) -> Option<&DutRow> {
        self.duts.get(self.selected)
    }

    /// Return the currently selected DUT id, if any.
    #[must_use]
    pub fn selected_dut_id(&self) -> Option<&str> {
        self.selected_dut().map(|d| d.id.as_str())
    }

    /// Return whether `dut_id` is currently locked in `needs_inspection`.
    #[must_use]
    pub fn dut_needs_inspection(&self, dut_id: &str) -> bool {
        self.leases
            .get(dut_id)
            .is_some_and(|lease| lease.phase == "needs_inspection")
    }

    /// Return whether the currently selected DUT is locked in `needs_inspection`.
    #[must_use]
    pub fn selected_needs_inspection(&self) -> bool {
        self.selected_dut_id()
            .is_some_and(|id| self.dut_needs_inspection(id))
    }

    /// Upsert one pending alert item (deduplicated by `(dut_id, source)`).
    pub fn push_alert(&mut self, item: AlertItem) {
        if let Some(existing) = self
            .alerts
            .iter_mut()
            .find(|a| a.dut_id == item.dut_id && a.source == item.source)
        {
            *existing = item;
        } else {
            self.alerts.push(item);
        }
    }

    /// Remove resolved alert matching `(dut_id, source)`.
    pub fn resolve_alert(&mut self, dut_id: &str, source: AlertSource) {
        self.alerts
            .retain(|a| !(a.dut_id == dut_id && a.source == source));
    }

    /// Format an [`AlertItem`] cleanly for the English TUI alert banner.
    #[must_use]
    pub fn format_alert(item: &AlertItem) -> String {
        match &item.text {
            AlertText::Raw { title, detail } => {
                if detail.is_empty() {
                    format!("[{}] {title}", item.dut_id)
                } else {
                    format!("[{}] {title} — {detail}", item.dut_id)
                }
            }
            AlertText::Templated { code, args } => {
                if args.is_empty() {
                    format!("[{}] {code:?}", item.dut_id)
                } else {
                    let pairs: Vec<String> = args.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    format!("[{}] {code:?} ({})", item.dut_id, pairs.join(", "))
                }
            }
        }
    }

    /// Process one terminal key event through the `Ctrl+B` prefix state machine.
    pub fn handle_key(&mut self, key: KeyEvent) -> TuiAction {
        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?' | 'q') | KeyCode::Enter
            ) {
                self.show_help = false;
            }
            return TuiAction::None;
        }

        if self.prefix_armed {
            self.prefix_armed = false;
            return self.handle_prefix_key(key);
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('b' | 'B'))
        {
            self.prefix_armed = true;
            "PREFIX (Ctrl+B): n/p switch, o/c open/close, r reboot, s recover, a ack, q detach, ? help"
                .clone_into(&mut self.status_line);
            return TuiAction::None;
        }

        // In read-only stale mode, ignore console writes.
        if !self.is_live() {
            return TuiAction::None;
        }

        if let Some(dut) = self.selected_dut()
            && dut.open
            && let Some(bytes) = encode_key_event(key)
        {
            return TuiAction::WriteBytes {
                dut_id: dut.id.clone(),
                bytes,
            };
        }

        TuiAction::None
    }

    fn handle_prefix_key(&mut self, key: KeyEvent) -> TuiAction {
        match key.code {
            KeyCode::Char('q' | 'Q') => TuiAction::Detach,
            KeyCode::Char('?') => {
                self.show_help = true;
                TuiAction::None
            }
            KeyCode::Char('n' | 'N') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('p' | 'P') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('o' | 'O') => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.selected_dut_id()
                    .map_or(TuiAction::None, |id| TuiAction::OpenSession(id.to_owned()))
            }
            KeyCode::Char('c' | 'C') => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.selected_dut_id()
                    .map_or(TuiAction::None, |id| TuiAction::CloseSession(id.to_owned()))
            }
            KeyCode::Char('r' | 'R') => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.selected_dut_id()
                    .map_or(TuiAction::None, |id| TuiAction::RebootNode(id.to_owned()))
            }
            KeyCode::Char('s' | 'S') => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.selected_dut_id().map_or(TuiAction::None, |id| {
                    TuiAction::ResolveInspection(id.to_owned())
                })
            }
            KeyCode::Char('a' | 'A') => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.alerts
                    .last()
                    .map_or(TuiAction::None, |alert| TuiAction::AckAlert {
                        dut_id: alert.dut_id.clone(),
                        source: alert.source,
                    })
            }
            KeyCode::Char('b' | 'B') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if !self.is_live() {
                    return TuiAction::None;
                }
                self.selected_dut_id()
                    .map_or(TuiAction::None, |id| TuiAction::WriteBytes {
                        dut_id: id.to_owned(),
                        bytes: vec![0x02],
                    })
            }
            _ => {
                "Prefix cancelled".clone_into(&mut self.status_line);
                TuiAction::None
            }
        }
    }

    fn move_selection(&mut self, delta: isize) -> TuiAction {
        if self.duts.is_empty() {
            return TuiAction::None;
        }
        let len = self.duts.len();
        let next = if delta >= 0 {
            (self.selected + delta.unsigned_abs()) % len
        } else {
            let step = delta.unsigned_abs() % len;
            (self.selected + len - step) % len
        };
        if next != self.selected {
            self.selected = next;
            self.screen_text = None;
            self.screen_seq = 0;
            if let Some(id) = self.selected_dut_id() {
                return TuiAction::SelectChanged(id.to_owned());
            }
        }
        TuiAction::None
    }
}

/// Encode a crossterm [`KeyEvent`] into raw VT100/UTF-8 bytes for serial TX.
#[must_use]
pub fn encode_key_event(key: KeyEvent) -> Option<Vec<u8>> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        if let KeyCode::Char(c) = key.code {
            let lower = c.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                let ctrl = (lower as u8) - b'a' + 1;
                return Some(vec![ctrl]);
            }
        }
        return None;
    }

    match key.code {
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            Some(s.as_bytes().to_vec())
        }
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        KeyCode::Home => Some(b"\x1b[H".to_vec()),
        KeyCode::End => Some(b"\x1b[F".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> TuiState {
        let mut st = TuiState::new("linaro@192.168.1.105");
        st.connection = ConnectionState::Live {
            epoch: 1,
            host: None,
        };
        st.duts = vec![
            DutRow {
                id: "board-a".into(),
                name: "Board A".into(),
                port: "/dev/ttyUSB0".into(),
                baud: 115_200,
                open: true,
                source: "device".into(),
            },
            DutRow {
                id: "board-b".into(),
                name: "Board B".into(),
                port: "/dev/ttyUSB1".into(),
                baud: 1_500_000,
                open: false,
                source: "idle".into(),
            },
        ];
        st
    }

    #[test]
    fn prefix_machine_handles_switch_detach_reboot_and_literal_ctrl_b() {
        let mut st = sample_state();
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            TuiAction::None
        );
        assert!(st.prefix_armed);
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            TuiAction::SelectChanged("board-b".into())
        );
        assert_eq!(st.selected, 1);

        // Ctrl+B r triggers node reboot recipe on selected DUT.
        st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            TuiAction::RebootNode("board-b".into())
        );

        // Ctrl+B Ctrl+B sends literal 0x02.
        st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL)),
            TuiAction::WriteBytes {
                dut_id: "board-b".into(),
                bytes: vec![0x02],
            }
        );

        // Ctrl+B q detaches cleanly.
        st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            TuiAction::Detach
        );

        // Ctrl+B s resolves safety inspection on the selected DUT.
        st.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
            TuiAction::ResolveInspection("board-b".into())
        );
    }

    #[test]
    fn direct_typing_forwards_bytes_only_when_live_and_open() {
        let mut st = sample_state();
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            TuiAction::WriteBytes {
                dut_id: "board-a".into(),
                bytes: vec![0x03],
            }
        );
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::WriteBytes {
                dut_id: "board-a".into(),
                bytes: vec![b'\r'],
            }
        );

        // When stale, keystrokes are suppressed to avoid queuing unintended writes.
        st.connection = ConnectionState::Stale {
            last_error: "disconnected".into(),
        };
        assert_eq!(
            st.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            TuiAction::None
        );
    }
}
