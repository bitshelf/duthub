# Implementation Plan: Replace `alacritty_terminal` with `libghostty-vt`

**Directory**: `.specify/specs/006-libghostty-vt-engine/` | **Spec**: [spec.md](./spec.md)

## Summary

Replace `alacritty_terminal` (`0.26`) with `libghostty-vt 1.0.1` via crates.io wrapper `ghostty-vt = "=0.9.0"` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`) inside `crates/duthub-device/src/term.rs`, behind engine-agnostic `TerminalEmulator` (`!Send`) and `VtActor` (`Send + Debug`). Bootstrap pinned Zig `0.17.0` locally via `cargo xtask setup-zig` into gitignored `.tools/zig/current/`, harden `libghostty-vt` defaults (disabling Kitty graphics, Glyph protocol, clipboard writes, title/size reports), update boundary guards and third-party license notices, and migrate `real.rs`, `usb_shell.rs`, and `duthub-bench`.

## Technical Context

- **Crates & Target Types**: `duthub-device` (lib), `duthub-bench` (bench), `xtask` (bin), `duthub-desktop` (tests + `licenses.rs`)
- **Edition / MSRV / Toolchain**: Rust `2024` / MSRV `1.100` / `nightly-2026-11-26`
- **Target Platforms**: `x86_64-pc-windows-msvc` (`+crt-static`), `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`
- **Primary Dependencies & Feature Flags**: `ghostty-vt = { version = "=0.9.0", default-features = false, features = ["kitty-graphics"] }` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`; `kitty-graphics` adds zero dependencies and exposes the setters needed to disable Kitty graphics), `sha2` in `tools/xtask`, `base64` (dev-dep) in `crates/duthub-device`.
- **Storage / Wire Contracts**: Unchanged (`ScreenSnapshot`, `ScreenRow`).
- **Testing & Verification**: `cargo xtask setup-zig`, `cargo test -p xtask`, `cargo test -p duthub-device --all-features`, `cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --lib licenses`, `cargo bench -p duthub-bench --bench hot_paths -- term_ --max-time 0.5`, `cargo bin typos`, `bot-gate run fmt clippy arch-invariants`, `cargo xtask check`, `RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p duthubd`.

## Crate & Dependency Boundaries

```text
.specify/specs/006-libghostty-vt-engine/
├── spec.md
├── plan.md
├── tasks.md
└── checklists/
    └── requirements.md
```

- **Normal Dependencies**: Only `duthub-device` depends on `ghostty-vt`. `duthub-bench` drops its direct `alacritty_terminal` dev-dependency and uses `duthub_device::term::TerminalEmulator`.
- **Dev-Dependencies**: `duthub-device` adds `base64.workspace = true` for Kitty graphics APC security tests.
- **Architectural Boundary Checks**: `apps/desktop/tests/dependency_graph.rs` adds `"ghostty-vt"` and `"ghostty-vt-sys"` alongside `"alacritty_terminal"` in both thin-client and pure-crate forbidden lists.

## Ownership, Concurrency & Resource Model

- **Data Flow & Ownership**:
  - `TerminalEmulator` owns `ghostty_vt::Terminal`, `RenderState`, `RowIterator`, `CellIterator`, `scrollback_rows`, and `sync_started: Option<Instant>`.
  - `usb_shell.rs` creates `TerminalEmulator` directly on its existing dedicated OS thread `duthub-usb-shell-rx`.
  - `real.rs` spawns `VtActor`, which runs a dedicated OS thread `duthub-vt` owning `TerminalEmulator` exclusively and receiving `VtCmd` messages over a bounded `tokio::sync::mpsc::channel(256)`.
- **Sync / Async Boundary**:
  - Zero mutexes held across `.await`. `VtActor` uses `blocking_recv()` on its OS thread and `oneshot` channels for request-reply commands (`FeedAndSnapshot`, `TickSnapshot`, `ResetAndSnapshot`, `ReadHistory`).
- **Teardown & RAII**:
  - Dropping `VtActor` drops `tx`, closing the channel so `duthub-vt` exits cleanly without blocking async executors. Tests may call `shutdown(self)` to join the thread explicitly.

## Design Details

- **Color Resolution**:
  - Initialize `Palette::default()` (xterm 6x6x6 cube + grayscale ramp) and overwrite indices `0..16` with `BASE16` from `term.rs`. Leave default foreground/background unset (`None`) so unstyled cells yield `None`. Read OSC 10/11 overrides once per snapshot and honor `style.inverse`.
- **In-progress Escape Sequence Safety in `print_annotation`**:
  - Save `terminal.continuation()` (tracking enabled at 64 KiB). If non-empty, send CAN (`\x18`) to return to ground, reset SGR (`\x1b[0m`), emit `\r\n` if `cursor_x() > 0`, emit sanitized annotation + `\r\n`, and replay the saved continuation bytes.
- **Mode 2026 Synchronized Output**:
  - Drain `terminal.events()` on every `feed()`, arming `sync_started` on `Event::RenderHold(true)` and clearing on `Event::RenderHold(false)`, `resize()`, or `reset()`. Cross-check `Mode::SYNC_OUTPUT`. `flush_expired_sync(now)` clears `Mode::SYNC_OUTPUT` once `SYNC_UPDATE_TIMEOUT` (1s) elapses.
- **Scrollback & History Pagination**:
  - Disable default 10 MB byte cap (`set_scrollback_max_bytes(None)`) and enforce `set_scrollback_max_lines(Some(history))`.
  - Live snapshots scroll to `ScrollViewport::Bottom` and use `RenderState::set_overscan(Overscan { above, below: 0 })`.
  - History pages compute `start_idx..=end_idx`, scroll to `vp_top`, apply `Overscan`, filter rows by absolute index, and always restore `ScrollViewport::Bottom` and `Overscan::default()`.
- **Zig `0.17.0` Bootstrap**:
  - `cargo xtask setup-zig` downloads the pinned platform tarball from `ZIG_MIRROR` or `https://ziglang.org/download/0.17.0`, verifies exact SHA-256, extracts to `.tools/zig/current/`, and confirms `zig version == 0.17.0`. `xtask` resolves `ZIG` automatically for `check` and `self-test`, and `.cargo/config.toml` sets `[env] ZIG = { value = ".tools/zig/current/zig", relative = true }` (non-forced) so plain `cargo build`/`run`/`test`, `prek`, and `bot-gate` resolve `.tools/zig/current` automatically while still honoring an explicit `ZIG` override.

## Unsafe & FFI Inventory

None in workspace code. All modified workspace crates (`duthub-device`, `duthub-bench`, `xtask`, `duthub-desktop`) enforce `#![forbid(unsafe_code)]`. All C FFI bindings live inside the audited external crates.io packages `ghostty-vt` / `ghostty-vt-sys`.

## Testing & Verification Strategy

- **Existing Coverage**: All 18 existing unit tests in `crates/duthub-device/src/term.rs` migrated to `TerminalEmulator`.
- **New Regression Tests**:
  - `vt_actor_is_send_and_drops_cleanly`
  - `kitty_graphics_file_and_temp_file_are_disabled`
  - `osc_dynamic_palette_overrides_and_resets`
  - `combining_marks_preserve_char_offset_and_cursor`
  - `annotation_does_not_corrupt_in_progress_device_osc`
  - `contents_formatted_and_plain_roundtrip`
- **Gate Commands**: Recorded in the verification results section below once executed.

## Constitution Check

| Section | Status | Notes / Deviations |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | `ghostty-vt` confined to `duthub-device`; thin clients and pure crates guarded in `dependency_graph.rs`. |
| §2 Quality Gates & SDD | Pass | Sole spec under `.specify/specs/006-libghostty-vt-engine/`; verified via `bot-gate` and `cargo xtask check`. |
| §3 Errors, English & i18n | Pass | English-only comments/logs/errors; no historical dates; no UI string changes. |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | `!Send` engine isolated in `VtActor` OS thread; zero locks across `.await`. |
| §5 Naming, Imports & Zero `#[allow]` | Pass | `Debug` on all `pub` types; `#[must_use]` on pure getters; zero `#[allow]`. |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | `#![forbid(unsafe_code)]` preserved; Kitty graphics, Glyph, clipboard writes, and reports disabled. |
| §7 Contracts, Licensing & Sync | Pass | Wire contracts unchanged; `NOTICE`, `assets/licenses/libghostty-vt.txt`, `licenses.rs`, and baseline specs synced. |

## Incremental Normalization / Complexity Tracking

| Topic | Why Needed / Deviation | Verification |
| --- | --- | --- |
| `kitty-graphics` feature enabled on `ghostty-vt` | Adds zero crate dependencies and is required to call the setter APIs that explicitly disable Kitty graphics (enabled at 10 MB by default inside C `libghostty-vt`). | `kitty_graphics_file_and_temp_file_are_disabled` |
| Dedicated OS thread in `VtActor` | `ghostty-vt` handles are `!Send + !Sync` and `duthub-device` forbids `unsafe_code`; `run_real_session` requires a `Send` future on Tokio multi-thread runtime. | `vt_actor_is_send_and_drops_cleanly` |

## Verification Results

Observed on Windows (`x86_64-pc-windows-msvc`, `nightly-2026-11-26`, Zig `0.17.0`):

- `cargo xtask setup-zig`: `Verified SHA-256 for zig-x86_64-windows-0.17.0.zip`, `ZIG READY: D:\Users\luo-j\Desktop\serialmcp\duthub\.tools\zig\current\zig.exe`.
- Leftover checks: zero `todo!()`; `alacritty_terminal` appears only in `apps/desktop/tests/dependency_graph.rs`; no top-level `specs/`, `openspec/`, or `.codex/`.
- `cargo test -p xtask`: `4 passed; 0 failed`.
- `cargo test -p duthub-device --all-features --lib term::tests`: `29 passed; 0 failed; 1 ignored` (`0.05s`).
- `cargo test -p duthub-desktop --test architecture_invariants`: `4 passed; 0 failed`.
- `cargo test -p duthub-desktop --test dependency_graph`: `3 passed; 0 failed`.
- `cargo test -p duthub-desktop --lib licenses`: `1 passed; 0 failed`.
- `cargo test -p duthub-bench --benches`: passed.
- `cargo bench -p duthub-bench --bench hot_paths -- term_ --max-time 0.5`:
  - `term_contents_formatted`: fastest `49.49 µs`, median `57.84 µs`, mean `63.56 µs` (`2` allocs, `16.18 KB`).
  - `term_feed_and_snapshot (4096)`: fastest `302.4 µs`, median `438.1 µs` (`9.366 MB/s`, `60` allocs, `10.45 KB` alloc / `12.85 KB` max).
  - `term_feed_and_snapshot (32768)`: fastest `1.975 ms`, median `2.869 ms` (`11.42 MB/s`, `404` allocs, `72.29 KB` alloc / `92.61 KB` max).
  - `term_resize_reflow`: fastest `295.8 µs`, median `358.8 µs`, mean `395.5 µs`.
- `cargo bin typos --force-exclude --config .config/typos.toml`: passed (zero typos).
- `bot-gate config validate bot-gate.toml`: `OK config valid`.
- `bot-gate run fmt clippy arch-invariants`: `Gate passed` (`fmt`, `clippy`, `arch-invariants` all passed).
- `cargo xtask check`: `[1/3] fmt`, `[2/3] clippy --workspace --all-targets --all-features -- -D warnings`, `[3/3] cargo test --workspace --quiet` all passed (`XTASK CHECK OK`).
- `cargo test --workspace --all-features --quiet`: exit `0` (`duthub-device`: `206 passed; 0 failed; 4 ignored`; `duthub-desktop`: `108 passed; 0 failed`).
- `RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p duthubd`: exit `0` (`Finished release profile [optimized] target(s) in 5m 57s`).
