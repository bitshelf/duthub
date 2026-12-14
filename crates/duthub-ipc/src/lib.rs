//! Local IPC transport, NDJSON framing, daemon discovery, and detached spawning
//! for `duthubd` and thin clients.
//!
//! Strictly `#![forbid(unsafe_code)]`, zero `duthub-platform`, zero `duthub-headless`,
//! and zero `gpui`.

#![forbid(unsafe_code)]

pub mod discovery;
pub mod frame;
pub mod spawn;
pub mod transport;

pub use discovery::{
    DaemonRecord, config_slug, daemon_record_path, default_endpoint, read_daemon_record,
    remove_daemon_record, write_daemon_record,
};
pub use frame::{
    CLIENT_EVENT_CAPACITY, ClientHandshake, FrameReader, FrameStream, FrameWriter, IpcClient,
    read_bounded_line,
};
pub use spawn::{
    DEFAULT_SPAWN_TIMEOUT, ensure_local_daemon, ensure_local_daemon_with_parent,
    sibling_daemon_executable, spawn_detached_daemon, spawn_detached_daemon_with_config,
    spawn_detached_daemon_with_parent, try_connect_existing,
};
#[cfg(windows)]
pub use transport::PipeServerFactory;
pub use transport::{LocalListener, LocalStream, connect_local};

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_proto::{ClientFrame, IPC_PROTO_VERSION, Method, ServerEvent, ServerFrame};

    #[tokio::test]
    async fn duplex_ipc_client_handles_concurrent_rpc_and_events() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let mut framed = FrameStream::new(server_io);
            let hello = framed
                .read_client_frame()
                .await
                .expect("read hello")
                .expect("hello frame");
            assert!(matches!(hello, ClientFrame::Hello { .. }));
            framed
                .write_server_frame(&ServerFrame::Hello {
                    v: IPC_PROTO_VERSION,
                    daemon: "duthubd-test/0.2.0".into(),
                    epoch: 12345,
                    proto: IPC_PROTO_VERSION,
                    revision: 3,
                    features: vec![],
                    host: None,
                    pending_alerts: vec![],
                })
                .await
                .expect("write hello");

            // Push one event immediately.
            framed
                .write_server_frame(&ServerFrame::Event {
                    v: IPC_PROTO_VERSION,
                    seq: 1,
                    event: ServerEvent::ConfigChanged {
                        config_kind: "duts".into(),
                        revision: 4,
                    },
                })
                .await
                .expect("write event");

            // Handle one RPC + one ping.
            for _ in 0..2 {
                match framed.read_client_frame().await.expect("read") {
                    Some(ClientFrame::Request { id, method, .. }) => {
                        framed
                            .write_server_frame(&ServerFrame::ok(
                                id,
                                serde_json::json!({ "echoMethod": method }),
                            ))
                            .await
                            .expect("write res");
                    }
                    Some(ClientFrame::Ping { id, .. }) => {
                        framed
                            .write_server_frame(&ServerFrame::Pong {
                                v: IPC_PROTO_VERSION,
                                id,
                                epoch: 12345,
                            })
                            .await
                            .expect("write pong");
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        });

        let client = IpcClient::connect_stream(client_io, "test-client", "tok-1", "en-US")
            .await
            .expect("connect");
        assert_eq!(client.epoch(), 12345);
        let mut events = client.subscribe();

        let res = client
            .call(Method::DaemonStatus, serde_json::json!({}))
            .await
            .expect("rpc call");
        assert_eq!(res["echoMethod"], "daemon.status");
        assert_eq!(client.ping().await.expect("ping"), 12345);

        let evt = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .expect("event timeout")
            .expect("event");
        assert!(matches!(
            evt,
            ServerEvent::ConfigChanged { revision: 4, .. }
        ));
        server_task.await.expect("server join");
    }

    #[tokio::test]
    async fn local_transport_loopback_connect_and_hello() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let endpoint = if cfg!(windows) {
            format!(r"\\.\pipe\duthubd-test-{}", uuid::Uuid::new_v4().simple())
        } else {
            tmp.path().join("test.sock").to_string_lossy().into_owned()
        };
        let mut listener = LocalListener::bind(endpoint.clone()).expect("bind local listener");

        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept");
            let mut framed = FrameStream::new(stream);
            let _ = framed.read_client_frame().await.expect("hello");
            framed
                .write_server_frame(&ServerFrame::Hello {
                    v: IPC_PROTO_VERSION,
                    daemon: "duthubd-loopback".into(),
                    epoch: 777,
                    proto: IPC_PROTO_VERSION,
                    revision: 1,
                    features: vec![],
                    host: None,
                    pending_alerts: vec![],
                })
                .await
                .expect("reply hello");
        });

        let stream = connect_local(&endpoint).await.expect("connect local");
        let client = IpcClient::connect_stream(stream, "loopback-client", "tok", "en-US")
            .await
            .expect("handshake");
        assert_eq!(client.epoch(), 777);
        server.await.expect("server done");
    }

    #[test]
    fn daemon_record_roundtrip_and_slug_stability() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let slug1 = config_slug(tmp.path());
        let slug2 = config_slug(tmp.path());
        assert_eq!(slug1.len(), 16);
        assert_eq!(slug1, slug2);

        let record = DaemonRecord {
            pid: 4242,
            epoch: 999,
            proto: IPC_PROTO_VERSION,
            endpoint: default_endpoint(tmp.path()),
            token: "secret-record-token".into(),
            version: "0.2.0".into(),
        };
        assert!(!format!("{record:?}").contains("secret-record-token"));
        write_daemon_record(tmp.path(), &record).expect("write");
        let loaded = read_daemon_record(tmp.path())
            .expect("read")
            .expect("present");
        assert_eq!(loaded, record);
        remove_daemon_record(tmp.path());
        assert_eq!(read_daemon_record(tmp.path()).expect("read empty"), None);
    }
}
