# Feature Specification: Replace `alacritty_terminal` with `libghostty-vt`

**Feature ID / Directory**: `.specify/specs/006-libghostty-vt-engine/`

**Status**: Active

**Owning Crates**: `crates/duthub-device`, `crates/duthub-bench`, `tools/xtask`, `apps/desktop` (boundary guard & license notice)

**Input**: Replace `alacritty_terminal` (`0.26`) with `libghostty-vt 1.0.1` via `ghostty-vt = "=0.9.0"` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`) while preserving `#![forbid(unsafe_code)]`, `ScreenSnapshot` wire compatibility, static cross-platform builds (Windows MSVC `+crt-static` and Linux static `musl`), and GitHub Spec Kit / RustBot governance.

## Overview & Boundaries *(mandatory)*

- **Responsibilities**:
  - Encapsulate `ghostty-vt` exclusively inside `crates/duthub-device/src/term.rs` behind `TerminalEmulator` (synchronous, `!Send`) and `VtActor` (dedicated OS thread wrapper, `Send + Debug`).
  - Preserve `ScreenSnapshot` / `ScreenRow` extraction semantics, scrollback/history paging, `[TX]` annotation safety, and Mode 2026 synchronized-output hold gating.
  - Explicitly disable Kitty graphics, Glyph protocol, clipboard writes, and title reports, restrict APC buffer size (`4 KiB`), and forward only strictly allowlisted numeric VT100/xterm size and status replies (`CSI 0 n`, `CSI <r>;<c> R`, `CSI ?<r>;<c> R`, `CSI 8;<r>;<c> t`) while dropping pixel-size and unsolicited Mode 2048 reports.
  - Track passive UAPI.15 OSC 3008 hierarchical terminal context frames and FinalTerm/Ghostty/VS Code OSC 133 semantic prompt boundaries via `OscContextTracker` (`crates/duthub-device/src/osc_context.rs`), dropping raw `cmdline` values and returning `None` on targets that do not emit OSC 3008 (Debian 11/12, Android, BusyBox/Buildroot, U-Boot, RTOS).
  - Attribute Agent commands natively using `libghostty-vt` `TrackedGridRef` spans (`ScreenRow.agent_span`) whenever a healthy OSC 3008 or OSC 133 semantic shell prompt is active (skipping the `# [agent]` suffix, preserving PS2 `> ` prompts, surviving wide characters, resize reflow, and scrollback history), automatically expiring stale shell context after hardware resets, `ESC c` RIS, or >16 unprompted newlines, and tripping a fallback breaker when a shell omits `PS0` / `133;C`.
  - Provide reproducible, SHA-256-verified project-local Zig `0.17.0` bootstrapping via `cargo xtask setup-zig` for building the static `libghostty-vt` library without any C++ runtime on static Linux `musl`.
  - Expose `contents_formatted` (VT) and `contents_plain` (unwrapped plain text) on `TerminalEmulator`.
- **Out of Scope**:
  - No GPUI cell-grid renderer rewrite (UI continues consuming `ScreenSnapshot`).
  - No breaking changes to `duthub-core::ipc::ScreenSnapshot` / `ScreenRow` JSON wire schema (only additive optional fields `terminalContext` and `agentSpan`, omitted when `None`) or MCP tool schemas.
  - No Kitty graphics image decoding or rendering.
  - No local `ghostty-sys` workspace crate (would violate `#![forbid(unsafe_code)]` and `architecture_invariants.rs`).
- **Upstream Callers / Downstream Dependencies**:
  - Upstream callers: `crates/duthub-device/src/real.rs` (`VtActor`), `crates/duthub-device/src/usb_shell.rs` (`TerminalEmulator`), `crates/duthub-bench/benches/hot_paths.rs` (`TerminalEmulator`), `crates/duthub-headless/src/core.rs` (`SCROLLBACK_HISTORY` constant only).
  - Downstream dependency: `ghostty-vt = "=0.9.0"` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`, Apache-2.0) wrapping `libghostty-vt 1.0.1` (MIT) built statically via Zig `0.17.0`.

## Domain Model & Public Contracts

- **Core Types & Invariants** (`crates/duthub-device/src/term.rs`):
  - `TermGrid { cols: usize, rows: usize }`: grid dimensions clamped to `1..=u16::MAX` when passed to `libghostty-vt`.
  - `TerminalHistoryPage { screen: ScreenSnapshot, skip: usize, earlier: usize }`: bounded history page ending `skip` rows before the live tail.
  - `TerminalEmulator` (`!Send`, `Debug`): owns `ghostty_vt::Terminal`, `RenderState`, `RowIterator`, `CellIterator`, configured `scrollback_rows`, and Mode 2026 `sync_started: Option<Instant>`.
  - `VtActor` (`Send + Debug`): owns `TerminalEmulator` on a dedicated OS thread (`duthub-vt`) driven over bounded `tokio::sync::mpsc` (`256`) + `tokio::sync::oneshot`. Dropping `VtActor` closes the sender so the thread exits without blocking async callers.
  - Constants preserved: `SNAPSHOT_MAX_ROWS = 400`, `LIVE_SNAPSHOT_ROW_CAP = 1_000`, `SCROLLBACK_HISTORY`, `MIN_SCROLLBACK_ROWS`, `MAX_SCROLLBACK_ROWS`, `HISTORY_PAGE_ROWS = 4_000`, `DEFAULT_COLS = 100`, `DEFAULT_ROWS = 30`, `SYNC_UPDATE_TIMEOUT = 1s`.
- **Wire / Persistence Keys**:
  - Backward-compatible additive optional `camelCase` fields only: `ScreenSnapshot.terminalContext` (`Option<Box<TerminalContextSnapshot>>`, `depth: u32`, `cmdline` omitted) and `ScreenRow.agentSpan` (`Option<(u32, u32)>`, character range `[startChar, endChar]`), both skipped on serialize when `None`.

## User / Caller Scenarios & Testing *(mandatory)*

### Scenario 1 - Serial & USB-Shell Emulation Compatibility (Priority: P1)

Operators and agents receive identical terminal frames, colors, cursor offsets, history pages, and mode flags from serial UART and USB debug shells after switching from `alacritty_terminal` to `libghostty-vt`.

**Independent Test**: `cargo test -p duthub-device --all-features`

**Acceptance Scenarios**:

1. **Given** ANSI SGR colors (BASE16, 256-color index 196, true-color RGB `18;255;52`, default fg/bg, inverse), **When** bytes are fed into `TerminalEmulator`, **Then** `snapshot()` produces the exact RGB values (`0x00cc_6666`, `0x00b5_bd68`, `0x00ff_0000`, `0x0012_ff34`) and `None` for unstyled default colors.
2. **Given** CJK wide characters and combining marks (`e\u{0301}x `) with trailing spaces before the cursor, **When** `snapshot()` runs, **Then** `cursor_char` uses Rust character offsets (not byte offsets or display cell widths), wide spacers are skipped after checking cursor position, and trailing spaces are preserved up to the cursor only on the cursor row.
3. **Given** `> 2 * HISTORY_PAGE_ROWS` lines in scrollback, **When** `snapshot_history(skip)` pages backwards, **Then** the oldest row `"00000"` is reachable with `earlier == 0`, cursor is hidden on history pages, and the viewport is restored to the live bottom afterwards.
4. **Given** an in-progress CSI (`\x1b[31`) or OSC (`\x1b]0;win`) sequence from the device, **When** `print_annotation("[TX] ...")` runs, **Then** the annotation renders cleanly on its own line starting at column 0 without leaking escape sequences or corrupting the resumed device sequence.
5. **Given** Mode 2026 (`\x1b[?2026h`), **When** bytes arrive before `\x1b[?2026l`, **Then** `is_sync_active()` holds snapshot publication; if the end sequence is missing, `flush_expired_sync` clears the hold once `SYNC_UPDATE_TIMEOUT` elapses.
6. **Given** fullscreen alt-screen, DECCKM, bracketed paste, OSC 4 override, and unfinished escape sequence, **When** `reset()` runs, **Then** grid dimensions persist, alt-screen and modes reset, BASE16 palette and security settings are re-applied, and fresh text renders cleanly.

### Scenario 2 - Security Hardening Against Untrusted Terminal Streams (Priority: P1)

Untrusted bytes from serial devices or remote PTYs must not read/delete local files, access shared memory, write the clipboard, or allocate unbounded APC/event buffers.

**Independent Test**: `cargo test -p duthub-device --all-features kitty_graphics_file_and_temp_file_are_disabled`

**Acceptance Scenarios**:

1. **Given** a real temporary file on disk, **When** a Kitty graphics APC payload referencing it with `t=t` or `t=f` is fed to `TerminalEmulator`, **Then** the file remains intact on disk and `kitty_image_storage_limit()` is `0`.
2. **Given** OSC 52/5522 clipboard write, Glyph protocol APC, title report (CSI 21 t), pixel-size report (CSI 14 t), or unsolicited Mode 2048 reports, **When** fed to `TerminalEmulator`, **Then** all of those are denied/disabled and APC buffer is capped at 4 KiB; strictly allowlisted numeric VT100/xterm size/status queries (`CSI 0 n`, `CSI <r>;<c> R`, `CSI ?<r>;<c> R`, `CSI 8;<r>;<c> t`) are forwarded only under `VtReplyBudget` rate limiting and garble/write-lock suppression.
3. **Given** long-running streams emitting BEL/OSC/query events, **When** `feed()` runs repeatedly, **Then** `terminal.events()` is drained after every write so the internal event queue never grows unboundedly.

### Scenario 3 - Reproducible Static Cross-Platform Builds & Boundary Guards (Priority: P1)

Developers and CI build `duthub` and static `duthubd` reproducibly across Windows MSVC (`+crt-static`), Linux glibc, and Linux static `musl` (`x86_64` & `aarch64`) without requiring a C++ runtime on musl or leaking `ghostty-vt` into thin clients or pure crates.

**Independent Test**: `cargo test -p xtask && cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --lib licenses`

**Acceptance Scenarios**:

1. **Given** a clean host without Zig `0.17.0` on `PATH`, **When** `cargo xtask setup-zig` runs, **Then** it downloads the pinned Zig `0.17.0` archive, verifies its SHA-256 digest, extracts to `.tools/zig/current/`, verifies `zig version == 0.17.0`, and is idempotent on subsequent runs.
2. **Given** the workspace dependency graph on Windows and Linux, **When** `dependency_graph` runs, **Then** `ghostty-vt`, `ghostty-vt-sys`, and `alacritty_terminal` are absent from `duthub-desktop`, `duthub-tui`, `duthub-core`, and `duthub-proto`.
3. **Given** `duthub-desktop` license tests and `NOTICE`, **When** `licenses` unit tests run, **Then** `libghostty-vt` MIT license text is embedded and complete (`> 512` bytes with grant clause).

### Scenario 4 - Formatted & Plain Content Export (Priority: P2)

`TerminalEmulator` exposes `contents_formatted()` (VT) and `contents_plain()` (unwrapped plain text) for session replay and agent inspection without exposing `ghostty-vt` types.

**Independent Test**: `cargo test -p duthub-device --all-features contents_formatted_and_plain_roundtrip`

**Acceptance Scenarios**:

1. **Given** colored wrapped terminal output, **When** `contents_plain()` and `contents_formatted()` are called, **Then** `contents_plain()` returns unwrapped plain text and replaying `contents_formatted()` into a fresh `TerminalEmulator` preserves text and SGR foreground color.

### Edge Cases

- `snapshot_history` called with `skip` larger than total rows returns an empty page with `earlier == 0`.
- Leading blank history rows are skipped on live snapshots; if every row is skipped and `rows` is empty, `cursor_row` and `cursor_char` are cleared to `None`.
- Cursor positioned at the rightmost column (pending wrap) still records `cursor_row` / `cursor_char`.
- `VtActor` dropped while commands are pending shuts down its background OS thread cleanly without blocking an async executor.

## State Machine & Lifecycle *(include when stateful)*

- **Mode 2026 Render Hold**:
  - `Idle` (`sync_started: None`) -> `Event::RenderHold(true)` or `Mode::SYNC_OUTPUT == true` -> `Held` (`sync_started: Some(now)`).
  - `Held` -> `Event::RenderHold(false)` / `Mode::SYNC_OUTPUT == false` / `resize()` / `reset()` -> `Idle`.
  - `Held` -> `flush_expired_sync(now)` with `now >= start + 1s` -> clears `Mode::SYNC_OUTPUT`, transitions to `Idle`, returns `true`.
- **`VtActor` Lifecycle**:
  - `spawn(scrollback_rows)` creates bounded channel (`256`) and OS thread `duthub-vt` owning `TerminalEmulator`; `spawn_with_replies(scrollback_rows)` and `pub(crate) spawn_with_replies_and_protocol(scrollback_rows, semantic_shell_protocol, clear_context_epoch)` additionally return a bounded receiver (`16`) for allowlisted VT100 query replies delivered non-blockingly via `try_send`. `feed_sync` ensures semantic protocol transitions are published before `SerialChunk` emission; `begin_agent_command` / `cancel_pending_agent_command` manage native `TrackedGridRef` spans; `clear_context()` and the shared monotonic `clear_context_epoch` reset OSC 3008 / OSC 133 state without clearing visible screen contents.
  - `Drop` drops `tx`, unblocking `rx.blocking_recv()` so the thread exits deterministically. `#[cfg(test)] shutdown(self)` also joins the thread.

## Requirements *(mandatory)*

- **FR-001**: `ghostty-vt` MUST be declared with `version = "=0.9.0"` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`), `default-features = false`, and `features = ["kitty-graphics"]` (zero extra deps; required to disable Kitty graphics).
- **FR-002**: Every `Terminal` MUST apply security hardening and `BASE16` palette defaults on creation and after every `reset()`.
- **FR-002b**: `TerminalEmulator::take_pty_writes()` MUST only emit allowlisted numeric replies (`CSI 0 n`, `CSI <r>;<c> R`, `CSI ?<r>;<c> R`, `CSI 8;<r>;<c> t`) collected during `feed()` (never `resize()`/`reset()`/`print_annotation()`). Serial sessions MUST suppress replies while RX garble is active/paused or `LeaseAuthority::is_write_locked` is `true` (`Protected`), and enforce per-window rate limiting (`VtReplyBudget`).
- **FR-002c**: `OscContextTracker` MUST bound payload size (`8 KiB`), stack depth (`16`), and field length (`256` chars), strip control characters, omit `cmdline`, and stay on a zero-allocation fast path when no ESC bytes arrive in idle ground state.
- **FR-002d**: `TerminalEmulator` MUST record `ScreenRow.agent_span` only for writes preceded by `begin_agent_command()` while `is_semantic_shell_ready()` is `true` on the primary screen (never for human input), slice `vt_write` at exact OSC 3008 / OSC 133 boundary offsets, cap retained tracked spans at `64`, clear pending spans on manual typing/control keys without tripping the fallback breaker, and trip the fallback breaker when a prompt returns without `CommandStart` (`PS0` / `133;C`).
- **FR-003**: `TerminalEmulator::feed()` MUST drain `terminal.events()` on every call.
- **FR-004**: `crates/duthub-device/src/term.rs` MUST keep `#![forbid(unsafe_code)]` (inherited from `lib.rs`); zero `unsafe` anywhere outside `platform/duthub-platform/src/win32/`.
- **FR-005**: `print_annotation()` MUST save and replay `terminal.continuation()` so partial device escape sequences are preserved without corruption.
- **FR-006**: `snapshot_history()` MUST restore `ScrollViewport::Bottom` and default `Overscan` before returning.
- **FR-007**: `dependency_graph.rs` MUST forbid `ghostty-vt`, `ghostty-vt-sys`, and `alacritty_terminal` in thin clients and pure domain/wire crates.
- **FR-008**: `NOTICE`, `assets/licenses/libghostty-vt.txt`, and `apps/desktop/src/licenses.rs` MUST document `libghostty-vt` and its embedded static components.
- **FR-009**: `cargo xtask setup-zig` MUST verify exact SHA-256 checksums for all 6 supported `(os, arch)` Zig `0.17.0` archives and install under gitignored `.tools/zig/current/`.
- **FR-010**: `alacritty_terminal` MUST be removed from `Cargo.toml`, `crates/duthub-device/Cargo.toml`, `crates/duthub-bench/Cargo.toml`, and all production/test source imports (retained only in `dependency_graph.rs` forbidden lists).

## Error & Failure Semantics

| Error Variant / Code | Trigger Condition | Caller Recovery | Panic / `expect` Risk |
| --- | --- | --- | --- |
| `setup-zig` unsupported host | `(os, arch)` not in 6-entry table | Exit non-zero with clear English diagnostic | None |
| `setup-zig` checksum mismatch | Downloaded archive SHA-256 differs from pin | Delete temp dir and exit non-zero | None |
| `ghostty-vt` setter error | Unexpected library error on compile-time valid options | Panic with explicit invariant message | Documented invariant |
| `VtActor` channel closed | Thread panicked or exited | Async methods return `None` / default safely | None |

## Non-Functional Constraints

- **Concurrency & Locking**: Zero locks held across `.await`; `VtActor` isolates `!Send` `ghostty-vt` state on one dedicated OS thread.
- **Security & Isolation**: Kitty graphics, Glyph protocol, clipboard writes, title reports, pixel-size reports, and unsolicited Mode 2048 reports disabled (only strictly allowlisted numeric `CSI 0 n` / `R` / `8;<r>;<c> t` replies forwarded under rate limiting and write-lock/garble suppression); APC capped at 4 KiB.
- **Platform Matrix**: `x86_64-pc-windows-msvc` (`+crt-static`), `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` (zero `PT_INTERP`, zero `DT_NEEDED`).
- **Performance / Bounds**: Scrollback byte cap disabled in favor of line cap (`MIN_SCROLLBACK_ROWS..=MAX_SCROLLBACK_ROWS`); continuation buffer capped at 64 KiB; `VtActor` channel bounded at 256 commands; `SYNC_UPDATE_TIMEOUT = 1s`.

## Success Criteria *(mandatory)*

- **SC-001**: Zero `alacritty_terminal` occurrences outside `apps/desktop/tests/dependency_graph.rs` and historical spec notes.
- **SC-002**: `cargo test -p duthub-device --all-features` passes all existing migrated tests and all 6 new regression tests.
- **SC-003**: `cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --lib licenses` passes.
- **SC-004**: `cargo bench -p duthub-bench --bench hot_paths -- term_ --max-time 0.5` runs and reports timing/allocation results.
- **SC-005**: `cargo bin typos`, `bot-gate run fmt clippy arch-invariants`, and `cargo xtask check` pass cleanly.
- **SC-006**: `RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p duthubd` links cleanly with native MSVC `ghostty-vt-static.lib`.

## Known Debt & Deviations

None.

## Open Clarifications

None.
