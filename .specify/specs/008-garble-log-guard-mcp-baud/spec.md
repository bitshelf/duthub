# Feature Specification: Garble Log Guard & Temporary Leased MCP `serial_set_baud`

**Feature ID / Directory**: `.specify/specs/008-garble-log-guard-mcp-baud/`

**Status**: Completed

**Owning Crates**: `crates/duthub-core`, `crates/duthub-proto`, `crates/duthub-device`, `crates/duthub-headless`, `crates/duthub-mcp`, `apps/duthubd`, `apps/desktop`

**References**:
- Baseline data model: [002-data-model-persistence](../002-data-model-persistence/spec.md)
- Baseline IPC/MCP contract: [003-ipc-mcp-contract](../003-ipc-mcp-contract/spec.md)

## Overview & Boundaries

- **Goals**:
  1. Upgrade raw RX garble detection with streaming UTF-8 boundary scanning (`Utf8CarryScanner`) so valid multi-byte UTF-8 (including split Chinese text) scores `0‰` while `115200 ↔ 1500000` framing noise (`0x00`, invalid `0x80..=0xFF`) trips rapidly.
  2. Add a default-ON per-DUT zero-pollution log guard (`RxGarbleGuard`, `serial.garbleGuard` default `true`, omitted when `true`) that holds suspect bursts in a bounded 4 KiB RAM staging buffer, drops garbled bursts without writing a single garbled byte to disk (emitting only one concise diagnostic notice), shields `libghostty-vt` and `EventBus`, aborts boot learning immediately when garbled, and recovers losslessly from dual-baud transitions (`>=64B` clean line with newline & `>=16` visible chars, or `>=12B` quiet prompt after `500ms` silence).
  3. Upgrade `SessionCommand::SetBaud` to confirmed reopen with automatic rollback to the previous working baud on hardware/driver open failure, immediate handling during reconnect backoff, and live `active_baud` tracking.
  4. Expose a dedicated MCP tool `serial_set_baud` (`USER_EXTRA_TOOL_NAMES`, 9th interactive tool / 23 total on user HTTP listeners; excluded from `PLAN_TOOL_NAMES` and `EVIDENCE_TOOL_NAMES`) that applies a **temporary, TTL-leased baud override** without ever mutating the human-configured `duts.json` baseline, with zero TX bytes sent, passive `verifyMs` + `revertOnGarble` rollback (`BAUD_VERIFY_GARBLED`), explicit-lease binding, Manual Takeover/TTL/human-edit auto-revert, and `dut_status`/`serial_read` garble/override telemetry + hints.
- **Out of Scope**:
  - Automatic background baud probing or silent TX probing bytes.
  - Allowing MCP Agents to persistently overwrite `duts.json`'s `serial.baud`.
  - Saving intercepted garbled bytes to a separate sidecar disk file.

## Requirements

- **FR-001 (Default-ON Garble Guard & Strict `duts.json` Schema)**: `SerialConfig.garble_guard` MUST default to `true` and omit serialization when `true` (`skip_serializing_if = "is_true"`). It is an advanced JSON-only setting in `duts.json` and is not exposed in the desktop Connection Management UI. `GarbledDetection` and `duts.json` `garbledByDut` are removed. `DutsFile` and `SerialConfig` enforce `#[serde(deny_unknown_fields)]`, so legacy `duts.json` files carrying removed or unknown keys fail deserialization with an explicit error (and are backed up by `store::load_duts`). The desktop **Alerts** panel `opt-serial-garbled` toggle controls `AlertSource::SerialGarbled` suppression independently of `dut.serial.garble_guard`.
- **FR-002 (Zero-Pollution `RxGarbleGuard`)**: Clean RX chunks (0 bad bytes) bypass staging with 0ms delay. Suspect bursts stage in RAM (`<= 4096` bytes) and trip `PausedGarbled` at `>= 128` bytes & `>= 250‰` bad bytes (or meter `Garbled`), dropping staged garbage so zero garbled bytes reach disk, `BootReference`, or `DutQuota`, emitting exactly one `[serial] [garble-guard] paused disk logging` notice, and updating `GarbledStats.{logGuardPaused, suppressedLogBytes}` on pushed `ScreenSnapshot`s.
- **FR-003 (Lossless Dual-Baud Recovery & Boot-Learning Abort)**: While `PausedGarbled`, contiguous clean runs of `>= 64` bytes with newline & `>= 16` visible chars (or `>= 12` bytes & `>= 8` visible chars after `500ms` silence) recover losslessly from byte 0 of the first clean line and emit one `[serial] [garble-guard] resumed disk logging` notice. `boot_reference::learn` aborts promptly when `garble_abort` is tripped.
- **FR-004 (Confirmed Rollback `SetBaud` & Live Human Persistence)**: `SetBaud` synchronously confirms port reopen and restores the previous baud on open error. Human `session.set_baud` (`persist: true` default) persists to `duts.json` and clears any active Agent override; unrelated `duts.json` saves MUST NOT clobber an active temporary override, while saving a modified `dut.serial.baud` live-applies it.
- **FR-005 (Temporary Leased MCP `serial_set_baud`)**: `serial_set_baud` requires `DutAction::SerialWrite` + control lease, rejects Plan/A2A/Manual Takeover, never modifies `duts.json`, sends zero TX bytes, enforces TTL (`15..=600s`, default `180s`), supports `revert: true`, binds auto-revert only to explicitly passed `leaseId`, runs optional passive `verifyMs` (`0..=3000ms`, default `300ms`) with `revertOnGarble` (default `true`, returning `BAUD_VERIFY_GARBLED`), and surfaces active overrides in `ScreenSnapshot.baudOverride` with a desktop 1-click Revert banner (`baud-override-revert`).
- **FR-006 (Garble & Override Telemetry)**: `dut_status` exposes `serial.configuredBaud`, `serial.activeBaud`, `serial.garbled`, `serial.baudOverride`, and `serial.baudHint` when garbled. `serial_read` exposes `activeBaud`, `garbled`, `baudOverride`, and `hint` when garbled or overridden.
