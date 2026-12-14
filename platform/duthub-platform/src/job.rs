//! Process-tree containment (Win32 Job Object with `KILL_ON_JOB_CLOSE`).

use std::io;

/// Keeps the OS containment handle alive for the lifetime of the process.
#[derive(Debug)]
#[must_use = "dropping the Job handle immediately terminates the contained process tree"]
pub struct Job {
    #[cfg(windows)]
    inner: crate::win32::job::Job,
}

impl Job {
    /// Create a containment job whose only limit is reaping descendants on close.
    pub fn create_containment() -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: crate::win32::job::Job::create_containment()?,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }

    /// Assign the current process to this containment job.
    pub fn assign_current_process(&self) -> io::Result<()> {
        #[cfg(windows)]
        {
            self.inner.assign_current_process()
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }

    /// Keep the containment job handle open until OS process teardown.
    ///
    /// Dropping a `KILL_ON_JOB_CLOSE` handle inside the contained process itself
    /// immediately terminates the current process inside `CloseHandle` with exit
    /// code `0`, skipping remaining destructors and masking non-zero `ExitCode`s.
    /// Leaving the handle open on normal return lets `ExitProcess` close it
    /// atomically, preserving the exact process exit code while still reaping
    /// all descendant processes.
    pub fn leak_until_process_exit(self) {
        #[cfg(windows)]
        std::mem::forget(self);
        #[cfg(not(windows))]
        let _ = self;
    }
}

/// Contain the current process tree so force-killing the process reaps child
/// helpers (`ffmpeg`, `openocd`, shells).
///
/// Clients must call this **after** spawning a detached `duthubd` process so
/// killing the UI never terminates the background daemon.
#[must_use = "the returned Job handle must stay alive for the process lifetime"]
pub fn contain_current_process() -> io::Result<Job> {
    let job = Job::create_containment()?;
    job.assign_current_process()?;
    Ok(job)
}
