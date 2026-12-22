# Requirements Checklist: `006-libghostty-vt-engine`

- [x] `ghostty-vt = "=0.9.0"` (locked to `0.9.0+ghostty-vt.1.0.1` in `Cargo.lock`) is confined strictly to `crates/duthub-device/src/term.rs`.
- [x] Zero `unsafe` code introduced in `crates/`, `apps/`, `platform/`, or `tools/`.
- [x] Kitty graphics (`storage_limit = 0`, file/temp-file/SHM off), Glyph protocol, clipboard writes, title reports, and size reports are explicitly disabled on creation and after RIS `reset()`.
- [x] `terminal.events()` is drained on every `feed()`.
- [x] `print_annotation()` preserves in-progress device CSI and OSC sequences via `continuation()`.
- [x] Mode 2026 render hold gates snapshot publication, clears on ESU / resize / reset, and recovers on 1-second timeout.
- [x] `snapshot_history()` always restores `ScrollViewport::Bottom` and default `Overscan`.
- [x] `dependency_graph.rs` guards against `ghostty-vt`, `ghostty-vt-sys`, and `alacritty_terminal` in thin clients and pure crates.
- [x] `NOTICE`, `assets/licenses/libghostty-vt.txt`, and `apps/desktop/src/licenses.rs` include complete `libghostty-vt` attribution.
- [x] `cargo xtask setup-zig` verifies SHA-256 checksums for Zig `0.17.0` and installs under gitignored `.tools/zig/current/`.
- [x] No top-level `specs/`, `openspec/`, or `.codex/` directories created.
- [x] All code comments, diagnostics, and tests are in English with no historical dates.
