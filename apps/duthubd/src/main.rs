//! Standalone headless `duthubd` server binary.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    duthub_daemon::cli::run_cli(std::env::args().skip(1))
}
