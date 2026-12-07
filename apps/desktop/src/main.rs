//! Standalone thin GPUI desktop client binary (`duthub-client`).

#![forbid(unsafe_code)]
#![cfg_attr(
    all(windows, not(debug_assertions), feature = "no-console"),
    windows_subsystem = "windows"
)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    duthub_desktop::app::run_desktop_app(&args, false)
}
