# Duthub Engineering Constitution

- **Version**: 1.0.0
- **Edition**: Rust `2024`
- **MSRV**: `1.100` (pinned toolchain: `nightly-2026-11-26` in `rust-toolchain.toml`, next-generation trait solver enabled globally; fallback temporarily via `RUSTFLAGS=-Znext-solver=coherence` on upstream solver regressions)
- **Targets**: `x86_64-pc-windows-msvc` (Windows 11 Build 26100+ with native PSEC 1.1+), `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-musl` (static `duthubd`)
- **Core Stack**: `gpui-kit` (desktop only), `tokio`, `axum`, `rmcp`, `russh`, `serde`, `serde_json`, `thiserror`, `anyhow`, `tracing`, `mxc-sdk`, `zeroize`, `subtle`, `cap-std`
- **Baseline References**: Rust Official Style Guide, Rust API Guidelines, Google Rust Style Guide (Tailored), Microsoft Pragmatic Rust Guidelines, `AGENTS.md`

---

## 1. Layering & Mechanical Architectural Invariants

This workspace enforces strict unidirectional layering across 26 crates. Violations are rejected mechanically by `apps/desktop/tests/dependency_graph.rs` and `apps/desktop/tests/architecture_invariants.rs` on both `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`:

1. **Pure Domain & Wire Crates (`crates/duthub-core`, `crates/duthub-proto`)**:
   - Runtime-free and UI-free: never depend on `mio`, `axum`, `reqwest`, `russh`, `gpui-kit`, `duthub-platform`, `ghostty-vt`, `ghostty-vt-sys`, `alacritty_terminal`, `portable-pty`, `serialport`, or `tokio-serial`.
   - `crates/duthub-proto/Cargo.toml` must never declare `tokio` as a direct dependency.
   - Public types follow Rust API Guidelines: typed errors (`thiserror`), minimal visibility, `Debug` (redacted for credentials/tokens), `#[must_use]`, and `#[non_exhaustive]`.
2. **Library Crates (`crates/*`)**:
   - Never depend on `duthub-platform`.
   - Enforce `#![forbid(unsafe_code)]` at every crate root and integration test.
3. **Platform FFI Adapter (`platform/duthub-platform`)**:
   - Sole home for OS FFI `unsafe` code, confined strictly to `platform/duthub-platform/src/win32/`.
   - Non-Windows modules under `platform/duthub-platform/` contain zero `unsafe`.
4. **Thin Clients (`apps/desktop`, `apps/duthub-tui`)**:
   - `gpui-kit` (and `gpui*`) is strictly confined to `apps/desktop`.
   - `apps/desktop/Cargo.toml` must never directly depend on `windows`.
   - Thin clients never depend on `duthub-headless`, `duthubd`, `duthub-device`, `duthub-control`, `duthub-flash`, `duthub-adb`, `duthub-media`, `duthub-openocd`, `duthub-hid`, `duthub-mcp`, `duthub-a2a`, `duthub-agent`, `duthub-sandbox`, `duthub-tooldown`, or `duthub-transfer`.
5. **Daemon & Unified Entrypoint (`apps/duthubd`, `apps/duthub`, `crates/duthub-headless`)**:
   - Own hardware access, serial/USB sessions, protocol servers (MCP/A2A), hosted Agent sessions, and configuration persistence.
   - All `apps/*` roots enforce `#![forbid(unsafe_code)]`.

---

## 2. Deterministic Quality Gates & Dual-Tool Governance

### SDD Tooling Roles (Single Source of Truth)

- **Specifications**: GitHub Spec Kit (`specify-cli`) owns the **sole** specification tree under `.specify/` (`.specify/memory/`, `.specify/specs/`, `.specify/templates/`, `.specify/scripts/`). Do **not** introduce a top-level `specs/` directory, do **not** introduce `openspec/`, and do **not** create `.codex/`.
- **Rust Skills & Structured Gate**: RustBot (`rust-bot`, initialized via `rust-bot init --icode --project --skip-mcp --quiet` into `.agents/`) provides Rust engineering/audit/test skills; BotGate (`bot-gate`, configured in `bot-gate.toml`) provides structured JSON/Markdown gate reports under `.botgate/` (gitignored).
- **Upgrade Note**: After upgrading `specify-cli` or re-running `specify init --force`, re-verify that `.specify/scripts/python/create_new_feature.py` and `.agents/skills/speckit-specify/SKILL.md` still target `.specify/specs/` rather than top-level `specs/`.

### Required Verification Commands

No task is complete without actual command output (verbal assertions never substitute):

```bash
# Primary repository gate (fmt + clippy --all-targets --all-features -D warnings + workspace tests)
cargo xtask check

# Structured BotGate report (.botgate/report.json & .botgate/report.md)
bot-gate config validate bot-gate.toml
bot-gate run fmt clippy arch-invariants

# Pre-commit / pre-push hooks (prek.toml)
cargo bin typos --force-exclude --config .config/typos.toml

# Supply-chain policy check (when cargo-deny is installed)
cargo deny check

# Full-feature regression & UI self-test (only when window rendering changes)
cargo test --workspace --all-features
cargo xtask self-test

# Targeted Miri verification when modifying unsafe-adjacent or cross-platform logic
cargo +nightly miri test -p <crate>
```

- All Cargo build outputs must stay inside the repository's `target/` directory (exception: `CARGO_TARGET_DIR=/var/tmp/duthub-target` on Linux build hosts with constrained `/home` space).
- Formatting, imports, and static rules belong to `rustfmt`, `clippy.toml`, and `[workspace.lints]` in `Cargo.toml`; this constitution governs architecture, contracts, and semantic invariants.

---

## 3. Error Semantics, Language & Localization

### Error Semantics Triad

- **`Option<T>`**: Expected, normal-domain absence of a value.
- **`Result<T, E>`**: Recoverable external, user, I/O, network, protocol, or authorization failures.
  - **Library crates**: Typed `thiserror` error enums implementing `std::error::Error + Send + Sync + 'static`. Do not leak `anyhow::Error` or bare untyped `String` where structured variants belong.
  - **Applications / CLI entrypoints**: `anyhow` is permitted to attach execution context.
- **`panic!`**: Strictly reserved for broken internal invariants.
  - Avoid unjustified `.unwrap()` in production library code; use `.expect("clear invariant reason")` when an invariant holds.
  - Never use `std::panic::catch_unwind` as business control flow (FFI unwind boundaries excluded).
  - Lock acquisition on `Mutex`/`RwLock` must use `duthub_core::util::{lock,read,write}_unpoisoned` or `.expect(...)` stating the invariant.

### Language & Localization

- All owned Rust source comments, rustdoc, tests, scripts, CI diagnostics, `tracing::*` logs, `println!`/`eprintln!`, `#[ignore]` reasons, `panic!`, and test failure messages must be written in **English**.
- Do not embed historical change dates (for example, `2026-xx-xx`) in code comments or diagnostics.
- Product UI strings must go through `crate::i18n::label` / `message`, updating `zh-CN.json` and `en-US.json` together.

---

## 4. Type System, Ownership, Concurrency & Anti-Bloat Rules

### Correctness by Construction

- Model mutually exclusive states with `enum` state machines rather than loose `bool`/`Option<T>` combinations.
- Use newtypes to isolate distinct semantic identifiers (e.g., `DutId`, `LeaseId`).
- Prefer borrowed slice parameters (`&str`, `&[T]`, `&Path`) over `&String`, `&Vec<T>`, `&PathBuf`.
- Avoid >16 KiB stack arrays, unnecessary `.clone()`, intermediate `.collect::<Vec<_>>()`, and `push_str(&format!(...))`.
- Use `try_from`, `cast_signed`, and `cast_unsigned` instead of lossy `as` casts.
- Never hold synchronous lock guards across `.await` (`await_holding_lock = "deny"`). Move blocking I/O and heavy computation to async APIs, `spawn_blocking`, or dedicated worker threads with explicit cancellation and teardown ownership.
- Release writer locks before invoking error-annotation callbacks on serial log paths.
- Use `Command::env` or dependency injection in tests; never mutate process environment globally (`std::env::set_var` is disallowed by `clippy.toml`).

### Anti-Bloat Hard Constraints

- **Rule of Three**: Do not extract speculative traits or generic frameworks until the same logic appears in 3+ real call sites.
- **No Redundant Internal DTO Layers**: Do not clone near-identical structs across internal module boundaries without a genuine wire/serialization or security-boundary reason.
- **Delete-Old-First**: When refactoring internals, replace call sites directly rather than leaving `foo_v2()`, dead `legacy_mode` flags, or commented-out code.
- **Entropy Control**: Keep each feature/fix change scoped to a single reviewable PR; remove complexity during review and schedule periodic entropy-reduction/refactor specs when debt accumulates.

### Runtime Small-Bug Deterministic RCA Loop

1. Capture context via `tracing` (`#[tracing::instrument]`, `RUST_LOG`).
2. Minimize the failing input or event sequence.
3. Write a failing reproduction test (**Red**) before changing production code.
4. Perform read-only Root Cause Analysis: identify the violated invariant, check whether the spec missed the case or the code violated the spec, and prefer shrinking illegal states with types rather than stacking defensive `if` patches.
5. Apply the minimal fix (**Green**) and update the owning `.specify/specs/<feature>/spec.md` edge case in the same change.

---

## 5. Naming, Imports & Lint Discipline

- **Zero `#[allow(...)]` attributes**: Every lint suppression across `crates/`, `apps/`, and `platform/` must use `#[expect(..., reason = "...")]`. Enforced statically by `apps/desktop/tests/architecture_invariants.rs`.
- **Rust API Guidelines Naming**: `as_*` (borrow), `to_*` (expensive conversion), `into_*` (consuming conversion); constructors `new`/`try_new`/`from_*`; getters without `get_`; collections with `len()` provide `is_empty()`.
- **Public Types**: Implement `Debug` on all public types (`missing_debug_implementations = "warn"`). Types carrying secrets, tokens, passphrases, or credentials must provide a manually redacted `Debug` implementation.
- **Exhaustiveness & Return Values**: Annotate extensible public enums/structs with `#[non_exhaustive]` and pure/critical-return functions with `#[must_use]`.
- **Wildcard Imports**: Avoid `use foo::*;` outside `prelude` and `use super::*;` in test modules.
- **Control Flow**: Prefer `match` (including tuple/guard patterns) over long `if / else if` chains.

---

## 6. `unsafe`, FFI, Security & Sandbox Redlines

1. **Strict `unsafe` Isolation**:
   - All `crates/*` and `apps/*` enforce `#![forbid(unsafe_code)]`.
   - `unsafe` is permitted **only** inside `platform/duthub-platform/src/win32/`.
   - Every `unsafe` block and `unsafe impl` requires an adjacent English `// SAFETY:` comment establishing the exact invariants (`undocumented_unsafe_blocks = "deny"`).
   - Every `unsafe fn` requires a `# Safety` rustdoc section (`missing_safety_doc = "deny"`).
   - Review aliasing, initialization, thread affinity, `Send`/`Sync`, `Drop`, and unwind boundaries on every Win32 FFI change, and pair with native Windows verification.
2. **Transport & Access Isolation**:
   - `duthubd` never opens a client control TCP listener; local IPC uses owner-only Windows named pipes or `0700` Unix sockets with per-boot constant-time token checks (`subtle::ConstantTimeEq`).
   - Remote control tunnels exclusively over pure-Rust SSH (`russh`) with TOFU SHA-256 host-key pinning (fail-closed on `HostKeyMismatch`).
   - MCP HTTP always enforces Bearer authentication, `Host`/`Origin` validation, and `lanAccess` / `mcpLoopbackOnlyDuts` listener binding rules. Tokens, lease handles, and single-use approvals are distinct credentials re-verified before hardware dispatch.
   - Manual takeover revokes agent leases and blocks every write path at the real I/O boundary while keeping read/capture active.
   - Secrets live in the OS keyring (`SecretStore`) or `zeroize::Zeroizing` wrappers; MCP credentials persist via `save_settings_secured`.
3. **Sandboxing**:
   - OS-enforced isolation is provided exclusively by `mxc-sdk`. Validate policy before creating a cell; never add automatic fallback/downgrade paths.
   - On Windows without default env inheritance, preserve `SYSTEMROOT` and point `LOCALAPPDATA` inside the cell.

---

## 7. Persistence, Wire Contracts, Licensing & Drift Prevention

- Configuration lives under `<workdir>/.duthub/` (priority: `--workdir`, saved `workspaceDir`, executable directory); runtime artifacts live under `.duthub/data/`; downloaded tool assets under `.duthub/tools/` (lookup order: explicit path, downloaded path, `PATH`); per-DUT directories sit at `<workdir>/<dut-dir>/`.
- Keep JSON (`camelCase` with `skip_serializing_if` for default optional fields), IPC v1, MCP, and A2A contracts backward compatible. Saving an empty DUT list is valid.
- Hardware control routes strictly by stable `DutId`. Relay hold ON/OFF uses the same physical channel and releases on blur, leave, or close. Serial write acknowledgements report enqueueing only; device echo confirms execution.
- Any change to `pub` APIs, wire protocols, persisted schemas, state machines, or security boundaries must update the corresponding `.specify/specs/` document in the same commit/PR.
- When introducing third-party assets or dependencies requiring in-product attribution, update `NOTICE` and `apps/desktop/src/licenses.rs` in the same change (minimal concise listing by default, full license expandable on demand).
- Any future publishable crate must explicitly add `.specify/`, `.agents/`, `.botgate/` to `[package] exclude` in its `Cargo.toml`.

---

## 8. Google Rust Explicit Exclusions & Legacy Ratchet

### Explicit Exclusions from Internal Google Rust Conventions

- **No single-directory crate flattening**: Use standard hierarchical Rust modules (`src/domain/mod.rs` or `src/domain.rs` + `src/domain/*.rs`).
- **No ban on `async/await` or `std::thread`**: `tokio` and dedicated worker threads are standard when following Section 4 concurrency rules.
- **No GoogleTest assertion style**: Use native Rust testing (`cargo test`, optional `cargo-nextest`, property/snapshot tests as needed).

### Legacy Exceptions & Ratchet Roadmap

Rather than performing a disruptive workspace-wide rewrite, tighten these incrementally as owning specs are updated:

1. **`missing_docs`**: Currently `missing-docs = "allow"` in `bot-gate.toml` `[doc-check]` while internal crates close documentation gaps. Tighten crate-by-crate starting with `duthub-proto` and `duthub-core`.
2. **`unwrap_used` in production libraries**: Enforce clean `?`/`expect("invariant")` on all new and modified production functions; enable crate-level denies once existing call sites are cleared.
3. **`bot-metric` complexity & duplication baselines**: Currently excluded from `bot-gate.toml` `profile = "pr"` because `bot-metric` is not installed locally. Introduce `bot-metric.toml` once the tool is adopted in CI.
4. **Supply-chain gating in `bot-gate.toml`**: `deny.toml` is already active; re-enable `supply-chain` in `bot-gate.toml` on runners with `cargo-deny` installed.
5. **Unwired standalone crates**: `crates/duthub-transfer` is implemented and tested standalone but not yet integrated into `duthub-headless`/`duthubd` (tracked in `.specify/specs/001-daemon-architecture/spec.md` `Known Debt & Deviations`).
