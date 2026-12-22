//! Safe wrapper for OS window handles and runtime window properties.

/// Opaque native window handle passed from UI composition roots (`apps/desktop`)
/// without leaking GUI framework types into `duthub-platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowHandle(isize);

impl WindowHandle {
    /// Construct a handle from a raw platform integer identifier (`HWND` on Windows).
    #[must_use]
    pub const fn from_raw(raw: isize) -> Self {
        Self(raw)
    }

    /// Return the raw platform integer identifier.
    #[must_use]
    pub const fn raw(self) -> isize {
        self.0
    }
}

/// Apply or clear the always-on-top window flag (`WS_EX_TOPMOST` on Windows)
/// without moving, resizing, or activating the window.
///
/// On non-Windows platforms this is a safe no-op returning `Ok(())`.
pub fn set_topmost(handle: WindowHandle, topmost: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::win32::window::set_topmost(handle, topmost)
    }
    #[cfg(not(windows))]
    {
        let _ = (handle, topmost);
        Ok(())
    }
}

/// Query the OS caret blink half-period in milliseconds for cursor blink sync.
///
/// Returns `None` when the OS explicitly disables caret blinking (`INFINITE`).
/// On non-Windows platforms this falls back to `Some(500)`.
#[must_use]
pub fn system_caret_blink_interval_ms() -> Option<u32> {
    #[cfg(windows)]
    {
        crate::win32::window::system_caret_blink_interval_ms()
    }
    #[cfg(not(windows))]
    {
        Some(500)
    }
}

/// Check whether the current process has a visible or inherited console window.
///
/// Used by native Windows tests to verify background tools spawned by
/// `duthub-core::process::RealProcessRunner` never flash a console window.
#[cfg(windows)]
#[must_use]
pub fn current_process_console_is_hidden_and_detached() -> bool {
    crate::win32::console_probe::is_hidden_and_detached()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_handle_roundtrips_raw_value() {
        let handle = WindowHandle::from_raw(0x1234);
        assert_eq!(handle.raw(), 0x1234);
    }

    #[test]
    fn system_caret_blink_interval_is_bounded_or_disabled() {
        if let Some(ms) = system_caret_blink_interval_ms() {
            assert!((100..=2_000).contains(&ms));
        }
    }
}
