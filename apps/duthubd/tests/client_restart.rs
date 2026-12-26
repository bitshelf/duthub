//! Proves that disconnecting and reconnecting a thin client over IPC keeps
//! the daemon epoch, open serial session, and serial log stream running
//! uninterrupted.

use std::sync::Arc;
use std::time::Duration;

use duthub_core::keys::MemorySecretStore;
use duthub_daemon::{ServerContext, serve_connection};
use duthub_headless::{DaemonCore, DaemonOptions};
use duthub_ipc::IpcClient;
use duthub_proto::Method;
use serde_json::json;
use tokio::sync::watch;

#[tokio::test]
async fn client_disconnect_and_reconnect_preserves_serial_session_and_log_growth() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".duthub");
    let work_dir = config_dir.join("data");
    let artifact_root = tmp.path().to_path_buf();

    let core = DaemonCore::start_with_handle(
        DaemonOptions {
            config_dir,
            work_dir,
            artifact_root,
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

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let ctx = Arc::new(ServerContext::new(
        core.clone(),
        "test-token".into(),
        shutdown_tx,
    ));

    // Client A connects, opens a demo serial session, observes lines, then drops.
    let (a_client_io, a_server_io) = tokio::io::duplex(64 * 1024);
    let a_srv = tokio::spawn(serve_connection(ctx.clone(), a_server_io));
    let client_a = IpcClient::connect_stream(a_client_io, "client-a", "test-token", "en-US")
        .await
        .expect("connect A");
    let epoch_a = client_a.epoch();

    client_a
        .call(
            Method::SessionOpen,
            json!({ "dutId": "board-demo", "name": "Demo Board", "port": "DEMO", "demo": true }),
        )
        .await
        .expect("open demo session");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let screen_a = client_a
        .call(Method::SessionScreen, json!({ "dutId": "board-demo" }))
        .await
        .expect("screen A");
    let seq_a = screen_a["seq"].as_u64().expect("seq A");
    assert!(seq_a > 0, "expected demo serial output before disconnect");

    // Simulate client A crashing / closing.
    drop(client_a);
    let _ = tokio::time::timeout(Duration::from_secs(2), a_srv).await;

    // Wait while zero clients are connected: daemon must keep receiving & logging serial output.
    tokio::time::sleep(Duration::from_millis(180)).await;

    // Client B connects and inspects the live session.
    let (b_client_io, b_server_io) = tokio::io::duplex(64 * 1024);
    let b_srv = tokio::spawn(serve_connection(ctx.clone(), b_server_io));
    let client_b = IpcClient::connect_stream(b_client_io, "client-b", "test-token", "en-US")
        .await
        .expect("connect B");

    assert_eq!(
        client_b.epoch(),
        epoch_a,
        "daemon epoch must not change across client restart"
    );

    let sessions = client_b
        .call(Method::SessionList, json!({}))
        .await
        .expect("session list B");
    let list = sessions["sessions"].as_array().expect("sessions array");
    assert!(
        list.iter().any(|s| s["dutId"] == "board-demo"),
        "board-demo session must remain open after client A exited: {list:?}"
    );

    let screen_b = client_b
        .call(Method::SessionScreen, json!({ "dutId": "board-demo" }))
        .await
        .expect("screen B");
    let seq_b = screen_b["seq"].as_u64().expect("seq B");
    assert!(
        seq_b > seq_a,
        "serial seq must keep growing while no client is attached (before={seq_a}, after={seq_b})"
    );

    drop(client_b);
    let _ = tokio::time::timeout(Duration::from_secs(2), b_srv).await;
    let core_shutdown = core.clone();
    let _ = tokio::task::spawn_blocking(move || core_shutdown.shutdown()).await;
}
