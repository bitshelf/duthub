//! Cross-platform OS watcher for detecting when a parent process exits.
//!
//! Zero `unsafe` code here: Windows kernel handle waiting lives in
//! `crate::win32::parent`; non-Windows platforms poll `/proc`.

use std::io;

/// Blocks in [`Self::wait`] until either the watched parent process terminates
/// or the paired [`ParentExitCancel`] handle is dropped.
#[derive(Debug)]
pub struct ParentExitWatcher {
    #[cfg(windows)]
    inner: crate::win32::parent::ParentExitWatcher,
    #[cfg(not(windows))]
    inner: unix::UnixParentExitWatcher,
}

/// Cancels an active [`ParentExitWatcher::wait`] call when dropped.
#[derive(Debug)]
pub struct ParentExitCancel {
    #[cfg(windows)]
    _inner: crate::win32::parent::ParentExitCancel,
    #[cfg(not(windows))]
    _inner: unix::UnixParentExitCancel,
}

impl ParentExitWatcher {
    /// Start watching `parent_pid`.
    ///
    /// Returns `Ok(None)` when `parent_pid == 0` or the parent process has
    /// already exited before watching started.
    pub fn watch(parent_pid: u32) -> io::Result<Option<(Self, ParentExitCancel)>> {
        #[cfg(windows)]
        {
            Ok(crate::win32::parent::ParentExitWatcher::watch(parent_pid)?
                .map(|(inner, cancel)| (Self { inner }, ParentExitCancel { _inner: cancel })))
        }
        #[cfg(not(windows))]
        {
            Ok(unix::UnixParentExitWatcher::watch(parent_pid)
                .map(|(inner, cancel)| (Self { inner }, ParentExitCancel { _inner: cancel })))
        }
    }

    /// Block until the parent process exits (`true`) or watching is cancelled (`false`).
    #[must_use]
    pub fn wait(self) -> bool {
        self.inner.wait()
    }
}

#[cfg(not(windows))]
mod unix {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    const POLL_INTERVAL: Duration = Duration::from_millis(200);

    #[derive(Debug)]
    pub(super) struct UnixParentExitWatcher {
        parent_pid: u32,
        initial_ppid_matches: bool,
        cancelled: Arc<AtomicBool>,
    }

    #[derive(Debug)]
    pub(super) struct UnixParentExitCancel {
        cancelled: Arc<AtomicBool>,
    }

    impl Drop for UnixParentExitCancel {
        fn drop(&mut self) {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    fn read_ppid() -> Option<u32> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .and_then(|val| val.trim().parse::<u32>().ok())
    }

    fn pid_alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    impl UnixParentExitWatcher {
        pub(super) fn watch(parent_pid: u32) -> Option<(Self, UnixParentExitCancel)> {
            if parent_pid == 0 {
                return None;
            }
            let initial_ppid_matches = read_ppid() == Some(parent_pid);
            if !initial_ppid_matches && !pid_alive(parent_pid) {
                return None;
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            Some((
                Self {
                    parent_pid,
                    initial_ppid_matches,
                    cancelled: Arc::clone(&cancelled),
                },
                UnixParentExitCancel { cancelled },
            ))
        }

        pub(super) fn wait(self) -> bool {
            loop {
                if self.cancelled.load(Ordering::Acquire) {
                    return false;
                }
                if self.initial_ppid_matches {
                    if read_ppid() != Some(self.parent_pid) {
                        return true;
                    }
                } else if !pid_alive(self.parent_pid) {
                    return true;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use super::*;

    fn spawn_idle_child() -> std::process::Child {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new("cmd")
                .args(["/C", "more"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .expect("spawn dummy child on windows")
        }
        #[cfg(not(windows))]
        {
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dummy child on unix")
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 process/event FFI")]
    fn watcher_wakes_when_child_process_exits() {
        let mut child = spawn_idle_child();
        let (watcher, _cancel) = ParentExitWatcher::watch(child.id())
            .expect("watch child")
            .expect("live child must return watcher");

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(watcher.wait());
        });

        let _ = child.kill();
        let _ = child.wait();

        let exited = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher must wake on child exit");
        assert!(exited, "watcher.wait() must return true on parent exit");
        let _ = handle.join();
    }

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 process/event FFI")]
    fn watcher_unblocks_when_cancelled() {
        let (watcher, cancel) = ParentExitWatcher::watch(std::process::id())
            .expect("watch self")
            .expect("live current process must return watcher");

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(watcher.wait());
        });

        std::thread::sleep(Duration::from_millis(30));
        drop(cancel);

        let exited = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("watcher must unblock on cancel");
        assert!(!exited, "watcher.wait() must return false when cancelled");
        let _ = handle.join();
    }
}
