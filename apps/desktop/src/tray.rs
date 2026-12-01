//! Safe thin-client wrappers over `duthub-platform` single-instance, tray, and window services.
//!
//! Zero `unsafe` code: every platform FFI boundary is encapsulated in `duthub-platform`.

use duthub_platform::single_instance::{AlreadyRunning, InstanceGuard, acquire_for_current_exe};
use duthub_platform::tray::{TrayNotifyLevel, identity_guid_bytes};

/// High-level visual state of the tray indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    Normal,
    Alert,
    Offline,
}

/// Acquire the per-executable single-instance guard for the desktop shell.
pub fn acquire_desktop_instance() -> Result<InstanceGuard, AlreadyRunning> {
    acquire_for_current_exe()
}

/// Compute a deterministic tray identity GUID from the executable path.
#[must_use]
pub fn tray_guid_for_exe(exe_path: &str) -> [u8; 16] {
    identity_guid_bytes(exe_path)
}

/// Pure visual tray summary derived from active daemon state.
#[must_use]
pub const fn compute_tray_status(pending_alerts: usize, connected: bool) -> TrayStatus {
    if !connected {
        TrayStatus::Offline
    } else if pending_alerts > 0 {
        TrayStatus::Alert
    } else {
        TrayStatus::Normal
    }
}

/// Map an alert severity level to the platform tray balloon severity.
#[must_use]
pub const fn notify_level_for_alert(level: duthub_core::alerts::AlertLevel) -> TrayNotifyLevel {
    match level {
        duthub_core::alerts::AlertLevel::Error => TrayNotifyLevel::Error,
        duthub_core::alerts::AlertLevel::Warning => TrayNotifyLevel::Warning,
        duthub_core::alerts::AlertLevel::Info => TrayNotifyLevel::Info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_status_tracks_connectivity_and_alerts() {
        assert_eq!(compute_tray_status(0, true), TrayStatus::Normal);
        assert_eq!(compute_tray_status(2, true), TrayStatus::Alert);
        assert_eq!(compute_tray_status(0, false), TrayStatus::Offline);
        assert_eq!(
            tray_guid_for_exe(r"C:\Duthub\duthub.exe"),
            tray_guid_for_exe(r"c:\duthub\duthub.exe")
        );
    }
}
