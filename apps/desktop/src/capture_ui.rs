//! Pure HDMI/Camera monitor placement state machine (window vs docked side pane).
//!
//! No GPUI types live here so transitions are deterministic and unit-tested directly.
//! Invariants:
//! - at most one float window exists;
//! - while `Floating`, closing or switching the side panel must not stop the preview;
//! - main window closing closes any open float window before stopping preview.

/// Where the monitor preview currently renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorPlacement {
    /// Preview rendered in the right-hand docked side panel.
    Docked,
    /// Preview rendered in the borderless always-on-top float window; docked pane shows a placeholder.
    Floating,
    /// Main window is closing; no preview work remains.
    Closing,
}

/// Events driving monitor placement transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorEvent {
    /// User clicked Float while docked.
    OpenFloat,
    /// User clicked Redock in the float window.
    Redock,
    /// Float window closed via its own X (which notifies explicitly) or the OS
    /// close button (`on_window_should_close`).
    UserClosedWindow,
    /// Right side panel closed by user.
    SidePanelClosed,
    /// Right side panel switched to another tool tab (USB Shell, Agent, etc.).
    PanelSwitched,
    /// Frame pump reported an unrecoverable capture error.
    PreviewFailed,
    /// Main window is closing.
    MainWindowClosing,
    /// Main window closed.
    MainWindowClosed,
}

/// Side-effect actions returned by [`next`], applied in the order returned by [`MonitorAction::steps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorAction {
    None,
    OpenFloatWindow,
    CloseFloatWindow,
    FocusMainWindow,
    StopPreview,
    ShowDockedPlaceholder,
    CloseFloatWindowAndFocusMain,
    StopPreviewAndCloseFloatWindow,
}

impl MonitorAction {
    /// Individual actions performed in application order.
    #[must_use]
    pub const fn steps(self) -> &'static [Self] {
        match self {
            Self::None => &[],
            Self::OpenFloatWindow => &[Self::OpenFloatWindow],
            Self::CloseFloatWindow => &[Self::CloseFloatWindow],
            Self::FocusMainWindow => &[Self::FocusMainWindow],
            Self::StopPreview => &[Self::StopPreview],
            Self::ShowDockedPlaceholder => &[Self::ShowDockedPlaceholder],
            Self::CloseFloatWindowAndFocusMain => &[Self::CloseFloatWindow, Self::FocusMainWindow],
            Self::StopPreviewAndCloseFloatWindow => &[Self::StopPreview, Self::CloseFloatWindow],
        }
    }

    /// True if `step` appears in [`Self::steps`].
    #[must_use]
    pub fn contains(self, step: Self) -> bool {
        self.steps().contains(&step)
    }
}

/// Advance the monitor placement state machine by one event.
#[must_use]
pub const fn next(
    state: MonitorPlacement,
    event: MonitorEvent,
) -> (MonitorPlacement, MonitorAction) {
    use MonitorAction as A;
    use MonitorEvent as E;
    use MonitorPlacement as P;

    match (state, event) {
        (P::Docked, E::OpenFloat) => (P::Floating, A::OpenFloatWindow),
        (P::Floating, E::Redock) => (P::Docked, A::CloseFloatWindowAndFocusMain),
        (P::Floating, E::UserClosedWindow) => (P::Docked, A::ShowDockedPlaceholder),
        (P::Docked, E::SidePanelClosed | E::PanelSwitched) => (P::Docked, A::StopPreview),
        (P::Floating, E::MainWindowClosing | E::MainWindowClosed) => {
            (P::Closing, A::CloseFloatWindow)
        }
        (_, E::PreviewFailed) => (P::Docked, A::StopPreviewAndCloseFloatWindow),
        (P::Docked, E::MainWindowClosing | E::MainWindowClosed) | (P::Closing, _) => {
            (P::Closing, A::None)
        }
        (P::Floating, E::OpenFloat | E::SidePanelClosed | E::PanelSwitched) => {
            (P::Floating, A::None)
        }
        (P::Docked, E::Redock | E::UserClosedWindow) => (P::Docked, A::None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floating_ignores_side_panel_close_and_switches() {
        let (state, action) = next(MonitorPlacement::Docked, MonitorEvent::OpenFloat);
        assert_eq!(state, MonitorPlacement::Floating);
        assert_eq!(action, MonitorAction::OpenFloatWindow);

        let (state2, action2) = next(state, MonitorEvent::SidePanelClosed);
        assert_eq!(state2, MonitorPlacement::Floating);
        assert_eq!(action2, MonitorAction::None);

        let (state3, action3) = next(state, MonitorEvent::PanelSwitched);
        assert_eq!(state3, MonitorPlacement::Floating);
        assert_eq!(action3, MonitorAction::None);
    }

    #[test]
    fn user_closed_window_returns_to_docked_placeholder() {
        let (state, action) = next(MonitorPlacement::Floating, MonitorEvent::UserClosedWindow);
        assert_eq!(state, MonitorPlacement::Docked);
        assert_eq!(action, MonitorAction::ShowDockedPlaceholder);
    }

    #[test]
    fn redock_closes_float_and_focuses_main_while_close_closes_float() {
        let (state, action) = next(MonitorPlacement::Floating, MonitorEvent::Redock);
        assert_eq!(state, MonitorPlacement::Docked);
        assert!(action.contains(MonitorAction::CloseFloatWindow));
        assert!(action.contains(MonitorAction::FocusMainWindow));

        let (closing, close_action) =
            next(MonitorPlacement::Floating, MonitorEvent::MainWindowClosing);
        assert_eq!(closing, MonitorPlacement::Closing);
        assert_eq!(close_action, MonitorAction::CloseFloatWindow);
    }
}
