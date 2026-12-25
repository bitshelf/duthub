# Feature Specification: Terminal Drag-Selection Auto-Scroll & Cross-Screen Copy

**Feature ID / Directory**: `.specify/specs/009-terminal-drag-selection-scroll/`

**Status**: Completed

**Owning Crates**: `apps/desktop`

**Input**: Fix serial terminal (and USB side-panel shell) text selection so left-dragging past viewport edges continuously auto-scrolls across scrollback and lazy history pages, supports out-of-window pointer tracking, wheel-while-dragging, `Shift+Click` cross-screen extension, and preserves selection against incoming live output.

## Overview & Boundaries

- **Responsibilities**:
  - Provide a single shared `SelectionDragScroll` controller covering both the main serial terminal (`WheelScrollTarget::MainTerminal`) and the USB side-panel shell (`WheelScrollTarget::SideShell`).
  - Keep pointer tracking active across the whole window (and outside the window via Win32 `SetCapture` paired with a window-level `MouseMoveEvent` listener).
  - Unblock lazy `session.history` pagination during upward drag-selection with exact offset compensation and automatic loop resumption once older rows arrive.
  - Freeze the displayed tail on drag start and keep a completed non-empty selection intact against incoming live output until copied, dismissed, typed over, or reset.
- **Out of Scope**:
  - Changing the daemon `session.history` wire protocol or `libghostty-vt` scrollback engine.
  - Adding new persistent settings keys in `settings.json` (reuses `serial.scrollSpeedMultiplier` and `serial.copyOnSelect`).
  - Modifying the separate `duthub-device::selection` module (no desktop crate dependency exists per architecture invariants).
- **Upstream Callers / Downstream Dependencies**:
  - Consumes `CoreHandle::session_history`, `gpui_kit::UniformListScrollHandle`, `gpui_kit::ScrollHandle`, and `window.on_next_frame`.

## Domain Model & Public Contracts

- **`DragEdge`** (`apps/desktop/src/terminal_selection.rs`):
  - `Above(f32)` — pointer above viewport top edge by positive overshoot pixels.
  - `Inside` — pointer vertically within `[viewport_top, viewport_bottom]`.
  - `Below(f32)` — pointer below viewport bottom edge by positive overshoot pixels.
- **Pure Helpers** (`apps/desktop/src/terminal_selection.rs`):
  - `classify_drag_edge(pointer_y: f32, viewport_top: f32, viewport_bottom: f32) -> DragEdge`
  - `drag_autoscroll_step(edge: DragEdge, dt_secs: f32, speed_multiplier: f32) -> Option<f32>`
  - `edge_clamped_row(edge: DragEdge, offset_y: f32, viewport_height: f32, row_height: f32, item_count: usize) -> Option<usize>`
- **`SelectionDragScroll`** (`apps/desktop/src/terminal_panel.rs`, `pub(crate)`):
  - Shared frame-paced auto-scroll state (`target`, `dut_id`, `pointer`, `last_tick`, `generation`, `scheduled`) owned by `Workbench`.
- **`TerminalBuffer::selection_anchor`** (`apps/desktop/src/terminal_view.rs`):
  - Optional `TextPoint` enabling `Click -> Scroll -> Shift+Click` cross-screen selection extension; shifted by `prepend_terminal_history` and cleared alongside selection resets.
- **`SidePanelState::shell_selection_anchor`** (`apps/desktop/src/side_panel.rs`):
  - Matching anchor for the USB side-panel shell.
- **Wire / Persistence Keys**: None added or changed.

## User / Caller Scenarios & Testing

### Scenario 1 - Drag-Select Upward & Downward Across Multiple Screens (Priority: P1)

A user clicks near the bottom of a multi-screen serial log (or USB side shell), holds the left mouse button, drags above the top edge (including outside the window), watches the terminal smoothly auto-scroll upward across multiple screens, releases on the target line, and copies all spanned lines.

**Independent Test**: `cargo test -p duthub-desktop terminal_drag_selection_auto_scrolls`

**Acceptance Scenarios**:

1. **Given** a 200-row serial terminal settled at the bottom, **When** the user presses left-click near the bottom and drags above the window top (`y < 0`), **Then** `terminal_scroll` advances upward across multiple screens, the selection clamps vertically to the top visible row while keeping the pointer's live horizontal X column (clamping to `0` at/left of the margin and `row_char_len` at/past EOL), releasing stops `SelectionDragScroll`, and copying yields lines spanning well above the initial visible screen.
2. **Given** a 200-row serial terminal scrolled to row 0, **When** the user presses left-click near the top and drags below the window bottom, **Then** `terminal_scroll` advances downward across multiple screens, the selection clamps vertically to the bottom visible row while keeping the pointer's live horizontal X column, and dragging back inside the viewport immediately stops auto-scrolling while keeping `dragging == true`.
3. **Given** the USB side-panel shell with 120 rows, **When** the user drags above the shell viewport edge, **Then** the shared `SelectionDragScroll` scrolls `side_panel.shell_scroll` and copies the multi-screen selection cleanly.

### Scenario 2 - Seamless Scrollback History Paging During Drag (Priority: P1)

While dragging upward past the 400-row live snapshot window (or a snapshot shorter than 400 rows due to stripped leading blank lines), older history pages load without interrupting the drag or jumping the viewport.

**Independent Test**: `cargo test -p duthub-desktop terminal_drag_selection_resumes_across_prepended_history`

**Acceptance Scenarios**:

1. **Given** an active upward drag near the top of the frozen tail (`rows 100..200`), **When** `session.history` returns older rows (`0..100`), **Then** `prepend_terminal_history` shifts both `selection` and `selection_anchor` by `+100`, compensates `offset.y` with zero visual jump, and the next render resumes `SelectionDragScroll` into the newly loaded rows.
2. **Given** a snapshot with fewer than 400 rows (`EarlierHistory::Unknown`), **When** the user scrolls upward near the top, **Then** `next_history_skip` probes `Some(0)` once and caches `EarlierHistory::Exhausted` if no earlier rows exist.

### Scenario 3 - Live Output Preservation, Wheel-While-Dragging & Shift+Click (Priority: P1)

**Independent Test**: `cargo test -p duthub-desktop prepend_scrollback_shifts_selection`

**Acceptance Scenarios**:

1. **Given** a completed non-empty selection at the bottom of a streaming terminal, **When** new `ScreenSnapshot` frames arrive, **Then** `follow_terminal_tail` preserves the frozen tail and selection until the user copies (`Ctrl+C` / menu), clicks to dismiss, types, or explicitly resets/jumps.
2. **Given** a mouse-down anchor followed by wheel/scrollbar scrolling across screens, **When** the user `Shift+Click`s a target line, **Then** selection extends from the remembered anchor across all intervening lines.
3. **Given** an active left-drag, **When** the user spins the mouse wheel, **Then** the dragging selection endpoint updates live against the new scroll offset.

### Edge Cases

- Non-finite (`NaN`/`inf`) or inverted viewport bounds safely classify as `DragEdge::Inside` and produce `None` scroll steps.
- Reaching the scroll top (with no pending history) or bottom pauses the loop (`scheduled = false`) so idle frames perform zero wasted ticks.
- Opening an overlay/dialog, switching or closing tabs, navigating home, or disconnecting cancels `SelectionDragScroll` and clears any stuck `dragging` state without triggering `copy_on_select`.
- Switching tabs while a `session.history` request is in flight never mutates the newly active tab's scroll handle.

## State Machine & Lifecycle

- **States**: `Idle` (`selection_drag_scroll == None`), `Active { scheduled: true }` (frame loop advancing offset), `Paused { scheduled: false }` (pointer remains past edge while at a scroll boundary; wakes on `MouseMoveEvent` or history prepend).
- **Transitions**:
  - `MouseMove(Inside)` -> `Idle` (exact hit-testing).
  - `MouseMove(Above|Below)` while dragging -> `Active` (edge-clamped hit-testing + velocity ramp).
  - Frame tick moved == false -> `Paused`.
  - History prepended while `Paused` and able to move -> `Active`.
  - `MouseUp` / `!left_pressed` / `clear_terminal_selection` / `cancel_scroll_sessions` / overlay open -> `Idle`.

## Requirements

- **FR-001**: System MUST smoothly auto-scroll both the main serial terminal and USB side-panel shell whenever a left-drag selection moves above or below the scrollable text viewport bounds, scaling velocity with overshoot distance, normalizing by frame `dt`, and honoring `serial.scrollSpeedMultiplier`.
- **FR-002**: System MUST process `MouseMoveEvent` at window scope (without `is_hovered` filtering) during active drag so pointers dragged outside the window continue updating selection and accelerating auto-scroll.
- **FR-003**: System MUST match Rex out-of-bounds selection alignment: clamp vertically to the top or bottom visible row (`Above` -> top visible row, `Below` -> bottom visible row) while continuing to track the pointer's live horizontal X coordinate via `terminal_col_for_x` (naturally clamping to `0` at/left of the margin and `row_char_len` at/past line end), using exact character hit-testing inside the viewport across `Char`, `Word`, and `Line` granularities.
- **FR-004**: System MUST allow lazy `session.history` pagination while dragging upward (including snapshots shorter than 400 rows when `EarlierHistory::Unknown`), shift `selection` and `selection_anchor`, compensate `offset.y` without jumping, guard scroll-handle mutations to the active DUT tab, and automatically resume paused upward drag auto-scroll once older rows arrive.
- **FR-005**: System MUST refresh dragging selection endpoints during direct and smooth wheel scrolling and support `Shift+Click` cross-screen selection extension from an active selection or remembered anchor.
- **FR-006**: System MUST freeze the displayed tail immediately on drag start and keep both the frozen tail and any completed non-empty selection intact against incoming live output until copied, dismissed, typed over, or explicitly reset/jumped.
- **FR-007**: System MUST pause auto-scrolling with zero idle ticks at scroll boundaries and cleanly cancel drag-scroll state on release, overlay open, tab switch/close, or navigation home.

## Error & Failure Semantics

| Error / Condition | Trigger Condition | Recovery | Panic / `expect` Risk |
| --- | --- | --- | --- |
| Non-finite pointer / bounds | Degenerate layout or test coordinate | Returns `DragEdge::Inside` / `None` step | None |
| Stale `session.history` response | User jumped to bottom, reset, or switched tab | `scrollback_pending` UUID & `active_tab_dut` guards discard or skip scroll-handle mutation | None |
| `session.history` RPC failure | Daemon disconnected or I/O error | `scrollback_pending` cleared; drag stays intact on existing rows | None |
| Scroll boundary reached | `offset.y` clamped to `0` or `-max_offset.y` | `scheduled = false` (no idle spin); resumes on move or history prepend | None |

## Non-Functional Constraints

- **Concurrency & Locking**: Pure UI-thread state inside `Workbench`; async `session.history` runs on background executor with `scrollback_pending` UUID fencing. No locks held across `.await`.
- **Security & Isolation**: Zero `unsafe` code (`#![forbid(unsafe_code)]`), zero `#[allow(...)]`, client-only change with no new IPC/MCP permissions.
- **Platform Matrix**: Windows 11 26100+ (with Win32 `SetCapture` in `gpui_platform_windows`), Linux glibc; pure geometry tests run on all targets.
- **Performance / Bounds**: Frame-rate independent (`dt_scale` clamped to `0.25..=3.0`, speed multiplier `0.25..=4.0`), zero spin at boundaries, single history probe when `EarlierHistory::Unknown`.

## Success Criteria

- **SC-001**: Dragging past viewport top/bottom (including outside window bounds) scrolls continuously across multiple screens and copies 100% of spanned rows in both main terminal and USB side shell.
- **SC-002**: Upward drag across prepended history rows shifts selection and scroll offset with zero visual jump and resumes auto-scrolling cleanly.
- **SC-003**: Completed non-empty selections remain intact and copyable even while new serial output arrives.
- **SC-004**: All unit tests, GPUI tests, `bot-gate run fmt clippy arch-invariants`, `cargo xtask check`, and `typos` pass with zero warnings.

## Known Debt & Deviations

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `DEBT-01` | Low | Deduplication | `apps/desktop/src/terminal_selection.rs` duplicates `crates/duthub-device/src/selection.rs` because thin clients cannot depend on `duthub-device` per layering invariants | Pre-existing |

## Open Clarifications

None.
