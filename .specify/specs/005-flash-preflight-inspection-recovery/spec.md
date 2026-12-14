# Feature Specification: Flash Preflight & Needs-Inspection Recovery

**Feature ID / Directory**: `.specify/specs/005-flash-preflight-inspection-recovery/`

**Status**: Active

**Owning Crates**: `crates/duthub-core`, `crates/duthub-proto`, `crates/duthub-headless`, `crates/duthub-mcp`, `apps/duthubd`, `apps/duthub`, `apps/desktop`, `apps/duthub-tui`

**Input**: Bug feedback `feedback-1797585294933-needs_inspectionduthubflashDUT-0001.md`: `flash_update` entered `needs_inspection` on a pre-condition failure (no RockUSB device in Loader/MaskROM), the operator had no discoverable "Mark safe & recover" action, and serial writes were silently dropped while the RX prompt stayed visible.

## Overview & Boundaries

- **Responsibilities**:
  - Preflight RockUSB device presence via `flash_list` before `dut_control(action="flash_update")` enters `LeasePhase::Protected`.
  - Classify unambiguous non-destructive flash failures (no RockUSB device / pre-spawn errors) as safe exits so they never escalate into `LeasePhase::NeedsInspection`.
  - Propagate real-time lease phase changes (`LeaseChanged`) and dedicated inspection alerts (`AlertCode::NeedsInspection` under `AlertSource::Flash`) from `ControlLeaseManager` through `DaemonCore` and IPC v1 to connected clients.
  - Expose high-visibility recovery entry points in the desktop terminal banner, alert dialog, tab/home cards, connection footer, TUI, and `duthubd --resolve-inspection <dutId>`.
  - Surface async serial write denials from `duthubd` in the desktop UI instead of silently dropping keystrokes.
- **Out of Scope**:
  - Changing firmware flashing executables or adding shell interpolation.
  - Weakening `NeedsInspection` blocking semantics on genuine mid-flash faults or timeouts.
  - Client-side speculative dropping of keystrokes based on cached lease state (`duthubd` remains the single source of truth).
- **Upstream Callers / Downstream Dependencies**: MCP clients call `dut_control(action="flash_update")`; thin clients (`apps/desktop`, `apps/duthub-tui`) receive `ServerEvent::LeaseChanged` and invoke `lease.resolve_inspection`.

## Domain Model & Public Contracts

- `LeaseStatus.inspection_op` (`Option<String>`, serde `inspectionOp`, `skip_serializing_if = "Option::is_none"`): records the operation that triggered `LeasePhase::NeedsInspection` while keeping `protected_op: None`.
- `LeaseChangeEvent` + `ControlLeaseManager::set_change_callback`: emitted strictly after dropping the `states` mutex guard.
- `AlertCode::NeedsInspection` (emitted under `AlertSource::Flash`, separate from `AlertSource::AgentNotice` dedup windows).
- `LeaseStatusDto`: adds optional camelCase fields `protectedOp` and `inspectionOp`.
- `ServerEvent::LeaseChanged { lease: LeaseStatusDto }` (wire event `"lease_changed"`).
- `DaemonEvent::LeaseChanged { lease: LeaseView }`.
- `duthubd --resolve-inspection <dut-id>` (forwarded by `duthub`).

## User / Caller Scenarios & Testing

### Scenario 1 - `flash_update` Preflight Without Loader/MaskROM (Priority: P1)

**Independent Test**: `cargo test -p duthub-mcp --test transfer_and_flash_e2e`

**Acceptance Scenarios**:

1. **Given** a DUT whose `flash_list` returns no Loader or MaskROM device (e.g. `"List of rockusb connected(0)"`), **When** an Agent calls `dut_control(action="flash_update", fileId=..., leaseId=...)`, **Then** it fails immediately with coded error `-32000`, `data.kind = "precondition"`, `data.code = "FLASH_DEVICE_NOT_IN_LOADER"`, capability-aware `hint`, does NOT call the flash backend, does NOT enter `Protected` or `NeedsInspection`, and preserves the explicit `leaseId`.
2. **Given** `flash_list` itself errors (missing preset or executable), **When** `flash_update` runs, **Then** it fails with `FLASH_PREFLIGHT_FAILED` without locking the DUT.

### Scenario 2 - TOCTOU Non-Destructive vs. Genuine Flash Fault (Priority: P1)

**Independent Test**: `cargo test -p duthub-mcp --lib --test transfer_and_flash_e2e`

**Acceptance Scenarios**:

1. **Given** `flash_list` succeeded with `Mode=Loader` but `flash_update` exits `255` with `"No found any rockusb device,please plug device in!"` and no write-stage markers, **When** `flash_update` finishes, **Then** it returns `ok: false`, `needsInspection: false`, and exits `Protected` safely (`Free`).
2. **Given** `flash_update` exits non-zero after write-stage output (e.g. `"Downloading firmware..."`) or times out (`exitCode: None`), **When** it finishes, **Then** it returns `ok: false`, `needsInspection: true`, locks the DUT in `NeedsInspection`, and explains read-only serial prompt visibility plus real recovery locations in `nextActionHint`.

### Scenario 3 - Real-Time Lease Push & Dedicated Inspection Alert (Priority: P1)

**Independent Test**: `cargo test -p duthub-core --lib lease && cargo test -p duthub-headless --lib`

**Acceptance Scenarios**:

1. **Given** a DUT transitions from `Protected` to `NeedsInspection` via `exit_protected(dut, false)`, **Then** `ControlLeaseManager` invokes its change callback after releasing `states` mutex, `DaemonCore` broadcasts `DaemonEvent::LeaseChanged` (`phase == "needs_inspection"`, `inspection_op == Some(op)`) and pushes `AlertCode::NeedsInspection` under `AlertSource::Flash` (clearing prior `Flash` dedup so it never collides with `AgentNotice` / `notify_user`).
2. **Given** an operator calls `resolve_inspection(dut, true)`, **Then** `inspection_op` is cleared, `AlertResolved(Flash)` is emitted, and `LeaseChanged(free)` is broadcast.

### Scenario 4 - High-Visibility Recovery Entry Points (Priority: P1)

**Independent Test**: `cargo test -p duthub-desktop --lib gpui_tests && cargo test -p duthub-tui`

**Acceptance Scenarios**:

1. **Given** a DUT is in `needs_inspection` with the Connection panel closed, **Then** the terminal tab shows `terminal-inspection-banner` with `terminal-lease-recover` above `terminal-viewport`, tab dot is red, home card highlights the lock with `home-recover-{dutId}`, and the alert dialog displays `alert-recover-inspection` without a mute button.
2. **Given** a TUI client connected to a daemon where the selected DUT is in `needs_inspection`, **Then** the terminal border turns red with `[NEEDS INSPECTION - WRITES BLOCKED · Ctrl+B s recover]` and pressing `Ctrl+B s` emits `TuiAction::ResolveInspection`.
3. **Given** a headless host, **When** an operator runs `duthubd --resolve-inspection <dutId>`, **Then** the daemon resolves the inspection lock over local IPC.

### Scenario 5 - Non-Silent Serial Write Rejection (Priority: P2)

**Acceptance Scenarios**:

1. **Given** a DUT is locked in `needs_inspection` while its serial prompt (`root@debian:/#`) remains visible, **When** the operator types in the terminal or clicks a quick command, **Then** `duthubd` denies the write, `CoreHandle` surfaces the error to `Workbench`, and the UI shows a rate-limited localized toast explaining that writes are intercepted and refreshes lease state.

### Edge Cases

- Entering `NeedsInspection` preserves `LeaseStatus.protected_op == None` while setting `inspection_op == Some(op)`.
- `set_manual_control` toggles must emit a `LeaseChangeEvent` even when no DUTs have tracked `DutState` entries yet.
- `resolve_inspection(dut, false)` is a no-op and must not clear the lock or emit a resolved event.
- Re-entrant `mgr.status(dut)` inside `LeaseChangeCallback` must never deadlock.

## State Machine & Lifecycle

- `Free` -> `Held` -> `Protected` (`protected_op = Some(op)`)
- `Protected` -> `Free` (on `exit_protected(true)` or non-destructive / pre-spawn failure)
- `Protected` -> `NeedsInspection` (`protected_op = None`, `inspection_op = Some(op)`) on unknown/destructive failure
- `NeedsInspection` -> `Free` (`inspection_op = None`) only via `resolve_inspection(dut, true)` (GUI button, TUI `Ctrl+B s`, IPC `lease.resolve_inspection`, or CLI `--resolve-inspection`)

## Requirements

- **FR-001**: `dut_control(action="flash_update")` MUST run `flash_list` preflight before entering `LeasePhase::Protected`.
- **FR-002**: Unambiguous no-RockUSB / pre-spawn errors MUST NOT escalate a DUT into `LeasePhase::NeedsInspection`.
- **FR-003**: `ControlLeaseManager` change callbacks MUST execute outside the `states` mutex lock.
- **FR-004**: `AlertCode::NeedsInspection` MUST use `AlertSource::Flash` so it never consumes `AlertSource::AgentNotice` dedup windows.
- **FR-005**: Recovery messages and UI banners MUST state that serial output/prompts may remain visible (read-only) while writes are intercepted, and point exclusively to real recovery controls.
- **FR-006**: Desktop UI MUST surface async `SessionWrite` denials instead of dropping them with only a log line, **except** during normal `Protected` operations (such as active firmware flashing), where `terminal-protected-banner`, `serialWriteBlockedProtected` toasts, actor `[lease]` error notes, and background heartbeat probes are silently suppressed/deferred while `NeedsInspection` recovery indicators remain fully active.
- **FR-007**: `dut_control(action="flash_list"|"flash_update"|"flash_reboot")` MUST use the active preset's `FlashListParser` and `targetSelectArgs`, exclude configured non-BootROM gadgets, lock newly entered devices via directed multiset diff (`current_flashable \ baseline`) from automatic pre-entry baselines, pass `targetSelectArgs` whenever a target ID is resolved, and fail closed with `FLASH_DEVICE_NOT_IN_LOADER`, `FLASH_AMBIGUOUS_DEVICE`, or `FLASH_TARGET_NOT_FOUND` before entering `Protected`.

## Error & Failure Semantics

| Error Variant / Code | Trigger Condition | Caller Recovery | Panic / `expect` Risk |
| --- | --- | --- | --- |
| `FLASH_DEVICE_NOT_IN_LOADER` | `flash_list` reports neither Loader nor MaskROM | Enter Loader/MaskROM (`adb_exec reboot_loader`, `enter_download`, or manual), verify via `flash_list`, retry | None |
| `FLASH_PREFLIGHT_FAILED` | `flash_list` failed to run (preset/exe error) | Check flash preset config and executable path; DUT was not locked | None |
| `DUT_PROTECTED` (`needs_inspection`) | Previous protected op had unknown outcome | Operator inspects hardware and invokes Mark safe & recover (UI / TUI / CLI) | None |

## Non-Functional Constraints

- **Concurrency & Locking**: `states` mutex is dropped before `on_change` callback invocation; zero locks held across `.await`.
- **Security & Isolation**: No new TCP listeners, zero `unsafe`, `#![forbid(unsafe_code)]` preserved across all touched crates/apps.
- **Backward Compatibility**: All new DTO/model JSON fields are optional (`skip_serializing_if = "Option::is_none"`).

## Success Criteria

- **SC-001**: All new unit, E2E, GPUI, and TUI tests pass.
- **SC-002**: `cargo bin typos`, `bot-gate run fmt clippy arch-invariants`, `cargo xtask check`, `cargo test --workspace --all-features`, and `cargo xtask self-test` pass.

## Known Debt & Deviations

- `None`

## Open Clarifications

- `None`
