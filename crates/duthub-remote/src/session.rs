//! Pure-Rust SSH session client (`russh`) that authenticates via key or password,
//! verifies TOFU `known_hosts`, probes the remote shell when set to `Auto`,
//! launches `duthubd bridge` over SSH `exec`, and wraps the channel into
//! [`duthub_ipc::IpcClient`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duthub_core::util::lock_unpoisoned;
use duthub_ipc::IpcClient;
use duthub_proto::dto::HostRuntimeInfoDto;
use russh::client;
use russh::keys::{
    HashAlg, PrivateKeyWithHashAlg, PublicKeyBase64, decode_secret_key, load_secret_key,
};
use russh::{ChannelMsg, Disconnect};

use crate::address::SshAddress;
use crate::hosts::RemoteShell;
use crate::known_hosts::{HostKeyCheck, HostKeyPolicy, KnownHostsStore, sha256_fingerprint};
use crate::secret::{RemoteError, SshCredentials};
use crate::shell::{SHELL_PROBE_COMMAND, detect_shell_from_probe, render_bridge_command};

/// Client connection lifecycle state machine (`Rex` / `Herdr` model).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Live {
        epoch: u64,
        host: Option<HostRuntimeInfoDto>,
    },
    /// Lost network connectivity; UI renders dimmed read-only state while reconnecting.
    Stale {
        last_error: String,
    },
    /// Interactive password/passphrase required; background loops never prompt.
    NeedsAuth {
        reason: String,
    },
    /// Host key changed since last TOFU record; hard-blocked until operator intervenes.
    HostKeyRejected {
        expected: String,
        presented: String,
    },
}

/// Exponential backoff schedule for automatic reconnects (`1s -> 2s -> 4s -> ... -> 30s`).
#[derive(Debug, Clone, Copy)]
pub struct ReconnectBackoff {
    base: Duration,
    max: Duration,
    attempt: u32,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(1),
            max: Duration::from_secs(30),
            attempt: 0,
        }
    }
}

impl ReconnectBackoff {
    /// Return the next backoff delay and advance the attempt counter.
    pub fn next_delay(&mut self) -> Duration {
        let shift = self.attempt.min(5);
        self.attempt = self.attempt.saturating_add(1);
        let factor = 1u32.checked_shl(shift).unwrap_or(32);
        self.base.saturating_mul(factor).min(self.max)
    }

    /// Reset backoff after a healthy `Live` connection.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Options controlling one remote SSH bridge connection.
#[derive(Debug, Clone)]
pub struct RemoteConnectOptions {
    pub address: String,
    pub credentials: SshCredentials,
    pub shell: RemoteShell,
    pub remote_binary: Option<String>,
    pub remote_workdir: Option<String>,
    pub allow_autostart: bool,
    pub host_key_policy: HostKeyPolicy,
    pub config_dir: PathBuf,
    pub client_name: String,
    pub locale: String,
    pub connect_timeout: Duration,
}

impl RemoteConnectOptions {
    #[must_use]
    pub fn new(
        address: impl Into<String>,
        credentials: SshCredentials,
        config_dir: PathBuf,
    ) -> Self {
        Self {
            address: address.into(),
            credentials,
            shell: RemoteShell::Auto,
            remote_binary: None,
            remote_workdir: None,
            allow_autostart: true,
            host_key_policy: HostKeyPolicy::TrustOnFirstUse,
            config_dir,
            client_name: format!("duthub-client/{}", env!("CARGO_PKG_VERSION")),
            locale: "en-US".to_owned(),
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// Live SSH-backed remote connection owning both the SSH session handle and
/// the multiplexed [`IpcClient`].
pub struct RemoteSession {
    address: SshAddress,
    resolved_shell: RemoteShell,
    handle: client::Handle<SshClientHandler>,
    client: IpcClient,
}

impl std::fmt::Debug for RemoteSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSession")
            .field("address", &self.address.to_string())
            .field("resolved_shell", &self.resolved_shell)
            .field("epoch", &self.client.epoch())
            .finish_non_exhaustive()
    }
}

impl RemoteSession {
    #[must_use]
    pub const fn address(&self) -> &SshAddress {
        &self.address
    }

    #[must_use]
    pub const fn resolved_shell(&self) -> RemoteShell {
        self.resolved_shell
    }

    #[must_use]
    pub const fn client(&self) -> &IpcClient {
        &self.client
    }

    /// Gracefully disconnect the underlying SSH session.
    pub async fn disconnect(self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "client disconnect", "en")
            .await;
    }
}

struct SshClientHandler {
    host_id: String,
    known_hosts: Arc<Mutex<KnownHostsStore>>,
    policy: HostKeyPolicy,
    host_key_error: Arc<Mutex<Option<RemoteError>>>,
}

impl client::Handler for SshClientHandler {
    type Error = russh::Error;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "russh::client::Handler::check_server_key is an async trait method"
    )]
    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let algorithm = key.algorithm().to_string();
        let raw_bytes = key.public_key_bytes();
        let fingerprint = sha256_fingerprint(&raw_bytes);

        let mut store = lock_unpoisoned(&self.known_hosts);
        match store.check(&self.host_id, &algorithm, &fingerprint) {
            HostKeyCheck::Matched => Ok(true),
            HostKeyCheck::Mismatch {
                host_id,
                expected,
                presented,
            } => {
                *lock_unpoisoned(&self.host_key_error) = Some(RemoteError::HostKeyMismatch {
                    host_id,
                    expected,
                    presented,
                });
                Ok(false)
            }
            HostKeyCheck::Unknown {
                host_id,
                algorithm,
                fingerprint,
            } => {
                let allowed = match &self.policy {
                    HostKeyPolicy::Strict => false,
                    HostKeyPolicy::TrustOnFirstUse => true,
                    HostKeyPolicy::Prompt(cb) => cb(&host_id, &algorithm, &fingerprint),
                };
                if allowed {
                    if let Err(err) = store.trust(&host_id, &algorithm, &fingerprint) {
                        *lock_unpoisoned(&self.host_key_error) = Some(RemoteError::Transport(
                            format!("failed persisting known_hosts entry: {err}"),
                        ));
                        return Ok(false);
                    }
                    Ok(true)
                } else {
                    *lock_unpoisoned(&self.host_key_error) = Some(RemoteError::HostKeyUntrusted {
                        host_id,
                        algorithm,
                        fingerprint,
                    });
                    Ok(false)
                }
            }
        }
    }
}

/// Connect to a remote `duthubd` over SSH `exec` (`duthubd bridge`) and complete
/// the `duthub-proto` `hello` handshake.
pub async fn connect_remote(options: RemoteConnectOptions) -> Result<RemoteSession, RemoteError> {
    let address = SshAddress::parse(&options.address)?;
    let user = address.effective_user();
    let known_hosts = Arc::new(Mutex::new(
        KnownHostsStore::load(&options.config_dir).map_err(RemoteError::Transport)?,
    ));
    let host_key_error = Arc::new(Mutex::new(None));

    let ssh_config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(120)),
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        ..client::Config::default()
    });

    let handler = SshClientHandler {
        host_id: address.known_hosts_id(),
        known_hosts,
        policy: options.host_key_policy.clone(),
        host_key_error: host_key_error.clone(),
    };

    let target = (address.host.as_str(), address.port);
    let connect_res = tokio::time::timeout(
        options.connect_timeout,
        client::connect(ssh_config, target, handler),
    )
    .await
    .map_err(|_| RemoteError::Transport("SSH connection timed out".into()))?;

    let mut handle = match connect_res {
        Ok(h) => h,
        Err(err) => {
            if let Some(hk_err) = lock_unpoisoned(&host_key_error).take() {
                return Err(hk_err);
            }
            return Err(RemoteError::Transport(err.to_string()));
        }
    };

    authenticate(&mut handle, &user, &address.host, &options.credentials).await?;

    let resolved_shell = match options.shell {
        RemoteShell::Auto => probe_remote_shell(&mut handle).await,
        explicit => explicit,
    };

    let exec_cmd = render_bridge_command(
        resolved_shell,
        options.remote_binary.as_deref(),
        options.remote_workdir.as_deref(),
        options.allow_autostart,
    )?;

    let channel = handle.channel_open_session().await.map_err(|err| {
        RemoteError::Transport(format!("failed opening SSH session channel: {err}"))
    })?;
    channel
        .exec(true, exec_cmd)
        .await
        .map_err(|err| RemoteError::Transport(format!("failed executing remote bridge: {err}")))?;

    let stream = channel.into_stream();
    // Token is substituted by `duthubd bridge` on the remote host from its local daemon.json.
    let client = tokio::time::timeout(
        options.connect_timeout,
        IpcClient::connect_stream(
            stream,
            options.client_name,
            "__BRIDGE_AUTH__",
            options.locale,
        ),
    )
    .await
    .map_err(|_| RemoteError::Transport("IPC handshake over SSH bridge timed out".into()))??;

    Ok(RemoteSession {
        address,
        resolved_shell,
        handle,
        client,
    })
}

async fn authenticate(
    handle: &mut client::Handle<SshClientHandler>,
    user: &str,
    host: &str,
    credentials: &SshCredentials,
) -> Result<(), RemoteError> {
    match credentials {
        SshCredentials::Password { password } => {
            let res = handle
                .authenticate_password(user, password.expose())
                .await
                .map_err(|_| RemoteError::AuthRejected {
                    user: user.to_owned(),
                    host: host.to_owned(),
                })?;
            if res.success() {
                return Ok(());
            }
            // Some Linux sshd setups use keyboard-interactive (PAM) for password prompts.
            if try_keyboard_interactive_password(handle, user, password.expose()).await {
                return Ok(());
            }
            Err(RemoteError::AuthRejected {
                user: user.to_owned(),
                host: host.to_owned(),
            })
        }
        SshCredentials::KeyFile { path, passphrase } => {
            let pass = passphrase.as_ref().map(crate::secret::SecretString::expose);
            let key = load_secret_key(path, pass).map_err(|err| {
                RemoteError::Key(format!("failed loading key {}: {err}", path.display()))
            })?;
            authenticate_with_key(handle, user, host, key).await
        }
        SshCredentials::KeyPem { pem, passphrase } => {
            let pass = passphrase.as_ref().map(crate::secret::SecretString::expose);
            let key = decode_secret_key(pem.expose(), pass)
                .map_err(|err| RemoteError::Key(format!("failed decoding private key: {err}")))?;
            authenticate_with_key(handle, user, host, key).await
        }
        SshCredentials::DefaultKeys => {
            let candidates = default_key_paths();
            for candidate in candidates {
                if !candidate.is_file() {
                    continue;
                }
                if let Ok(key) = load_secret_key(&candidate, None)
                    && authenticate_with_key(handle, user, host, key).await.is_ok()
                {
                    return Ok(());
                }
            }
            Err(RemoteError::AuthRejected {
                user: user.to_owned(),
                host: host.to_owned(),
            })
        }
    }
}

async fn authenticate_with_key(
    handle: &mut client::Handle<SshClientHandler>,
    user: &str,
    host: &str,
    key: russh::keys::PrivateKey,
) -> Result<(), RemoteError> {
    let hash_alg = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten()
        .or(Some(HashAlg::Sha256));
    let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
    let res = handle
        .authenticate_publickey(user, key_with_alg)
        .await
        .map_err(|err| RemoteError::Transport(format!("publickey auth failed: {err}")))?;
    if res.success() {
        Ok(())
    } else {
        Err(RemoteError::AuthRejected {
            user: user.to_owned(),
            host: host.to_owned(),
        })
    }
}

async fn try_keyboard_interactive_password(
    handle: &mut client::Handle<SshClientHandler>,
    user: &str,
    password: &str,
) -> bool {
    let Ok(mut resp) = handle
        .authenticate_keyboard_interactive_start(user, None)
        .await
    else {
        return false;
    };
    for _ in 0..4 {
        match resp {
            client::KeyboardInteractiveAuthResponse::Success => return true,
            client::KeyboardInteractiveAuthResponse::Failure { .. } => return false,
            client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                if prompts.len() != 1 || prompts[0].echo {
                    return false;
                }
                let answers = vec![password.to_owned()];
                match handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                {
                    Ok(next) => resp = next,
                    Err(_) => return false,
                }
            }
        }
    }
    false
}

async fn probe_remote_shell(handle: &mut client::Handle<SshClientHandler>) -> RemoteShell {
    let Ok(mut channel) = handle.channel_open_session().await else {
        return RemoteShell::Posix;
    };
    if channel.exec(true, SHELL_PROBE_COMMAND).await.is_err() {
        return RemoteShell::Posix;
    }
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if out.len() < 1024 {
                        out.extend_from_slice(&data);
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    })
    .await;
    let text = String::from_utf8_lossy(&out);
    detect_shell_from_probe(&text)
}

fn default_key_paths() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let Some(home) = home else {
        return Vec::new();
    };
    let ssh_dir = Path::new(&home).join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .map(|name| ssh_dir.join(name))
        .collect()
}
