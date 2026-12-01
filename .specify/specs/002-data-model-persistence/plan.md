# Architecture Plan: Data Model & Persistence

**Directory**: `.specify/specs/002-data-model-persistence/` | **Spec**: [spec.md](./spec.md)

## Summary

Pure schema, atomic storage, and `DutNode` domain-projection crate (`crates/duthub-core`) with zero async runtime, UI, or FFI dependencies.

## Technical Context

- **Crate**: `crates/duthub-core` (`lib`, `build`, `test`), Edition `2024`, `#![forbid(unsafe_code)]`.
- **Internal Dependencies**: None (leaf domain crate).
- **Key External Dependencies**: `serde`, `serde_json`, `thiserror`, `cap-std`, `tempfile`, `sha2`, `subtle`, `base64`, `uuid`.
- **Fixtures**: `docs/examples/settings.json`, `docs/examples/duts.json` (kept in `docs/examples/` because integration tests resolve `../../docs/examples/`).

## Crate & Dependency Boundaries

- Depended on by almost every crate in the workspace; must never pull `tokio`, `axum`, `gpui*`, `russh`, or `duthub-platform` (enforced by `apps/desktop/tests/dependency_graph.rs`).

## Ownership, Concurrency & Resource Model

- Config persistence uses `NamedTempFile` + `sync_all()` + atomic replace; initial creation uses `persist_noclobber` so concurrent startup cannot clobber user files `[crates/duthub-core/src/store.rs:100-107]`.
- Directory traversal safety relies on `cap_std::fs::Dir` and `symlink_metadata` checks to reject junctions/symlinks `[crates/duthub-core/src/store.rs:177-197]`.
- All secret material stays out of `settings.json` / `duts.json` via OS keyring references (`SecretStore`).

## Unsafe & FFI Inventory

`None` (`#![forbid(unsafe_code)]` at `crates/duthub-core/src/lib.rs:7`).

## Testing & Verification Strategy

- `cargo test -p duthub-core --test roundtrip`
- `cargo test -p duthub-core --test dut_node`
- `cargo test -p duthub-core --test capture_settings_roundtrip`
- `cargo test -p duthub-core --test tools_download_roundtrip`
- `cargo test -p duthub-core --test duts_garbled_roundtrip`

## Constitution Check

| Section | Status | Notes |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | Zero internal/runtime dependencies |
| §2 Quality Gates & SDD | Pass | Fixture roundtrips protect v1 schema |
| §3 Errors, English & i18n | Partial | `DATA-DEBT-01`: Chinese `DeviceError::Invalid` strings in `store.rs` |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | Atomic temp-file writes, `cap_std` safety |
| §5 Naming, Imports & Zero `#[allow]` | Pass | `#[expect(..., reason = "...")]` used (e.g. `agent_access.rs:51-69`) |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | `#![forbid(unsafe_code)]` |
| §7 Contracts, Licensing & Sync | Pass | `data-model.md` synced to `model.rs` |

## Incremental Normalization

1. Translate remaining Chinese `DeviceError::Invalid` strings in `crates/duthub-core/src/store.rs` to English (`DATA-DEBT-01`).
