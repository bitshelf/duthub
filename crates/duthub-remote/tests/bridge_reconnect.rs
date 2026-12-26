//! Proves that forcibly cutting an SSH bridge channel mid-session does NOT
//! interrupt the remote `DaemonCore`'s serial session or log stream, and
//! reconnecting over SSH recovers the same daemon epoch and advancing `seq`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use duthub_core::keys::MemorySecretStore;
use duthub_daemon::{ServerContext, serve_connection};
use duthub_headless::{DaemonCore, DaemonOptions};
use duthub_proto::Method;
use duthub_remote::{
    RemoteConnectOptions, RemoteShell, SecretString, SshCredentials, connect_remote,
};
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

struct ReconnectServer {
    daemon_ctx: Arc<ServerContext>,
    cut_tx: watch::Sender<bool>,
}

impl russh::server::Server for ReconnectServer {
    type Handler = ReconnectHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        ReconnectHandler {
            daemon_ctx: self.daemon_ctx.clone(),
            cut_rx: self.cut_tx.subscribe(),
            channels: HashMap::new(),
        }
    }
}

struct ReconnectHandler {
    daemon_ctx: Arc<ServerContext>,
    cut_rx: watch::Receiver<bool>,
    channels: HashMap<ChannelId, tokio::io::DuplexStream>,
}

impl russh::server::Handler for ReconnectHandler {
    type Error = russh::Error;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "russh::server::Handler trait method is async"
    )]
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "lab" && password == "pw" {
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
        _data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;

        let (bridge_io, daemon_io) = tokio::io::duplex(64 * 1024);
        let (mut to_client_read, mut from_client_write) = tokio::io::split(bridge_io);
        let (client_in_write, mut client_in_read) = tokio::io::duplex(64 * 1024);
        self.channels.insert(channel, client_in_write);

        tokio::spawn(serve_connection(self.daemon_ctx.clone(), daemon_io));

        let mut cut_in = self.cut_rx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                tokio::select! {
                    _ = cut_in.changed() => {
                        if *cut_in.borrow() {
                            break;
                        }
                    }
                    res = client_in_read.read(&mut buf) => {
                        match res {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if from_client_write.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                                let _ = from_client_write.flush().await;
                            }
                        }
                    }
                }
            }
        });

        let handle = session.handle();
        let mut cut_out = self.cut_rx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                tokio::select! {
                    _ = cut_out.changed() => {
                        if *cut_out.borrow() {
                            let _ = handle.close(channel).await;
                            break;
                        }
                    }
                    res = to_client_read.read(&mut buf) => {
                        match res {
                            Ok(0) | Err(_) => {
                                let _ = handle.eof(channel).await;
                                let _ = handle.close(channel).await;
                                break;
                            }
                            Ok(n) => {
                                if handle.data(channel, buf[..n].to_vec()).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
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

#[tokio::test]
async fn ssh_channel_cut_and_reconnect_keeps_remote_serial_session_alive() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let daemon_dir = tmp.path().join("daemon");
    let client_cfg = tmp.path().join("client-cfg");
    std::fs::create_dir_all(&client_cfg).expect("mkdir");

    let core = DaemonCore::start_with_handle(
        DaemonOptions {
            config_dir: daemon_dir.join(".duthub"),
            work_dir: daemon_dir.join(".duthub").join("data"),
            artifact_root: daemon_dir,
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
    let (cut_tx, _) = watch::channel(false);

    let mut rng = rand::rng();
    let host_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("host key");
    let ssh_cfg = Arc::new(russh::server::Config {
        keys: vec![host_key],
        ..russh::server::Config::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let cut_tx_srv = cut_tx.clone();
    let srv_task = tokio::spawn(async move {
        let mut server = ReconnectServer {
            daemon_ctx,
            cut_tx: cut_tx_srv,
        };
        let _ = server.run_on_socket(ssh_cfg, &listener).await;
    });

    let make_opts = || {
        let mut opts = RemoteConnectOptions::new(
            format!("ssh://lab@127.0.0.1:{port}"),
            SshCredentials::Password {
                password: SecretString::new("pw"),
            },
            client_cfg.clone(),
        );
        opts.shell = RemoteShell::Posix;
        opts
    };

    // Connect session 1 and open a demo serial session on the remote daemon.
    let s1 = connect_remote(make_opts()).await.expect("connect 1");
    let epoch_1 = s1.client().epoch();
    s1.client()
        .call(
            Method::SessionOpen,
            json!({ "dutId": "board-ssh", "name": "SSH Board", "port": "DEMO", "demo": true }),
        )
        .await
        .expect("open demo over ssh");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let seq_1 = s1
        .client()
        .call(Method::SessionScreen, json!({ "dutId": "board-ssh" }))
        .await
        .expect("screen 1")["seq"]
        .as_u64()
        .expect("seq 1");
    assert!(seq_1 > 0);

    // Server forcibly severs the SSH exec channel (simulating Wi-Fi drop).
    let _ = cut_tx.send(true);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        s1.client().is_closed(),
        "client must observe closed state after SSH channel cut"
    );
    s1.disconnect().await;

    // Network recovers; reconnect session 2.
    let _ = cut_tx.send(false);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let s2 = connect_remote(make_opts()).await.expect("reconnect 2");
    assert_eq!(s2.client().epoch(), epoch_1);
    // Write on the still-open remote session without re-opening it, proving the
    // daemon kept the session alive across the SSH disconnect.
    s2.client()
        .call(
            Method::SessionWrite,
            json!({ "dutId": "board-ssh", "text": "help" }),
        )
        .await
        .expect("write after reconnect");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let seq_2 = s2
        .client()
        .call(Method::SessionScreen, json!({ "dutId": "board-ssh" }))
        .await
        .expect("screen 2")["seq"]
        .as_u64()
        .expect("seq 2");
    assert!(
        seq_2 > seq_1,
        "remote serial session must advance across SSH disconnect (before={seq_1}, after={seq_2})"
    );

    s2.disconnect().await;
    srv_task.abort();
    let core_shutdown = core.clone();
    let _ = tokio::task::spawn_blocking(move || core_shutdown.shutdown()).await;
}
