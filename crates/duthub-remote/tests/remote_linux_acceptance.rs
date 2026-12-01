//! Real-host Windows-to-Linux SSH acceptance test against a live Linux `duthubd`
//! server. Ignored by default so offline CI stays deterministic.
//!
//! Run explicitly:
//! ```powershell
//! $env:DUTHUB_TEST_SSH_HOST = "ubuntu@192.168.1.127"
//! $env:DUTHUB_TEST_SSH_PASSWORD = "<password>"   # or DUTHUB_TEST_SSH_KEY="<path>"
//! cargo test -p duthub-remote --test remote_linux_acceptance -- --ignored --nocapture
//! ```

use std::path::PathBuf;
use std::time::Duration;

use duthub_proto::Method;
use duthub_remote::{
    HostKeyPolicy, RemoteConnectOptions, RemoteShell, SecretString, SshCredentials, connect_remote,
};
use serde_json::json;

fn credentials_from_env() -> SshCredentials {
    if let Ok(key_path) = std::env::var("DUTHUB_TEST_SSH_KEY")
        && !key_path.trim().is_empty()
    {
        return SshCredentials::KeyFile {
            path: PathBuf::from(key_path),
            passphrase: std::env::var("DUTHUB_TEST_SSH_PASSPHRASE")
                .ok()
                .filter(|s| !s.is_empty())
                .map(SecretString::new),
        };
    }
    if let Ok(pw) = std::env::var("DUTHUB_TEST_SSH_PASSWORD")
        && !pw.is_empty()
    {
        return SshCredentials::Password {
            password: SecretString::new(pw),
        };
    }
    SshCredentials::DefaultKeys
}

#[tokio::test]
#[ignore = "requires a real SSH server; set DUTHUB_TEST_SSH_HOST (and DUTHUB_TEST_SSH_PASSWORD or DUTHUB_TEST_SSH_KEY)"]
async fn windows_client_connects_to_real_linux_duthubd_over_ssh() {
    let raw_host = std::env::var("DUTHUB_TEST_SSH_HOST")
        .expect("set DUTHUB_TEST_SSH_HOST (e.g. ubuntu@192.168.1.127)");
    let address = if raw_host.starts_with("ssh://") {
        raw_host
    } else {
        format!("ssh://{raw_host}")
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let config_dir = tmp.path().join(".duthub");
    std::fs::create_dir_all(&config_dir).expect("mkdir");

    let build_opts = || {
        let mut opts =
            RemoteConnectOptions::new(address.clone(), credentials_from_env(), config_dir.clone());
        opts.shell = RemoteShell::Auto;
        opts.host_key_policy = HostKeyPolicy::TrustOnFirstUse;
        opts.remote_binary = std::env::var("DUTHUB_TEST_REMOTE_BINARY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        opts.remote_workdir = std::env::var("DUTHUB_TEST_REMOTE_WORKDIR")
            .ok()
            .filter(|s| !s.trim().is_empty());
        opts.connect_timeout = Duration::from_secs(20);
        opts
    };

    // 1. Connect via pure-Rust russh -> Auto shell probe -> duthubd bridge -> IPC hello.
    let s1 = connect_remote(build_opts())
        .await
        .expect("connect to real Linux duthubd over SSH");
    assert_eq!(s1.resolved_shell(), RemoteShell::Posix);

    let status = s1
        .client()
        .call(Method::DaemonStatus, json!({}))
        .await
        .expect("daemon.status");
    let remote_os = status["host"]["os"].as_str().unwrap_or("");
    let remote_arch = status["host"]["arch"].as_str().unwrap_or("");
    let remote_lan_ip = status["host"]["lanIp"].as_str().unwrap_or("<none>");
    let epoch_1 = s1.client().epoch();
    println!(
        "[acceptance] connected: os={remote_os} arch={remote_arch} lanIp={remote_lan_ip} epoch={epoch_1}"
    );
    assert_eq!(remote_os, "linux");

    // 2. Enumerate real Linux serial ports via ports.list.
    let ports_val = s1
        .client()
        .call(Method::PortsList, json!({}))
        .await
        .expect("ports.list");
    let ports = ports_val["ports"].as_array().expect("ports array");
    println!(
        "[acceptance] remote serial ports discovered ({}): {:?}",
        ports.len(),
        ports
            .iter()
            .filter_map(|p| p["portName"].as_str())
            .collect::<Vec<_>>()
    );

    // 3. Open a demo session, disconnect SSH, reconnect SSH, verify epoch & session continuity.
    let dut_id = "ssh-accept-demo";
    s1.client()
        .call(
            Method::SessionOpen,
            json!({ "dutId": dut_id, "name": "SSH Accept Demo", "port": "DEMO", "demo": true }),
        )
        .await
        .expect("session.open");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let seq_1 = s1
        .client()
        .call(Method::SessionScreen, json!({ "dutId": dut_id }))
        .await
        .expect("session.screen 1")["seq"]
        .as_u64()
        .expect("seq 1");
    assert!(seq_1 > 0, "expected demo output on remote Linux duthubd");

    s1.disconnect().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let s2 = connect_remote(build_opts())
        .await
        .expect("reconnect to real Linux duthubd");
    assert_eq!(
        s2.client().epoch(),
        epoch_1,
        "remote Linux duthubd epoch must remain unchanged across client reconnect"
    );
    let seq_2 = s2
        .client()
        .call(Method::SessionScreen, json!({ "dutId": dut_id }))
        .await
        .expect("session.screen 2")["seq"]
        .as_u64()
        .expect("seq 2");
    println!("[acceptance] continuity verified: seq {seq_1} -> {seq_2}, epoch={epoch_1}");
    assert!(
        seq_2 > seq_1,
        "remote demo session must keep running across client disconnect ({seq_1} -> {seq_2})"
    );

    // Clean up demo session on remote host.
    let _ = s2
        .client()
        .call(Method::SessionClose, json!({ "dutId": dut_id }))
        .await;
    s2.disconnect().await;
}
