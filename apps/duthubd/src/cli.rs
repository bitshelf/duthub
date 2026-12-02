//! `duthubd` headless daemon CLI runner, shared by the standalone `duthubd`
//! server binary and the unified `duthub` client+server executable.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use duthub_core::store::config_dir_in;
use duthub_headless::{DaemonCore, DaemonOptions};
use duthub_ipc::{
    DaemonRecord, IpcClient, LocalListener, config_slug, connect_local, default_endpoint,
    read_daemon_record, remove_daemon_record, write_daemon_record,
};
use duthub_platform::hid::NativeHidBackend;
use duthub_platform::secrets::default_secret_store;
use duthub_proto::{IPC_PROTO_VERSION, Method};
use tokio::sync::watch;

use crate::{ServerContext, bridge, serve_connection};

enum CliAction {
    Run {
        workdir: Option<PathBuf>,
        idle_secs: u64,
        no_protocol_servers: bool,
    },
    Bridge {
        workdir: Option<PathBuf>,
        allow_autostart: bool,
    },
    Status {
        workdir: Option<PathBuf>,
    },
    Stop {
        workdir: Option<PathBuf>,
    },
    Help,
}

fn parse_args(iter: impl IntoIterator<Item = String>) -> Result<CliAction, String> {
    let mut args = iter.into_iter().peekable();
    let mut workdir: Option<PathBuf> = None;
    let mut idle_secs: u64 = 0;
    let mut no_protocol_servers = false;
    let mut is_bridge = false;
    let mut allow_autostart = true;
    let mut is_status = false;
    let mut is_stop = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "daemon" | "--daemon" => {}
            "bridge" => is_bridge = true,
            "--workdir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--workdir requires a directory path".to_owned())?;
                workdir = Some(PathBuf::from(raw));
            }
            "--idle-secs" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--idle-secs requires an integer".to_owned())?;
                idle_secs = raw
                    .parse::<u64>()
                    .map_err(|err| format!("invalid --idle-secs value {raw:?}: {err}"))?;
            }
            "--no-autostart" => allow_autostart = false,
            "--no-protocol-servers" => no_protocol_servers = true,
            "--status" => is_status = true,
            "--stop" => is_stop = true,
            "-h" | "--help" => return Ok(CliAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if is_bridge {
        return Ok(CliAction::Bridge {
            workdir,
            allow_autostart,
        });
    }
    if is_status {
        return Ok(CliAction::Status { workdir });
    }
    if is_stop {
        return Ok(CliAction::Stop { workdir });
    }
    Ok(CliAction::Run {
        workdir,
        idle_secs,
        no_protocol_servers,
    })
}

fn resolve_paths(explicit_workdir: Option<&Path>) -> (PathBuf, PathBuf, PathBuf) {
    if let Some(root) = explicit_workdir {
        let config_dir = root.join(".duthub");
        let work_dir = config_dir.join("data");
        return (config_dir, work_dir, root.to_path_buf());
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let config_dir = config_dir_in(&exe_dir);
    let work_dir = config_dir.join("data");
    (config_dir, work_dir, exe_dir)
}

/// Entry point for running `duthubd` CLI actions (daemon, bridge, status, stop).
pub fn run_cli(args: impl IntoIterator<Item = String>) -> ExitCode {
    let action = match parse_args(args) {
        Ok(action) => action,
        Err(msg) => {
            eprintln!("duthubd: {msg}");
            return ExitCode::from(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("duthubd-main")
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("duthubd: failed to create async runtime: {err}");
            return ExitCode::from(1);
        }
    };

    rt.block_on(run_action(action))
}

async fn run_action(action: CliAction) -> ExitCode {
    match action {
        CliAction::Help => {
            println!(
                "duthubd {}\nUsage:\n  duthubd [--daemon] [--workdir <dir>] [--idle-secs <n>]\n  duthubd --status [--workdir <dir>]\n  duthubd --stop [--workdir <dir>]\n  duthubd bridge [--workdir <dir>] [--no-autostart]",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        CliAction::Bridge {
            workdir,
            allow_autostart,
        } => {
            let (config_dir, _, _) = resolve_paths(workdir.as_deref());
            let code = bridge::run_bridge(&config_dir, workdir.as_deref(), allow_autostart).await;
            let exit = u8::try_from(code).unwrap_or(1);
            ExitCode::from(exit)
        }
        CliAction::Status { workdir } => {
            let (config_dir, _, _) = resolve_paths(workdir.as_deref());
            match bridge::ping_daemon(&config_dir).await {
                Ok((record, epoch)) => {
                    println!(
                        "running pid={} epoch={} proto={} endpoint={} version={}",
                        record.pid, epoch, record.proto, record.endpoint, record.version
                    );
                    ExitCode::SUCCESS
                }
                Err(msg) => {
                    eprintln!("stopped: {msg}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Stop { workdir } => {
            let (config_dir, _, _) = resolve_paths(workdir.as_deref());
            match stop_running_daemon(&config_dir).await {
                Ok(()) => {
                    println!("duthubd stop requested");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("duthubd --stop failed: {err}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Run {
            workdir,
            idle_secs,
            no_protocol_servers,
        } => {
            let (config_dir, work_dir, artifact_root) = resolve_paths(workdir.as_deref());
            match run_daemon(
                config_dir,
                work_dir,
                artifact_root,
                idle_secs,
                !no_protocol_servers,
            )
            .await
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(DaemonExit::AlreadyRunning) => {
                    eprintln!("duthubd: another instance is already running for this config root");
                    ExitCode::from(2)
                }
                Err(DaemonExit::Fatal(err)) => {
                    eprintln!("duthubd fatal error: {err:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

enum DaemonExit {
    AlreadyRunning,
    Fatal(anyhow::Error),
}

async fn stop_running_daemon(config_dir: &Path) -> anyhow::Result<()> {
    let record = read_daemon_record(config_dir)
        .map_err(anyhow::Error::msg)?
        .ok_or_else(|| anyhow::anyhow!("daemon.json not found"))?;
    let stream = connect_local(&record.endpoint)
        .await
        .with_context(|| format!("failed to connect to {}", record.endpoint))?;
    let client = IpcClient::connect_stream(stream, "duthubd-stop", &record.token, "en-US")
        .await
        .map_err(|err| anyhow::anyhow!("handshake failed: {err}"))?;
    let _ = client
        .call(Method::DaemonShutdown, serde_json::json!({}))
        .await
        .map_err(|err| anyhow::anyhow!("shutdown request failed: {err}"))?;
    Ok(())
}

async fn run_daemon(
    config_dir: PathBuf,
    work_dir: PathBuf,
    artifact_root: PathBuf,
    idle_secs: u64,
    start_protocol_servers: bool,
) -> Result<(), DaemonExit> {
    std::fs::create_dir_all(&config_dir)
        .context("failed to create config directory")
        .map_err(DaemonExit::Fatal)?;

    let slug = config_slug(&config_dir);
    let instance_name = format!("duthubd-{slug}");
    let _instance_guard = duthub_platform::single_instance::acquire(&instance_name)
        .map_err(|_| DaemonExit::AlreadyRunning)?;

    let _job_guard = duthub_platform::job::contain_current_process().ok();

    let secrets = default_secret_store(&config_dir);
    duthub_core::keys::install_default_secret_store(secrets.clone());

    let core = DaemonCore::start_with_handle(
        DaemonOptions {
            config_dir: config_dir.clone(),
            work_dir,
            artifact_root,
            secrets,
            hid_backend: Some(NativeHidBackend::boxed()),
            control_backend: None,
            start_protocol_servers,
            start_device_watchers: start_protocol_servers,
            demo_delay_ms: 80,
        },
        tokio::runtime::Handle::current(),
    )
    .context("failed to start DaemonCore")
    .map_err(DaemonExit::Fatal)?;

    let endpoint = default_endpoint(&config_dir);
    let mut listener = bind_secure_listener(&endpoint)
        .with_context(|| format!("failed to bind local IPC endpoint {endpoint}"))
        .map_err(DaemonExit::Fatal)?;

    let ipc_token = format!(
        "dth-ipc-{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let record = DaemonRecord {
        pid: std::process::id(),
        epoch: core.epoch(),
        proto: IPC_PROTO_VERSION,
        endpoint: endpoint.clone(),
        token: ipc_token.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    write_daemon_record(&config_dir, &record)
        .map_err(anyhow::Error::msg)
        .map_err(DaemonExit::Fatal)?;

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let ctx = Arc::new(ServerContext::new(core.clone(), ipc_token, shutdown_tx));

    let mut idle_since: Option<Instant> = None;
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        idle_since = None;
                        let conn_ctx = ctx.clone();
                        tokio::spawn(async move {
                            serve_connection(conn_ctx, stream).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(%err, "IPC accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    // Allow the RPC response for `daemon.shutdown` to flush before closing listeners.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = idle_tick.tick(), if idle_secs > 0 => {
                let clients = ctx.connected_clients.load(Ordering::Acquire);
                if clients == 0 && !core.has_active_work() {
                    let started = idle_since.get_or_insert_with(Instant::now);
                    if started.elapsed() >= Duration::from_secs(idle_secs) {
                        break;
                    }
                } else {
                    idle_since = None;
                }
            }
        }
    }

    let core_for_shutdown = core.clone();
    let _ = tokio::task::spawn_blocking(move || core_for_shutdown.shutdown()).await;
    remove_daemon_record(&config_dir);
    drop(listener);
    Ok(())
}

fn bind_secure_listener(endpoint: &str) -> std::io::Result<LocalListener> {
    #[cfg(windows)]
    {
        let factory: duthub_ipc::PipeServerFactory =
            Arc::new(duthub_platform::pipe::create_user_only_server);
        LocalListener::bind_windows_with_factory(endpoint, factory)
    }
    #[cfg(not(windows))]
    {
        LocalListener::bind(endpoint)
    }
}
