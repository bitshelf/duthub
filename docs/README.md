# Duthub Documentation

Duthub specifications and engineering rules are managed under **GitHub Spec Kit** (`.specify/`) as the single source of truth, paired with **RustBot** skills and **BotGate** (`bot-gate.toml`).

## Entry Points

- **Engineering Constitution**: [`.specify/memory/constitution.md`](../.specify/memory/constitution.md) — Workspace invariants, error/lint/safety rules, anti-bloat discipline, and dual-tool SDD governance.
- **Specification Index**: [`.specify/specs/README.md`](../.specify/specs/README.md) — Baseline specifications migrated from legacy `docs/`:
  - [`001-daemon-architecture`](../.specify/specs/001-daemon-architecture/spec.md) — Headless daemon (`duthubd`), thin GPUI/TUI clients, enforced crate invariants, and SSH remote topology.
  - [`002-data-model-persistence`](../.specify/specs/002-data-model-persistence/spec.md) — `.duthub/` layout, config ownership, `tools.capture`, `DutNode`, and v1 JSON schema.
  - [`003-ipc-mcp-contract`](../.specify/specs/003-ipc-mcp-contract/spec.md) — `IPC_PROTO_VERSION = 1` NDJSON protocol (`8 MiB` max frame), MCP Streamable HTTP tools, and transfer/workspace routes.
  - [`004-security-sandbox`](../.specify/specs/004-security-sandbox/spec.md) — Zero-TCP daemon IPC, named pipe/UDS auth, SSH TOFU & `zeroize`, MCP Bearer/leases/manual takeover, and `mxc-sdk` sandboxing.
- **Configuration Test Fixtures**: [`examples/settings.json`](examples/settings.json), [`examples/duts.json`](examples/duts.json) — Retained here as roundtrip test fixtures for `duthub-core`.
- **Quality Gate & Agent Rules**: [`bot-gate.toml`](../bot-gate.toml), [`AGENTS.md`](../AGENTS.md).

## Local SDD Tooling Setup (Automatic Per Workspace)

Spec Kit skills under `.agents/skills/speckit-*/` are tracked in Git. `rust-bot` and `bot-gate` are pinned in `[workspace.metadata.bin]` (installed into `.bin/` via `cargo-run-bin`). Upstream RustBot packs under `.agents/` and local `specify-cli` under `.tools/specify/` are gitignored and automatically bootstrapped via `xtask` (no `.codex/` or `openspec/`):

```powershell
cargo xtask setup-sdd
```
