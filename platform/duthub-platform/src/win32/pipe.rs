//! Owner-only Windows named pipe creation using an explicit SDDL DACL.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::core::w;

/// RAII guard for a Windows security descriptor allocated by `LocalAlloc`.
struct OwnedSecurityDescriptor {
    ptr: PSECURITY_DESCRIPTOR,
}

impl OwnedSecurityDescriptor {
    /// Allocate a protected DACL granting full access solely to the owning user (`OW`)
    /// and `SYSTEM` (`SY`) is intentionally excluded unless needed: `"D:P(A;;GA;;;OW)"`
    /// restricts access strictly to the creator/owner account.
    fn owner_only() -> io::Result<Self> {
        let mut ptr = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `w!("D:P(A;;GA;;;OW)")` is a static NUL-terminated UTF-16 SDDL string,
        // and `&mut ptr` is a valid out-pointer. On success Windows allocates the
        // descriptor via `LocalAlloc`, owned and freed by `Drop`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;GA;;;OW)"),
                SDDL_REVISION_1,
                &raw mut ptr,
                None,
            )
        }
        .map_err(|err| {
            io::Error::other(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {err}"
            ))
        })?;
        Ok(Self { ptr })
    }
}

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        if !self.ptr.0.is_null() {
            // SAFETY: `self.ptr.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`
            // and is freed exactly once on drop.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.ptr.0))) };
        }
    }
}

pub(crate) fn create_user_only_server(
    pipe_name: &str,
    first_instance: bool,
) -> io::Result<NamedPipeServer> {
    const SA_SIZE: u32 = {
        assert!(size_of::<SECURITY_ATTRIBUTES>() <= u32::MAX as usize);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "size_of::<SECURITY_ATTRIBUTES>() is statically asserted <= u32::MAX"
        )]
        {
            size_of::<SECURITY_ATTRIBUTES>() as u32
        }
    };
    let sd = OwnedSecurityDescriptor::owner_only()?;
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: SA_SIZE,
        lpSecurityDescriptor: sd.ptr.0,
        bInheritHandle: false.into(),
    };
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first_instance)
        .reject_remote_clients(true);
    // SAFETY: `attrs` points to a valid, initialized `SECURITY_ATTRIBUTES` struct whose
    // `lpSecurityDescriptor` (`sd`) stays alive for the entire synchronous pipe creation call.
    unsafe {
        opts.create_with_security_attributes_raw(
            pipe_name,
            std::ptr::from_mut(&mut attrs).cast::<c_void>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    #[tokio::test]
    #[cfg_attr(miri, ignore = "creates a real Windows named pipe")]
    async fn owner_only_pipe_accepts_same_user_client() {
        let name = format!(r"\\.\pipe\duthub-platform-test-{}", std::process::id());
        let server = create_user_only_server(&name, true).expect("create owner-only pipe");
        let client_name = name.clone();
        let client_task = tokio::spawn(async move {
            let mut client = ClientOptions::new().open(&client_name).expect("open pipe");
            client.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            client.read_exact(&mut buf).await.unwrap();
            buf
        });
        server.connect().await.expect("accept client");
        let mut server = server;
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        server.write_all(b"pong").await.unwrap();
        let reply = client_task.await.unwrap();
        assert_eq!(&reply, b"pong");
    }
}
