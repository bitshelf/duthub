---
description: "Task list for 009-terminal-drag-selection-scroll"
---

# Tasks: Terminal Drag-Selection Auto-Scroll & Cross-Screen Copy

**Input**: `.specify/specs/009-terminal-drag-selection-scroll/spec.md`, `plan.md`

## Phase 1: Specification & RustBot Pre-Check

- [x] T001 Run `rustbot-pack render --point design:pre` and `apply:pre`
- [x] T002 Create `.specify/specs/009-terminal-drag-selection-scroll/{spec,plan,tasks}.md` and register in `.specify/specs/README.md`

## Phase 2: Pure Drag-Scroll Math & Tests (`terminal_selection.rs`)

- [x] T003 [S1] Add `DragEdge`, `classify_drag_edge`, `drag_autoscroll_step`, and `edge_clamped_row` in `apps/desktop/src/terminal_selection.rs`
- [x] T004 [S1] Add unit tests covering edge classification, velocity curve, `dt` clamping, speed multiplier, NaN/degenerate bounds, and deep scrollback clamping

## Phase 3: Buffer Anchor, Selection Preservation & History Probe (`terminal_view.rs`)

- [x] T005 [S2][S3] Add `selection_anchor` to `TerminalBuffer`, shift it in `prepend_terminal_history`, preserve completed non-empty selection in `follow_terminal_tail`, and allow `EarlierHistory::Unknown` probe in `next_history_skip`
- [x] T006 [S2][S3] Add unit tests in `apps/desktop/src/terminal_view.rs`

## Phase 4: Shared `SelectionDragScroll`, History Paging & Viewport Wiring

- [x] T007 [S1][S2][S3] Implement `SelectionDragScroll`, edge-clamped hit-testing, `Shift+Click`, wheel-drag refresh, unblocked `scroll_terminal_history`, and `apply_terminal_history_page` in `apps/desktop/src/terminal_panel.rs`
- [x] T008 [S1] Add `selection_drag_scroll` / `selection_drag_scroll_gen` and window-level `MouseMoveEvent` listener in `apps/desktop/src/workbench.rs`
- [x] T009 [S1][S3] Add `shell_selection_anchor`, `Shift+Click`, edge clamping, live-output selection preservation, and shared `SelectionDragScroll` integration in `apps/desktop/src/side_panel.rs`

## Phase 5: End-to-End GPUI Verification & RustBot Gates

- [x] T010 [S1][S2][S3] Add GPUI end-to-end tests in `apps/desktop/src/gpui_tests.rs`
- [x] T011 Run RustBot audit checklist over diff (`unsafe`, `#[allow]`, `todo!()`, English comments, checked arithmetic, error handling)
- [x] T012 Run `cargo bin typos --force-exclude --config .config/typos.toml`
- [x] T013 Run `bot-gate config validate bot-gate.toml` and `bot-gate run fmt clippy arch-invariants`
- [x] T014 Run `cargo xtask check` and `cargo xtask self-test`
- [x] T015 Update task statuses and create walkthrough artifact
