//! In-process `russh::server` tests covering SSH key auth, password auth
//! (including secret-redaction guarantees), TOFU `known_hosts` mismatch blocking,
//! and shell command rendering / auto-detection (`Posix`, `Cmd`, `PowerShell`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use duthub_core::keys::MemorySecretStore;
use duthub_daemon::{ServerContext, serve_connection};
use duthub_headless::{DaemonCore, DaemonOptions};
use duthub_proto::Method;
use duthub_remote::{
    HostKeyPolicy, RemoteConnectOptions, RemoteError, RemoteShell, SHELL_PROBE_COMMAND,
    SecretString, SshAddress, SshCredentials, connect_remote, detect_shell_from_probe,
    render_bridge_command,
};
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

struct TestSshState {
    expected_user: String,
    expected_password: String,
    expected_pubkey: PublicKey,
    probe_reply: String,
    seen_commands: Mutex<Vec<String>>,
    daemon_ctx: Arc<ServerContext>,
}

struct TestServer {
    state: Arc<TestSshState>,
}

impl russh::server::Server for TestServer {
    type Handler = TestConnHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        TestConnHandler {
            state: self.state.clone(),
            channels: HashMap::new(),
        }
    }
}

struct TestConnHandler {
    state: Arc<TestSshState>,
    channels: HashMap<ChannelId, tokio::io::DuplexStream>,
}

impl russh::server::Handler for TestConnHandler {
    type Error = russh::Error;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "russh::server::Handler trait method is async"
    )]
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == self.state.expected_user && password == self.state.expected_password {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "russh::server::Handler trait method is async"
    )]
    async fn auth_publickey(
        &mut self,
        user: &str,
        public_key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.state.expected_user && public_key.public_key == &self.state.expected_pubkey
        {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "russh::server::Handler trait method is async"
    )]
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.state.seen_commands.lock().unwrap().push(cmd.clone());
        session.channel_success(channel)?;

        if cmd == SHELL_PROBE_COMMAND {
            session.data(channel, self.state.probe_reply.as_bytes().to_vec())?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
            return Ok(());
        }

        // Emulate `duthubd bridge` piping channel stdin/stdout into `serve_connection`.
        let (bridge_io, daemon_io) = tokio::io::duplex(64 * 1024);
        let (mut to_client_read, mut from_client_write) = tokio::io::split(bridge_io);
        let (client_in_write, mut client_in_read) = tokio::io::duplex(64 * 1024);
        self.channels.insert(channel, client_in_write);

        let ctx = self.state.daemon_ctx.clone();
        tokio::spawn(serve_connection(ctx, daemon_io));

        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = client_in_read.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if from_client_write.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                let _ = from_client_write.flush().await;
            }
        });

        let handle = session.handle();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = to_client_read.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if handle.data(channel, buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });

        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(writer) = self.channels.get_mut(&channel) {
            let _ = writer.write_all(data).await;
            let _ = writer.flush().await;
        }
        Ok(())
    }
}

async fn spawn_test_ssh_server(
    host_key: PrivateKey,
    state: Arc<TestSshState>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let config = Arc::new(russh::server::Config {
        keys: vec![host_key],
        ..russh::server::Config::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ssh");
    let port = listener.local_addr().expect("addr").port();
    let task = tokio::spawn(async move {
        let mut server = TestServer { state };
        let _ = server.run_on_socket(config, &listener).await;
    });
    (port, task)
}

#[test]
fn ssh_address_and_shell_rendering_cover_posix_cmd_and_powershell() {
    let addr = SshAddress::parse("ssh://ubuntu@192.168.1.127:2222").expect("parse");
    assert_eq!(addr.user.as_deref(), Some("ubuntu"));
    assert_eq!(addr.host, "192.168.1.127");
    assert_eq!(addr.port, 2222);
    assert_eq!(addr.known_hosts_id(), "[192.168.1.127]:2222");

    assert_eq!(
        detect_shell_from_probe("C:\\Windows\\system32\\cmd.exe $PSVersionTable.PSVersion\r\n"),
        RemoteShell::Cmd
    );
    assert_eq!(
        detect_shell_from_probe("%COMSPEC% 7.4.6\r\n"),
        RemoteShell::PowerShell
    );
    assert_eq!(
        detect_shell_from_probe("%COMSPEC% .PSVersion\n"),
        RemoteShell::Posix
    );

    let cmd_line = render_bridge_command(
        RemoteShell::Cmd,
        Some(r"C:\Program Files\Duthub\duthubd.exe"),
        Some(r"C:\My Lab\Work Dir"),
        true,
    )
    .expect("valid cmd bridge command");
    assert!(cmd_line.contains(r#""C:\Program Files\Duthub\duthubd.exe""#));
    assert!(cmd_line.contains(r#""C:\My Lab\Work Dir""#));

    // Reject cmd.exe metacharacters, env expansion, newlines, and trailing backslashes.
    assert!(
        render_bridge_command(RemoteShell::Cmd, Some("duthubd.exe & calc.exe"), None, true)
            .is_err()
    );
    assert!(render_bridge_command(RemoteShell::Cmd, None, Some(r"C:\Work\%TEMP%"), true).is_err());
    assert!(render_bridge_command(RemoteShell::Cmd, None, Some(r"C:\Work\"), true).is_err());
    assert!(
        render_bridge_command(RemoteShell::Posix, Some("duthubd\necho pwn"), None, true).is_err()
    );

    let ps_line = render_bridge_command(
        RemoteShell::PowerShell,
        Some(r"C:\Program Files\Duthub\duthubd.exe"),
        None,
        false,
    )
    .expect("valid powershell bridge command");
    assert!(ps_line.starts_with(r"& 'C:\Program Files\Duthub\duthubd.exe'"));
    assert!(ps_line.contains("'--no-autostart'"));
}

#[tokio::test]
async fn ssh_key_password_tofu_and_auto_shell_detection_work_end_to_end() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let daemon_dir = tmp.path().join("daemon");
    let client_cfg = tmp.path().join("client-cfg");
    std::fs::create_dir_all(&client_cfg).expect("mkdir");

    let core = DaemonCore::start_with_handle(
        DaemonOptions {
            config_dir: daemon_dir.join(".duthub"),
            work_dir: daemon_dir.join(".duthub").join("data"),
            artifact_root: daemon_dir.clone(),
            secrets: Arc::new(MemorySecretStore::default()),
            hid_backend: None,
            control_backend: None,
            network_provider: None,
            start_protocol_servers: false,
            start_device_watchers: false,
            demo_delay_ms: 15,
        },
        tokio::runtime::Handle::current(),
    )
    .expect("start core");

    let (shutdown_tx, _) = watch::channel(false);
    let daemon_ctx = Arc::new(ServerContext::new(
        core.clone(),
        "__BRIDGE_AUTH__".into(),
        shutdown_tx,
    ));

    let mut rng = rand::rng();
    let host_key_1 = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("host key 1");
    let client_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("client key");
    let client_pem = client_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .expect("openssh pem")
        .to_string();

    let secret_pw = "SuperSecretLabPass!99";
    let state = Arc::new(TestSshState {
        expected_user: "tester".into(),
        expected_password: secret_pw.into(),
        expected_pubkey: client_key.public_key().clone(),
        probe_reply: "C:\\Windows\\system32\\cmd.exe $PSVersionTable.PSVersion\r\n".into(),
        seen_commands: Mutex::new(Vec::new()),
        daemon_ctx,
    });

    let (port, srv1) = spawn_test_ssh_server(host_key_1, state.clone()).await;

    // 1) Password auth + Auto shell detection -> detects Cmd, records TOFU key, runs RPC.
    let mut pw_opts = RemoteConnectOptions::new(
        format!("ssh://tester@127.0.0.1:{port}"),
        SshCredentials::Password {
            password: SecretString::new(secret_pw),
        },
        client_cfg.clone(),
    );
    pw_opts.host_key_policy = HostKeyPolicy::TrustOnFirstUse;
    let session = connect_remote(pw_opts)
        .await
        .expect("password auth connects");
    assert_eq!(session.resolved_shell(), RemoteShell::Cmd);
    assert_eq!(session.client().epoch(), core.epoch());
    let status = session
        .client()
        .call(Method::DaemonStatus, json!({}))
        .await
        .expect("daemon.status over ssh");
    assert_eq!(status["host"]["epoch"], core.epoch());
    session.disconnect().await;

    // 2) Wrong password fails closed and NEVER leaks the password in Error/Debug.
    let wrong_pw = "WrongSecretDoNotLeak123!";
    let bad_opts = RemoteConnectOptions::new(
        format!("ssh://tester@127.0.0.1:{port}"),
        SshCredentials::Password {
            password: SecretString::new(wrong_pw),
        },
        client_cfg.clone(),
    );
    assert!(!format!("{bad_opts:?}").contains(wrong_pw));
    let err = connect_remote(bad_opts)
        .await
        .expect_err("wrong password must fail");
    assert!(matches!(err, RemoteError::AuthRejected { .. }));
    assert!(!err.to_string().contains(wrong_pw));
    assert!(!format!("{err:?}").contains(wrong_pw));

    // 3) Key auth succeeds against the TOFU-recorded host key under Strict policy.
    let mut key_opts = RemoteConnectOptions::new(
        format!("ssh://tester@127.0.0.1:{port}"),
        SshCredentials::KeyPem {
            pem: SecretString::new(client_pem.clone()),
            passphrase: None,
        },
        client_cfg.clone(),
    );
    key_opts.host_key_policy = HostKeyPolicy::Strict;
    key_opts.shell = RemoteShell::Posix;
    let key_sess = connect_remote(key_opts)
        .await
        .expect("key auth matches recorded known_hosts");
    assert_eq!(key_sess.client().ping().await.expect("ping"), core.epoch());
    key_sess.disconnect().await;

    // 4) Host key rotation on the same host:port MUST fail closed with HostKeyMismatch.
    srv1.abort();
    let host_key_2 = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("host key 2");
    // Rebind on the exact same port to simulate a MITM / host-key mismatch.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    if let Ok(listener2) = TcpListener::bind(("127.0.0.1", port)).await {
        let cfg2 = Arc::new(russh::server::Config {
            keys: vec![host_key_2],
            ..russh::server::Config::default()
        });
        let srv2 = tokio::spawn(async move {
            let mut server = TestServer { state };
            let _ = server.run_on_socket(cfg2, &listener2).await;
        });
        let mismatch_opts = RemoteConnectOptions::new(
            format!("ssh://tester@127.0.0.1:{port}"),
            SshCredentials::KeyPem {
                pem: SecretString::new(client_pem),
                passphrase: None,
            },
            client_cfg,
        );
        let mismatch_err = connect_remote(mismatch_opts)
            .await
            .expect_err("rotated host key must fail closed");
        assert!(
            matches!(mismatch_err, RemoteError::HostKeyMismatch { .. }),
            "expected HostKeyMismatch, got {mismatch_err:?}"
        );
        srv2.abort();
    }

    let core_shutdown = core.clone();
    let _ = tokio::task::spawn_blocking(move || core_shutdown.shutdown()).await;
}
