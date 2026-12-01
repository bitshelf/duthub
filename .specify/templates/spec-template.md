# Feature Specification: [FEATURE NAME]

**Feature ID / Directory**: `.specify/specs/[###-feature-name]/`

**Status**: Draft | Baseline | Active | Deprecated

**Owning Crates**: `[crates/*, apps/*, platform/*]`

**Input**: User description / source baseline: "$ARGUMENTS"

## Overview & Boundaries *(mandatory)*

- **Responsibilities**: [What this module/feature owns]
- **Out of Scope**: [Explicit non-goals]
- **Upstream Callers / Downstream Dependencies**: [Crate, IPC, MCP, or OS boundaries]

## Domain Model & Public Contracts

- **Core Types & Invariants**: [Key structs, enums, traits, newtypes with source refs `[src/path/file.rs:line]`]
- **Wire / Persistence Keys**: [`camelCase` serde fields, `skip_serializing_if` defaults, backward-compatibility rules]

## User / Caller Scenarios & Testing *(mandatory)*

### Scenario 1 - [Brief Title] (Priority: P1)

[Describe this caller journey in plain language]

**Independent Test**: [Exact `cargo test` command or scenario verifying this slice independently]

**Acceptance Scenarios**:

1. **Given** [initial state], **When** [action], **Then** [expected outcome] `[path/to/test.rs:line]`
2. **Given** [boundary/error state], **When** [action], **Then** [expected outcome]

### Edge Cases

- What happens when [boundary condition]?
- How does the system handle [disconnect / restart / permission / concurrency failure]?

## State Machine & Lifecycle *(include when stateful)*

- **States**: [Enum variants]
- **Transitions & Illegal-State Handling**: [Event -> Next state / error]

## Requirements *(mandatory)*

- **FR-001**: System MUST [specific observable behavior] `[src/path/file.rs:line]`
- **FR-002**: System MUST [boundary / authorization / persistence invariant] `[src/path/file.rs:line]`
- **FR-003**: System MUST [unclear item marked `[NEEDS CLARIFICATION: specific question]`]

## Error & Failure Semantics

| Error Variant / Code | Trigger Condition | Caller Recovery | Panic / `expect` Risk |
| --- | --- | --- | --- |
| `[ErrorVariant / CODE]` | [Exact trigger] | [Deterministic recovery] | [None or documented invariant] |

## Non-Functional Constraints

- **Concurrency & Locking**: [Locking rules, cancellation, no lock across `.await`]
- **Security & Isolation**: [Auth, grant, lease, sandbox, path confinement]
- **Platform Matrix**: [Windows 11 26100+ / Linux glibc / `aarch64-unknown-linux-musl`]
- **Performance / Bounds**: [Buffer caps, frame limits, timeouts, resource quotas]

## Success Criteria *(mandatory)*

- **SC-001**: [Measurable, testable criterion]

## Known Debt & Deviations

> Record suspected bugs, historical hacks, or constitution deviations objectively here rather than normalizing them as requirements.

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `[DEBT-01]` | High / Medium / Low | [Area] | [Description] `[path:line]` | Open |

## Open Clarifications

- `[NEEDS CLARIFICATION: ...]` (or `None`)
