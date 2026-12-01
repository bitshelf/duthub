//! Native Windows verification that `duthub_core::process::RealProcessRunner`
//! spawns background tools without creating or inheriting a visible console.

#![cfg(windows)]

use std::time::Duration;

use duthub_core::process::{ProcessRunner, RealProcessRunner};

fn is_fake_tool_mode() -> bool {
    std::env::args()
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--exact")
}

#[test]
fn fake_tool_console_state() {
    if !is_fake_tool_mode() {
        return;
    }
    assert!(
        duthub_platform::window::current_process_console_is_hidden_and_detached(),
        "background tool must not display or inherit a visible console window"
    );
}

#[test]
#[cfg_attr(miri, ignore = "spawns a native Windows child process")]
fn runner_starts_windows_tools_without_a_console() {
    let exe = std::env::current_exe().expect("current_exe");
    let args = vec![
        "fake_tool_console_state".to_owned(),
        "--exact".to_owned(),
        "--test-threads=1".to_owned(),
    ];
    let result = RealProcessRunner
        .run(&exe, &args, Duration::from_secs(10))
        .expect("should launch background tool and collect output");
    assert_eq!(result.exit_code, Some(0), "{}", result.stdout);
}
