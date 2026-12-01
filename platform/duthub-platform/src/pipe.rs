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
