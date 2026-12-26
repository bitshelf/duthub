//! Desktop GPUI application launcher shared by the standalone `duthub-client`
//! binary and the unified `duthub` client+server executable.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::{Context, Filter, SubscriberExt as _};
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::core_handle::CoreHandle;
use crate::i18n::{self, Lang};
use crate::tray::{acquire_desktop_instance, show_already_running};
use crate::workbench::Workbench;

struct LocalDaemonShutdownGuard<'a>(&'a CoreHandle);

impl Drop for LocalDaemonShutdownGuard<'_> {
    fn drop(&mut self) {
        self.0.shutdown_local_daemon();
    }
}

#[cfg(any(all(windows, debug_assertions), test))]
fn is_harmless_dxgi_debug_probe(target: &str, file: &str, message: &str) -> bool {
    let from_directx_devices = file.ends_with("directx_devices.rs");
    (from_directx_devices && message.contains("0x887A002D"))
        || (target == "gpui_windows::directx_devices"
            && message.contains("Failed to get DXGI debug interface"))
}

#[cfg(all(windows, debug_assertions))]
#[derive(Default)]
struct DxgiProbeVisitor {
    target: String,
    file: String,
    message: String,
}

#[cfg(all(windows, debug_assertions))]
impl tracing::field::Visit for DxgiProbeVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "log.target" => {
                self.target.clear();
                self.target.push_str(value);
            }
            "log.file" => {
                self.file.clear();
                self.file.push_str(value);
            }
            "message" => {
                self.message.clear();
                self.message.push_str(value);
            }
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message.clear();
            let _ = std::fmt::write(&mut self.message, format_args!("{value:?}"));
        }
    }
}

/// Suppresses the expected `DXGI_ERROR_SDK_COMPONENT_MISSING` (`0x887A002D`) probe noise
/// emitted by `gpui-pre-windows` in debug builds on machines without the Windows Graphics Tools
/// optional feature installed.
struct DxgiDebugNoiseFilter;

impl<S: tracing::Subscriber> Filter<S> for DxgiDebugNoiseFilter {
    fn enabled(&self, _meta: &tracing::Metadata<'_>, _cx: &Context<'_, S>) -> bool {
        true
    }

    #[cfg(all(windows, debug_assertions))]
    fn event_enabled(&self, event: &tracing::Event<'_>, _cx: &Context<'_, S>) -> bool {
        if event.metadata().target() != "log" {
            return true;
        }
        let mut visitor = DxgiProbeVisitor::default();
        event.record(&mut visitor);
        !is_harmless_dxgi_debug_probe(&visitor.target, &visitor.file, &visitor.message)
    }

    #[cfg(not(all(windows, debug_assertions)))]
    fn event_enabled(&self, _event: &tracing::Event<'_>, _cx: &Context<'_, S>) -> bool {
        true
    }
}

fn init_desktop_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(DxgiDebugNoiseFilter),
        )
        .try_init();
}

/// Launch the GPUI desktop client.
///
/// When `embedded_daemon` is `true`, local daemon startup spawns the current
/// executable with `--daemon` instead of looking for a sibling `duthubd` binary.
pub fn run_desktop_app(args: &[String], embedded_daemon: bool) -> ExitCode {
    let self_test = args.iter().any(|a| a == "--self-test");

    init_desktop_tracing();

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

    // CRITICAL ORDER: Connect or spawn the detached daemon with `--parent-pid`
    // BEFORE placing the desktop UI process inside a Windows Job Object so an
    // abnormal UI crash/termination lets the daemon execute its graceful 9-step
    // hardware shutdown (relays OFF, logs flushed, `daemon.json` removed)
    // instead of being hard-killed by `KILL_ON_JOB_CLOSE`.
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

    let job_guard = match duthub_platform::job::contain_current_process() {
        Ok(guard) => Some(guard),
        Err(err) => {
            eprintln!("duthub-desktop: job containment warning: {err}");
            None
        }
    };

    let daemon_guard = (!self_test).then(|| LocalDaemonShutdownGuard(&core));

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
                if let Some(job) = job_guard {
                    job.leak_until_process_exit();
                }
                return ExitCode::from(1);
            }
        };
        if let Err(err) = core.session_write_line("self-test-dut", "help") {
            eprintln!("SELF-TEST FAILED: write line over IPC: {err:#}");
            let _ = core.daemon_shutdown();
            if let Some(job) = job_guard {
                job.leak_until_process_exit();
            }
            return ExitCode::from(1);
        }
        let _ = session_id;
    }

    let frames = Arc::new(AtomicUsize::new(0));
    let frames_for_app = frames.clone();
    let core_for_app = core.clone();
    let failed = Arc::new(AtomicBool::new(false));
    let failed_for_app = failed.clone();
    let exit_completed = Arc::new(AtomicBool::new(false));
    let exit_completed_for_app = exit_completed.clone();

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
        let exit_completed_in_view = exit_completed_for_app.clone();
        let opening = gpui_kit::open_window(options, cx, move |_window, cx| {
            cx.new(|cx| {
                Workbench::new(cx, core_in_view, alerts_in_view, frames_in_view, self_test)
                    .with_exit_completed(exit_completed_in_view)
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

    exit_completed.store(true, Ordering::Release);

    // Guarantee the local companion daemon and all hardware resources (serial COM
    // ports, relays, MCP/A2A listeners) are released on every desktop exit path
    // (including unwind panics via `daemon_guard`).
    drop(daemon_guard);

    if let Some(job) = job_guard {
        job.leak_until_process_exit();
    }

    if failed.load(Ordering::Acquire) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::is_harmless_dxgi_debug_probe;

    #[test]
    fn dxgi_probe_filter_matches_only_expected_debug_layer_noise() {
        assert!(is_harmless_dxgi_debug_probe(
            "",
            r"C:\Users\dev\.cargo\registry\src\gpui-pre-windows-0.3.15\src\directx_devices.rs",
            "The application requested an operation that depends on a missing or mismatched SDK component. (0x887A002D)",
        ));
        assert!(is_harmless_dxgi_debug_probe(
            "gpui_windows::directx_devices",
            r"C:\Users\dev\.cargo\registry\src\gpui-pre-windows-0.3.15\src\directx_devices.rs",
            "Failed to get DXGI debug interface. DirectX debugging features will be disabled.",
        ));

        assert!(!is_harmless_dxgi_debug_probe(
            "duthub_desktop::app",
            "apps/desktop/src/app.rs",
            "real error mentioning 0x887A002D",
        ));
        assert!(!is_harmless_dxgi_debug_probe(
            "",
            r"C:\Users\dev\.cargo\registry\src\gpui-pre-windows-0.3.15\src\directx_devices.rs",
            "device lost (0x887A0005)",
        ));
    }
}
