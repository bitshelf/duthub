//! Win32 parent-process exit watcher using kernel process handle and cancel event.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;

use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
};

#[derive(Debug)]
pub(crate) struct ParentExitWatcher {
    parent: OwnedHandle,
    cancel: Arc<OwnedHandle>,
}

#[derive(Debug)]
pub(crate) struct ParentExitCancel {
    cancel: Arc<OwnedHandle>,
}

impl ParentExitWatcher {
    pub(crate) fn watch(parent_pid: u32) -> io::Result<Option<(Self, ParentExitCancel)>> {
        if parent_pid == 0 {
            return Ok(None);
        }
        // SAFETY: `OpenProcess` is called with `PROCESS_SYNCHRONIZE` (no inheritance) for
        // `parent_pid`; on success the returned handle is owned exclusively here.
        let parent_raw = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) } {
            Ok(handle) => handle,
            Err(err) if err.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(None),
            Err(err) => return Err(io::Error::other(err)),
        };
        // SAFETY: `parent_raw` is a newly opened valid process handle owned exclusively here.
        let parent = unsafe { OwnedHandle::from_raw_handle(parent_raw.0) };

        // SAFETY: Anonymous manual-reset event with default security; no pointers escape.
        let cancel_raw =
            unsafe { CreateEventW(None, true, false, None) }.map_err(io::Error::other)?;
        // SAFETY: `cancel_raw` is a newly created valid event handle owned exclusively here.
        let cancel = Arc::new(unsafe { OwnedHandle::from_raw_handle(cancel_raw.0) });

        Ok(Some((
            Self {
                parent,
                cancel: Arc::clone(&cancel),
            },
            ParentExitCancel { cancel },
        )))
    }

    pub(crate) fn wait(self) -> bool {
        let handles = [
            HANDLE(self.parent.as_raw_handle()),
            HANDLE(self.cancel.as_raw_handle()),
        ];
        // SAFETY: Both `parent` and `cancel` are live owned Win32 handles kept valid
        // for the full duration of this synchronous wait call.
        let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        result == WAIT_OBJECT_0
    }
}

impl Drop for ParentExitCancel {
    fn drop(&mut self) {
        // SAFETY: `self.cancel` is a valid owned Win32 event handle.
        unsafe {
            let _ = SetEvent(HANDLE(self.cancel.as_raw_handle()));
        }
    }
}
