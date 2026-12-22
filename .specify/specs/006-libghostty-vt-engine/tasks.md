---
description: "Rust SDD task list for replacing alacritty_terminal with libghostty-vt"
---

# Tasks: Replace `alacritty_terminal` with `libghostty-vt`

**Input**: Design documents from `.specify/specs/006-libghostty-vt-engine/`

**Prerequisites**: `spec.md`, `plan.md`, `checklists/requirements.md`

**Execution Discipline**: Follow **Spec -> Tooling -> Deps/Guards/Licenses -> Tests & Implementation -> Verification & Spec Sync**.

---

## Phase 1: Spec Kit Artifacts & Baseline Sync

- [x] T001 Author `.specify/specs/006-libghostty-vt-engine/spec.md`, `plan.md`, `tasks.md`, and `checklists/requirements.md`
- [x] T002 Set `.specify/feature.json` to `.specify/specs/006-libghostty-vt-engine`
- [x] T003 [P] Sync `.specify/specs/README.md`, `.specify/specs/001-daemon-architecture/spec.md`, and `.specify/memory/constitution.md` with `ghostty-vt` / `ghostty-vt-sys`

## Phase 2: Project-Local Zig `0.17.0` Bootstrap & CI

- [x] T004 Add `/.tools/` to `.gitignore` and `sha2.workspace = true` to `tools/xtask/Cargo.toml`
- [x] T005 Implement `cargo xtask setup-zig`, `resolve_zig`, and unit tests in `tools/xtask/src/main.rs`
- [x] T006 Run `cargo xtask setup-zig` and verify `zig version == 0.17.0`
- [x] T007 [P] Update `.github/workflows/crate-compile.yml`, `.github/workflows/release.yml`, `.github/workflows/benchmarks.yml`, and `scripts/cross-aarch64.sh`

## Phase 3: Dependencies, Boundary Guards & License Notices

- [x] T008 Update `Cargo.toml`, `crates/duthub-device/Cargo.toml`, and `crates/duthub-bench/Cargo.toml`
- [x] T009 [P] Add `"ghostty-vt"` and `"ghostty-vt-sys"` to `apps/desktop/tests/dependency_graph.rs`
- [x] T010 [P] Add `assets/licenses/libghostty-vt.txt`, update `NOTICE`, and register in `apps/desktop/src/licenses.rs`

## Phase 4: `TerminalEmulator`, `VtActor`, Tests, Callers & Benchmarks

- [x] T011 Implement `TerminalEmulator` and `VtActor` in `crates/duthub-device/src/term.rs`
- [x] T012 Migrate all 18 existing `term.rs` unit tests and add 6 new regression tests (including `VtActor`, Kitty graphics security, OSC 4 reset, combining marks, partial OSC annotation, formatted/plain roundtrip)
- [x] T013 [P] Migrate `crates/duthub-device/src/real.rs` to `VtActor`
- [x] T014 [P] Migrate `crates/duthub-device/src/usb_shell.rs` to `TerminalEmulator`
- [x] T015 [P] Migrate `crates/duthub-bench/benches/hot_paths.rs` to `TerminalEmulator` and add `term_resize_reflow` and `term_contents_formatted`

## Phase 5: Deterministic Verification & Spec Sync

- [x] T016 Confirm zero `todo!()` and zero leftover `alacritty_terminal` references outside `dependency_graph.rs`
- [x] T017 Run `cargo test -p xtask`, `cargo test -p duthub-device --all-features`, `cargo test -p duthub-desktop --test dependency_graph --test architecture_invariants --lib licenses`
- [x] T018 Run `cargo test -p duthub-bench --benches` and `cargo bench -p duthub-bench --bench hot_paths -- term_ --max-time 0.5`
- [x] T019 Run `cargo bin typos --force-exclude --config .config/typos.toml`, `bot-gate config validate bot-gate.toml`, `bot-gate run fmt clippy arch-invariants`, and `cargo xtask check`
- [x] T020 Run `cargo test --workspace --all-features` and `RUSTFLAGS="-C target-feature=+crt-static" cargo build --release -p duthubd`
- [x] T021 Record observed results in `plan.md` and mark all tasks complete in `tasks.md`
