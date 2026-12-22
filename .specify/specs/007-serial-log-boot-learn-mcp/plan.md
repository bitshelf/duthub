# Implementation Plan: Serial Log Persistence, Boot Learning Fix, `list_com_ports` & Prompt-Aware `serial_exec`

## Architecture & Component Changes

| Layer / Crate | Key Changes | Legacy Removals |
| --- | --- | --- |
| `crates/duthub-core` | Add `SerialConfig.disable_log_persistence` (`skip_serializing_if = "is_false"`). Replace minimal `SerialPortInfo` with enriched struct (`kind`, `manufacturer`, `product`, `serial_number`, `usb_vid`, `usb_pid`, `status`, `vid_pid()`), add `SerialPortKind`, `SerialPortStatus`. | Old 2-field `SerialPortInfo` |
| `crates/duthub-proto` | Enrich `PortInfoDto` with optional camelCase metadata. | None |
| `crates/duthub-device` | Update `SerialLogOptions` + `LogMsg::SetLogMode` + `SessionLogWriter::set_log_mode` with `enabled: bool`. Fix `boot_reference::learn` nested Tokio runtime panic via `device.runtime.block_on`, add `POST_BOUNDARY_SETTLE`, `Lagged` & transient disconnect handling, CR normalization, ANSI CSI skipping, KMP matching, expanded anchors. Add enriched `available_ports`, non-destructive `probe_port_status`, `ports_hint`. | `session_log_enabled`, `with_session_logging`, `set_session_logging`, `LogMsg::SetBootReference`, `SessionLogWriter::set_boot_reference`, `DeviceService::apply_boot_reference` |
| `crates/duthub-headless` | `boot_learning::record_learned_reference` sets `split_logs = true` and optional `reference_similarity`. `DaemonCore::start_boot_learning` rejects `disable_log_persistence == true` and applies live `SerialLogOptions`. `apply_duts_side_effects` pushes per-DUT `enabled`/`split`. `LiveMcpState::discover_com_ports` delegates to `DeviceService::list_ports_with_status`. | `.with_session_logging(true)` |
| `apps/duthubd` | `Method::SessionOpen` applies per-DUT `enabled`/`split`. `Method::PortsList` maps enriched metadata (`probeStatus` optional, default `false` for fast UI refresh). | None |
| `crates/duthub-mcp` | Add `src/prompt.rs` (tail-anchored prompt regex, sub-prompt detection, pager stripping, output cleanup). Add read-only `list_com_ports` to `PLAN_TOOL_NAMES` (14 tools) with annotations & DUT-scoped isolation. Extend `serial_exec` with `waitForPrompt`, `promptRegex`, `autoPage`, `raw`, `wake`, `commands`. Sync `skill.rs`. | `SerialExecArgs.trigger_reset` (`triggerReset`) |
| `apps/desktop` | Inline editable `dut-name` in Connection & Create headers. Move `splitLogs` / boot reference / learning controls + new `opt-disable-serial-log-disk` into `serial_panel`. Update `zh-CN.json` & `en-US.json` and GPUI tests. | Standalone `serial_logs_panel` (#8), `dut-name` inside `serial_panel` |
| `skills/duthub` & `.specify/specs` | Update `SKILL.md`, `tools-and-errors.md`, `recipes.md`, `002/data-model.md`, `003/spec.md`, `003/contracts/{ipc-wire-v1.md,mcp-tools.md}`, `README.md`. | `triggerReset` doc references |

## Verification Strategy

- `cargo test -p duthub-core --test roundtrip --test dut_node`
- `cargo test -p duthub-proto`
- `cargo test -p duthub-device`
- `cargo test -p duthub-headless`
- `cargo test -p duthub-mcp`
- `cargo test -p duthub-desktop`
- `bot-gate run` + `cargo bin typos` + `cargo bin lychee` + `cargo xtask check` + `cargo test --workspace --all-features`
