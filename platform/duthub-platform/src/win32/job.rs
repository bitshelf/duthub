//! Windows Job Object containment (`KILL_ON_JOB_CLOSE`).

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Threading::GetCurrentProcess;

#[derive(Debug)]
pub(crate) struct Job {
    handle: OwnedHandle,
}

impl Job {
    fn raw_handle(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    pub(crate) fn create_containment() -> io::Result<Self> {
        const INFO_SIZE: u32 = {
            assert!(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() <= u32::MAX as usize);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() is statically asserted <= u32::MAX"
            )]
            {
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32
            }
        };
        // SAFETY: Anonymous non-inheritable Job Object; ownership transfers to `OwnedHandle`.
        let handle = unsafe { CreateJobObjectW(None, None) }.map_err(io::Error::other)?;
        // SAFETY: `CreateJobObjectW` succeeded and returned a valid handle owned exclusively here.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let job = Self { handle };

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        // SAFETY: `info` is aligned and initialized with exact `INFO_SIZE`, `job.handle`
        // is a live Job Object handle, and the kernel reads `info` synchronously.
        unsafe {
            SetInformationJobObject(
                job.raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast::<c_void>(),
                INFO_SIZE,
            )
        }
        .map_err(io::Error::other)?;
        Ok(job)
    }

    pub(crate) fn assign_current_process(&self) -> io::Result<()> {
        // SAFETY: `GetCurrentProcess` returns the pseudo-handle for the current process,
        // and `self.raw_handle()` is a live owned Job Object handle.
        unsafe { AssignProcessToJobObject(self.raw_handle(), GetCurrentProcess()) }
            .map_err(|error| io::Error::other(format!("AssignProcessToJobObject failed: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 Job Object FFI")]
    fn create_containment_job_succeeds() {
        let job = Job::create_containment().expect("CreateJobObjectW must succeed");
        drop(job);
    }
}
