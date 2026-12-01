//! Spawns the real `duthubd` binary over real OS IPC (Windows Named Pipe /
//! Unix domain socket), connects client A, opens a demo serial session, drops
//! client A, connects client B, and verifies PID/epoch/session continuity plus
//! clean `daemon.shutdown`.

use std::path::Path;
use std::time::{Duration, Instant};

use duthub_ipc::{IpcClient, connect_local, read_daemon_record, spawn_detached_daemon_with_config};
use duthub_proto::Method;
use serde_json::json;

async fn wait_and_connect(config_dir: &Path, client_name: &str) -> (u32, IpcClient) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(record)) = read_daemon_record(config_dir)
            && let Ok(stream) = connect_local(&record.endpoint).await
            && let Ok(client) =
                IpcClient::connect_stream(stream, client_name, &record.token, "en-US").await
        {
            return (record.pid, client);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for duthubd at {}",
            config_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

#[tokio::test]
async fn real_duthubd_process_survives_client_restart_and_shuts_down_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".duthub");
    let daemon_exe = Path::new(env!("CARGO_BIN_EXE_duthubd"));

    let _spawned_pid =
        spawn_detached_daemon_with_config(daemon_exe, Some(&config_dir), Some(tmp.path()), 60)
            .expect("spawn duthubd");

    let (pid_a, client_a) = wait_and_connect(&config_dir, "probe-a").await;
    let epoch_a = client_a.epoch();

    client_a
        .call(
            Method::SessionOpen,
            json!({ "dutId": "proc-demo", "name": "Proc Demo", "port": "DEMO", "demo": true }),
        )
        .await
        .expect("open demo session");

    tokio::time::sleep(Duration::from_millis(250)).await;
    let screen_a = client_a
        .call(Method::SessionScreen, json!({ "dutId": "proc-demo" }))
        .await
        .expect("screen A");
    let seq_a = screen_a["seq"].as_u64().expect("seq A");
    assert!(seq_a > 0, "expected demo output before client A exits");

    // Disconnect client A completely.
    drop(client_a);
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Reconnect fresh client B over real OS IPC.
    let (pid_b, client_b) = wait_and_connect(&config_dir, "probe-b").await;
    assert_eq!(pid_b, pid_a, "duthubd PID must remain unchanged");
    assert_eq!(
        client_b.epoch(),
        epoch_a,
        "duthubd epoch must remain unchanged"
    );

    let screen_b = client_b
        .call(Method::SessionScreen, json!({ "dutId": "proc-demo" }))
        .await
        .expect("screen B");
    let seq_b = screen_b["seq"].as_u64().expect("seq B");
    assert!(
        seq_b > seq_a,
        "serial session must advance across client restart (before={seq_a}, after={seq_b})"
    );

    // Cleanly stop the real daemon process and confirm daemon.json is removed.
    client_b
        .call(Method::DaemonShutdown, json!({}))
        .await
        .expect("daemon shutdown");
    drop(client_b);

    let deadline = Instant::now() + Duration::from_secs(5);
    while read_daemon_record(&config_dir).ok().flatten().is_some() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        read_daemon_record(&config_dir).expect("read daemon.json"),
        None,
        "duthubd must remove daemon.json on clean shutdown"
    );
}
