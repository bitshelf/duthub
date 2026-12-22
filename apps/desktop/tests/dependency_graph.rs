//! Dual-target workspace dependency graph invariants enforced via `cargo tree`.
//!
//! Guards the core architectural boundaries across both `x86_64-pc-windows-msvc`
//! and `x86_64-unknown-linux-gnu`:
//! - GPUI is strictly confined to `apps/desktop`.
//! - Thin clients (`duthub-desktop`, `duthub-tui`) never depend on hardware,
//!   protocol-server, Agent, or headless-daemon crates.
//! - Pure library crates (`crates/*`) never depend on `duthub-platform`.
//! - `duthub-proto` and `duthub-core` remain runtime- and UI-free.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

const TARGETS: &[&str] = &["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"];

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn normal_dependencies(package: &str, target: &str) -> BTreeSet<String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let output = Command::new(cargo)
        .current_dir(workspace_root())
        .args([
            "tree", "-p", package, "--edges", "normal", "--target", target, "--prefix", "none",
            "--format", "{p}",
        ])
        .output()
        .expect("spawn cargo tree");
    assert!(
        output.status.success(),
        "cargo tree failed for {package} ({target}):\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

fn assert_none_present(package: &str, target: &str, deps: &BTreeSet<String>, forbidden: &[&str]) {
    let hits: Vec<&&str> = forbidden
        .iter()
        .filter(|name| deps.contains(**name))
        .collect();
    assert!(
        hits.is_empty(),
        "dependency invariant violated for '{package}' on target '{target}': forbidden crates present: {hits:?}"
    );
}

#[test]
fn gpui_is_strictly_confined_to_desktop_app() {
    let non_gpui_packages = [
        "duthub-core",
        "duthub-proto",
        "duthub-ipc",
        "duthub-remote",
        "duthub-headless",
        "duthub-platform",
        "duthubd",
        "duthub-tui",
    ];
    let gpui_crates = [
        "gpui-kit",
        "gpui-base",
        "gpui-component",
        "gpui-pre",
        "gpui",
    ];
    for target in TARGETS {
        for pkg in non_gpui_packages {
            let deps = normal_dependencies(pkg, target);
            assert_none_present(pkg, target, &deps, &gpui_crates);
        }
    }
}

#[test]
fn thin_clients_never_depend_on_hardware_daemon_or_protocol_crates() {
    let forbidden_for_clients = [
        "duthub-headless",
        "duthubd",
        "duthub-device",
        "duthub-control",
        "duthub-flash",
        "duthub-adb",
        "duthub-media",
        "duthub-openocd",
        "duthub-hid",
        "duthub-mcp",
        "duthub-a2a",
        "duthub-agent",
        "duthub-sandbox",
        "duthub-tooldown",
        "duthub-transfer",
        "ghostty-vt",
        "ghostty-vt-sys",
        "alacritty_terminal",
        "portable-pty",
        "axum",
        "rmcp",
        "tokio-serial",
        "serialport",
    ];
    for target in TARGETS {
        for client in ["duthub-desktop", "duthub-tui"] {
            let deps = normal_dependencies(client, target);
            assert_none_present(client, target, &deps, &forbidden_for_clients);
        }
    }
}

#[test]
fn library_crates_never_depend_on_platform_and_proto_core_stay_pure() {
    let pure_crates = [
        "duthub-core",
        "duthub-proto",
        "duthub-ipc",
        "duthub-remote",
        "duthub-device",
        "duthub-control",
        "duthub-flash",
        "duthub-adb",
        "duthub-media",
        "duthub-openocd",
        "duthub-hid",
        "duthub-sandbox",
        "duthub-transfer",
        "duthub-mcp",
        "duthub-a2a",
        "duthub-agent",
        "duthub-tooldown",
        "duthub-headless",
    ];
    for target in TARGETS {
        for pkg in pure_crates {
            let deps = normal_dependencies(pkg, target);
            assert_none_present(pkg, target, &deps, &["duthub-platform"]);
        }

        // Pure wire & domain crates must stay free of async I/O reactors (`mio`),
        // HTTP servers, SSH, GPUI, PTY, and OS FFI.
        for pure in ["duthub-proto", "duthub-core"] {
            let deps = normal_dependencies(pure, target);
            assert_none_present(
                pure,
                target,
                &deps,
                &[
                    "mio",
                    "axum",
                    "reqwest",
                    "russh",
                    "gpui-kit",
                    "duthub-platform",
                    "ghostty-vt",
                    "ghostty-vt-sys",
                    "alacritty_terminal",
                    "portable-pty",
                    "serialport",
                    "tokio-serial",
                ],
            );
        }

        // `duthub-proto` must never declare `tokio` as a direct dependency.
        let proto_manifest =
            std::fs::read_to_string(workspace_root().join("crates/duthub-proto/Cargo.toml"))
                .expect("read duthub-proto/Cargo.toml");
        assert!(
            !proto_manifest.lines().any(|line| {
                let t = line.trim();
                t.starts_with("tokio ") || t.starts_with("tokio=") || t.starts_with("tokio.")
            }),
            "duthub-proto/Cargo.toml must not directly depend on tokio"
        );
    }
}
