//! Desktop GPUI application launcher shared by the standalone `duthub-client`
//! binary and the unified `duthub` client+server executable.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

use crate::core_handle::CoreHandle;
use crate::i18n::{self, Lang};
use crate::tray::{acquire_desktop_instance, show_already_running};
use crate::workbench::Workbench;

/// Launch the GPUI desktop client.
///
/// When `embedded_daemon` is `true`, local daemon startup spawns the current
/// executable with `--daemon` instead of looking for a sibling `duthubd` binary.
pub fn run_desktop_app(args: &[String], embedded_daemon: bool) -> ExitCode {
    let self_test = args.iter().any(|a| a == "--self-test");

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    tracing::info!(self_test, embedded_daemon, "duthub-desktop starting");

    // Keep single-instance lock alive in normal mode; skip in --self-test so
    // CI/regression runs never collide with a developer's open desktop window.
    let _instance_guard = if self_test {
        None
    } else if let Ok(guard) = acquire_desktop_instance() {
        Some(guard)
    } else {
        Lang::current().activate();
        show_already_running(
            i18n::label("alreadyRunningTitle"),
            i18n::label("alreadyRunningBody"),
        );
        eprintln!("duthub-desktop: another instance is already running");
        return ExitCode::SUCCESS;
    };

    let (config_dir, workdir, explicit_workdir, self_test_dir) = if self_test {
        let dir = std::env::temp_dir().join(format!(
            "duthub-self-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join(".duthub");
        (cfg, dir.clone(), Some(dir.clone()), Some(dir))
    } else {
        let exe_dir = duthub_core::store::exe_dir().unwrap_or_else(|_| PathBuf::from("."));
        let cfg = duthub_core::store::config_dir_in(&exe_dir);
        let saved_ws = duthub_core::store::load_settings(&cfg)
            .ok()
            .and_then(|s| s.workspace_dir);
        let explicit =
            duthub_core::store::explicit_workspace(&exe_dir, std::env::args_os().skip(1))
                .ok()
                .flatten();
        let cli_ws = explicit.as_ref().map(|p| p.to_string_lossy().into_owned());
        let root = duthub_core::store::resolve_portable_work_dir_in(
            &exe_dir,
            saved_ws.as_deref(),
            cli_ws.as_deref(),
        );
        (cfg, root, explicit, None)
    };

    duthub_core::keys::install_default_secret_store(
        duthub_platform::secrets::default_secret_store(&config_dir),
    );

    Lang::from_setting("system").activate();

    let core =
        match CoreHandle::new_with_mode(config_dir, workdir, explicit_workdir, embedded_daemon) {
            Ok(handle) => handle,
            Err(err) => {
                eprintln!("duthub-desktop: failed to initialize CoreHandle: {err:#}");
                return ExitCode::from(1);
            }
        };

    // CRITICAL ORDER: Connect or spawn the detached daemon BEFORE placing the
    // desktop UI process inside a Windows Job Object so killing `duthub.exe`
    // never terminates the daemon or its serial/Agent sessions.
    let initial_alerts = match core.connect_local(Lang::current().code()) {
        Ok(alerts) => {
            tracing::info!(alerts = alerts.len(), "connected to local duthubd");
            alerts
        }
        Err(err) => {
            eprintln!("duthub-desktop: failed to connect to local duthubd: {err:#}");
            return ExitCode::from(1);
        }
    };

    let _job_guard = match duthub_platform::job::contain_current_process() {
        Ok(guard) => Some(guard),
        Err(err) => {
            eprintln!("duthub-desktop: job containment warning: {err}");
            None
        }
    };

    // In --self-test mode, verify a real round-trip serial DEMO session over IPC.
    if self_test {
        let session_id = match core.session_open(
            "self-test-dut",
            Some("Self Test DUT"),
            Some("DEMO"),
            Some(115_200),
            true,
        ) {
            Ok(id) => id,
            Err(err) => {
                eprintln!("SELF-TEST FAILED: open demo session over IPC: {err:#}");
                let _ = core.daemon_shutdown();
                return ExitCode::from(1);
            }
        };
        if let Err(err) = core.session_write_line("self-test-dut", "help") {
            eprintln!("SELF-TEST FAILED: write line over IPC: {err:#}");
            let _ = core.daemon_shutdown();
            return ExitCode::from(1);
        }
        let _ = session_id;
    }

    let frames = Arc::new(AtomicUsize::new(0));
    let frames_for_app = frames.clone();
    let core_for_app = core.clone();
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failed_for_app = failed.clone();

    gpui_kit::application()
        .with_assets(crate::icons::IconAssets)
        .run(move |cx: &mut gpui_kit::App| {
        tracing::info!("entering GPUI application callback");
        gpui_kit::init(cx);
        // Register bundled fonts before any window lays out text.
        crate::fonts::load_embedded_fonts(cx);
        crate::theme::apply_brand(cx, crate::theme::ThemeMode::default());
        let bounds = Bounds::centered(None, size(px(1200.0), px(760.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Duthub".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        };

        let frames_in_view = frames_for_app.clone();
        let core_in_view = core_for_app.clone();
        let alerts_in_view = initial_alerts.clone();
        let opening = gpui_kit::open_window(options, cx, move |_window, cx| {
            cx.new(|cx| {
                Workbench::new(cx, core_in_view, alerts_in_view, frames_in_view, self_test)
            })
        });

        let frames = frames_for_app.clone();
        let core_shutdown = core_for_app.clone();
        let cleanup_dir = self_test_dir.clone();
        let failed_flag = failed_for_app.clone();
        cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| {
            if let Err(err) = opening.await {
                eprintln!("duthub-desktop: failed to open main window: {err:#}");
                if self_test {
                    let _ = core_shutdown.daemon_shutdown();
                }
                failed_flag.store(true, Ordering::Release);
                cx.update(|cx| cx.quit());
                return;
            }
            tracing::info!("main GPUI window opened");
            cx.update(|cx| cx.activate(true));

            if self_test {
                cx.background_executor()
                    .timer(Duration::from_millis(900))
                    .await;
                let rendered = frames.load(Ordering::Relaxed);
                let screen_seq = core_shutdown
                    .session_screen("self-test-dut")
                    .map_or(0, |(_, seq)| seq);
                let _ = core_shutdown.daemon_shutdown();
                if let Some(dir) = cleanup_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                if rendered == 0 || screen_seq == 0 {
                    eprintln!("SELF-TEST FAILED: frames={rendered} screen_seq={screen_seq}");
                    failed_flag.store(true, Ordering::Release);
                    cx.update(|cx| cx.quit());
                    return;
                }
                println!(
                    "SELF-TEST OK: {rendered} frames · ipc seq={screen_seq} · duthub v{} (embedded_daemon={embedded_daemon})",
                    env!("CARGO_PKG_VERSION")
                );
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    // Guarantee the local companion daemon and all hardware resources (serial COM
    // ports, relays, MCP/A2A listeners) are released on every desktop exit path.
    core.shutdown_local_daemon();

    if failed.load(Ordering::Acquire) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
