//! Platform [`SecretStore`] backends:
//! - Windows: [`KeyringStore`] backed by Windows Credential Manager.
//! - Cross-platform / Linux default: [`FileStore`] storing secrets under
//!   `<root>/<namespace>/<id>` with `0700` directories and `0600` files verified
//!   by read-back on Unix (fail-closed if strict permissions cannot be applied).

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use duthub_core::keys::{SERVICE_NAME, SecretStore};

/// Directory name under `config_dir` (`<root>/.duthub/`) used by [`FileStore`].
pub const SECRETS_DIR_NAME: &str = "secrets";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// File-backed [`SecretStore`] with strict owner-only Unix permissions (`0700`/`0600`).
pub struct FileStore {
    root: PathBuf,
}

impl fmt::Debug for FileStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileStore")
            .field("root", &self.root)
            .finish()
    }
}

impl FileStore {
    /// Construct a file-backed store rooted at `root`.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Default file-backed store under `<config_dir>/secrets` (where `config_dir` is `<root>/.duthub`).
    #[must_use]
    pub fn for_config_dir(config_dir: &Path) -> Self {
        Self::new(config_dir.join(SECRETS_DIR_NAME))
    }

    fn resolve_entry_path(&self, entry: &str) -> Result<PathBuf, String> {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("secret entry key is empty".to_owned());
        }
        let mut path = self.root.clone();
        let mut segments = 0usize;
        for raw_segment in trimmed.split('/') {
            if raw_segment.is_empty() || raw_segment == "." || raw_segment == ".." {
                return Err(format!("invalid secret entry key '{entry}'"));
            }
            if raw_segment.contains('\\') || raw_segment.contains('\0') {
                return Err(format!("invalid characters in secret entry key '{entry}'"));
            }
            let seg_path = Path::new(raw_segment);
            let mut comps = seg_path.components();
            match (comps.next(), comps.next()) {
                (Some(Component::Normal(_)), None) => {
                    path.push(raw_segment);
                    segments += 1;
                }
                _ => return Err(format!("unsafe secret entry segment in '{entry}'")),
            }
        }
        if segments == 0 {
            return Err(format!("invalid secret entry key '{entry}'"));
        }
        Ok(path)
    }

    fn ensure_dir_private(dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create secret directory {}: {err}", dir.display()))?;
        let meta = fs::symlink_metadata(dir)
            .map_err(|err| format!("failed to stat secret directory {}: {err}", dir.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "secret directory {} is a symlink or non-directory",
                dir.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|err| {
                format!("failed to set 0700 permissions on {}: {err}", dir.display())
            })?;
            let checked = fs::symlink_metadata(dir).map_err(|err| {
                format!("failed to verify permissions on {}: {err}", dir.display())
            })?;
            if checked.file_type().is_symlink() || !checked.is_dir() {
                return Err(format!(
                    "secret directory {} changed into unsafe entry",
                    dir.display()
                ));
            }
            let mode = checked.permissions().mode() & 0o777;
            if mode != 0o700 {
                return Err(format!(
                    "secret directory {} has unsafe mode {:o}; expected 700",
                    dir.display(),
                    mode
                ));
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn verify_existing_file_private(file_path: &Path) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(file_path)
            .map_err(|err| format!("failed to stat secret file {}: {err}", file_path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "secret file {} is a symlink or non-regular file",
                file_path.display()
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err(format!(
                "secret file {} has unsafe mode {:o}; expected 600",
                file_path.display(),
                mode
            ));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn verify_existing_file_private(file_path: &Path) -> Result<(), String> {
        let meta = fs::symlink_metadata(file_path)
            .map_err(|err| format!("failed to stat secret file {}: {err}", file_path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "secret file {} is a symlink or non-regular file",
                file_path.display()
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    fn ensure_file_private(file_path: &Path) -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            format!(
                "failed to set 0600 permissions on {}: {err}",
                file_path.display()
            )
        })?;
        Self::verify_existing_file_private(file_path)
    }

    #[cfg(not(unix))]
    fn ensure_file_private(file_path: &Path) -> Result<(), String> {
        Self::verify_existing_file_private(file_path)
    }
}

impl SecretStore for FileStore {
    fn get_raw_entry(&self, entry: &str) -> Result<Option<String>, String> {
        let path = self.resolve_entry_path(entry)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => Self::verify_existing_file_private(&path)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("failed to stat secret entry '{entry}': {err}")),
        }
        match fs::read_to_string(&path) {
            Ok(secret) => Ok(Some(secret)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("failed to read secret entry '{entry}': {err}")),
        }
    }

    fn set_raw_entry(&self, entry: &str, secret: &str) -> Result<(), String> {
        let path = self.resolve_entry_path(entry)?;
        Self::ensure_dir_private(&self.root)?;
        if let Some(parent) = path.parent() {
            Self::ensure_dir_private(parent)?;
        }
        let parent = path
            .parent()
            .ok_or_else(|| format!("secret entry '{entry}' has no parent directory"))?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".{}.tmp-{}-{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("secret"),
            std::process::id(),
            seq,
        );
        let tmp_path = parent.join(tmp_name);
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .map_err(|err| format!("failed to open temporary secret file: {err}"))?;
        if let Err(err) = file
            .write_all(secret.as_bytes())
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to write temporary secret file: {err}"));
        }
        drop(file);
        if let Err(err) = Self::ensure_file_private(&tmp_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        fs::rename(&tmp_path, &path).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            format!("failed to commit secret entry '{entry}': {err}")
        })?;
        Self::ensure_file_private(&path)
    }

    fn delete_raw_entry(&self, entry: &str) -> Result<(), String> {
        let path = self.resolve_entry_path(entry)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("failed to delete secret entry '{entry}': {err}")),
        }
    }
}

/// Windows Credential Manager [`SecretStore`] backend.
#[cfg(windows)]
#[derive(Debug, Default)]
pub struct KeyringStore;

#[cfg(windows)]
impl SecretStore for KeyringStore {
    fn get_raw_entry(&self, entry: &str) -> Result<Option<String>, String> {
        match keyring::Entry::new(SERVICE_NAME, entry) {
            Ok(entry) => match entry.get_password() {
                Ok(value) => Ok(Some(value)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(error.to_string()),
            },
            Err(error) => Err(error.to_string()),
        }
    }

    fn set_raw_entry(&self, entry: &str, secret: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(SERVICE_NAME, entry).map_err(|error| error.to_string())?;
        entry
            .set_password(secret)
            .map_err(|error| error.to_string())
    }

    fn delete_raw_entry(&self, entry: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(SERVICE_NAME, entry).map_err(|error| error.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Construct the platform-default [`SecretStore`] for `config_dir`.
///
/// - Windows: [`KeyringStore`] (Windows Credential Manager).
/// - Non-Windows: [`FileStore`] under `<config_dir>/secrets` (where `config_dir` is `<root>/.duthub`).
#[must_use]
pub fn default_secret_store(config_dir: &Path) -> Arc<dyn SecretStore> {
    #[cfg(windows)]
    {
        let _ = (config_dir, SERVICE_NAME);
        Arc::new(KeyringStore)
    }
    #[cfg(not(windows))]
    {
        let _ = SERVICE_NAME;
        Arc::new(FileStore::for_config_dir(config_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "creates temporary files on the host filesystem")]
    fn file_store_roundtrip_and_traversal_rejection() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FileStore::new(dir.path().join("secrets"));
        assert_eq!(store.get_raw_entry("mcp/cred-1").unwrap(), None);
        store.set_raw_entry("mcp/cred-1", "dth-secret-xyz").unwrap();
        assert_eq!(
            store.get_raw_entry("mcp/cred-1").unwrap().as_deref(),
            Some("dth-secret-xyz")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(dir.path().join("secrets/mcp/cred-1"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }
        store.delete_raw_entry("mcp/cred-1").unwrap();
        assert_eq!(store.get_raw_entry("mcp/cred-1").unwrap(), None);
        // Path traversal must be rejected.
        assert!(store.set_raw_entry("../escape", "bad").is_err());
        assert!(store.get_raw_entry("mcp/..").is_err());
        assert!(store.get_raw_entry("").is_err());
    }

    #[test]
    fn file_store_rejects_unsafe_keys_pure() {
        let store = FileStore::new(PathBuf::from("secrets"));
        assert!(store.resolve_entry_path("").is_err());
        assert!(store.resolve_entry_path("../x").is_err());
        assert!(store.resolve_entry_path("a/../b").is_err());
        assert!(store.resolve_entry_path("a\\b").is_err());
        assert!(store.resolve_entry_path("remote/host-1/password").is_ok());
    }
}
