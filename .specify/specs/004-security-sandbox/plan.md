# Architecture Plan: Security Model & Sandboxing

**Directory**: `.specify/specs/004-security-sandbox/` | **Spec**: [spec.md](./spec.md)

## Summary

Defense-in-depth across transport isolation (`duthub-ipc` / `duthub-remote`), authentication/authorization/leases (`duthub-core` / `duthub-mcp`), safe subprocess/filesystem guards (`duthub-core`), and OS-enforced containment (`duthub-sandbox` / `mxc-sdk`).

## Technical Context

- **Crates**: `duthub-core`, `duthub-ipc`, `duthub-remote`, `duthub-mcp`, `duthub-sandbox`, `duthub-platform`.
- **Key Security Crates**: `zeroize`, `subtle`, `sha2`, `cap-std`, `mxc-sdk`, `russh`.

## Crate & Dependency Boundaries

- Security policies live in pure crates (`duthub-core`, `duthub-sandbox`) without UI dependencies.
- Win32 pipe DACLs, single-instance guards, Job Objects, and keyring adapters live inside `platform/duthub-platform`.

## Ownership, Concurrency & Resource Model

- `AuthFailureLimiter` caps tracked source buckets at `MAX_TRACKED_AUTH_SOURCES = 1024` so rotating source addresses cannot exhaust memory `[crates/duthub-mcp/src/auth_http.rs:101-103]`.
- `ControlLeaseManager` holds all leases in memory (restart invalidates every lease ID) and polls waiters every 200 ms without requiring a Tokio runtime in `duthub-core` `[crates/duthub-core/src/lease.rs:6,12,28]`.
- `AuditSink` bounds on-disk growth via 8 MiB file rotation and daily rotation caps `[crates/duthub-core/src/audit.rs:12-14,29]`.

## Unsafe & FFI Inventory

- `crates/duthub-core`, `crates/duthub-ipc`, `crates/duthub-remote`, `crates/duthub-mcp`, `crates/duthub-sandbox`: **None** (`#![forbid(unsafe_code)]`).
- `platform/duthub-platform/src/win32/`: Win32 DACL named pipe (`pipe.rs`), Job Object (`job.rs`), parent watcher (`parent.rs`), process helpers (`process.rs`), single-instance guard (`single_instance.rs`) — full inventory in [`.specify/specs/001-daemon-architecture/plan.md`](../001-daemon-architecture/plan.md).

## Testing & Verification Strategy

- `cargo test -p duthub-core --test lease_invariants`
- `cargo test -p duthub-device --test lease_admission`
- `cargo test -p duthub-mcp --test http_auth_e2e --test workspace_fs_e2e`
- `cargo test -p duthub-sandbox --lib --test source_contract --test streaming_spawn`
- `cargo test -p duthub-transfer --test auth_failclosed --test isolation --test reject_paths`
- `cargo test -p duthub-desktop --test architecture_invariants`

## Constitution Check

| Section | Status | Notes |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | Pure policy crates separated from `duthub-platform` |
| §2 Quality Gates & SDD | Pass | Security test suites cover core invariants |
| §3 Errors, English & i18n | Pass | Structured `thiserror` enums, redacted `Debug` |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | Bounded maps/rings/channels and RAII guards |
| §5 Naming, Imports & Zero `#[allow]` | Pass | Verified by `architecture_invariants.rs` |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | Fail-closed auth, TOFU, and `mxc-sdk` containment |
| §7 Contracts, Licensing & Sync | Pass | Spec aligned with runtime code |
