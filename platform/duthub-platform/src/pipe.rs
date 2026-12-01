//! Windows owner-only named pipe creation.
//!
//! Creates a named pipe whose DACL grants full access strictly to the account
//! owner (`OWNER_RIGHTS` / `OW`) so other local accounts on the same machine
//! cannot open the daemon IPC endpoint.

#[cfg(windows)]
use std::io;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer;

/// Create a Tokio [`NamedPipeServer`] restricted to the owning user account.
#[cfg(windows)]
pub fn create_user_only_server(
    pipe_name: &str,
    first_instance: bool,
) -> io::Result<NamedPipeServer> {
    crate::win32::pipe::create_user_only_server(pipe_name, first_instance)
}

/// Apply an owner-only protected DACL to `path` (Windows) or `0700`/`0600` mode (Unix).
pub fn restrict_path_owner_only(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        crate::win32::pipe::restrict_path_owner_only(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to adjust permissions on a symlink",
            ));
        }
        let mode = if meta.is_dir() { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        Ok(())
    }
}
