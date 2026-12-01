//! Daemon endpoint naming, `<slug>` derivation, and `daemon.json` discovery.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Persisted discovery record written at `<config>/.duthub/data/runtime/daemon.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonRecord {
    pub pid: u32,
    pub epoch: u64,
    pub proto: u32,
    pub endpoint: String,
    pub token: String,
    pub version: String,
}

impl fmt::Debug for DaemonRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonRecord")
            .field("pid", &self.pid)
            .field("epoch", &self.epoch)
            .field("proto", &self.proto)
            .field("endpoint", &self.endpoint)
            .field_with("token", |fmt| fmt.write_str("[REDACTED]"))
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Derive a deterministic 16-hex-character `<slug>` from a normalized config root.
///
/// One configuration root maps to exactly one daemon endpoint and single-instance
/// guard (`duthubd-<slug>`).
#[must_use]
pub fn config_slug(config_dir: &Path) -> String {
    let canonical = std::fs::canonicalize(config_dir).unwrap_or_else(|_| config_dir.to_path_buf());
    let mut normalized = canonical.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = normalized.strip_prefix("//?/") {
        normalized = stripped.to_owned();
    }
    let lowered = normalized.trim_end_matches('/').to_ascii_lowercase();
    let digest = Sha256::digest(lowered.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Path to `<config_dir>/data/runtime/daemon.json`.
#[must_use]
pub fn daemon_record_path(config_dir: &Path) -> PathBuf {
    config_dir.join("data").join("runtime").join("daemon.json")
}

/// Compute the default local IPC endpoint for `config_dir`.
///
/// - Windows: `\\.\pipe\duthubd-<slug>`
/// - Unix: `$XDG_RUNTIME_DIR/duthub/duthubd-<slug>.sock` (when `XDG_RUNTIME_DIR`
///   is an existing `0700` directory) or `<config_dir>/data/runtime/sock/duthubd.sock`.
#[must_use]
pub fn default_endpoint(config_dir: &Path) -> String {
    let slug = config_slug(config_dir);
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\duthubd-{slug}")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = usable_xdg_runtime_dir() {
            return xdg
                .join("duthub")
                .join(format!("duthubd-{slug}.sock"))
                .to_string_lossy()
                .into_owned();
        }
        config_dir
            .join("data")
            .join("runtime")
            .join("sock")
            .join("duthubd.sock")
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(not(windows))]
fn usable_xdg_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let raw = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(raw);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    if (meta.permissions().mode() & 0o777) != 0o700 {
        return None;
    }
    #[cfg(target_os = "linux")]
    if let Ok(self_meta) = std::fs::metadata("/proc/self")
        && meta.uid() != self_meta.uid()
    {
        return None;
    }
    let _ = meta.uid();
    Some(path)
}

/// Read `daemon.json` if present.
pub fn read_daemon_record(config_dir: &Path) -> Result<Option<DaemonRecord>, String> {
    let path = daemon_record_path(config_dir);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(|err| format!("failed to parse {}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read {}: {err}", path.display())),
    }
}

/// Write `daemon.json` atomically (`0700` dir and `0600` file on Unix, fail-closed).
pub fn write_daemon_record(config_dir: &Path, record: &DaemonRecord) -> Result<PathBuf, String> {
    use std::io::Write as _;

    let path = daemon_record_path(config_dir);
    let parent = path
        .parent()
        .ok_or_else(|| format!("daemon record path {} has no parent", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("failed to set 0700 on {}: {err}", parent.display()))?;
        let meta = std::fs::symlink_metadata(parent)
            .map_err(|err| format!("failed to stat {}: {err}", parent.display()))?;
        if meta.file_type().is_symlink()
            || !meta.is_dir()
            || (meta.permissions().mode() & 0o777) != 0o700
        {
            return Err(format!(
                "runtime directory {} has unsafe permissions",
                parent.display()
            ));
        }
    }

    let payload = serde_json::to_vec_pretty(record)
        .map_err(|err| format!("failed to serialize {}: {err}", path.display()))?;
    let tmp_path = parent.join(format!(".daemon.json.tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|err| format!("failed to open {}: {err}", tmp_path.display()))?;
    if let Err(err) = file.write_all(&payload).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write {}: {err}", tmp_path.display()));
    }
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) =
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("failed to secure {}: {err}", tmp_path.display()));
        }
        let meta = std::fs::symlink_metadata(&tmp_path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("failed to stat {}: {err}", tmp_path.display())
        })?;
        if meta.file_type().is_symlink() || (meta.permissions().mode() & 0o777) != 0o600 {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "temporary daemon record {} has unsafe mode",
                tmp_path.display()
            ));
        }
    }
    std::fs::rename(&tmp_path, &path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("failed to commit {}: {err}", path.display())
    })?;
    Ok(path)
}

/// Remove `daemon.json` (idempotent).
pub fn remove_daemon_record(config_dir: &Path) {
    let _ = std::fs::remove_file(daemon_record_path(config_dir));
}
