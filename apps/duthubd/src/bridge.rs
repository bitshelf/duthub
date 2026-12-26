//! `duthubd bridge`: stdio-to-local-IPC bridge executed over SSH `exec`.
//!
//! Remote thin clients authenticate over SSH (key or password) and run
//! `duthubd bridge` on the server host. Because `bridge` runs under the
//! authenticated SSH account, it reads `<config>/.duthub/data/runtime/daemon.json`,
//! auto-starts a detached `duthubd` if needed (unless disabled), injects the
//! local daemon token into the initial `ClientFrame::Hello`, and splices the
//! remainder of the NDJSON byte stream bidirectionally between stdio and the
//! local pipe/socket.

use std::path::Path;
use std::time::{Duration, Instant};

use duthub_ipc::{
    FrameStream, connect_local, read_bounded_line, read_daemon_record, sibling_daemon_executable,
    spawn_detached_daemon_with_config,
};
use duthub_proto::{ClientFrame, IPC_PROTO_VERSION, IpcError, ServerFrame, encode_client_frame};
use tokio::io::{AsyncWriteExt, BufReader};

/// Exit code when `--no-autostart` / `DUTHUB_AUTOSTART=0` is active and no daemon is running.
pub const EXIT_NOT_RUNNING: i32 = 3;
/// Exit code when `duthubd` failed to start or become reachable within the startup timeout.
pub const EXIT_START_FAILED: i32 = 4;
/// Exit code when the initial bridge handshake failed.
pub const EXIT_HANDSHAKE_FAILED: i32 = 5;
/// Exit code on transport I/O error during bridging.
pub const EXIT_IO_ERROR: i32 = 6;

const BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(15);

/// Run the stdio bridge and return the documented process exit code.
pub async fn run_bridge(
    config_dir: &Path,
    explicit_workdir: Option<&Path>,
    allow_autostart: bool,
) -> i32 {
    let autostart = allow_autostart && std::env::var("DUTHUB_AUTOSTART").as_deref() != Ok("0");

    let (mut local_stream, record) =
        match connect_or_autostart(config_dir, explicit_workdir, autostart).await {
            Ok(pair) => pair,
            Err(code) => return code,
        };

    // Read the first line (ClientFrame::Hello) from stdin with MAX_FRAME_BYTES bound and timeout,
    // substitute the local daemon token, and forward it before entering bidirectional streaming.
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut stdin_reader = BufReader::new(stdin);
    let mut line_buf = Vec::with_capacity(1024);
    let first_line = match tokio::time::timeout(
        Duration::from_secs(10),
        read_bounded_line(&mut stdin_reader, &mut line_buf),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return 0,
        Ok(Err(err)) => {
            let reply = ServerFrame::err(0, err);
            if let Ok(encoded) = duthub_proto::encode_server_frame(&reply) {
                let _ = stdout.write_all(encoded.as_bytes()).await;
                let _ = stdout.flush().await;
            }
            return EXIT_HANDSHAKE_FAILED;
        }
        Err(_) => {
            let reply = ServerFrame::err(0, IpcError::unauthorized("bridge hello timed out"));
            if let Ok(encoded) = duthub_proto::encode_server_frame(&reply) {
                let _ = stdout.write_all(encoded.as_bytes()).await;
                let _ = stdout.flush().await;
            }
            return EXIT_HANDSHAKE_FAILED;
        }
    };

    let mut frame = match duthub_proto::decode_client_frame(&first_line) {
        Ok(frame) => frame,
        Err(err) => {
            let reply = ServerFrame::err(0, err);
            if let Ok(encoded) = duthub_proto::encode_server_frame(&reply) {
                let _ = stdout.write_all(encoded.as_bytes()).await;
                let _ = stdout.flush().await;
            }
            return EXIT_HANDSHAKE_FAILED;
        }
    };

    if let ClientFrame::Hello { ref mut token, .. } = frame {
        // SSH authentication already authorized this bridge process to read daemon.json.
        token.clone_from(&record.token);
    } else {
        let reply = ServerFrame::err(0, IpcError::unauthorized("first IPC frame must be hello"));
        if let Ok(encoded) = duthub_proto::encode_server_frame(&reply) {
            let _ = stdout.write_all(encoded.as_bytes()).await;
            let _ = stdout.flush().await;
        }
        return EXIT_HANDSHAKE_FAILED;
    }

    let Ok(rewritten) = encode_client_frame(&frame) else {
        return EXIT_HANDSHAKE_FAILED;
    };
    if local_stream.write_all(rewritten.as_bytes()).await.is_err()
        || local_stream.flush().await.is_err()
    {
        return EXIT_IO_ERROR;
    }

    // Splice remaining stdin -> daemon and daemon -> stdout concurrently.
    let (mut daemon_read, mut daemon_write) = tokio::io::split(local_stream);

    let to_daemon = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match tokio::io::AsyncReadExt::read(&mut stdin_reader, &mut buf).await {
                Ok(0) => {
                    let _ = daemon_write.shutdown().await;
                    return Ok::<(), std::io::Error>(());
                }
                Ok(n) => {
                    daemon_write.write_all(&buf[..n]).await?;
                    daemon_write.flush().await?;
                }
                Err(err) => return Err(err),
            }
        }
    };

    let to_stdout = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match tokio::io::AsyncReadExt::read(&mut daemon_read, &mut buf).await {
                Ok(0) => {
                    let _ = stdout.flush().await;
                    return Ok::<(), std::io::Error>(());
                }
                Ok(n) => {
                    stdout.write_all(&buf[..n]).await?;
                    stdout.flush().await?;
                }
                Err(err) => return Err(err),
            }
        }
    };

    tokio::select! {
        res = to_daemon => match res {
            Ok(()) => 0,
            Err(_) => EXIT_IO_ERROR,
        },
        res = to_stdout => match res {
            Ok(()) => 0,
            Err(_) => EXIT_IO_ERROR,
        },
    }
}

pub(crate) async fn connect_or_autostart(
    config_dir: &Path,
    explicit_workdir: Option<&Path>,
    autostart: bool,
) -> Result<(duthub_ipc::LocalStream, duthub_ipc::DaemonRecord), i32> {
    if let Ok(Some(record)) = read_daemon_record(config_dir)
        && let Ok(stream) = connect_local(&record.endpoint).await
    {
        return Ok((stream, record));
    }

    if !autostart {
        return Err(EXIT_NOT_RUNNING);
    }

    let exe = std::env::current_exe()
        .ok()
        .or_else(sibling_daemon_executable)
        .ok_or(EXIT_START_FAILED)?;

    // Remote bridged daemons stay running (`--idle-secs 0`) unless explicitly stopped.
    let default_cfg = exe.parent().map(|p| p.join(".duthub"));
    let cfg_override = (default_cfg.as_deref() != Some(config_dir)).then_some(config_dir);
    if spawn_detached_daemon_with_config(&exe, cfg_override, explicit_workdir, 0).is_err() {
        return Err(EXIT_START_FAILED);
    }

    let deadline = Instant::now() + BRIDGE_START_TIMEOUT;
    loop {
        if let Ok(Some(record)) = read_daemon_record(config_dir)
            && let Ok(stream) = connect_local(&record.endpoint).await
        {
            return Ok((stream, record));
        }
        if Instant::now() >= deadline {
            return Err(EXIT_START_FAILED);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Helper used by `--status` and `--stop` CLI commands to query a running daemon.
pub async fn ping_daemon(
    config_dir: &Path,
) -> Result<
    (
        duthub_ipc::DaemonRecord,
        u64,
        Option<duthub_proto::dto::HostRuntimeInfoDto>,
    ),
    String,
> {
    let record = read_daemon_record(config_dir)?
        .ok_or_else(|| "daemon.json not found (duthubd is not running)".to_owned())?;
    let stream = connect_local(&record.endpoint)
        .await
        .map_err(|err| format!("failed to connect to {}: {err}", record.endpoint))?;
    let mut framed = FrameStream::new(stream);
    framed
        .write_client_frame(&ClientFrame::Hello {
            v: IPC_PROTO_VERSION,
            client: "duthubd-cli".into(),
            token: record.token.clone(),
            locale: "en-US".into(),
            features: vec![],
        })
        .await
        .map_err(|err| err.to_string())?;
    match framed
        .read_server_frame()
        .await
        .map_err(|err| err.to_string())?
    {
        Some(ServerFrame::Hello { epoch, host, .. }) => Ok((record, epoch, host)),
        other => Err(format!("unexpected hello response: {other:?}")),
    }
}
