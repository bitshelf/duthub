# Tasks: Serial Log Persistence, Boot Learning Fix, `list_com_ports` & Prompt-Aware `serial_exec`

- [x] T001 Create `.specify/specs/007-serial-log-boot-learn-mcp/{spec.md,plan.md,tasks.md}` and update baseline specs `002`, `003`, `README.md`
- [x] T002 Add `SerialConfig.disable_log_persistence` and enriched `SerialPortInfo` / `SerialPortKind` / `SerialPortStatus` in `duthub-core` and update all `SerialConfig` literals
- [x] T003 Add enriched `PortInfoDto` in `duthub-proto`
- [x] T004 Update `SessionLogWriter`, `LogMsg::SetLogMode`, `SerialLogOptions`, and `DeviceService` for per-DUT disk persistence and delete legacy global session-logging / `apply_boot_reference` paths
- [x] T005 Fix `boot_reference::learn` (remove nested Tokio runtime, add settle/lag/disconnect/CR resilience), ANSI-safe KMP `BootReference::partition`, expanded anchors, and regression tests
- [x] T006 Implement enriched port discovery, and non-destructive status probing in `duthub-device/src/real.rs` and `DeviceService`
- [x] T007 Update `boot_learning`, `DaemonCore`, and `apps/duthubd` (`SessionOpen`, `PortsList`, `start_boot_learning`, `apply_duts_side_effects`) + tests
- [x] T008 Add `crates/duthub-mcp/src/prompt.rs`, register read-only `list_com_ports` (14th Plan tool), enhance `serial_exec`, remove `triggerReset`, update `skill.rs` / `skills/duthub/`, and update/add MCP tests
- [x] T009 Restructure desktop Connection header (`dut-name`), consolidate `serial_panel` (remove `serial_logs_panel`, add `opt-disable-serial-log-disk` + coupled splitting UI), update `zh-CN.json` / `en-US.json`, and update GPUI tests
- [x] T010 Self-audit against `rb-review` checklist, check zero `todo!()`, run targeted tests, `bot-gate run`, `typos`, `lychee`, `cargo xtask check`, and `cargo test --workspace --all-features`
