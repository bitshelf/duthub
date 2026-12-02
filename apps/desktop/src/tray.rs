//! Safe thin-client wrappers over `duthub-platform` single-instance, tray, and window services.
//!
//! Zero `unsafe` code: every platform FFI boundary is encapsulated in `duthub-platform`.

pub use duthub_platform::single_instance::show_already_running;
use duthub_platform::single_instance::{AlreadyRunning, InstanceGuard, acquire_for_current_exe};
pub use duthub_platform::tray::{
    TrayError, TrayEvent, TrayHandle, TrayNotification, TrayNotifyLevel, TrayOptions,
    identity_guid_bytes, install_with_handle,
};
use duthub_platform::window::{WindowHandle, set_topmost};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Extract the platform window handle from a GPUI `Window`.
fn gpui_window_handle(window: &gpui_kit::Window) -> Result<WindowHandle, String> {
    let raw = HasWindowHandle::window_handle(window)
        .map_err(|err| err.to_string())?
        .as_raw();
    match raw {
        RawWindowHandle::Win32(handle) => Ok(WindowHandle::from_raw(handle.hwnd.get())),
        _ => Err("window handle is not backed by Win32".to_owned()),
    }
}

/// Install the platform notification-area (system tray) icon bound to a GPUI `Window`.
pub fn install_for_window(
    window: &gpui_kit::Window,
    options: TrayOptions,
) -> Result<TrayHandle, TrayError> {
    let handle = gpui_window_handle(window).map_err(TrayError::WindowCreate)?;
    install_with_handle(handle, options)
}

/// Toggle `WS_EX_TOPMOST` (on Windows) for a GPUI window (used by floating HDMI preview).
pub fn set_window_topmost(window: &gpui_kit::Window, topmost: bool) -> Result<(), String> {
    let handle = gpui_window_handle(window)?;
    set_topmost(handle, topmost)
}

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
