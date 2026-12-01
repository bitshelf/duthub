# Architecture Plan: Daemon & Thin-Client Architecture

**Directory**: `.specify/specs/001-daemon-architecture/` | **Spec**: [spec.md](./spec.md)

## Summary

Documents the actual 26-crate workspace topology, dependency invariants, FFI isolation inventory, and CI verification matrix verified from `cargo metadata --no-deps` (`.specify/tmp/crates-topology.json`).

## Technical Context

- **Workspace**: 26 Cargo members, Edition `2024`, MSRV `1.100`, pinned `nightly-2026-11-26`, default member `apps/duthub`.
- **Targets**: `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`.
- **CI Workflows**: `.github/workflows/crate-compile.yml` runs `windows`, `linux-native`, and `linux-aarch64-musl`.

## Crate & Dependency Boundaries (26 Members)

Verified from `cargo metadata --no-deps --format-version 1`:

| Crate | Targets | Normal Internal Deps | Dev Internal Deps |
| --- | --- | --- | --- |
| `duthub` (`apps/duthub`) | bin, build | `duthub-desktop`, `duthubd` | — |
| `duthub-desktop` (`apps/desktop`) | bin, build, lib, test | `duthub-core`, `duthub-ipc`, `duthub-platform`, `duthub-proto`, `duthub-remote` | — |
| `duthub-tui` (`apps/duthub-tui`) | bin | `duthub-core`, `duthub-ipc`, `duthub-proto`, `duthub-remote` | — |
| `duthubd` (`apps/duthubd`) | bin, lib, test | `duthub-core`, `duthub-headless`, `duthub-ipc`, `duthub-platform`, `duthub-proto` | — |
| `duthub-headless` | lib, test | `duthub-a2a`, `duthub-adb`, `duthub-agent`, `duthub-control`, `duthub-core`, `duthub-device`, `duthub-flash`, `duthub-hid`, `duthub-mcp`, `duthub-media`, `duthub-openocd`, `duthub-sandbox`, `duthub-tooldown` | — |
| `duthub-platform` (`platform/`) | lib, test | `duthub-core`, `duthub-hid` | — |
| `duthub-ipc` | lib | `duthub-core`, `duthub-proto` | — |
| `duthub-remote` | lib, test | `duthub-core`, `duthub-ipc`, `duthub-proto` | `duthub-headless`, `duthubd` |
| `duthub-proto` | lib | `duthub-core` | — |
| `duthub-core` | build, lib, test | — | — |
| `duthub-a2a` | lib, test | `duthub-core`, `duthub-mcp` | — |
| `duthub-agent` | lib | `duthub-core`, `duthub-mcp`, `duthub-sandbox`, `duthub-tooldown` | — |
| `duthub-mcp` | bin, lib, test | `duthub-core` | — |
| `duthub-media` | lib | `duthub-adb`, `duthub-core`, `duthub-tooldown` | — |
| `duthub-openocd` | lib | `duthub-core`, `duthub-tooldown` | — |
| `duthub-control` | lib, test | `duthub-core` | `duthub-device` |
| `duthub-device` | lib, test | `duthub-core` | — |
| `duthub-adb` | lib | `duthub-core` | — |
| `duthub-flash` | lib | `duthub-core` | — |
| `duthub-hid` | lib | `duthub-core` | — |
| `duthub-tooldown` | lib, test | `duthub-core` | — |
| `duthub-transfer` | example, lib, test | `duthub-core` | — |
| `duthub-sandbox` | lib, test | — | — |
| `duthub-bench` | bench, lib | `duthub-core`, `duthub-device` | `duthub-ipc`, `duthub-proto` |
| `duthub-devtools` (`tools/`) | bin | — | — |
| `xtask` (`tools/xtask`) | bin | — | — |

Note: `duthub-remote` dev-depends on `duthub-headless` and `duthubd` purely for integration testing; normal builds of thin clients never pull daemon or hardware crates.

## Ownership, Concurrency & Resource Model

- **Daemon ownership**: `DaemonCore` owns device actors, relay hold leases, media capture managers, OpenOCD probes, hosted agents, MCP/A2A HTTP listeners, and the scheduler/watch loops `[crates/duthub-headless/src/core.rs:1979-2044]`.
- **Companion exit**: `apps/desktop/src/app.rs:176` spawns `duthub --daemon --parent-pid <pid>` detached before joining the UI Windows Job Object so graceful shutdown completes before OS process termination.
- **Shutdown bounds**: Serial session close and watch thread join each wait up to 300 ms so hung external probes never wedge daemon exit.

## Unsafe & FFI Inventory

All `crates/*` and `apps/*` enforce `#![forbid(unsafe_code)]`. All `unsafe` tokens reside strictly inside `platform/duthub-platform/src/win32/` (11 files, line-match counts via scan):

| File | `unsafe` matches | Purpose |
| --- | ---: | --- |
| `platform/duthub-platform/src/win32/tray.rs` | 81 | Win32 system tray icon / message window FFI |
| `platform/duthub-platform/src/win32/hid.rs` | 13 | Windows HID enumeration & I/O |
| `platform/duthub-platform/src/win32/clipboard.rs` | 11 | Win32 clipboard image/text access |
| `platform/duthub-platform/src/win32/process.rs` | 8 | Win32 process creation/tree helpers |
| `platform/duthub-platform/src/win32/parent.rs` | 6 | Parent-process handle wait watcher |
| `platform/duthub-platform/src/win32/pipe.rs` | 6 | Owner-only DACL named pipe security |
| `platform/duthub-platform/src/win32/job.rs` | 4 | Windows Job Object assignment |
| `platform/duthub-platform/src/win32/single_instance.rs` | 4 | Single-instance mutex guard |
| `platform/duthub-platform/src/win32/mod.rs` | 3 | Module exports & shared helpers |
| `platform/duthub-platform/src/win32/console_probe.rs` | 1 | Console attachment probe |
| `platform/duthub-platform/src/win32/window.rs` | 1 | Window handle utility |

Every `win32/` file containing `unsafe` is verified to carry `// SAFETY:` comments by `apps/desktop/tests/architecture_invariants.rs:150-156`.

## Testing & Verification Strategy

- `cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --locked`
- `cargo test -p duthubd --test parent_exit`
- `cargo xtask check`
- `bot-gate run fmt clippy arch-invariants`
- CI: `.github/workflows/crate-compile.yml` (`windows`, `linux-native`, `linux-aarch64-musl`).

## Constitution Check

| Section | Status | Notes |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | Enforced mechanically on Windows & Linux |
| §2 Quality Gates & SDD | Pass | Dual gate (`xtask check` + `bot-gate`) active |
| §3 Errors, English & i18n | Pass | English diagnostics across workspace |
| §4 Ownership, Concurrency & Anti-Bloat | Partial | `duthub-transfer` standalone crate pending runtime wiring (`ARCH-DEBT-01`) |
| §5 Naming, Imports & Zero `#[allow]` | Pass | Zero `#[allow(...)]` enforced statically |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | Strictly confined to `platform/duthub-platform/src/win32/` |
| §7 Contracts, Licensing & Sync | Pass | `NOTICE` and `licenses.rs` maintained |

## Incremental Normalization

1. Decide and complete `ARCH-DEBT-01`: wire `duthub-transfer` into `duthub-headless` or consolidate with `duthub-mcp/src/http_transfer.rs`.
2. Track `ARCH-DEBT-02` as a dedicated spec when adding a second flashing tool adapter.
