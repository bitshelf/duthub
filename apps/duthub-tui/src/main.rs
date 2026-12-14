//! Minimal cross-platform TUI thin client for `duthubd`.
//!
//! Strictly `#![forbid(unsafe_code)]`, zero GPUI, and zero hardware/daemon
//! library dependencies: talks exclusively to a local or SSH-remote `duthubd`
//! over `duthub-proto` frames.

#![forbid(unsafe_code)]

mod app;
mod cli;
mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use duthub_core::DutsFile;
use duthub_ipc::{
    DEFAULT_SPAWN_TIMEOUT, IpcClient, ensure_local_daemon, sibling_daemon_executable,
};
use duthub_proto::dto::SessionSummaryDto;
use duthub_proto::{Method, ServerEvent};
use duthub_remote::{
    ConnectionState, RemoteConnectOptions, RemoteSession, SecretString, SshCredentials,
    connect_remote,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use serde_json::json;

use crate::app::{TuiAction, TuiState};
use crate::cli::{AuthMode, CliArgs, USAGE, parse_args};

enum Connection {
    Local(IpcClient),
    Remote(RemoteSession),
}

impl Connection {
    fn client(&self) -> &IpcClient {
        match self {
            Self::Local(client) => client,
            Self::Remote(remote) => remote.client(),
        }
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    if args.show_help {
        print!("{USAGE}");
        return Ok(());
    }

    let (conn, target_label) = connect_target(&args).await?;
    let mut state = TuiState::new(target_label);
    let handshake = conn.client().handshake().clone();
    state.connection = ConnectionState::Live {
        epoch: handshake.epoch,
        host: handshake.host.clone(),
    };
    state.host = handshake.host;
    for alert in handshake.pending_alerts {
        state.push_alert(alert);
    }
    state.status_line = format!(
        "Connected to {} (epoch {})",
        handshake.daemon, handshake.epoch
    );

    refresh_duts_and_sessions(&conn, &mut state, args.dut.as_deref()).await;
    refresh_lease_status(&conn, &mut state).await;
    refresh_screen(&conn, &mut state).await;

    let mut events = conn.client().subscribe();

    enable_raw_mode().context("enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("enter alternate screen")?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("initialize ratatui terminal")?;
    terminal.clear().context("clear terminal")?;

    let mut last_screen_poll = Instant::now();
    let mut last_ping = Instant::now();
    let mut screen_dirty = false;

    loop {
        terminal.draw(|frame| ui::render(frame, &state))?;

        // Drain pending daemon push events without blocking rendering.
        loop {
            match events.try_recv() {
                Ok(ServerEvent::Serial(env)) => {
                    if env.dut_id.as_deref() == state.selected_dut_id() {
                        screen_dirty = true;
                    }
                }
                Ok(ServerEvent::ConfigChanged { .. }) => {
                    refresh_duts_and_sessions(&conn, &mut state, None).await;
                }
                Ok(ServerEvent::Alert { item }) => {
                    state.push_alert(item);
                }
                Ok(ServerEvent::AlertResolved { dut_id, source }) => {
                    state.resolve_alert(&dut_id, source);
                }
                Ok(ServerEvent::LeaseChanged { lease }) => {
                    if !lease.dut_id.is_empty() {
                        state.leases.insert(lease.dut_id.clone(), lease);
                    }
                }
                Ok(ServerEvent::DaemonStopping) => {
                    state.connection = ConnectionState::Stale {
                        last_error: "daemon stopping".to_owned(),
                    };
                    "Daemon is stopping".clone_into(&mut state.status_line);
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                    state.status_line = format!("Resyncing after {n} dropped events");
                    refresh_duts_and_sessions(&conn, &mut state, None).await;
                    screen_dirty = true;
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    state.connection = ConnectionState::Stale {
                        last_error: "IPC event stream closed".to_owned(),
                    };
                    "Disconnected from duthubd (Ctrl+B q to exit)"
                        .clone_into(&mut state.status_line);
                    break;
                }
            }
        }

        // Poll terminal input briefly so frames stay responsive.
        if event::poll(Duration::from_millis(35)).context("poll terminal events")? {
            match event::read().context("read terminal event")? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match state.handle_key(key) {
                    TuiAction::None => {}
                    TuiAction::Detach => break,
                    TuiAction::SelectChanged(_) => {
                        refresh_lease_status(&conn, &mut state).await;
                        refresh_screen(&conn, &mut state).await;
                    }
                    TuiAction::WriteBytes { dut_id, bytes } => {
                        let res = conn
                            .client()
                            .call(
                                Method::SessionWrite,
                                json!({ "dutId": dut_id, "bytes": bytes }),
                            )
                            .await;
                        if let Err(err) = res {
                            state.status_line = format!("Write failed: {err}");
                        } else {
                            screen_dirty = true;
                        }
                    }
                    TuiAction::OpenSession(dut_id) => {
                        match conn
                            .client()
                            .call(Method::SessionOpen, json!({ "dutId": dut_id }))
                            .await
                        {
                            Ok(_) => {
                                state.status_line = format!("Opened session for {dut_id}");
                                refresh_duts_and_sessions(&conn, &mut state, None).await;
                                refresh_screen(&conn, &mut state).await;
                            }
                            Err(err) => {
                                state.status_line = format!("Open failed: {err}");
                            }
                        }
                    }
                    TuiAction::CloseSession(dut_id) => {
                        match conn
                            .client()
                            .call(Method::SessionClose, json!({ "dutId": dut_id }))
                            .await
                        {
                            Ok(_) => {
                                state.status_line = format!("Closed session for {dut_id}");
                                state.screen_text = None;
                                refresh_duts_and_sessions(&conn, &mut state, None).await;
                            }
                            Err(err) => {
                                state.status_line = format!("Close failed: {err}");
                            }
                        }
                    }
                    TuiAction::RebootNode(dut_id) => {
                        match conn
                            .client()
                            .call(
                                Method::NodeRunRecipe,
                                json!({ "dutId": dut_id, "recipe": "reboot" }),
                            )
                            .await
                        {
                            Ok(_) => {
                                state.status_line = format!("Executed reboot recipe for {dut_id}");
                            }
                            Err(err) => {
                                state.status_line = format!("Reboot recipe failed: {err}");
                            }
                        }
                    }
                    TuiAction::AckAlert { dut_id, source } => {
                        let res = conn
                            .client()
                            .call(
                                Method::AlertAck,
                                json!({ "dutId": dut_id, "source": source }),
                            )
                            .await;
                        if let Err(err) = res {
                            state.status_line = format!("Alert ack failed: {err}");
                        } else {
                            state.resolve_alert(&dut_id, source);
                            state.status_line = format!("Acknowledged alert for {dut_id}");
                        }
                    }
                    TuiAction::ResolveInspection(dut_id) => {
                        match conn
                            .client()
                            .call(
                                Method::LeaseResolveInspection,
                                json!({ "dutId": dut_id, "safe": true }),
                            )
                            .await
                        {
                            Ok(reply) => {
                                if let Some(lease) = reply.get("lease").cloned().and_then(|v| {
                                    serde_json::from_value::<duthub_proto::dto::LeaseStatusDto>(v)
                                        .ok()
                                }) {
                                    state.leases.insert(dut_id.clone(), lease);
                                }
                                state.status_line =
                                    format!("Resolved safety inspection lock for {dut_id}");
                            }
                            Err(err) => {
                                state.status_line = format!("Resolve inspection failed: {err}");
                            }
                        }
                    }
                },
                Event::Resize(cols, rows) => {
                    if let Some(dut) = state.selected_dut()
                        && dut.open
                    {
                        let term_cols = usize::from(cols.saturating_sub(30)).max(20);
                        let term_rows = usize::from(rows.saturating_sub(5)).max(8);
                        let _ = conn
                            .client()
                            .call(
                                Method::SessionResize,
                                json!({
                                    "dutId": dut.id,
                                    "cols": term_cols,
                                    "rows": term_rows,
                                }),
                            )
                            .await;
                    }
                }
                _ => {}
            }
        }

        if state.is_live()
            && (screen_dirty || last_screen_poll.elapsed() >= Duration::from_millis(250))
        {
            refresh_screen(&conn, &mut state).await;
            screen_dirty = false;
            last_screen_poll = Instant::now();
        }

        if state.is_live() && last_ping.elapsed() >= Duration::from_secs(5) {
            if let Err(err) = conn.client().ping().await {
                state.connection = ConnectionState::Stale {
                    last_error: err.to_string(),
                };
                "Lost connection to duthubd (Ctrl+B q to exit)".clone_into(&mut state.status_line);
            }
            last_ping = Instant::now();
        }
    }

    Ok(())
}

async fn connect_target(args: &CliArgs) -> Result<(Connection, String)> {
    if let Some(address) = &args.target {
        let credentials = match args.auth {
            AuthMode::Default => SshCredentials::DefaultKeys,
            AuthMode::Key => SshCredentials::KeyFile {
                path: args
                    .key_path
                    .clone()
                    .context("--auth key requires --key <PATH>")?,
                passphrase: std::env::var("DUTHUB_SSH_PASSPHRASE")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(SecretString::new),
            },
            AuthMode::Password => {
                let password = if let Ok(env_pw) = std::env::var("DUTHUB_SSH_PASSWORD")
                    && !env_pw.is_empty()
                {
                    env_pw
                } else {
                    prompt_password(&format!("SSH password for {address}: "))?
                };
                SshCredentials::Password {
                    password: SecretString::new(password),
                }
            }
        };

        let known_hosts_dir = default_known_hosts_dir();
        let mut opts = RemoteConnectOptions::new(address.to_string(), credentials, known_hosts_dir);
        opts.shell = args.shell;
        opts.remote_binary = args.remote_bin.clone();
        opts.client_name = format!("duthub-tui/{}", env!("CARGO_PKG_VERSION"));

        let session = connect_remote(opts)
            .await
            .with_context(|| format!("connect to remote duthubd at {address}"))?;
        let label = address.to_string();
        return Ok((Connection::Remote(session), label));
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let config_dir = duthub_core::store::config_dir_in(&exe_dir);
    let daemon_exe = sibling_daemon_executable().context("locate sibling duthubd executable")?;
    let client = ensure_local_daemon(
        &config_dir,
        &daemon_exe,
        args.workdir.as_deref(),
        0,
        &format!("duthub-tui/{}", env!("CARGO_PKG_VERSION")),
        "en-US",
        DEFAULT_SPAWN_TIMEOUT,
    )
    .await
    .context("connect to local duthubd")?;
    Ok((Connection::Local(client), "local".to_owned()))
}

fn default_known_hosts_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
        .join(".duthub")
}

fn prompt_password(prompt: &str) -> Result<String> {
    use crossterm::event::{KeyCode, KeyModifiers};
    use zeroize::Zeroizing;

    eprint!("{prompt}");
    io::stderr().flush()?;

    // Use crossterm raw mode to read password characters without echoing plaintext.
    enable_raw_mode()?;
    let mut password = Zeroizing::new(String::new());
    let read_res = (|| -> Result<()> {
        loop {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match key.code {
                    KeyCode::Enter => break,
                    KeyCode::Backspace => {
                        password.pop();
                    }
                    KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        anyhow::bail!("SSH password entry cancelled");
                    }
                    KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        password.push(ch);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    let _ = disable_raw_mode();
    eprintln!();
    read_res?;
    Ok((*password).clone())
}

async fn refresh_duts_and_sessions(
    conn: &Connection,
    state: &mut TuiState,
    preferred_dut: Option<&str>,
) {
    let config_duts = conn
        .client()
        .call(Method::ConfigGet, json!({}))
        .await
        .ok()
        .and_then(|v| v.get("duts").cloned())
        .and_then(|v| serde_json::from_value::<DutsFile>(v).ok())
        .map_or_default(|d| d.duts);

    let sessions: Vec<SessionSummaryDto> = conn
        .client()
        .call(Method::SessionList, json!({}))
        .await
        .ok()
        .and_then(|v| v.get("sessions").cloned())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    state.sync_duts(&config_duts, &sessions, preferred_dut);
}

async fn refresh_lease_status(conn: &Connection, state: &mut TuiState) {
    let Some(dut_id) = state.selected_dut_id().map(str::to_owned) else {
        return;
    };
    if let Ok(val) = conn
        .client()
        .call(Method::LeaseStatus, json!({ "dutId": dut_id }))
        .await
        && let Ok(lease) = serde_json::from_value::<duthub_proto::dto::LeaseStatusDto>(val)
    {
        state.leases.insert(dut_id, lease);
    }
}

async fn refresh_screen(conn: &Connection, state: &mut TuiState) {
    let Some(dut) = state.selected_dut() else {
        state.screen_text = None;
        return;
    };
    if !dut.open {
        state.screen_text = None;
        return;
    }
    let dut_id = dut.id.clone();
    if let Ok(val) = conn
        .client()
        .call(Method::SessionScreen, json!({ "dutId": dut_id }))
        .await
    {
        state.screen_seq = val
            .get("seq")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        state.screen_text = val
            .get("screen")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
    }
}
