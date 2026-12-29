# Feature Specification: Flash Preflight & Protected Exclusion

**Feature ID / Directory**: `.specify/specs/005-flash-preflight-inspection-recovery/`

**Status**: Superseded (`NeedsInspection` and heuristic flash failure classification removed)

**Owning Crates**: `crates/duthub-core`, `crates/duthub-proto`, `crates/duthub-headless`, `crates/duthub-mcp`, `apps/duthubd`, `apps/duthub`, `apps/desktop`, `apps/duthub-tui`

**Input**: Originally created to eliminate false `needs_inspection` locks during `flash_update`. Subsequently superseded after removing `LeasePhase::NeedsInspection`, `AlertCode::NeedsInspection`, `lease.resolve_inspection`, `duthubd --resolve-inspection`, and heuristic flash failure classification.

## Overview & Boundaries

- **Retained Behaviors**:
  - Preflight download-mode device presence and target selection via `flash_list` before `flash_update` enters `LeasePhase::Protected`.
  - `LeasePhase::Protected` flash mutual exclusion with RAII `ProtectedFlashGuard` guaranteeing clean `Protected -> Free` exit on completion, failure, or error.
  - Real-time lease phase push (`ServerEvent::LeaseChanged` / `DaemonEvent::LeaseChanged`) invoked strictly after dropping the `states` mutex guard.
  - Non-silent surfacing of async serial write denials from `duthubd` in the desktop UI (while normal `Protected` operations keep their passive banner/suppression behavior).
  - Stateless `FlashDriver` execution excluding driver-defined non-BootROM gadgets and failing closed with `FLASH_DEVICE_NOT_IN_DOWNLOAD`, `FLASH_AMBIGUOUS_DEVICE`, `FLASH_TARGET_NOT_FOUND`, or `FLASH_PREFLIGHT_FAILED` before entering `Protected`.
- **Removed Behaviors**:
  - `LeasePhase::NeedsInspection`, `LeaseStatus.inspection_op`, `LeaseStatusDto.inspectionOp`, and `AlertCode::NeedsInspection`.
  - Heuristic flash failure classification (pre-spawn markers / non-destructive output regexes) and `needsInspection` MCP response field.
  - `lease.resolve_inspection` IPC method, TUI `Ctrl+B s` recovery action, desktop "Mark safe & recover" controls, and `duthubd --resolve-inspection <dutId>`.
- **Out of Scope**:
  - Changing firmware flashing executables or adding shell interpolation.
  - Client-side speculative dropping of keystrokes based on cached lease state (`duthubd` remains the single source of truth).
- **Upstream Callers / Downstream Dependencies**: MCP clients call `flash_list` / `flash_update`; thin clients (`apps/desktop`, `apps/duthub-tui`) receive `ServerEvent::LeaseChanged`.

## Domain Model & Public Contracts

- `LeasePhase`: `Free` | `Held` | `Protected` (`free` | `held` | `protected`).
- `LeaseStatus` / `LeaseStatusDto` / `ControlStatusDto`: carry optional `protectedOp` (`Option<String>`) and `temporary` (`bool`, omitted when `false`); `LeaseStatus` and `ControlStatusDto` also carry optional `protectedFile` (`Option<String>`).
- `LeaseChangeEvent` + `ControlLeaseManager::set_change_callback`: emitted strictly after dropping the `states` mutex guard.
- `ServerEvent::LeaseChanged { lease: LeaseStatusDto }` (wire event `"lease_changed"`).
- `DaemonEvent::LeaseChanged { lease: LeaseView }`.
- `flash_update` response reports factual `ok`, `exitCode`, `elapsedMs`, `stdout`, `stderr`, `driver`, `targetId`, `selectionSource`, `waitedMs`, `leaseReleasedAfterProtected`, and `nextActionHint` so the Agent decides whether to retry, switch image, or escalate via `notify_user`.

## User / Caller Scenarios & Testing

### Scenario 1 - `flash_update` Preflight Without Download-Mode Device (Priority: P1)

**Independent Test**: `cargo test -p duthub-mcp --test transfer_and_flash_e2e`

**Acceptance Scenarios**:

1. **Given** a DUT whose `flash_list` returns no download-mode device (e.g. `"List of rockusb connected(0)"`), **When** an Agent calls `flash_update(dutId=..., fileId=..., leaseId=...)`, **Then** it fails immediately with coded error `-32000`, `data.kind = "precondition"`, `data.code = "FLASH_DEVICE_NOT_IN_DOWNLOAD"`, capability-aware `hint`, does NOT call the flash backend, does NOT enter `Protected`, and preserves the explicit `leaseId`.
2. **Given** `flash_list` itself errors (missing preset or executable), **When** `flash_update` runs, **Then** it fails with `FLASH_PREFLIGHT_FAILED` without locking the DUT.

### Scenario 2 - Clean `Protected -> Free` Exit on Flash Faults (Priority: P1)

**Independent Test**: `cargo test -p duthub-mcp --lib --test transfer_and_flash_e2e`

**Acceptance Scenarios**:

1. **Given** `flash_update` exits non-zero (whether from TOCTOU disconnect or mid-flash failure) or errors, **When** `ProtectedFlashGuard` drops, **Then** `exit_protected(dut_id)` unconditionally transitions the DUT from `Protected` back to `Free`, omits `needsInspection`, and returns factual `exitCode`, `stdout`, `stderr`, `leaseReleasedAfterProtected`, and `nextActionHint`.

### Scenario 3 - Real-Time Lease Push (Priority: P1)

**Independent Test**: `cargo test -p duthub-core --lib lease && cargo test -p duthub-headless --lib`

**Acceptance Scenarios**:

1. **Given** a DUT enters or exits `Protected`, **Then** `ControlLeaseManager` invokes its change callback after releasing the `states` mutex and `DaemonCore` broadcasts `DaemonEvent::LeaseChanged` (`ServerEvent::LeaseChanged`).
2. **Given** a transient GUI control action or manual-control toggle runs, **Then** `LeaseChangeEvent` is emitted after releasing the `states` mutex (including when no DUTs have tracked `DutState` entries yet).

### Scenario 4 - Non-Silent Serial Write Rejection (Priority: P2)

**Acceptance Scenarios**:

1. **Given** a serial write is denied by `duthubd` (e.g. due to another holder), **When** the operator types in the terminal or clicks a quick command, **Then** `CoreHandle` surfaces the error to `Workbench`, and the UI shows a rate-limited localized toast and refreshes lease state.
2. **Given** a DUT is in normal `Protected` state (such as active firmware flashing), **Then** `terminal-protected-banner` communicates the active operation while noisy `serialWriteBlockedProtected` toasts, actor `[lease]` error notes, and background heartbeat probes are suppressed/deferred.

### Edge Cases

- `set_manual_control` toggles must emit a `LeaseChangeEvent` even when no DUTs have tracked `DutState` entries yet.
- Re-entrant `mgr.status(dut)` inside `LeaseChangeCallback` must never deadlock.
- `exit_protected(dut)` never restores the previous lease grant; it returns the DUT to `Free` and grants to the next eligible queued waiter, if any.

## State Machine & Lifecycle

- `Free` -> `Held` -> `Protected` (`protected_op = Some(op)`)
- `Protected` -> `Free` (`protected_op = None`, `protected_file = None`, `lease = None`) unconditionally on completion, failure, or error via `ProtectedFlashGuard` / `exit_protected(dut_id)`.

## Requirements

- **FR-001**: `flash_update` MUST run `flash_list` preflight before entering `LeasePhase::Protected`.
- **FR-002**: `ProtectedFlashGuard` MUST call `exit_protected(dut_id)` on every exit path so a DUT always returns to `Free` when flashing ends or fails.
- **FR-003**: `ControlLeaseManager` change callbacks MUST execute outside the `states` mutex lock.
- **FR-004**: `flash_update` MUST return factual execution diagnostics (`ok`, `exitCode`, `stdout`, `stderr`, `leaseReleasedAfterProtected`, `nextActionHint`) without heuristic failure classification.
- **FR-005**: Desktop UI MUST surface async `SessionWrite` denials instead of dropping them with only a log line, **except** during normal `Protected` operations (such as active firmware flashing), where `terminal-protected-banner` informs the operator and `serialWriteBlockedProtected` toasts, actor `[lease]` error notes, and background heartbeat probes are suppressed/deferred.
- **FR-006**: `flash_list` and `flash_update` MUST execute through the active preset's `FlashDriver` implementation, exclude driver-defined non-BootROM gadgets, select targets statelessly (explicit `targetId` or unique detected download-mode device), and fail closed with `FLASH_DEVICE_NOT_IN_DOWNLOAD`, `FLASH_AMBIGUOUS_DEVICE`, or `FLASH_TARGET_NOT_FOUND` before entering `Protected`. There is no `flash_reboot` tool or implicit cross-action baseline tracker.

## Error & Failure Semantics

| Error Variant / Code | Trigger Condition | Caller Recovery | Panic / `expect` Risk |
| --- | --- | --- | --- |
| `FLASH_DEVICE_NOT_IN_DOWNLOAD` | `flash_list` reports no download-mode device | Enter download mode explicitly (`adb_exec reboot_loader`, `dut_control(action="enter_download")`, or manual), verify via `flash_list`, retry | None |
| `FLASH_PREFLIGHT_FAILED` | `flash_list` failed to run (preset/exe error) | Check flash preset config and executable path; DUT was not locked | None |
| `DUT_PROTECTED` | Active protected op (e.g. `flash_update`) | Wait and poll `dut_status` until `dutState == "ready"` | None |

## Non-Functional Constraints

- **Concurrency & Locking**: `states` mutex is dropped before `on_change` callback invocation; zero locks held across `.await`.
- **Security & Isolation**: No new TCP listeners, zero `unsafe`, `#![forbid(unsafe_code)]` preserved across all touched crates/apps.
- **Backward Compatibility**: All new DTO/model JSON fields are optional (`skip_serializing_if = "Option::is_none"` or `skip_serializing_if = "std::ops::Not::not"`).

## Success Criteria

- **SC-001**: All unit, E2E, GPUI, and TUI tests pass.
- **SC-002**: `cargo bin typos`, `bot-gate run fmt clippy arch-invariants`, `cargo xtask check`, `cargo test --workspace --all-features`, and `cargo xtask self-test` pass.

## Known Debt & Deviations

- `None`

## Open Clarifications

- `None`
