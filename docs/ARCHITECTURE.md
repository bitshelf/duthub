# Architecture

Duthub splits hardware/protocol execution from presentation into a headless daemon (`duthubd`) and interchangeable thin clients (`apps/desktop` and `apps/duthub-tui`).

## High-Level Topology

```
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
          | duthub-agent   | duthub-sandbox | transfer|
          +-------------------------------------------+
```

## Enforced Invariants

Verified mechanically on both `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu` by `apps/desktop/tests/dependency_graph.rs` and `apps/desktop/tests/architecture_invariants.rs`:

1. **GPUI confinement**: Only `apps/desktop` depends on `gpui-kit`. No library crate, `duthubd`, or `duthub-tui` may reach `gpui*`.
2. **Thin clients**: Neither `duthub-desktop` nor `duthub-tui` depends on `duthub-headless`, `duthubd`, `duthub-device`, `duthub-control`, `duthub-flash`, `duthub-adb`, `duthub-media`, `duthub-openocd`, `duthub-hid`, `duthub-mcp`, `duthub-a2a`, `duthub-agent`, `duthub-sandbox`, `duthub-tooldown`, or `duthub-transfer`.
3. **FFI isolation**: Every crate under `crates/*` and every `apps/*` root enforces `#![forbid(unsafe_code)]`. All `unsafe` FFI is confined strictly to `platform/duthub-platform/src/win32/` with adjacent `// SAFETY:` comments.
4. **Companion vs. standalone lifecycle**: `duthub` spawns its companion `--daemon` detached with `--parent-pid` *before* joining the UI's Windows Job Object, so normal Tray Quit and abnormal UI crashes/kills both trigger a graceful 9-step hardware shutdown (relays OFF, logs flushed, child processes reaped, `daemon.json` removed). Standalone `duthubd` and SSH `bridge` daemons run without `--parent-pid` and remain alive across client disconnects.
5. **Target-scoped remote control**: When connected to a remote Linux or Windows `duthubd` over SSH, all DUT settings, hardware actions, MCP listeners, and hosted Agent sessions run on that remote server. Only `Settings -> Remote Hosts` edits client-local `hosts.json`.
6. **Static Linux deployment**: `scripts/cross-aarch64.sh` builds a statically linked `aarch64-unknown-linux-musl` `duthubd` binary with zero glibc or shared library dependencies.
