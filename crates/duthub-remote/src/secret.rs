//! Zeroized SSH credential wrappers and redacted error types.

use std::fmt;
use std::path::PathBuf;

use thiserror::Error;
use zeroize::Zeroizing;

/// Heap string whose memory is zeroized on drop and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Runtime credentials passed into [`crate::connect_remote`].
#[derive(Clone)]
#[non_exhaustive]
pub enum SshCredentials {
    /// Authenticate using a private key file on disk (optional zeroized passphrase).
    KeyFile {
        path: PathBuf,
        passphrase: Option<SecretString>,
    },
    /// Authenticate using an in-memory OpenSSH private key PEM string.
    KeyPem {
        pem: SecretString,
        passphrase: Option<SecretString>,
    },
    /// Authenticate using SSH password or keyboard-interactive password response.
    Password { password: SecretString },
    /// Try default private key files under `~/.ssh/` (`id_ed25519`, `id_ecdsa`, `id_rsa`).
    DefaultKeys,
}

impl fmt::Debug for SshCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyFile { path, passphrase } => f
                .debug_struct("SshCredentials::KeyFile")
                .field("path", path)
                .field("has_passphrase", &passphrase.is_some())
                .finish(),
            Self::KeyPem { passphrase, .. } => f
                .debug_struct("SshCredentials::KeyPem")
                .field_with("pem", |fmt| fmt.write_str("[REDACTED]"))
                .field("has_passphrase", &passphrase.is_some())
                .finish(),
            Self::Password { .. } => f
                .debug_struct("SshCredentials::Password")
                .field_with("password", |fmt| fmt.write_str("[REDACTED]"))
                .finish(),
            Self::DefaultKeys => f.write_str("SshCredentials::DefaultKeys"),
        }
    }
}

/// Errors returned by remote SSH transport operations.
///
/// Never embeds passwords, private keys, or passphrases.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RemoteError {
    #[error("invalid SSH address: {0}")]
    Address(#[from] crate::address::AddressError),
    #[error(
        "SSH host key mismatch for {host_id}: expected {expected}, server presented {presented}"
    )]
    HostKeyMismatch {
        host_id: String,
        expected: String,
        presented: String,
    },
    #[error("SSH host key for {host_id} ({algorithm} {fingerprint}) was not trusted")]
    HostKeyUntrusted {
        host_id: String,
        algorithm: String,
        fingerprint: String,
    },
    #[error("SSH authentication rejected for {user}@{host}")]
    AuthRejected { user: String, host: String },
    #[error("SSH key error: {0}")]
    Key(String),
    #[error("SSH connection failed: {0}")]
    Transport(String),
    #[error("remote bridge exited with code {code}: {stderr}")]
    BridgeExited { code: u32, stderr: String },
    #[error("IPC handshake over SSH bridge failed: {0}")]
    Ipc(#[from] duthub_proto::IpcError),
}
