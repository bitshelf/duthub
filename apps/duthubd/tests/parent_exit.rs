//! Verifies that a companion `duthubd` spawned with `--parent-pid` stays alive
//! while its parent process is running (even with `--idle-secs 0` and no IPC
//! clients), then gracefully shuts down and removes `daemon.json` as soon as
//! the parent process exits.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use duthub_ipc::{IpcClient, connect_local, read_daemon_record, spawn_detached_daemon_with_parent};
use duthub_proto::Method;

fn spawn_dummy_parent() -> std::process::Child {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("cmd")
            .args(["/C", "more"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy parent on windows")
    }
    #[cfg(not(windows))]
    {
        Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy parent on unix")
    }
}

async fn wait_and_connect(config_dir: &Path, client_name: &str) -> (String, IpcClient) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(record)) = read_daemon_record(config_dir)
            && let Ok(stream) = connect_local(&record.endpoint).await
            && let Ok(client) =
                IpcClient::connect_stream(stream, client_name, &record.token, "en-US").await
        {
            return (record.endpoint, client);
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
async fn companion_duthubd_exits_cleanly_when_parent_process_terminates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".duthub");
    let daemon_exe = Path::new(env!("CARGO_BIN_EXE_duthubd"));

    let mut parent = spawn_dummy_parent();
    let spawned_pid = spawn_detached_daemon_with_parent(
        daemon_exe,
        Some(&config_dir),
        Some(tmp.path()),
        0,
        Some(parent.id()),
    )
    .expect("spawn duthubd with --parent-pid");

    let (endpoint, client) = wait_and_connect(&config_dir, "parent-watch-probe").await;
    drop(client);

    // While the parent stays alive, the companion daemon must remain reachable even with idle_secs = 0.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        read_daemon_record(&config_dir).ok().flatten().is_some(),
        "daemon must stay alive while parent is still running"
    );

    // Force-kill the parent process (simulating UI crash or Task Manager termination).
    let _ = parent.kill();
    let _ = parent.wait();

    let deadline = Instant::now() + Duration::from_secs(5);
    while (read_daemon_record(&config_dir).ok().flatten().is_some()
        || duthub_platform::process::is_alive(spawned_pid))
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let still_alive = duthub_platform::process::is_alive(spawned_pid);
    if still_alive {
        let _ = duthub_platform::process::terminate(spawned_pid);
    }
    assert!(
        !still_alive,
        "companion daemon PID {spawned_pid} must exit promptly after parent exits"
    );
    assert_eq!(
        read_daemon_record(&config_dir).expect("read daemon.json"),
        None,
        "companion daemon must gracefully shut down and remove daemon.json after parent exits"
    );
    assert!(
        connect_local(&endpoint).await.is_err(),
        "daemon IPC endpoint must be closed after parent exits"
    );
}

#[tokio::test]
async fn companion_duthubd_exits_process_cleanly_on_daemon_shutdown_rpc() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".duthub");
    let daemon_exe = Path::new(env!("CARGO_BIN_EXE_duthubd"));

    let mut parent = spawn_dummy_parent();
    let spawned_pid = spawn_detached_daemon_with_parent(
        daemon_exe,
        Some(&config_dir),
        Some(tmp.path()),
        0,
        Some(parent.id()),
    )
    .expect("spawn duthubd with --parent-pid");

    let (endpoint, client) = wait_and_connect(&config_dir, "shutdown-rpc-probe").await;
    let _ = client
        .call(Method::DaemonShutdown, serde_json::json!({}))
        .await
        .expect("daemon.shutdown rpc");
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(5);
    while duthub_platform::process::is_alive(spawned_pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let still_alive = duthub_platform::process::is_alive(spawned_pid);
    if still_alive {
        let _ = duthub_platform::process::terminate(spawned_pid);
    }
    let _ = parent.kill();
    let _ = parent.wait();

    assert!(
        !still_alive,
        "companion daemon PID {spawned_pid} must exit promptly after daemon.shutdown"
    );
    assert_eq!(
        read_daemon_record(&config_dir).expect("read daemon.json"),
        None,
        "daemon.json must be removed on daemon.shutdown"
    );
    assert!(
        connect_local(&endpoint).await.is_err(),
        "daemon IPC endpoint must be closed after daemon.shutdown"
    );
}
