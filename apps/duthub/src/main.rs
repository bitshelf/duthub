//! Unified `duthub` executable: combines the GPUI desktop client and the
//! embedded `duthubd` headless server into a single binary.
//!
//! - Daemon / SSH bridge invocations (`--daemon`, `daemon`, `bridge`,
//!   `--status`, `--stop`, `--idle-secs`, `--no-protocol-servers`,
//!   `--no-autostart`) execute headless without initializing GPUI.
//! - Interactive invocations launch the GPUI desktop workbench and spawn
//!   a detached `duthub --daemon` instance from the same executable.

#![forbid(unsafe_code)]
#![cfg_attr(
    all(windows, not(debug_assertions), feature = "no-console"),
    windows_subsystem = "windows"
)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if is_daemon_invocation(&args[1..]) {
        return duthub_daemon::cli::run_cli(args.into_iter().skip(1));
    }
    duthub_desktop::app::run_desktop_app(&args, true)
}

fn is_daemon_invocation(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "daemon"
                | "--daemon"
                | "bridge"
                | "--status"
                | "--stop"
                | "--idle-secs"
                | "--parent-pid"
                | "--no-protocol-servers"
                | "--no-autostart"
                | "--resolve-inspection"
        )
    })
}
