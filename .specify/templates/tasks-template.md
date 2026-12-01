---
description: "Rust SDD task list template (Spec -> Test -> Code)"
---

# Tasks: [FEATURE NAME]

**Input**: Design documents from `.specify/specs/[###-feature-name]/`

**Prerequisites**: `spec.md`, `plan.md` (plus `data-model.md` / `contracts/` when present)

**Execution Discipline**: Follow **Spec → Test → Code**. Write failing tests before production code for every acceptance scenario and bug reproduction. Keep each change reviewable and free of speculative abstractions (Rule of Three).

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Independent task (distinct files, no blocking dependency)
- **[Story]**: Acceptance scenario / story label (e.g., `S1`, `S2`)
- Include exact crate/file paths and the deterministic verification command.

---

## Phase 1: Baseline & Contract Types (Spec-as-Type)

- [ ] T001 Confirm types, enums, error variants (`thiserror`), and serde keys in `crates/<crate>/src/...`
- [ ] T002 [P] Confirm constitution constraints (zero `#[allow(...)]`, `#![forbid(unsafe_code)]`, redacted `Debug`, `#[must_use]`, `#[non_exhaustive]`)

## Phase 2: Failing Tests First (Red)

- [ ] T003 [P] [S1] Add failing unit/integration/roundtrip test in `crates/<crate>/tests/<name>.rs`
- [ ] T004 [P] [S2] Add failing edge-case / authorization / concurrency test in `crates/<crate>/tests/<name>.rs`
- [ ] T005 Verify tests fail for the expected reason: `cargo test -p <crate> --test <name>`

## Phase 3: Minimal Implementation (Green)

- [ ] T006 [S1] Implement minimal production change in `crates/<crate>/src/...`
- [ ] T007 [S2] Handle error/boundary cases without swallowing errors (`let _ =` / `.ok()`) or stacking blind `if` patches
- [ ] T008 Update UI localization (`zh-CN.json` + `en-US.json`) if product strings changed

## Phase 4: Spec Sync & Deterministic Gates

- [ ] T009 Synchronize `.specify/specs/[###-feature-name]/` (and `skills/duthub/` / `NOTICE` / `licenses.rs` if affected)
- [ ] T010 Run `cargo bin typos --force-exclude --config .config/typos.toml`
- [ ] T011 Run `bot-gate run fmt clippy arch-invariants`
- [ ] T012 Run `cargo xtask check` (must print `XTASK CHECK OK`)
- [ ] T013 If `unsafe`/FFI-adjacent code changed, run targeted `cargo +nightly miri test -p <crate>` (document platform limits for Win32)
