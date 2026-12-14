//! Detached `duthubd` launch and local ensure-running helper.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use duthub_proto::{ErrorCode, IpcError};

use crate::discovery::read_daemon_record;
use crate::frame::IpcClient;
use crate::transport::connect_local;

/// Default maximum time to wait for a newly spawned `duthubd` to bind and answer `hello`.
pub const DEFAULT_SPAWN_TIMEOUT: Duration = Duration::from_secs(15);

/// Spawn `duthubd` detached from the caller's console/process group so killing or
/// closing the client never interrupts serial recording or hosted Agent sessions.
pub fn spawn_detached_daemon(
    daemon_exe: &Path,
    workdir: Option<&Path>,
    idle_secs: u64,
) -> io::Result<u32> {
    spawn_detached_daemon_with_config(daemon_exe, None, workdir, idle_secs)
}

/// Spawn `duthubd` detached, optionally overriding `--config-dir` (used by isolated
/// self-tests and bridged non-default config roots).
pub fn spawn_detached_daemon_with_config(
    daemon_exe: &Path,
    config_dir: Option<&Path>,
    workdir: Option<&Path>,
    idle_secs: u64,
) -> io::Result<u32> {
    spawn_detached_daemon_with_parent(daemon_exe, config_dir, workdir, idle_secs, None)
}

/// Spawn `duthubd` detached, optionally binding its lifetime to `parent_pid`
/// via `--parent-pid` so an abnormal UI exit triggers graceful daemon shutdown.
pub fn spawn_detached_daemon_with_parent(
    daemon_exe: &Path,
    config_dir: Option<&Path>,
    workdir: Option<&Path>,
    idle_secs: u64,
    parent_pid: Option<u32>,
) -> io::Result<u32> {
    let mut cmd = Command::new(daemon_exe);
    cmd.arg("--daemon");
    if let Some(cfg) = config_dir {
        cmd.arg("--config-dir").arg(cfg);
    }
    if let Some(dir) = workdir {
        cmd.arg("--workdir").arg(dir);
    }
    cmd.arg("--idle-secs").arg(idle_secs.to_string());
    if let Some(pid) = parent_pid {
        cmd.arg("--parent-pid").arg(pid.to_string());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .inherit_handles(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd.spawn()?;
    Ok(child.id())
}

/// Locate the sibling `duthubd` executable next to the current binary, falling
/// back to a unified `duthub` binary if present.
#[must_use]
pub fn sibling_daemon_executable() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let dir = current.parent()?;
    let candidates: &[&str] = if cfg!(windows) {
        &["duthubd.exe", "duthub.exe"]
    } else {
        &["duthubd", "duthub"]
    };
    for name in candidates {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Connect to an already-running local `duthubd` for `config_dir` without spawning one.
pub async fn try_connect_existing(
    config_dir: &Path,
    client_name: &str,
    locale: &str,
) -> Result<Option<IpcClient>, IpcError> {
    let Some(record) =
        read_daemon_record(config_dir).map_err(|msg| IpcError::new(ErrorCode::Io, msg))?
    else {
        return Ok(None);
    };
    let Ok(stream) = connect_local(&record.endpoint).await else {
        return Ok(None);
    };
    let client = IpcClient::connect_stream(stream, client_name, &record.token, locale).await?;
    let pong_epoch = client.ping().await?;
    if pong_epoch != record.epoch {
        return Ok(None);
    }
    Ok(Some(client))
}

/// Ensure a local `duthubd` is running for `config_dir`, spawning `daemon_exe`
/// detached when absent or stale, and return an authenticated [`IpcClient`].
pub async fn ensure_local_daemon(
    config_dir: &Path,
    daemon_exe: &Path,
    explicit_workdir: Option<&Path>,
    idle_secs: u64,
    client_name: &str,
    locale: &str,
    timeout: Duration,
) -> Result<IpcClient, IpcError> {
    ensure_local_daemon_with_parent(
        config_dir,
        daemon_exe,
        explicit_workdir,
        idle_secs,
        None,
        client_name,
        locale,
        timeout,
    )
    .await
}

/// Ensure a local `duthubd` is running for `config_dir`, optionally binding a
/// newly spawned companion daemon to `parent_pid`.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors ensure_local_daemon with an explicit parent_pid lifetime binding"
)]
pub async fn ensure_local_daemon_with_parent(
    config_dir: &Path,
    daemon_exe: &Path,
    explicit_workdir: Option<&Path>,
    idle_secs: u64,
    parent_pid: Option<u32>,
    client_name: &str,
    locale: &str,
    timeout: Duration,
) -> Result<IpcClient, IpcError> {
    if let Some(client) = try_connect_existing(config_dir, client_name, locale).await? {
        return Ok(client);
    }
    if !daemon_exe.is_file() {
        return Err(IpcError::new(
            ErrorCode::NotFound,
            format!("duthubd executable not found at {}", daemon_exe.display()),
        ));
    }
    let default_cfg = daemon_exe.parent().map(|p| p.join(".duthub"));
    let cfg_override = (default_cfg.as_deref() != Some(config_dir)).then_some(config_dir);
    spawn_detached_daemon_with_parent(
        daemon_exe,
        cfg_override,
        explicit_workdir,
        idle_secs,
        parent_pid,
    )
    .map_err(|err| {
        IpcError::new(
            ErrorCode::Io,
            format!("failed to spawn {}: {err}", daemon_exe.display()),
        )
    })?;

    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(client)) = try_connect_existing(config_dir, client_name, locale).await {
            return Ok(client);
        }
        if Instant::now() >= deadline {
            let log_path = config_dir.join("data").join("logs").join("duthubd.log");
            return Err(IpcError::new(
                ErrorCode::Io,
                format!(
                    "timed out waiting for duthubd to start (check log: {})",
                    log_path.display()
                ),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
