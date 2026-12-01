//! Windows named-mutex single-instance guard.

use std::os::windows::io::{FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
};
use windows::core::HSTRING;

use crate::single_instance::AlreadyRunning;

#[derive(Debug)]
pub(crate) struct InstanceGuard {
    _handle: OwnedHandle,
}

pub(crate) fn acquire(name: &str) -> Result<InstanceGuard, AlreadyRunning> {
    let mutex_name = HSTRING::from(format!("Local\\{name}"));
    // SAFETY: `mutex_name` is a valid NUL-terminated wide string that outlives the call.
    let handle = unsafe { CreateMutexW(None, false, &mutex_name) }.map_err(|_| AlreadyRunning)?;
    // SAFETY: Reads the calling thread's last-error value set immediately by `CreateMutexW`.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: `CreateMutexW` returned a valid handle; `OwnedHandle` closes it on drop.
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    if already_exists {
        return Err(AlreadyRunning);
    }
    Ok(InstanceGuard { _handle: owned })
}

pub(crate) fn show_already_running(title: &str, body: &str) {
    let body = HSTRING::from(body);
    let title = HSTRING::from(title);
    // SAFETY: Both wide strings are NUL-terminated and live across the synchronous call.
    let _ = unsafe {
        MessageBoxW(
            None,
            &body,
            &title,
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        )
    };
}
