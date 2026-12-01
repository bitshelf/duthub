//! Owner-only Windows named pipe creation using an explicit SDDL DACL.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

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

/// Apply a protected owner-only DACL (`D:P(A;OICI;GA;;;OW)` for directories,
/// `D:P(A;;GA;;;OW)` for files) onto `path` so other local users cannot read
/// `daemon.json` or runtime files even in shared folders.
pub(crate) fn restrict_path_owner_only(path: &Path) -> io::Result<()> {
    let is_dir = std::fs::symlink_metadata(path).map(|m| m.is_dir())?;
    let sddl = if is_dir {
        w!("D:P(A;OICI;GA;;;OW)")
    } else {
        w!("D:P(A;;GA;;;OW)")
    };
    let mut sd_ptr = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a static NUL-terminated UTF-16 SDDL literal and `&mut sd_ptr`
    // is a valid out-pointer; `OwnedSecurityDescriptor` frees `sd_ptr` on drop.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl,
            SDDL_REVISION_1,
            &raw mut sd_ptr,
            None,
        )
    }
    .map_err(|err| {
        io::Error::other(format!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {err}"
        ))
    })?;
    let sd = OwnedSecurityDescriptor { ptr: sd_ptr };

    let mut dacl_present = BOOL::default();
    let mut dacl_defaulted = BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `sd.ptr` is a valid security descriptor allocated above; out-pointers are valid.
    unsafe {
        GetSecurityDescriptorDacl(
            sd.ptr,
            &raw mut dacl_present,
            &raw mut dacl,
            &raw mut dacl_defaulted,
        )
    }
    .map_err(|err| io::Error::other(format!("GetSecurityDescriptorDacl failed: {err}")))?;
    if !dacl_present.as_bool() || dacl.is_null() {
        return Err(io::Error::other("owner-only SDDL produced an empty DACL"));
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated UTF-16 valid for the call, and `dacl` points into `sd`
    // which stays alive until after `SetNamedSecurityInfoW` returns.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(wide.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    let _ = PCWSTR::null();
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(status.0).unwrap_or(5),
        ));
    }
    Ok(())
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
