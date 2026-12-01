//! Pure-Rust SSH transport for connecting thin clients (`apps/desktop`,
//! `apps/duthub-tui`) to remote `duthubd` servers over SSH `exec` (`duthubd bridge`).
//!
//! Strictly `#![forbid(unsafe_code)]`, zero `duthub-headless`, zero `duthub-platform`,
//! and zero `gpui`.

#![forbid(unsafe_code)]

pub mod address;
pub mod hosts;
pub mod known_hosts;
pub mod secret;
pub mod session;
pub mod shell;

pub use address::{AddressError, DEFAULT_SSH_PORT, SshAddress};
pub use hosts::{
    AuthPreference, HOSTS_SCHEMA_VERSION, HostsFile, RemoteHostEntry, RemoteShell,
    delete_host_secrets, hosts_path, load_host_password, load_hosts, passphrase_secret_id,
    password_secret_id, save_host_password, save_hosts,
};
pub use known_hosts::{HostKeyCheck, HostKeyPolicy, KnownHostsStore, sha256_fingerprint};
pub use secret::{RemoteError, SecretString, SshCredentials};
pub use session::{
    ConnectionState, ReconnectBackoff, RemoteConnectOptions, RemoteSession, connect_remote,
};
pub use shell::{
    SHELL_PROBE_COMMAND, detect_shell_from_probe, quote_cmd, quote_posix, quote_powershell,
    render_bridge_command,
};
