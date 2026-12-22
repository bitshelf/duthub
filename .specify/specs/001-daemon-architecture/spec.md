# Baseline Specification: Daemon & Thin-Client Architecture

**Feature ID / Directory**: `.specify/specs/001-daemon-architecture/`

**Status**: Baseline (source-verified)

**Owning Crates**: `apps/duthub`, `apps/duthubd`, `apps/desktop`, `apps/duthub-tui`, `crates/duthub-headless`, `crates/duthub-ipc`, `crates/duthub-remote`, `platform/duthub-platform`

## Overview & Boundaries

- **Responsibilities**: Splits hardware/protocol execution from UI presentation into a headless daemon (`duthubd` backed by `crates/duthub-headless`) and interchangeable thin clients (`apps/desktop` using GPUI and `apps/duthub-tui`). The unified executable (`apps/duthub`) dispatches daemon/bridge CLI flags headless without initializing GPUI and launches the GPUI workbench otherwise `[apps/duthub/src/main.rs:18-41]`.
- **Out of Scope**: Wire message formats and MCP tool definitions (see `003-ipc-mcp-contract`), persisted JSON schema fields (see `002-data-model-persistence`), and authentication/sandboxing internals (see `004-security-sandbox`).
- **Topology**:

```text
+---------------------------+        +---------------------------+
|  apps/desktop (GPUI)      |        |  apps/duthub-tui (TUI)    |
|  #![forbid(unsafe_code)]  |        |  #![forbid(unsafe_code)]  |
|  CoreHandle / Remote UI   |        |  Ctrl+B prefix console    |
+-------------+-------------+        +-------------+-------------+
              |                                    |
              +-----------------+------------------+
                                |
          +---------------------+---------------------+
          | Local IPC (duthub-ipc)                    | Remote SSH (duthub-remote)
          | Windows owner-only Named Pipe             | Pure-Rust russh -> `duthubd bridge`
          | Linux 0700 Unix domain socket             | Key / Password / TOFU / Auto Shell
          +---------------------+---------------------+
                                |
                                v
          +-------------------------------------------+
          |           apps/duthubd (Daemon)           |
          |         crates/duthub-headless            |
          +-------------------------------------------+
          | duthub-device  | duthub-control | flash   |
          | duthub-adb     | duthub-media   | openocd |
          | duthub-hid     | duthub-mcp     | a2a     |
          | duthub-agent   | duthub-sandbox | tooldown|
          +-------------------------------------------+
```

## Domain Model & Public Contracts

- **Daemon Invocation Flags**: `apps/duthub/src/main.rs:26-41` routes `daemon`, `--daemon`, `bridge`, `--status`, `--stop`, `--idle-secs`, `--parent-pid`, `--no-protocol-servers`, and `--no-autostart` directly to `duthub_daemon::cli::run_cli`.
- **Ordered 9-Step Shutdown**: `DaemonCore::shutdown` `[crates/duthub-headless/src/core.rs:1979-2044]` executes idempotently via `shut_down.swap(true, AcqRel)`:
  1. Broadcast `DaemonEvent::DaemonStopping`.
  2. Release every active relay hold lease (`self.holds.release_all()`) so channels return OFF.
  3. Stop media recordings and `ffmpeg` subprocesses (`media.stop_all()`).
  4. Stop `OpenOCD` probe sessions (`self.probes.shutdown()`).
  5. Stop hosted Agent sessions (`agents.stop_all()`).
  6. Shut down A2A HTTP listeners.
  7. Refresh final MCP snapshot and shut down MCP HTTP listeners.
  8. Close serial and USB-shell sessions (up to 300 ms drain window) so raw RX/TX logs flush cleanly.
  9. Signal watch thread (up to 300 ms wait) and abort scheduler and device event pump tasks.
- **Ordered DUT Removal Cleanup**: `run_remove_dut` `[crates/duthub-headless/src/cleanup.rs:63-97]` executes `StripMcp` -> `PersistRemoval` -> `StopAndJoin` -> `DeleteA2aToken` -> `DeleteAgentDir`. Failures in the final best-effort steps persist to `<work_dir>/agent/pending-cleanup.json` `[crates/duthub-headless/src/cleanup.rs:118-120]` for retry on subsequent daemon startups.

## User / Caller Scenarios & Testing

### Scenario 1 - Enforced Dependency & Safety Boundaries (Priority: P1)

**Independent Test**: `cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --locked`

**Acceptance Scenarios**:

1. **Given** the workspace crate graph on `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`, **When** `dependency_graph` inspects normal edges via `cargo tree`, **Then**:
   - `gpui-kit`, `gpui-base`, `gpui-component`, `gpui-pre`, and `gpui` are absent from `duthub-core`, `duthub-proto`, `duthub-ipc`, `duthub-remote`, `duthub-headless`, `duthub-platform`, `duthubd`, and `duthub-tui` `[apps/desktop/tests/dependency_graph.rs:61-85]`.
   - `duthub-desktop` and `duthub-tui` do not depend on `duthub-headless`, `duthubd`, `duthub-device`, `duthub-control`, `duthub-flash`, `duthub-adb`, `duthub-media`, `duthub-openocd`, `duthub-hid`, `duthub-mcp`, `duthub-a2a`, `duthub-agent`, `duthub-sandbox`, `duthub-tooldown`, `duthub-transfer`, `ghostty-vt`, `ghostty-vt-sys`, `alacritty_terminal`, `portable-pty`, `axum`, `rmcp`, `tokio-serial`, or `serialport` `[apps/desktop/tests/dependency_graph.rs:88-120]`.
   - Pure library crates never depend on `duthub-platform`, and `duthub-proto`/`duthub-core` remain free of `mio`, `axum`, `reqwest`, `russh`, `gpui-kit`, `duthub-platform`, `ghostty-vt`, `ghostty-vt-sys`, `alacritty_terminal`, `portable-pty`, `serialport`, and `tokio-serial` `[apps/desktop/tests/dependency_graph.rs:123-173]`.
   - `crates/duthub-proto/Cargo.toml` does not declare `tokio` as a direct dependency `[apps/desktop/tests/dependency_graph.rs:171-181]`.
2. **Given** workspace Rust sources, **When** `architecture_invariants` scans `crates/`, `apps/`, and `platform/`, **Then**:
   - Every `crates/*/src/lib.rs` and every `apps/*` root declares `#![forbid(unsafe_code)]` `[apps/desktop/tests/architecture_invariants.rs:82-121]`.
   - Zero `unsafe` keywords exist outside `platform/duthub-platform/src/win32/`, and every `win32/` file containing `unsafe` carries `// SAFETY:` `[apps/desktop/tests/architecture_invariants.rs:124-158]`.
   - `apps/desktop/Cargo.toml` does not directly depend on `windows` `[apps/desktop/tests/architecture_invariants.rs:161-171]`.
   - Zero `#[allow(...)]` or `#![allow(...)]` attributes appear in workspace sources `[apps/desktop/tests/architecture_invariants.rs:174-199]`.

### Scenario 2 - Companion vs. Standalone Daemon Lifecycle (Priority: P1)

**Independent Test**: `cargo test -p duthubd --test parent_exit`

**Acceptance Scenarios**:

1. **Given** interactive desktop startup (`apps/desktop`), **When** it spawns its companion `--daemon` with `--parent-pid`, **Then** it connects/spawns detached **before** joining the UI's Windows Job Object `[apps/desktop/src/app.rs:176]`, so normal Tray Quit and abnormal UI crash/kill both trigger the 9-step graceful shutdown `[apps/duthubd/src/cli.rs:284-305]`.
2. **Given** standalone `duthubd` or SSH `duthubd bridge` invoked without `--parent-pid`, **When** a thin client disconnects, **Then** the daemon stays alive across client disconnects `[apps/duthubd/src/cli.rs:177]`.

### Scenario 3 - Target-Scoped Remote Control & Static Linux Deployment (Priority: P2)

**Acceptance Scenarios**:

1. **Given** a client connected to a remote `duthubd` over SSH (`duthub-remote` -> `duthubd bridge`), **When** DUT settings, hardware actions, MCP listeners, or hosted Agent sessions run, **Then** they execute strictly on that remote daemon; only client-local Remote Hosts settings edit `hosts.json`.
2. **Given** `scripts/cross-aarch64.sh` on CI, **When** cross-compiling `duthubd`, **Then** it produces a statically linked `aarch64-unknown-linux-musl` binary `[.github/workflows/crate-compile.yml:60-75]`.

## Requirements

- **FR-001**: System MUST keep `gpui*` strictly confined to `apps/desktop` `[apps/desktop/tests/dependency_graph.rs:61-85]`.
- **FR-002**: Thin clients (`apps/desktop`, `apps/duthub-tui`) MUST communicate with `duthubd` solely through `duthub-ipc` or `duthub-remote` using `duthub-proto` `[apps/desktop/tests/dependency_graph.rs:88-118]`.
- **FR-003**: `duthub-daemon` MUST execute the 9-step ordered shutdown at most once per process (`shut_down.swap`) `[crates/duthub-headless/src/core.rs:1979-1982]`.
- **FR-004**: `duthub` MUST spawn its companion daemon with `--parent-pid` prior to Job Object enrollment `[apps/desktop/src/app.rs:176]`.
- **FR-005**: DUT removal MUST abort before stopping actors if stripping MCP or persisting removal fails `[crates/duthub-headless/src/cleanup.rs:70-76]`.

## Error & Failure Semantics

| Scenario | Behavior | Source Ref |
| --- | --- | --- |
| Invalid `--parent-pid` integer | CLI returns error without starting daemon | `apps/duthubd/src/cli.rs:85-92` |
| `strip_mcp` fails during DUT removal | Aborts removal immediately; actors keep running | `crates/duthub-headless/src/cleanup.rs:70-72` |
| `delete_a2a_token` / `delete_agent_dir` fails | Marked incomplete, warning returned, appended to `pending-cleanup.json` | `crates/duthub-headless/src/cleanup.rs:80-95` |
| Watch thread blocked in multi-second probe on shutdown | Bounded 300 ms wait avoids blocking daemon exit | `crates/duthub-headless/src/core.rs:2033-2043` |

## Non-Functional Constraints

- **Platform Matrix**: Windows 11 Build 26100+ (native PSEC 1.1+), Linux glibc (`x86_64-unknown-linux-gnu`), static Linux musl (`aarch64-unknown-linux-musl`).
- **Build Target**: Workspace artifacts stay inside repository `target/` (except constrained Linux hosts `/var/tmp/duthub-target`).

## Success Criteria

- **SC-001**: `dependency_graph` and `architecture_invariants` pass on Windows and Linux CI jobs.
- **SC-002**: `apps/duthubd/tests/parent_exit.rs` verifies companion teardown on parent exit.
- **SC-003**: `linux-aarch64-musl` CI job builds static `duthubd` cleanly.

## Known Debt & Deviations

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `ARCH-DEBT-01` | Medium | `duthub-transfer` wiring | `crates/duthub-transfer` implements a standalone tus 1.0.0 receiver (`salvo-tus`) with auth/isolation/reject-path tests, but is **not yet depended on or wired** by `duthub-headless` or `duthubd` (HTTP tus uploads in production currently live in `crates/duthub-mcp/src/http_transfer.rs`). Verified via `cargo metadata` and workspace grep. | Open |
| `ARCH-DEBT-02` | Medium | `duthub-flash` multi-tool lifecycle | `crates/duthub-flash` currently centers on `FlashTester` allowlist probing and single-path preset wiring (`crates/duthub-flash/src/lib.rs:22-35`); full multi-adapter job persistence/cancellation remains planned (from local `ARCHITECTURE_REVIEW.md`). | Open |

## Open Clarifications

- `[NEEDS CLARIFICATION: Confirm whether crates/duthub-transfer will replace crates/duthub-mcp/src/http_transfer.rs or remain an optional standalone receiver binary.]`
