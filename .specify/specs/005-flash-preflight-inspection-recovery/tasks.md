# Tasks: Flash Preflight & Needs-Inspection Recovery

**Input**: Design documents from `.specify/specs/005-flash-preflight-inspection-recovery/`

**Prerequisites**: `spec.md`, `plan.md`

**Execution Discipline**: Follow **Spec → Test → Code**.

---

## Phase 1: Specification (Spec-First)

- [x] T001 Author `spec.md`, `plan.md`, and `tasks.md` under `.specify/specs/005-flash-preflight-inspection-recovery/`

## Phase 2: Core Lease Events, Inspection Alert & CLI

- [x] T002 [S3] Add `inspection_op`, `LeaseChangeEvent`, `LeaseChangeCallback`, and lock-free post-drop emission in `crates/duthub-core/src/lease.rs` + unit tests
- [x] T003 [S3] Add `AlertCode::NeedsInspection` in `crates/duthub-core/src/alerts.rs` + unit test
- [x] T004 [S3] Add `protected_op`/`inspection_op` to `LeaseStatusDto` and `ServerEvent::LeaseChanged` in `crates/duthub-proto/src/{dto.rs,lib.rs}` + roundtrip test
- [x] T005 [S3] Update `LeaseView` and wire `DaemonEvent::LeaseChanged` + `AlertSource::Flash` inspection alert/withdrawal in `crates/duthub-headless/src/{ops.rs,core.rs}` + test
- [x] T006 [S4] Update `apps/duthubd/src/{server.rs,cli.rs}` and `apps/duthub/src/main.rs` for `LeaseChanged`, `LeaseResolveInspection` reply, and `--resolve-inspection <dut-id>` + CLI test

## Phase 3: MCP Flash Preflight & Classification

- [x] T007 [S1][S2] Add `parse_rockusb_modes`, `is_non_destructive_flash_failure`, `is_pre_spawn_flash_error`, `flash_list` preflight, and updated hints in `crates/duthub-mcp/src/server.rs` + unit tests
- [x] T008 [S2] Update `NeedsInspection` hint text in `crates/duthub-mcp/src/http_transfer.rs` and `crates/duthub-mcp/locales/{zh-CN,en-US}.json`
- [x] T009 [S1][S2] Extend `crates/duthub-mcp/tests/transfer_and_flash_e2e.rs` covering no-Loader preflight, TOCTOU non-destructive failure, and genuine mid-flash fault

## Phase 4: Desktop UX & Non-Silent Serial Write Feedback

- [x] T010 [S5] Surface async `SessionWrite` failures via `CoreHandle::take_serial_write_error` in `apps/desktop/src/core_handle.rs`
- [x] T011 [S3][S4][S5] Handle `LeaseChanged`, `resolve_inspection`, serial write error toast, alert dialog recover button, tab/home lock indicators in `apps/desktop/src/workbench.rs` and `apps/desktop/src/pages/mod.rs`
- [x] T012 [S4][S5] Add persistent terminal lease banner (`terminal-inspection-banner`, `terminal-lease-recover`, `terminal-protected-banner`) and command-dock error reporting in `apps/desktop/src/terminal_panel.rs`
- [x] T013 [S3][S4] Add `AlertCode::NeedsInspection` mapping in `apps/desktop/src/alert_text.rs` and update `apps/desktop/locales/{zh-CN,en-US}.json`
- [x] T014 [S4] Add GPUI UI tests in `apps/desktop/src/gpui_tests.rs` for terminal inspection banner and alert dialog recovery button

## Phase 5: TUI Recovery Support

- [x] T015 [S4] Add `leases`, `TuiAction::ResolveInspection` (`Ctrl+B s`), `LeaseChanged` handling, and locked UI indicator in `apps/duthub-tui/src/{app.rs,ui.rs,main.rs}` + tests

## Phase 6: Spec Sync & Deterministic Gates

- [x] T016 Sync `.specify/specs/README.md`, `003-ipc-mcp-contract/`, `004-security-sandbox/`, and `skills/duthub/` (`docs/API_CONTRACT.md` already migrated to `003-ipc-mcp-contract/`)
- [x] T017 Check zero `todo!()` in workspace source
- [x] T018 Run `cargo bin typos --force-exclude --config .config/typos.toml` and `lychee`
- [x] T019 Run `bot-gate config validate bot-gate.toml` and `bot-gate run fmt clippy arch-invariants`
- [x] T020 Run `cargo xtask check`, `cargo test --workspace --all-features`, and `cargo xtask self-test`
