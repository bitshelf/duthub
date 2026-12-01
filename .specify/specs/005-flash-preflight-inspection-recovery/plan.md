# Implementation / Architecture Plan: Flash Preflight & Needs-Inspection Recovery

**Directory**: `.specify/specs/005-flash-preflight-inspection-recovery/` | **Spec**: [spec.md](./spec.md)

## Summary

Eliminate false `needs_inspection` locks during `dut_control(action="flash_update")` via mandatory `flash_list` preflight and conservative non-destructive failure classification; push real-time lease transitions and dedicated `AlertCode::NeedsInspection` (`AlertSource::Flash`) alerts from `duthubd` to clients; provide accessible "Mark safe & recover" entry points across desktop UI, TUI, and CLI; and surface rejected serial writes to operators.

## Technical Context

- **Crates & Target Types**: `duthub-core`, `duthub-proto`, `duthub-headless`, `duthub-mcp`, `duthubd`, `duthub`, `duthub-desktop`, `duthub-tui`
- **Edition / MSRV / Toolchain**: Rust `2024` / MSRV `1.100` / `nightly-2026-11-26`
- **Target Platforms**: `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`
- **Primary Dependencies & Feature Flags**: No new external dependencies added.
- **Storage / Wire Contracts**: Backward-compatible optional fields on `LeaseStatus` / `LeaseStatusDto`, new `ServerEvent::LeaseChanged`, new `AlertCode::NeedsInspection`, new `duthubd --resolve-inspection <dut-id>`.
- **Testing & Verification**: `cargo xtask check`, `bot-gate run fmt clippy arch-invariants`, `cargo test --workspace --all-features`, `cargo xtask self-test`.

## Crate & Dependency Boundaries

- **Normal Dependencies**: Unchanged. `duthub-core` and `duthub-proto` remain runtime- and UI-free; `duthub-desktop` and `duthub-tui` remain thin clients.
- **Dev-Dependencies**: Unchanged.
- **Architectural Boundary Checks**: `dependency_graph.rs` and `architecture_invariants.rs` remain satisfied.

## Ownership, Concurrency & Resource Model

- **Data Flow & Ownership**: `ControlLeaseManager` owns lease phase and `inspection_op`. Its `OnceLock<LeaseChangeCallback>` notifies `DaemonCore` strictly after dropping `self.states` mutex. `DaemonCore` broadcasts `DaemonEvent::LeaseChanged` and manages `AlertSource::Flash` alerts. `duthubd` maps events to `ServerEvent::LeaseChanged`.
- **Sync / Async Boundary**: `flash_list` preflight and `flash_update` execute inside `tokio::task::spawn_blocking`. `CoreHandle`'s async `serial_writer_task` records `SessionWrite` failures in `Mutex<Option<(String, String)>>` and wakes `Workbench` via `event_notify`.
- **Teardown & RAII**: No new background threads or child processes introduced.

## Unsafe & FFI Inventory

None. All touched crates and apps enforce `#![forbid(unsafe_code)]`.

## Testing & Verification Strategy

- **Unit Tests**: `lease.rs` (`inspection_op`, callback non-deadlock), `alerts.rs` (`NeedsInspection` serde/fallback), `duthub-proto` (`LeaseChanged` serde/compat), `duthub-mcp` (`parse_rockusb_modes`, `is_non_destructive_flash_failure`, `is_pre_spawn_flash_error`), `duthubd` CLI (`--resolve-inspection`), `apps/desktop` (`alert_text`, `i18n`, `gpui_tests`), `apps/duthub-tui` (`Ctrl+B s`, locked UI render).
- **Integration / E2E Tests**: `crates/duthub-mcp/tests/transfer_and_flash_e2e.rs` (no-Loader preflight, TOCTOU non-destructive failure, genuine mid-flash fault), `duthub-headless` event emission test.
- **Gate Commands**:
  - `cargo bin typos --force-exclude --config .config/typos.toml`
  - `cargo bin lychee --config .config/lychee.toml --offline .specify/specs .specify/memory docs README.md AGENTS.md`
  - `bot-gate config validate bot-gate.toml`
  - `bot-gate run fmt clippy arch-invariants`
  - `cargo xtask check`
  - `cargo test --workspace --all-features`
  - `cargo xtask self-test`

## Constitution Check

| Section | Status (`Pass` / `Partial` / `Fail`) | Notes / Deviations |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | No new cross-layer dependencies |
| §2 Quality Gates & SDD | Pass | Spec Kit `005` + BotGate + xtask |
| §3 Errors, English & i18n | Pass | English diagnostics/comments; zh-CN/en-US synced |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | Callbacks run outside mutex; no lock across `.await` |
| §5 Naming, Imports & Zero `#[allow]` | Pass | `#[must_use]`, `#[non_exhaustive]`, `#[expect]` only |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | Zero `unsafe`; lease gate preserved |
| §7 Contracts, Licensing & Sync | Pass | `003`/`004`/`API_CONTRACT.md`/`skills/duthub/` synced |

## Incremental Normalization / Complexity Tracking

| Topic | Why Needed / Deviation | Verification |
| --- | --- | --- |
| None | All changes minimal and directly scoped to bug feedback | Gates pass |
