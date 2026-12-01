# Duthub

Cross-platform DUT (Device Under Test) workbench with a headless Rust daemon (`duthubd`), thin GPUI desktop client (`duthub`), minimal terminal client (`duthub-tui`), pure-Rust SSH remote transport, first-class `DutNode` topology modeling, MCP/A2A integration, and Divan/CodSpeed performance benchmarks.

## Key Capabilities

- **Headless Daemon + Thin Clients**: `duthubd` owns all serial sessions, recording, relays, OpenOCD, HID, capture, MCP/A2A servers, and hosted Goose Agents. Closing or restarting the GUI or TUI never interrupts active sessions.
- **Zero-TCP Remote Management (Windows ↔ Linux)**: Connect from Windows or Linux clients to remote Linux or Windows `duthubd` servers over pure-Rust SSH (`russh` → `duthubd bridge`) with key or password auth, TOFU host-key verification, and automatic POSIX/cmd/PowerShell shell detection.
- **Static Linux Server Binaries**: Cross-compile `duthubd` for `aarch64-unknown-linux-musl` with zero glibc dependencies (`scripts/cross-aarch64.sh`) and deploy idempotently (`scripts/deploy-linux-server.sh`).
- **`DutNode` Aggregation**: Bind UART + Relay + OpenOCD + HID + ADB/HDC + Media per board with conflict validation and compound recipes (`reboot`, `reboot_into_loader`, `reboot_into_maskrom`).
- **Benchmarks with Allocation Profiling**: `duthub-bench` uses `codspeed-divan-compat` + `divan::AllocProfiler::system()` to track latency and heap allocations on serial/VT100, garble detection, NDJSON codec, highlight search, config validation, and IPC round-trip hot paths.

## Quick Start

```bash
# Run full workspace regression gate (fmt + clippy pedantic + tests)
bash scripts/regression

# Include live GPUI desktop + real duthubd IPC self-test
bash scripts/regression --desktop-self-test

# Launch minimal TUI client against a local or remote SSH duthubd
cargo run -p duthub-tui -- --target ssh://user@192.168.1.105

# Run Divan hot-path benchmarks with allocation profiling
cargo bench -p duthub-bench --bench hot_paths -- --max-time 0.5
cargo bench -p duthub-bench --bench ipc_throughput -- --max-time 0.5
```

## Documentation

See [docs/README.md](docs/README.md) for architecture, data model, wire protocol, and security documentation.
