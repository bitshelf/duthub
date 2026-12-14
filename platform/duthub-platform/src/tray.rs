//! System-tray port, pure tray helpers, and platform dispatch.
//!
//! All Win32 FFI lives in `crate::win32::tray`. Non-Windows builds expose the
//! exact same safe API as an explicit no-op stub so callers stay platform-free.

use std::fmt;

/// Blink half-period in milliseconds.
pub const FLASH_INTERVAL_MS: u64 = 500;

/// Shake frame period in milliseconds for tray icon alert motion.
pub const SHAKE_INTERVAL_MS: u64 = 160;

/// Hard cap for a single blinking episode in milliseconds.
pub const FLASH_MAX_MS: u64 = 30_000;

/// How strongly the OS currently wants notifications suppressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationGate {
    /// `QUNS_ACCEPTS_NOTIFICATIONS`: balloons may be shown.
    Allowed,
    /// `QUNS_QUIET_TIME`: only critical alerts may show a balloon.
    QuietTime,
    /// Busy / presentation / full-screen / locked / unknown: no balloon.
    Blocked,
}

/// Icon/balloon severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayNotifyLevel {
    Info,
    Warning,
    Error,
}

/// Events the tray thread reports to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Show the main window (icon click, balloon click, keyboard select).
    Show,
    /// Quit (tray menu).
    Quit,
    /// The shell refused to re-add the icon (e.g. after `TaskbarCreated`).
    IconLost,
}

/// Why tray installation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayError {
    ThreadSpawn(String),
    WindowCreate(String),
    IconAdd(String),
}

impl fmt::Display for TrayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ThreadSpawn(detail) => write!(f, "tray thread spawn failed: {detail}"),
            Self::WindowCreate(detail) => write!(f, "tray window creation failed: {detail}"),
            Self::IconAdd(detail) => write!(f, "tray icon load failed: {detail}"),
        }
    }
}

impl std::error::Error for TrayError {}

/// Localized labels for the tray context menu and icon tooltip.
#[derive(Debug, Clone)]
pub struct TrayOptions {
    pub tooltip: String,
    pub show_label: String,
    pub quit_label: String,
}

/// Test/diagnostic snapshot of the tray state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayProbe {
    pub hwnd: isize,
    pub taskbar_created_msg: u32,
    pub icon_rect: Option<[i32; 4]>,
    pub icon_visible: bool,
    pub main_visible: bool,
    pub alerting: bool,
    pub balloons_sent: u32,
}

/// One balloon request handed to the tray port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayNotification {
    pub title: String,
    pub body: String,
    pub level: TrayNotifyLevel,
    pub respect_quiet_time: bool,
}

/// Narrow system-tray port consumed by UI lifecycle controllers.
pub trait TrayBackend {
    fn hide_main(&self) -> bool;
    fn show_main(&self) -> bool;
    fn set_visible(&self, visible: bool) -> bool;
    fn set_tooltip(&self, text: &str);
    fn notify_balloon(&self, notification: &TrayNotification);
    fn start_flash(&self);
    fn stop_flash(&self);
    fn drain_events(&self) -> Vec<TrayEvent>;
    fn remove(&self);
}

/// Derive the stable 128-bit notification-icon identity for an executable path.
#[must_use]
pub fn identity_guid_bytes(exe_path: &str) -> [u8; 16] {
    let normalized = exe_path.to_lowercase();
    let mut a: u64 = 0xcbf2_9ce4_8422_2325;
    let mut b: u64 = 0x9e37_79b9_7f4a_7c15 ^ normalized.len() as u64;
    for byte in normalized.as_bytes() {
        a = (a ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        b = (b ^ u64::from(*byte).wrapping_add(0x51ed_2701)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_be_bytes());
    bytes[8..].copy_from_slice(&b.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

/// Whether a settings change must stop blinking (`SPI_SETCLIENTAREAANIMATION` off).
#[must_use]
pub const fn flash_stops_for_animation_change(
    flash_active: bool,
    animations_enabled: bool,
) -> bool {
    flash_active && !animations_enabled
}

const WM_LBUTTONUP_EVENT: u32 = 0x0202;
const WM_RBUTTONUP_EVENT: u32 = 0x0205;
const WM_CONTEXTMENU_EVENT: u32 = 0x007b;
const NIN_SELECT_EVENT: u32 = 1024;
const NIN_KEYSELECT_EVENT: u32 = 1025;

/// Split the point packed into `wParam` of a `NOTIFYICON_VERSION_4` callback.
#[must_use]
pub fn callback_point(wparam: usize) -> (i32, i32) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "masked to 16 bits before converting to u16"
    )]
    let x = i32::from(((wparam & 0xffff) as u16).cast_signed());
    #[expect(
        clippy::cast_possible_truncation,
        reason = "masked to 16 bits before converting to u16"
    )]
    let y = i32::from((((wparam >> 16) & 0xffff) as u16).cast_signed());
    (x, y)
}

/// Return the screen anchor carried by a `NOTIFYICON_VERSION_4` callback if valid.
#[must_use]
pub fn callback_anchor(event: u32, wparam: usize) -> Option<(i32, i32)> {
    let carries = matches!(
        event,
        WM_LBUTTONUP_EVENT
            | WM_RBUTTONUP_EVENT
            | WM_CONTEXTMENU_EVENT
            | NIN_SELECT_EVENT
            | NIN_KEYSELECT_EVENT
    );
    if !carries {
        return None;
    }
    match callback_point(wparam) {
        (0, 0) => None,
        point => Some(point),
    }
}

#[cfg(windows)]
pub use crate::win32::tray::{
    MENU_QUIT_ID, MENU_SHOW_ID, TrayHandle, animations_enabled, install_with_handle,
    menu_command_event, notification_gate, self_test_requested, test_menu_layout,
};

#[cfg(not(windows))]
mod stub {
    use super::{
        NotificationGate, TrayBackend, TrayError, TrayEvent, TrayNotification, TrayOptions,
        TrayProbe,
    };
    use crate::window::WindowHandle;

    #[derive(Debug)]
    pub struct TrayHandle;

    impl TrayHandle {
        #[must_use]
        pub fn hide_main(&self) -> bool {
            false
        }

        #[must_use]
        pub fn show_main(&self) -> bool {
            false
        }

        #[must_use]
        pub fn set_icon_visible(&self, _visible: bool) -> bool {
            false
        }

        #[must_use]
        pub fn main_minimized(&self) -> bool {
            false
        }

        pub fn flash_taskbar(&self) {}

        pub fn stop_taskbar_flash(&self) {}

        pub fn set_tooltip(&self, _text: &str) {}

        pub fn set_menu_labels(&self, _show_label: &str, _quit_label: &str) {}

        pub fn set_alert(&self, _active: bool) {}

        pub fn notify_balloon(&self, _notification: &TrayNotification) {}

        #[must_use]
        pub fn drain_events(&self) -> Vec<TrayEvent> {
            Vec::new()
        }

        #[must_use]
        pub fn probe(&self) -> TrayProbe {
            TrayProbe {
                hwnd: 0,
                taskbar_created_msg: 0,
                icon_rect: None,
                icon_visible: false,
                main_visible: true,
                alerting: false,
                balloons_sent: 0,
            }
        }

        pub fn remove(&self) {}
    }

    impl TrayBackend for TrayHandle {
        fn hide_main(&self) -> bool {
            self.hide_main()
        }

        fn show_main(&self) -> bool {
            self.show_main()
        }

        fn set_visible(&self, visible: bool) -> bool {
            self.set_icon_visible(visible)
        }

        fn set_tooltip(&self, text: &str) {
            Self::set_tooltip(self, text);
        }

        fn notify_balloon(&self, notification: &TrayNotification) {
            Self::notify_balloon(self, notification);
        }

        fn start_flash(&self) {
            self.set_alert(true);
        }

        fn stop_flash(&self) {
            self.set_alert(false);
        }

        fn drain_events(&self) -> Vec<TrayEvent> {
            Self::drain_events(self)
        }

        fn remove(&self) {
            Self::remove(self);
        }
    }

    pub fn install_with_handle(
        _handle: WindowHandle,
        _opts: TrayOptions,
    ) -> Result<TrayHandle, TrayError> {
        Err(TrayError::WindowCreate(
            "system tray is not supported on this platform".into(),
        ))
    }

    #[must_use]
    pub const fn animations_enabled() -> bool {
        true
    }

    #[must_use]
    pub const fn notification_gate() -> NotificationGate {
        NotificationGate::Blocked
    }
}

#[cfg(not(windows))]
pub use stub::{TrayHandle, animations_enabled, install_with_handle, notification_gate};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_guid_is_deterministic_and_case_insensitive() {
        let a = identity_guid_bytes(r"C:\Tools\Duthub.exe");
        let b = identity_guid_bytes(r"c:\tools\duthub.exe");
        let c = identity_guid_bytes(r"D:\Other\Duthub.exe");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a[6] & 0xf0, 0x50);
        assert_eq!(a[8] & 0xc0, 0x80);
    }

    #[test]
    fn callback_anchor_ignores_origin_and_unknown_events() {
        assert_eq!(callback_anchor(0x0202, 0), None);
        assert_eq!(callback_anchor(0x9999, 0x0010_0020), None);
        assert_eq!(callback_anchor(0x0202, 0x0010_0020), Some((32, 16)));
    }
}
