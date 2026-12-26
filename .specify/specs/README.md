# Duthub SDD Specifications (`.specify/specs/`)

This directory is the **single source of truth** for Duthub's architecture, data model, wire/MCP contracts, and security invariants, managed with **GitHub Spec Kit** (`specify-cli`).

## Baseline Specifications

Migrated from the legacy `docs/` Markdown files and verified against HEAD source code and tests:

| ID | Directory | Legacy Source | Scope |
| --- | --- | --- | --- |
| `001` | [`001-daemon-architecture/`](./001-daemon-architecture/spec.md) | `docs/ARCHITECTURE.md` (+ open items from local `ARCHITECTURE_REVIEW.md`) | Headless daemon (`duthubd`), thin GPUI/TUI clients, enforced crate invariants, companion vs. standalone lifecycle, SSH remote topology, static Linux musl build |
| `002` | [`002-data-model-persistence/`](./002-data-model-persistence/spec.md) | `docs/DATA_MODEL.md` + `docs/examples/*.json` | `.duthub/` workspace layout, config file ownership & `baseRevision`, `tools.capture`, `DutNode` aggregation/recipes, camelCase persistence schema |
| `003` | [`003-ipc-mcp-contract/`](./003-ipc-mcp-contract/spec.md) | `docs/API_CONTRACT.md` (+ open items from local `MCP_TEST_REPORT.md`) | `IPC_PROTO_VERSION = 1` NDJSON protocol (`MAX_FRAME_BYTES = 8 MiB`), all `Method` families, MCP Streamable HTTP tools, HTTP transfer/workspace routes, `.mcp.json` LAN IP resolution |
| `004` | [`004-security-sandbox/`](./004-security-sandbox/spec.md) | `docs/SECURITY.md` | Zero-TCP daemon IPC, named pipe/UDS auth, SSH TOFU & `zeroize` secrets, MCP Bearer/grants/leases/manual takeover, `#![forbid(unsafe_code)]`, `mxc-sdk` OS sandboxing |
| `005` | [`005-flash-preflight-inspection-recovery/`](./005-flash-preflight-inspection-recovery/spec.md) | Bug feedback RCA (superseded) | `flash_list` preflight, `Protected` flash mutual exclusion with clean `Protected -> Free` exit (`NeedsInspection` and heuristic flash failure classification removed), real-time `lease_changed` push, and non-silent serial write denials |
| `006` | [`006-libghostty-vt-engine/`](./006-libghostty-vt-engine/spec.md) | VT engine migration | Replace `alacritty_terminal` with `libghostty-vt` (`ghostty-vt = "=0.9.0+ghostty-vt.1.0.1"`) behind `TerminalEmulator` & `VtActor`, security hardening, and Zig `0.17.0` bootstrap |
| `007` | [`007-serial-log-boot-learn-mcp/`](./007-serial-log-boot-learn-mcp/spec.md) | Serial/MCP overhaul | Per-DUT `disableLogPersistence`, inline header DUT name & consolidated Serial panel, boot-learning nested-runtime fix & KMP/ANSI matching, read-only `list_com_ports`, and prompt-aware `serial_exec` |
| `008` | [`008-garble-log-guard-mcp-baud/`](./008-garble-log-guard-mcp-baud/spec.md) | Garble guard & baud lease | UTF-8-aware zero-pollution `RxGarbleGuard` (`serial.garbleGuard` default `true`), confirmed rollback `SetBaud`, and temporary TTL-leased MCP `serial_set_baud` |
| `009` | [`009-terminal-drag-selection-scroll/`](./009-terminal-drag-selection-scroll/spec.md) | Drag-selection auto-scroll | Shared `SelectionDragScroll` for main terminal & USB side shell, window-level pointer tracking, edge-clamped alignment, unblocked `session.history` paging during drag, wheel-while-dragging, `Shift+Click`, and completed selection preservation |
| `010` | [`010-dut-domains/`](./010-dut-domains/spec.md) | Cgroup-style DUT domains | Hierarchical `Domain` tree (`root` + `dom-*`), flat shared images under `domains/<name>/image/`, `EndpointScope::{Dut, Domain}`, monotonic action delegation, domain MCP endpoints/tokens, and domain-hosted Agents |

## Governance & Tooling Roles

- **Constitution**: [`.specify/memory/constitution.md`](../memory/constitution.md)
- **Templates**: [`.specify/templates/`](../templates/)
- **Spec Kit Layout**: All specifications live under `.specify/specs/` (no top-level `specs/` directory, no `openspec/` directory, no `.codex/` directory).
- **Searchability**: [`.rgignore`](../../.rgignore) un-ignores `.specify/memory/`, `.specify/specs/`, `.specify/templates/`, and `.agents/skills/` for ripgrep and AI agents.
- **RustBot + BotGate**: RustBot 2.x skills provide Rust engineering/audit/test workflows inside `.agents/` (gitignored upstream bundles; install locally via `rust-bot install && rust-bot init --icode --project --skip-mcp --quiet`). Quality gates run via `cargo xtask check` and `bot-gate` ([`bot-gate.toml`](../../bot-gate.toml)).

## Adding Incremental Specs

1. Create a new spec directory under `.specify/specs/NNN-short-name/` (via `/speckit-specify` or `python .specify/scripts/python/create_new_feature.py`).
2. Follow the skill-based Spec Kit loop: `/speckit-constitution` → `/speckit-specify` → `/speckit-plan` → `/speckit-tasks` → `/speckit-implement` ⇄ `/speckit-converge` (repeat until `Converged`) → Verify → Spec Sync. Note that `specify init` uses `--integration <name>` (replacing deprecated `--ai`); do not run `specify init --force` over the customized `.specify/specs/` layout.
3. Update the affected baseline spec (`001`–`004`) whenever a change modifies `pub` APIs, wire protocols, persisted schemas, or security invariants.
4. Run `cargo bin typos --force-exclude --config .config/typos.toml`, `cargo bin bot-gate run fmt clippy arch-invariants`, and `cargo xtask check` before completing the change.
