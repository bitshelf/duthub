# Implementation / Architecture Plan: Terminal Drag-Selection Auto-Scroll & Cross-Screen Copy

**Directory**: `.specify/specs/009-terminal-drag-selection-scroll/` | **Spec**: [spec.md](./spec.md)

## Summary

Introduce a single shared frame-paced `SelectionDragScroll` controller in `apps/desktop` serving both the main serial terminal (`WheelScrollTarget::MainTerminal`) and the USB side-panel shell (`WheelScrollTarget::SideShell`), paired with pure edge/velocity math in `terminal_selection.rs`, window-level `MouseMoveEvent` tracking in `workbench.rs`, unblocked lazy `session.history` pagination during upward drags, `Shift+Click` cross-screen selection extension, wheel-while-dragging updates, and live-output selection preservation in `terminal_view.rs`.

## Technical Context

- **Crates & Target Types**: `apps/desktop` (`duthub-desktop` lib/bin tests)
- **Edition / MSRV / Toolchain**: Rust `2024` / MSRV `1.100` / `nightly-2026-11-26`
- **Target Platforms**: `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`
- **Primary Dependencies & Feature Flags**: Existing `gpui-kit` workspace dependency; no new dependencies.
- **Storage / Wire Contracts**: Unchanged. Reuses `serial.scrollSpeedMultiplier` and `serial.copyOnSelect`.
- **Testing & Verification**: `cargo test -p duthub-desktop`, `bot-gate run fmt clippy arch-invariants`, `cargo xtask check`, `cargo bin typos`, `cargo xtask self-test`.

## Crate & Dependency Boundaries

```text
.specify/specs/009-terminal-drag-selection-scroll/
├── spec.md              # Behavior contracts & acceptance scenarios (FR-001..FR-007)
├── plan.md              # This file (architecture & compliance)
└── tasks.md             # Ordered Spec -> Test -> Code tasks
```

- **Normal Dependencies**: Unchanged.
- **Dev-Dependencies**: Unchanged.
- **Architectural Boundary Checks**: Only `apps/desktop` is modified; `dependency_graph.rs` and `architecture_invariants.rs` remain satisfied.

## Ownership, Concurrency & Resource Model

- **Data Flow & Ownership**:
  - `Workbench` owns `selection_drag_scroll: Option<SelectionDragScroll>` and `selection_drag_scroll_gen: u64`.
  - `TerminalBuffer` owns `selection`, `selection_anchor`, `copy_flash`, `scrollback`, and `scrollback_pending`.
  - `SidePanelState` owns `shell_selection`, `shell_selection_anchor`, and `shell_copy_flash`.
- **Sync / Async Boundary**:
  - Frame loop runs via `window.on_next_frame` on the UI thread with `generation` guard.
  - `session.history` RPC runs on `cx.background_executor()`, fenced on return by `scrollback_pending` UUID and `active_tab_dut`.
- **Teardown & RAII**:
  - `finish_*_selection`, `clear_terminal_selection`, `cancel_scroll_sessions`, overlay checks, and `tctx-clear` tear down `selection_drag_scroll` deterministically.

## Unsafe & FFI Inventory

None (`apps/desktop` enforces `#![forbid(unsafe_code)]`).

## Testing & Verification Strategy

- **Existing Coverage**: `terminal_selection::tests`, `terminal_view::tests`, `gpui_tests`.
- **New / Characterization Tests**:
  - Pure math tests in `terminal_selection.rs` for `DragEdge`, `classify_drag_edge`, `drag_autoscroll_step`, and `edge_clamped_row`.
  - Buffer tests in `terminal_view.rs` for finished selection preservation, `selection_anchor` shifting, and `< 400`-row history probing.
  - GPUI end-to-end tests in `gpui_tests.rs` for upward/downward drag auto-scroll (including out-of-window pointers), returning inside viewport, live-output preservation, history prepend resumption, `Shift+Click` cross-screen extension, and side-shell drag auto-scroll.
- **Gate Commands**:
  - `cargo test -p duthub-desktop`
  - `bot-gate config validate bot-gate.toml`
  - `bot-gate run fmt clippy arch-invariants`
  - `cargo xtask check`
  - `cargo bin typos --force-exclude --config .config/typos.toml`
  - `cargo xtask self-test`

## Constitution Check

| Section | Status (`Pass` / `Partial` / `Fail`) | Notes / Deviations |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | Only `apps/desktop` touched; no forbidden deps. |
| §2 Quality Gates & SDD | Pass | Lives under `.specify/specs/009-...`; no `openspec/`. |
| §3 Errors, English & i18n | Pass | English-only comments/tests/diagnostics; no UI string changes needed. |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | Single shared `SelectionDragScroll` for both terminals; no lock across `.await`. |
| §5 Naming, Imports & Zero `#[allow]` | Pass | `#[must_use]` on pure helpers, `#[expect(..., reason = "...")]` only if needed. |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | Zero `unsafe`. |
| §7 Contracts, Licensing & Sync | Pass | Spec 009 and README updated in the same change. |

## Incremental Normalization / Complexity Tracking

| Topic | Why Needed / Deviation | Verification |
| --- | --- | --- |
| `next_history_skip(&self)` signature cleanup | Removes unused `live_cap` parameter (single internal caller) | `cargo test -p duthub-desktop` |
