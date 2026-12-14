//! Cross-platform process liveness checking and fallback termination.

use std::io;

/// Returns `true` if `pid` currently refers to a live OS process.
#[must_use]
pub fn is_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        crate::win32::process::is_alive(pid)
    }
    #[cfg(not(windows))]
    {
        unix::is_alive(pid)
    }
}

/// Forcefully terminates process `pid` if it is still running.
///
/// Treats an already-exited PID as `Ok(())`.
pub fn terminate(pid: u32) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::win32::process::terminate(pid)
    }
    #[cfg(not(windows))]
    {
        unix::terminate(pid)
    }
}

#[cfg(not(windows))]
mod unix {
    use std::io;
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub(super) fn is_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        if Path::new("/proc").is_dir() {
            let stat_path = format!("/proc/{pid}/stat");
            if let Ok(stat) = std::fs::read_to_string(&stat_path) {
                if let Some(rparen) = stat.rfind(')')
                    && stat[rparen + 1..].trim_start().starts_with('Z')
                {
                    return false;
                }
                return true;
            }
            return Path::new(&format!("/proc/{pid}")).exists();
        }
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    pub(super) fn terminate(pid: u32) -> io::Result<()> {
        if pid == 0 || !is_alive(pid) {
            return Ok(());
        }
        let status = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() || !is_alive(pid) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "kill -9 {pid} exited with status {status}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::{is_alive, terminate};

    fn spawn_sleeping_child() -> std::process::Child {
        if cfg!(windows) {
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
            unreachable!()
        } else {
            Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dummy child on unix")
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "invokes OS process FFI")]
    fn current_process_is_alive_and_zero_is_not() {
        assert!(is_alive(std::process::id()));
        assert!(!is_alive(0));
    }

    #[test]
    #[cfg_attr(miri, ignore = "spawns OS child process and invokes process FFI")]
    fn terminate_stops_live_child_process() {
        let mut child = spawn_sleeping_child();
        let pid = child.id();
        assert!(is_alive(pid), "newly spawned child must report alive");
        terminate(pid).expect("terminate live child");
        let _ = child.wait();
        assert!(!is_alive(pid), "terminated child must no longer be alive");
        terminate(pid).expect("terminating already-exited child is idempotent");
    }
}
