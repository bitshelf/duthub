# Architecture Plan: Daemon IPC & MCP API Contract

**Directory**: `.specify/specs/003-ipc-mcp-contract/` | **Spec**: [spec.md](./spec.md)

## Summary

Separates pure wire framing (`duthub-proto`) from local IPC transport (`duthub-ipc`), Streamable HTTP MCP/transfer serving (`duthub-mcp`), per-DUT A2A surface (`duthub-a2a`), and runtime orchestration (`duthub-headless`).

## Technical Context

- **Crates**: `duthub-proto` (pure), `duthub-ipc`, `duthub-mcp` (axum + rmcp), `duthub-a2a`, `duthub-headless`.
- **Edition / Safety**: Rust `2024`, `#![forbid(unsafe_code)]` across all crates in scope.

## Crate & Dependency Boundaries

- `duthub-proto` -> `duthub-core` only (no `tokio`, no `axum`, no `gpui`).
- `duthub-ipc` -> `duthub-core`, `duthub-proto`.
- `duthub-mcp` -> `duthub-core`.
- `duthub-a2a` -> `duthub-core`, `duthub-mcp`.
- `duthub-headless` aggregates all protocol hosts and injects `McpState`.

## Ownership, Concurrency & Resource Model

- Streaming HTTP uploads use a dedicated blocking `BufWriter` (4 MiB) connected by a bounded 16-item channel so memory stays `O(1)` and network I/O overlaps disk writes and SHA-256 hashing `[crates/duthub-mcp/src/http_transfer.rs:49-52,114-120]`.
- `ActiveUploadGuard` RAII releases `(dut_id, filename)` upload reservations on drop `[crates/duthub-mcp/src/http_transfer.rs:92-104]`.
- Event bus uses per-session ring buffers (cap 2000) with a separate `latest_screen` slot `[crates/duthub-device/src/bus.rs:18-39]`.

## Unsafe & FFI Inventory

`None` (all crates in scope enforce `#![forbid(unsafe_code)]`).

## Testing & Verification Strategy

- `cargo test -p duthub-proto`
- `cargo test -p duthub-mcp --test http_auth_e2e --test media_ops --test workspace_fs_e2e`
- `cargo test -p duthub-a2a`

## Constitution Check

| Section | Status | Notes |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | `duthub-proto` stays runtime-free |
| §2 Quality Gates & SDD | Pass | Contracts synced with `server.rs` and `skills/duthub/` |
| §3 Errors, English & i18n | Partial | `API-DEBT-02` minor test message text (`> 1 MiB`) |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | Bounded streaming upload pipeline & RAII upload guard |
| §5 Naming, Imports & Zero `#[allow]` | Pass | Redacted `Debug` on token DTOs |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | Bearer, Host/Origin, and Plan allowlist enforced |
| §7 Contracts, Licensing & Sync | Pass | IPC v1 and MCP contracts documented |
