//! Win32 process liveness probing and fallback termination.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

pub(crate) fn is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: `OpenProcess` with `PROCESS_SYNCHRONIZE` requests a non-inheritable
    // synchronization handle for `pid`; on success the handle is exclusively owned.
    let raw = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => handle,
        Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => return true,
        Err(err) if err.code() == ERROR_INVALID_PARAMETER.to_hresult() => return false,
        Err(_) => return false,
    };
    // SAFETY: `OpenProcess` returned a valid handle owned exclusively here.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    // SAFETY: `owned` is a live process synchronization handle kept valid for the call.
    unsafe { WaitForSingleObject(HANDLE(owned.as_raw_handle()), 0) == WAIT_TIMEOUT }
}

pub(crate) fn terminate(pid: u32) -> io::Result<()> {
    if pid == 0 || !is_alive(pid) {
        return Ok(());
    }
    // SAFETY: `OpenProcess` requests `PROCESS_TERMINATE | PROCESS_SYNCHRONIZE`
    // (non-inheritable) for `pid`; on success the returned handle is exclusively owned.
    let raw = match unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => handle,
        Err(err) if err.code() == ERROR_INVALID_PARAMETER.to_hresult() || !is_alive(pid) => {
            return Ok(());
        }
        Err(err) => return Err(io::Error::other(err)),
    };
    // SAFETY: `OpenProcess` returned a valid process handle owned exclusively here.
    let owned = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let handle = HANDLE(owned.as_raw_handle());
    // SAFETY: `handle` is a live process handle opened with `PROCESS_TERMINATE`.
    if let Err(err) = unsafe { TerminateProcess(handle, 1) } {
        // Windows returns `ERROR_ACCESS_DENIED` if the target is already in teardown.
        // SAFETY: `handle` is opened with `PROCESS_SYNCHRONIZE`.
        if unsafe { WaitForSingleObject(handle, 1000) } == WAIT_OBJECT_0 || !is_alive(pid) {
            return Ok(());
        }
        return Err(io::Error::other(err));
    }
    // SAFETY: `handle` is opened with `PROCESS_SYNCHRONIZE`; wait briefly for kernel cleanup.
    let _ = unsafe { WaitForSingleObject(handle, 1000) };
    Ok(())
}
