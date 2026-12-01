//! Cross-platform process single-instance guards.
//!
//! - Windows: named mutex in the `Local\` namespace (isolated in `win32`).
//! - Non-Windows: exclusive `fs4` advisory lock file inside a `0700` runtime
//!   directory (`XDG_RUNTIME_DIR/duthub` or `std::env::temp_dir()/duthub-<uid>`).

use std::hash::{Hash, Hasher};

/// Returned when another process already holds the requested single-instance name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlreadyRunning;

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another instance is already running")
    }
}

impl std::error::Error for AlreadyRunning {}

/// Keeps the OS single-instance lock alive until dropped.
#[derive(Debug)]
pub struct InstanceGuard {
    #[cfg(windows)]
    _inner: crate::win32::single_instance::InstanceGuard,
    #[cfg(not(windows))]
    _lock_file: std::fs::File,
}

/// Acquire a process-wide single-instance guard for an arbitrary stable `name`.
pub fn acquire(name: &str) -> Result<InstanceGuard, AlreadyRunning> {
    let sanitized = sanitize_guard_name(name);
    #[cfg(windows)]
    {
        crate::win32::single_instance::acquire(&sanitized)
            .map(|inner| InstanceGuard { _inner: inner })
    }
    #[cfg(not(windows))]
    {
        acquire_lock_file(&sanitized).map(|file| InstanceGuard { _lock_file: file })
    }
}

/// Acquire the executable-path-derived single-instance guard (`duthub-<hash>`).
pub fn acquire_for_current_exe() -> Result<InstanceGuard, AlreadyRunning> {
    let exe = std::env::current_exe().map_err(|_| AlreadyRunning)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    exe.to_string_lossy().to_lowercase().hash(&mut hasher);
    acquire(&format!("duthub-{:016x}", hasher.finish()))
}

/// Inform the user why a second GUI instance is exiting.
pub fn show_already_running(title: &str, body: &str) {
    #[cfg(windows)]
    {
        crate::win32::single_instance::show_already_running(title, body);
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {body}");
    }
}

fn sanitize_guard_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "duthub".to_owned()
    } else {
        out
    }
}

#[cfg(not(windows))]
fn acquire_lock_file(name: &str) -> Result<std::fs::File, AlreadyRunning> {
    use fs4::fs_std::FileExt;
    use std::fs::OpenOptions;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("duthub-locks");
    std::fs::create_dir_all(&base_dir).map_err(|_| AlreadyRunning)?;
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(&base_dir, std::fs::Permissions::from_mode(0o700));
    }
    let lock_path = base_dir.join(format!("{name}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|_| AlreadyRunning)?;
    match file.try_lock_exclusive() {
        Ok(true) => Ok(file),
        Ok(false) | Err(_) => Err(AlreadyRunning),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_guard_name_strips_path_separators() {
        assert_eq!(sanitize_guard_name("duthubd/abc:1"), "duthubd_abc_1");
        assert_eq!(sanitize_guard_name(""), "duthub");
    }

    #[test]
    #[cfg_attr(miri, ignore = "acquires an OS named mutex or advisory file lock")]
    fn second_acquire_of_same_name_fails_until_first_drops() {
        let name = format!("duthub-test-{}", std::process::id());
        let first = acquire(&name).expect("first acquire must succeed");
        assert_eq!(acquire(&name).unwrap_err(), AlreadyRunning);
        drop(first);
        let second = acquire(&name).expect("acquire after drop must succeed");
        drop(second);
    }
}
