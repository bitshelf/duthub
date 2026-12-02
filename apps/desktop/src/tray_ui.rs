//! Pure tray close-plan, alert-routing, and taskbar-attention policies.
//!
//! No Win32 or GPUI handles live here so every rule can be unit-tested cleanly.
//! Notice: tray icon blinking is intentionally disabled on desktop alerts — hidden
//! or minimized windows signal attention via Windows taskbar jump (`FlashWindowEx`)
//! and notification balloons only.

/// What closing the main window should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDisposition {
    /// The tray is ready: hide the window and keep the companion daemon running.
    HideToTray,
    /// Tray unavailable (or the app is already quitting): release all resources and exit.
    Quit,
}

/// Decides whether a close request hides to the tray or exits cleanly.
#[must_use]
pub const fn close_disposition(tray_ready: bool, quitting: bool) -> CloseDisposition {
    if quitting || !tray_ready {
        CloseDisposition::Quit
    } else {
        CloseDisposition::HideToTray
    }
}

/// Ordered side-effect steps of closing or quitting the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseStep {
    /// Drop any active relay Hold-to-Test so a channel is never left energized.
    ReleaseRelay,
    /// Close any floating HDMI/camera monitor window before tearing down main.
    CloseFloat,
    /// Release inline preview/frame leases and close open serial tabs cleanly.
    StopPreview,
    /// Hide the main window to the notification area.
    HideWindow,
    /// Synchronously shut down the local companion daemon (`duthubd`) and exit.
    ShutdownDaemonAndDestroyMain,
}

const HIDE_PLAN: [CloseStep; 3] = [
    CloseStep::ReleaseRelay,
    CloseStep::CloseFloat,
    CloseStep::HideWindow,
];

const QUIT_PLAN: [CloseStep; 4] = [
    CloseStep::ReleaseRelay,
    CloseStep::CloseFloat,
    CloseStep::StopPreview,
    CloseStep::ShutdownDaemonAndDestroyMain,
];

/// Ordered close steps for `disposition`.
#[must_use]
pub fn close_plan(disposition: CloseDisposition) -> &'static [CloseStep] {
    match disposition {
        CloseDisposition::HideToTray => &HIDE_PLAN,
        CloseDisposition::Quit => &QUIT_PLAN,
    }
}

/// How the OS currently gates toast/balloon notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationGate {
    Allowed,
    QuietTime,
    Blocked,
}

/// How an alert should be presented to the user.
///
/// Desktop notifications jump the taskbar (`FlashWindowEx`) and show balloons when
/// hidden; the notification-area tray icon itself never blinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertPresentation {
    /// Window is visible and foregrounded: show the non-stacking in-app `Dialog`.
    InAppDialog,
    /// Window is hidden/minimized and OS allows balloons: show balloon + taskbar jump.
    BalloonAndTaskbarJump,
    /// Window is hidden/minimized and OS blocks balloons: queue in-app dialog + taskbar jump.
    TaskbarJumpOnly,
    /// Taskbar alerts are muted by settings: show balloon only if hidden/allowed.
    BalloonOnly,
    /// Muted and blocked: keep queued until window returns.
    QueueOnly,
}

/// Select alert presentation policy without blinking the tray icon.
#[must_use]
pub const fn alert_presentation(
    window_visible: bool,
    taskbar_jump_enabled: bool,
    gate: NotificationGate,
    critical: bool,
) -> AlertPresentation {
    if window_visible {
        return AlertPresentation::InAppDialog;
    }
    let balloon = match gate {
        NotificationGate::Allowed => true,
        NotificationGate::QuietTime => critical,
        NotificationGate::Blocked => false,
    };
    match (balloon, taskbar_jump_enabled) {
        (true, true) => AlertPresentation::BalloonAndTaskbarJump,
        (true, false) => AlertPresentation::BalloonOnly,
        (false, true) => AlertPresentation::TaskbarJumpOnly,
        (false, false) => AlertPresentation::QueueOnly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_disposition_quits_when_tray_unavailable_or_quitting() {
        assert_eq!(close_disposition(true, false), CloseDisposition::HideToTray);
        assert_eq!(close_disposition(false, false), CloseDisposition::Quit);
        assert_eq!(close_disposition(true, true), CloseDisposition::Quit);
    }

    #[test]
    fn close_plans_release_relay_first_and_shutdown_on_quit() {
        assert_eq!(
            close_plan(CloseDisposition::HideToTray),
            &[
                CloseStep::ReleaseRelay,
                CloseStep::CloseFloat,
                CloseStep::HideWindow
            ]
        );
        assert_eq!(
            close_plan(CloseDisposition::Quit),
            &[
                CloseStep::ReleaseRelay,
                CloseStep::CloseFloat,
                CloseStep::StopPreview,
                CloseStep::ShutdownDaemonAndDestroyMain
            ]
        );
    }

    #[test]
    fn alert_presentation_never_requests_tray_blink() {
        assert_eq!(
            alert_presentation(true, true, NotificationGate::Allowed, true),
            AlertPresentation::InAppDialog
        );
        assert_eq!(
            alert_presentation(false, true, NotificationGate::Allowed, true),
            AlertPresentation::BalloonAndTaskbarJump
        );
        assert_eq!(
            alert_presentation(false, true, NotificationGate::Blocked, true),
            AlertPresentation::TaskbarJumpOnly
        );
        assert_eq!(
            alert_presentation(false, false, NotificationGate::QuietTime, true),
            AlertPresentation::BalloonOnly
        );
        assert_eq!(
            alert_presentation(false, false, NotificationGate::QuietTime, false),
            AlertPresentation::QueueOnly
        );
    }
}
