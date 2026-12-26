//! `duthubd` headless daemon CLI runner, shared by the standalone `duthubd`
//! server binary and the unified `duthub` client+server executable.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use duthub_core::store::{
    config_dir_in, load_settings, resolve_portable_work_dir_in, runtime_dir_in,
};
use duthub_headless::{DaemonCore, DaemonOptions};
use duthub_ipc::{
    DaemonRecord, IpcClient, LocalListener, config_slug, connect_local, daemon_record_path,
    default_endpoint, read_daemon_record, remove_daemon_record, write_daemon_record,
};
use duthub_platform::hid::NativeHidBackend;
use duthub_platform::pipe::restrict_path_owner_only;
use duthub_platform::secrets::default_secret_store;
use duthub_proto::{IPC_PROTO_VERSION, Method};
use tokio::sync::watch;

use crate::{ServerContext, bridge, mcp_stdio, serve_connection};

enum CliAction {
    Run {
        config_dir: Option<PathBuf>,
        workdir: Option<PathBuf>,
        idle_secs: u64,
        parent_pid: Option<u32>,
        no_protocol_servers: bool,
    },
    Bridge {
        config_dir: Option<PathBuf>,
        workdir: Option<PathBuf>,
        allow_autostart: bool,
    },
    McpStdio {
        config_dir: Option<PathBuf>,
        workdir: Option<PathBuf>,
        dut_id: Option<String>,
        domain_id: Option<String>,
        allow_autostart: bool,
    },
    Status {
        config_dir: Option<PathBuf>,
    },
    Stop {
        config_dir: Option<PathBuf>,
    },
    Help,
}

fn parse_args(iter: impl IntoIterator<Item = String>) -> Result<CliAction, String> {
    let mut args = iter.into_iter().peekable();
    let mut config_dir: Option<PathBuf> = None;
    let mut workdir: Option<PathBuf> = None;
    let mut idle_secs: u64 = 0;
    let mut parent_pid: Option<u32> = None;
    let mut no_protocol_servers = false;
    let mut is_bridge = false;
    let mut is_mcp_stdio = false;
    let mut stdio_dut_id: Option<String> = None;
    let mut stdio_domain_id: Option<String> = None;
    let mut allow_autostart = true;
    let mut is_status = false;
    let mut is_stop = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "daemon" | "--daemon" => {}
            "bridge" => is_bridge = true,
            "mcp-stdio" => is_mcp_stdio = true,
            "--dut" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--dut requires a DUT ID".to_owned())?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("--dut requires a non-empty DUT ID".to_owned());
                }
                stdio_dut_id = Some(trimmed.to_owned());
            }
            "--domain" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--domain requires a domain ID".to_owned())?;
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err("--domain requires a non-empty domain ID".to_owned());
                }
                stdio_domain_id = Some(trimmed.to_owned());
            }
            "--config-dir" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--config-dir requires a directory path".to_owned())?;
                config_dir = Some(PathBuf::from(raw));
            }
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
            "--parent-pid" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--parent-pid requires a PID integer".to_owned())?;
                parent_pid = Some(
                    raw.parse::<u32>()
                        .map_err(|err| format!("invalid --parent-pid value {raw:?}: {err}"))?,
                );
            }
            "--no-autostart" => allow_autostart = false,
            "--no-protocol-servers" => no_protocol_servers = true,
            "--status" => is_status = true,
            "--stop" => is_stop = true,
            "-h" | "--help" => return Ok(CliAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if is_mcp_stdio {
        if stdio_dut_id.is_some() && stdio_domain_id.is_some() {
            return Err("mcp-stdio accepts either --dut or --domain, not both".to_owned());
        }
        return Ok(CliAction::McpStdio {
            config_dir,
            workdir,
            dut_id: stdio_dut_id,
            domain_id: stdio_domain_id,
            allow_autostart,
        });
    }
    if is_bridge {
        return Ok(CliAction::Bridge {
            config_dir,
            workdir,
            allow_autostart,
        });
    }
    if is_status {
        return Ok(CliAction::Status { config_dir });
    }
    if is_stop {
        return Ok(CliAction::Stop { config_dir });
    }
    Ok(CliAction::Run {
        config_dir,
        workdir,
        idle_secs,
        parent_pid,
        no_protocol_servers,
    })
}

fn resolve_paths(
    explicit_config_dir: Option<&Path>,
    explicit_workdir: Option<&Path>,
) -> (PathBuf, PathBuf, PathBuf) {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    // Configuration stays fixed at `<exe>/.duthub/` unless explicitly overridden
    // via `--config-dir` (for isolated tests / `--self-test`).
    let config_dir = explicit_config_dir.map_or_else(|| config_dir_in(&exe_dir), Path::to_path_buf);
    let work_dir = runtime_dir_in(&config_dir);
    let saved_ws = load_settings(&config_dir)
        .ok()
        .and_then(|s| s.workspace_dir);
    let cli_ws = explicit_workdir.map(|p| p.to_string_lossy().into_owned());
    let artifact_root =
        resolve_portable_work_dir_in(&exe_dir, saved_ws.as_deref(), cli_ws.as_deref());
    (config_dir, work_dir, artifact_root)
}

fn init_tracing(default_level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));
    // Always write logs to stderr without ANSI escapes so stdio JSON-RPC pipes stay clean.
    // Ignore Err when a global subscriber is already installed (e.g., embedded daemon or tests).
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();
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

    let default_level = match action {
        CliAction::Run { .. } => "info",
        CliAction::McpStdio { .. }
        | CliAction::Bridge { .. }
        | CliAction::Status { .. }
        | CliAction::Stop { .. }
        | CliAction::Help => "warn",
    };
    init_tracing(default_level);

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

    let is_mcp_stdio = matches!(action, CliAction::McpStdio { .. });
    let code = rt.block_on(run_action(action));
    if is_mcp_stdio {
        // On Windows a pending blocking stdin read cannot be cancelled by Tokio.
        rt.shutdown_background();
    } else {
        rt.shutdown_timeout(Duration::from_secs(2));
    }
    code
}

async fn run_action(action: CliAction) -> ExitCode {
    match action {
        CliAction::Help => {
            println!(
                "duthubd {}\nUsage:\n  duthubd [--daemon] [--workdir <dir>] [--idle-secs <n>] [--parent-pid <pid>]\n  duthubd --status [--workdir <dir>]\n  duthubd --stop [--workdir <dir>]\n  duthubd bridge [--workdir <dir>] [--no-autostart]\n  duthubd mcp-stdio [--dut <dut-id> | --domain <domain-id>] [--config-dir <dir>] [--workdir <dir>] [--no-autostart]",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        CliAction::McpStdio {
            config_dir,
            workdir,
            dut_id,
            domain_id,
            allow_autostart,
        } => {
            let (cfg, _, _) = resolve_paths(config_dir.as_deref(), workdir.as_deref());
            let code = mcp_stdio::run_mcp_stdio(
                &cfg,
                workdir.as_deref(),
                dut_id.as_deref(),
                domain_id.as_deref(),
                allow_autostart,
            )
            .await;
            let exit = u8::try_from(code).unwrap_or(1);
            ExitCode::from(exit)
        }
        CliAction::Bridge {
            config_dir,
            workdir,
            allow_autostart,
        } => {
            let (cfg, _, _) = resolve_paths(config_dir.as_deref(), workdir.as_deref());
            let code = bridge::run_bridge(&cfg, workdir.as_deref(), allow_autostart).await;
            let exit = u8::try_from(code).unwrap_or(1);
            ExitCode::from(exit)
        }
        CliAction::Status { config_dir } => {
            let (cfg, _, _) = resolve_paths(config_dir.as_deref(), None);
            match bridge::ping_daemon(&cfg).await {
                Ok((record, epoch, host)) => {
                    let workdir = host
                        .and_then(|h| h.workdir)
                        .map_or_default(|w| format!(" workdir={w}"));
                    println!(
                        "running pid={} epoch={} proto={} endpoint={} version={}{}",
                        record.pid, epoch, record.proto, record.endpoint, record.version, workdir
                    );
                    ExitCode::SUCCESS
                }
                Err(msg) => {
                    eprintln!("stopped: {msg}");
                    ExitCode::from(1)
                }
            }
        }
        CliAction::Stop { config_dir } => {
            let (cfg, _, _) = resolve_paths(config_dir.as_deref(), None);
            match stop_running_daemon(&cfg).await {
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
            config_dir,
            workdir,
            idle_secs,
            parent_pid,
            no_protocol_servers,
        } => {
            let (cfg, work_dir, artifact_root) =
                resolve_paths(config_dir.as_deref(), workdir.as_deref());
            match run_daemon(
                cfg,
                work_dir,
                artifact_root,
                idle_secs,
                parent_pid,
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
    parent_pid: Option<u32>,
    start_protocol_servers: bool,
) -> Result<(), DaemonExit> {
    std::fs::create_dir_all(&config_dir)
        .context("failed to create config directory")
        .map_err(DaemonExit::Fatal)?;

    let slug = config_slug(&config_dir);
    let instance_name = format!("duthubd-{slug}");
    let _instance_guard = duthub_platform::single_instance::acquire(&instance_name)
        .map_err(|_| DaemonExit::AlreadyRunning)?;

    let parent_watch = match parent_pid {
        Some(pid) => duthub_platform::parent_watch::ParentExitWatcher::watch(pid)
            .context("failed to watch parent UI process")
            .map_err(DaemonExit::Fatal)?,
        None => None,
    };
    if parent_pid.is_some() && parent_watch.is_none() {
        tracing::info!(
            ?parent_pid,
            "parent UI process already exited before daemon startup completed"
        );
        return Ok(());
    }
    let job_guard = duthub_platform::job::contain_current_process().ok();
    let (parent_cancel, mut parent_wait) = match parent_watch {
        Some((watcher, cancel)) => (
            Some(cancel),
            Some(tokio::task::spawn_blocking(move || watcher.wait())),
        ),
        None => (None, None),
    };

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
            network_provider: Some(Arc::new(
                duthub_platform::net::NativeNetworkInterfaceProvider,
            )),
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
    let record_path = daemon_record_path(&config_dir);
    if let Some(runtime_dir) = record_path.parent() {
        std::fs::create_dir_all(runtime_dir)
            .context("failed to create runtime directory")
            .map_err(DaemonExit::Fatal)?;
        restrict_path_owner_only(runtime_dir)
            .context("failed to restrict runtime directory permissions")
            .map_err(DaemonExit::Fatal)?;
    }
    write_daemon_record(&config_dir, &record)
        .map_err(anyhow::Error::msg)
        .map_err(DaemonExit::Fatal)?;
    restrict_path_owner_only(&record_path)
        .context("failed to restrict daemon.json permissions")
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
            () = wait_for_termination_signal() => {
                break;
            }
            parent_exited = async {
                match parent_wait.as_mut() {
                    Some(handle) => matches!(handle.await, Ok(true)),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if parent_exited {
                    tracing::info!(
                        ?parent_pid,
                        "parent UI process exited; shutting down companion daemon"
                    );
                    break;
                }
                parent_wait = None;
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

    drop(parent_cancel);
    // Close and unlink the IPC listener before removing daemon.json so callers
    // observing daemon.json disappear never race with a still-listening endpoint.
    drop(listener);
    remove_daemon_record(&config_dir);
    let core_for_shutdown = core.clone();
    let shutdown_done = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || core_for_shutdown.shutdown()),
    )
    .await;
    if shutdown_done.is_err() {
        tracing::warn!("daemon shutdown exceeded 5s timeout; forcing process exit");
        if let Some(job) = job_guard {
            job.leak_until_process_exit();
        }
        std::process::exit(0);
    }
    if let Some(job) = job_guard {
        job.leak_until_process_exit();
    }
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

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_mcp_stdio_and_rejects_conflicting_scopes() {
        let dut = parse_args([
            "mcp-stdio".to_owned(),
            "--dut".to_owned(),
            "board-a".to_owned(),
            "--no-autostart".to_owned(),
        ])
        .expect("parse mcp-stdio --dut");
        assert!(matches!(
            dut,
            CliAction::McpStdio {
                dut_id: Some(ref id),
                domain_id: None,
                allow_autostart: false,
                ..
            } if id == "board-a"
        ));

        let dom = parse_args([
            "mcp-stdio".to_owned(),
            "--domain".to_owned(),
            "root".to_owned(),
        ])
        .expect("parse mcp-stdio --domain");
        assert!(matches!(
            dom,
            CliAction::McpStdio {
                dut_id: None,
                domain_id: Some(ref id),
                allow_autostart: true,
                ..
            } if id == "root"
        ));

        let err = parse_args([
            "mcp-stdio".to_owned(),
            "--dut".to_owned(),
            "a".to_owned(),
            "--domain".to_owned(),
            "root".to_owned(),
        ])
        .err()
        .expect("conflicting flags must fail");
        assert!(err.contains("not both"), "{err}");
    }
}
