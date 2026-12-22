//! Win32 runtime window-level operations (`WS_EX_TOPMOST`).

use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCaretBlinkTime, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetWindowPos,
};

use crate::window::WindowHandle;

pub(crate) fn set_topmost(handle: WindowHandle, topmost: bool) -> Result<(), String> {
    let raw = handle.raw();
    if raw == 0 {
        return Err("cannot set topmost on a null window handle".to_owned());
    }
    let hwnd = HWND(raw as *mut c_void);
    let insert_after = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: `hwnd` is a non-null window handle supplied by the caller for a live window;
    // `SetWindowPos` only toggles the `WS_EX_TOPMOST` Z-order flag without resizing, moving,
    // or activating the window.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    }
    .map_err(|err| format!("SetWindowPos failed: {err}"))
}

pub(crate) fn system_caret_blink_interval_ms() -> Option<u32> {
    // SAFETY: `GetCaretBlinkTime` is a read-only Win32 user preference query taking no pointers
    // and having no side effects; it is safe to call from any thread.
    let raw = unsafe { GetCaretBlinkTime() };
    match raw {
        u32::MAX => None,
        0 => Some(500),
        ms => Some(ms.clamp(100, 2_000)),
    }
}
