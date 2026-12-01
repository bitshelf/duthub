# Implementation / Architecture Plan: [FEATURE]

**Directory**: `.specify/specs/[###-feature-name]/` | **Spec**: [spec.md](./spec.md)

**Note**: For brownfield baselines, document the **actual current implementation**, not desired future refactoring.

## Summary

[Primary requirement + technical approach / current architecture summary]

## Technical Context

- **Crates & Target Types**: [lib / bin / test crates]
- **Edition / MSRV / Toolchain**: Rust `2024` / MSRV `1.100` / `nightly-2026-11-26`
- **Target Platforms**: `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`
- **Primary Dependencies & Feature Flags**: [Exact crates and feature gates]
- **Storage / Wire Contracts**: [Files under `.duthub/`, IPC v1, MCP HTTP, A2A, or N/A]
- **Testing & Verification**: [`cargo xtask check`, `bot-gate run`, targeted `cargo test -p ...`]

## Crate & Dependency Boundaries

```text
.specify/specs/[###-feature-name]/
├── spec.md              # Behavior contracts & acceptance scenarios
├── plan.md              # This file (architecture & compliance)
├── data-model.md        # Schema/type contract (when applicable)
├── contracts/           # Wire/MCP/API contracts (when applicable)
└── tasks.md             # Ordered Spec -> Test -> Code tasks (for active changes)
```

- **Normal Dependencies**: [Verified from `cargo metadata`]
- **Dev-Dependencies**: [Test-only edges]
- **Architectural Boundary Checks**: Confirm `dependency_graph.rs` and `architecture_invariants.rs` remain satisfied.

## Ownership, Concurrency & Resource Model

- **Data Flow & Ownership**: [Actor / thread / task ownership]
- **Sync / Async Boundary**: [Lock scope, `spawn_blocking`, cancellation, no lock held across `.await`]
- **Teardown & RAII**: [`Drop` guards, process reaping, relay release, log flushing]

## Unsafe & FFI Inventory

- List every `unsafe` block, `unsafe fn`, `extern` boundary, and platform `#[cfg(...)]` path with its `// SAFETY:` / `# Safety` guarantee. Write `None` when the scope is `#![forbid(unsafe_code)]`.

## Testing & Verification Strategy

- **Existing Coverage**: [Exact integration/unit tests]
- **New / Characterization Tests**: [Tests to add before changing behavior]
- **Gate Commands**:
  - `cargo xtask check`
  - `bot-gate run fmt clippy arch-invariants`
  - `cargo test -p <crate> ...`

## Constitution Check

| Section | Status (`Pass` / `Partial` / `Fail`) | Notes / Deviations |
| --- | --- | --- |
| §1 Layering & Invariants | Pass | |
| §2 Quality Gates & SDD | Pass | |
| §3 Errors, English & i18n | Pass | |
| §4 Ownership, Concurrency & Anti-Bloat | Pass | |
| §5 Naming, Imports & Zero `#[allow]` | Pass | |
| §6 `unsafe`, FFI, Security & Sandbox | Pass | |
| §7 Contracts, Licensing & Sync | Pass | |

## Incremental Normalization / Complexity Tracking

> Record any justified constitution deviation or small follow-up refactor PRs (1 spec per PR).

| Topic | Why Needed / Deviation | Verification |
| --- | --- | --- |
| [Topic] | [Rationale] | [Test/gate] |
