# Baseline Specification: Security Model & Sandboxing

**Feature ID / Directory**: `.specify/specs/004-security-sandbox/`

**Status**: Baseline (source-verified)

**Owning Crates**: `crates/duthub-ipc`, `crates/duthub-remote`, `crates/duthub-core` (`agent_access`, `lease`, `approval`, `audit`, `process`, `path_guard`, `workspace_fs`), `crates/duthub-mcp` (`auth_http`), `crates/duthub-sandbox`, `platform/duthub-platform`

## Overview & Boundaries

- **Responsibilities**: Enforces zero-TCP daemon IPC, SSH host-key verification and secret zeroization, MCP Bearer authentication/authorization/lease fencing/manual takeover, audit redaction, virtual workspace path confinement, safe argv-only process execution, `#![forbid(unsafe_code)]`, and `mxc-sdk` OS-enforced sandboxing.
- **Out of Scope**: Non-security data model fields (`002-data-model-persistence`) and RPC method lists (`003-ipc-mcp-contract`).

## Security Controls & Contracts

### 1. Transport Isolation (Zero Client Control TCP)

- `duthubd` never opens a client control TCP listener.
- Local IPC uses a Windows owner-only DACL Named Pipe (`\\.\pipe\duthubd-<slug>`) or a Linux `0700`-directory Unix domain socket authenticated via a per-boot random token in `daemon.json` compared in constant time (`subtle::ConstantTimeEq`).
- Remote access tunnels exclusively over pure-Rust SSH (`russh`) executing `duthubd bridge`.

### 2. SSH Authentication & Host-Key Verification

- Supports SSH agent/default keys, explicit key files (optional passphrase), and password / keyboard-interactive auth `[crates/duthub-remote/src/secret.rs:34-49]`.
- `KnownHostsStore` implements TOFU using `SHA256:<base64-no-pad>` fingerprints; `HostKeyCheck::Mismatch` **always fails closed** regardless of `HostKeyPolicy` `[crates/duthub-remote/src/known_hosts.rs:21-35,57-61,98-113]`.
- Passwords, PEMs, and passphrases are wrapped in `SecretString(Zeroizing<String>)` with redacted `Debug` `[crates/duthub-remote/src/secret.rs:10-29,51-71]` and never written to `hosts.json`, logs, or argv. Persistent secrets live exclusively in the OS keyring (`SecretStore`).
- Background auto-reconnect never prompts for a password and never retries after `HostKeyMismatch`.

### 3. MCP Authentication, Authorization, Leases & Manual Takeover

- Every MCP HTTP listener requires Bearer auth, validates `Host` and rejects browser `Origin` headers, and rate-limits auth failures per source (`AUTH_FAILURE_LIMIT = 60` per `60s`, bounded `MAX_TRACKED_AUTH_SOURCES = 1024`) returning `429` with `Retry-After` `[crates/duthub-mcp/src/auth_http.rs:98-104]`.
- Wildcard (`0.0.0.0`) listeners validate `Host` dynamically via `DynamicHostAllowlist` across live OS IPv4 interfaces (LAN + overlay/mesh VPN + loopback, refreshing on 5s TTL or 1s miss interval) plus `agentAccess.allowedHosts`, so multi-network and newly connected overlay adapters work simultaneously without restarting while unknown external hosts and browser `Origin` headers remain rejected with `403` `[crates/duthub-mcp/src/transport.rs]`, `[crates/duthub-mcp/src/http_transfer.rs]`.
- Direct local-IPC `mcp-stdio` attaches exclusively over the owner-only Named Pipe / Unix socket authenticated with `daemon.json` (`"mcp_stdio_v1"` + `mcp.stdio_attach`) before event/writer tasks spawn, keeping HTTP listeners strictly fail-closed (`direct_stdio == false`). Direct-stdio sessions share `ControlLeaseManager` and `AuditSink` with HTTP/GUI while strictly enforcing `EndpointScope` (DUT isolation, custom-domain `allowedActions`, and ADB serial filtering) and disabling HTTP-only `x-mcp-file` upload capability.
- HTTP requests fail closed with `401` even when `agentAccess.enabled == false`; stdio and in-process GUI use `Principal::LocalAdmin` `[crates/duthub-core/src/agent_access.rs:9-12,80-84]`.
- Runtime indexes tokens by SHA-256 fingerprint and compares in constant time `[crates/duthub-core/src/agent_access.rs:15-16]`.
- **Scoped credential model (`EndpointScope::{Domain, Dut}`)**:
  - **Domain credentials (`cred-domain-root`, `cred-domain-*`)**: scoped dynamically against the live `DomainTopology`. Built-in `root` covers all DUTs with `DutAction::ALL_DOMAIN_ACTIONS` (all 10 actions); custom domains cover direct + descendant DUTs and intersect ancestor `allowedActions` monotonically. Moving a DUT or reparenting a domain immediately updates topology and revokes unauthorized active leases.
  - **DUT-dedicated credentials (`cred-dut-*`)**: daemon-owned; scoped to one DUT with `DutAction::DEDICATED_ENDPOINT_ACTIONS` (`read`, `capture`, `serialWrite`, `reset`, `power`, `relay`, `adb`, `flash`) plus read-only access to ancestor domain shared images.
  - Legacy manual per-DUT checkbox grant matrices (`DutGrant` / `cred-default-*`) have been removed cleanly.
- **Control leases** `[crates/duthub-core/src/lease.rs:1-28]`:
  - At most one active lease per DUT (`DEFAULT_LEASE_TTL = 120s`, `QUEUE_CAP = 8`, `WAIT_POLL = 200ms`).
  - Acquiring/taking over increments fencing generation; renewal preserves it; restarts invalidate all leases.
  - Device boundary re-verifies lease ownership and generation before dispatch.
  - Lease phases are `LeasePhase::{Free, Held, Protected}` (`free` | `held` | `protected`). Exiting `Protected` (via `exit_protected(dut_id)`) always transitions cleanly back to `Free`, clears `protected_op`, `protected_file`, and any prior lease, and wakes the next eligible queued waiter.
  - Typing or writing from the GUI on a `Free` DUT does **not** auto-acquire a `LeaseHolder::Gui` lease; Agents retain default control until the operator explicitly activates Manual Control (`set_manual_control`). The desktop UI removes the stealth per-DUT takeover button from the Connection footer, leaving only the bottom-right Manual Control toggle for taking control. Unleased queued GUI writes carry an internal fence (`GUI_UNLEASED_FENCE`) that allows writes under manual control while rejecting writes if an Agent later acquires control or enters `Protected`.
  - Transient GUI hardware control actions acquire a short-lived `LeaseHolder::Gui` mutual-exclusion lease flagged `temporary: true` and release it automatically via an RAII guard on completion or failure, waking FIFO-queued Agent waiters without leaving a lingering GUI hold or extending the lease on GUI serial writes. Both the Connection footer and the `AgentNotice` alert dialog hide release actions for `temporary: true` leases, exposing `Release manual control` when manual control is active and `Release control` only for persistent non-temporary GUI leases.
  - Disabling Manual Control via `set_manual_control(false)` clears any residual persistent non-temporary GUI leases while leaving active `temporary: true` hardware-action leases intact.
  - Lease transitions invoke `ControlLeaseManager::set_change_callback` strictly after dropping the `states` mutex so connected clients receive real-time `ServerEvent::LeaseChanged` updates without deadlock.
- **Single-use approvals** `[crates/duthub-core/src/approval.rs:1-25]`: `APPROVAL_TTL_SECS = 300`, CSPRNG `apr-` tokens bound to `(dut_id, action, args_json)` SHA-256 hash; audit stores fingerprints only.
- **Manual takeover**: revokes agent leases and blocks every write path (relay, power, reset, serial input, ADB, flash, upload) while keeping read/capture active.
- **Audit trail** `[crates/duthub-core/src/audit.rs:1-30]`: in-memory ring (`RING_CAP = 1000`) plus daily rotated JSONL (`MAX_AUDIT_FILE_BYTES = 8 MiB`) at `.duthub/logs/audit/agent-access-YYYYMMDD.jsonl`; raw tokens and `Authorization` headers are scrubbed before writing.
- **`[TX]` visibility**: agent serial writes are recorded as `[TX]` lines in the event stream and `.log` audit trail (never matching `waitFor` / `expect` patterns). The visible VT terminal screen renders the device echo directly without injecting a duplicate `[TX]` row.

### 4. Process Execution & Path Confinement

- `ProcessRunner` `[crates/duthub-core/src/process.rs:1-25]` executes `Command::new(resolved).args(argv)` directly (never via shell strings), blocks `.bat`/`.cmd` implicit shell execution on Windows, caps stdout/stderr (`MAX_OUTPUT = 65_536`), kills the full process tree on timeout, and bounds pipe draining (`DRAIN_TIMEOUT = 5s`).
- `duthub-flash::SAFE_ARGS` allowlists read-only probe flags (`["--help", "-h", "--version", "-V", "-v", "-?"]`) `[crates/duthub-flash/src/lib.rs]`. Target device selectors (`targetId`, e.g., Rockchip `LocationID` or serial) pass strict ASCII validation (no leading `-`, no whitespace or shell metacharacters) and each `FlashDriver` constructs argv arrays directly with zero shell interpolation.
- `workspace_fs` `[crates/duthub-core/src/workspace_fs.rs:1-80]` confines virtual `/` to `workDir` via `cap_std::fs::Dir`, rejecting dot-entries (`.duthub`, `.duthub-dut-id`, `.git`, `.env`), `..`, backslashes, `:`, control chars, symlinks/reparse points, Windows DOS reserved names, and unauthorized DUT folders.

### 5. Memory Safety & `mxc-sdk` OS Sandboxing

- Every `crates/*` and `apps/*` enforces `#![forbid(unsafe_code)]`; FFI `unsafe` exists solely in `platform/duthub-platform/src/win32/` with `// SAFETY:` comments.
- `duthub-sandbox` `[crates/duthub-sandbox/src/lib.rs:1-22]` enforces `#![forbid(unsafe_code)]` and delegates OS containment to `mxc-sdk::v1` (Windows 11 PSEC 1.1+ `ProcessContainer`, Linux `Bubblewrap`, macOS `Seatbelt`). Policy validation runs before cell creation; failures return `SandboxError` with **zero unsandboxed fallback**.

## User / Caller Scenarios & Testing

### Scenario 1 - Auth, Grant, Lease & Host-Key Fail-Closed (Priority: P1)

**Independent Test**: `cargo test -p duthub-core --test lease_invariants && cargo test -p duthub-device --test lease_admission && cargo test -p duthub-mcp --test http_auth_e2e --test workspace_fs_e2e`

**Acceptance Scenarios**:

1. **Given** an HTTP request with missing/invalid Bearer token or disabled `agentAccess`, **When** it hits `/mcp` or HTTP transfer routes, **Then** it fails closed with uniform `401` and audits without token contents `[crates/duthub-mcp/src/auth_http.rs:1-14]`.
2. **Given** repeated auth failures from one source exceeding 60 in 60s, **When** another request arrives, **Then** it returns `429` with `Retry-After` and emits one aggregated audit event `[crates/duthub-mcp/src/auth_http.rs:7-8,98-100]`.
3. **Given** a stale lease generation or GUI-held lease, **When** an Agent attempts serial/control write, **Then** admission denies and audits `write.deny` `[crates/duthub-device/tests/lease_admission.rs:1-6]`.
4. **Given** a changed SSH server host key, **When** `KnownHostsStore::check` runs, **Then** it returns `HostKeyCheck::Mismatch` and blocks connection regardless of `HostKeyPolicy` `[crates/duthub-remote/src/known_hosts.rs:34,98-106]`.

### Scenario 2 - Sandbox Fail-Closed & Workspace Isolation (Priority: P1)

**Independent Test**: `cargo test -p duthub-sandbox --lib --test source_contract --test streaming_spawn && cargo test -p duthub-mcp --test workspace_fs_e2e`

*(On native Windows 11 PSEC 1.1+ hosts, also run `duthub-sandbox`'s `security_invariants` test; GitHub `windows-latest` runners lack PSEC `[.github/workflows/crate-compile.yml:35-40]`.)*

## Requirements

- **FR-001**: All HTTP MCP and transfer routes MUST fail closed with `401` on invalid/missing/disabled auth `[crates/duthub-core/src/agent_access.rs:9-12]`.
- **FR-002**: Audit sinks and `Debug` impls MUST never expose plaintext tokens, passphrases, or `Authorization` headers `[crates/duthub-core/src/audit.rs:8-11]`.
- **FR-003**: `duthub-sandbox` MUST refuse execution on unsupported hosts or invalid policies with zero fallback `[crates/duthub-sandbox/src/lib.rs:16-19]`.
- **FR-004**: `workspace_fs` MUST reject dot-entries, traversal, symlinks/reparse points, and unauthorized DUT folders `[crates/duthub-core/src/workspace_fs.rs:3-7]`.

## Error & Failure Semantics

| Error | Trigger | Handling |
| --- | --- | --- |
| `RemoteError::HostKeyMismatch` | Server key != recorded TOFU fingerprint | Fail closed; do not auto-retry |
| `LeaseError::Busy` / `Protected` / `Expired` | Exclusive control conflict or active protected op | Deny write; return structured details |
| `ApprovalError::Missing` / `Unknown` / `Mismatch` | Absent, reused, expired, or mismatched token | Deny action; never log plaintext token |
| `SandboxError` | Invalid policy or missing MXC backend | Refuse execution; no downgrade |

## Success Criteria

- **SC-001**: All security, lease, auth, workspace, and sandbox contract tests pass on CI and local gates.

## Known Debt & Deviations

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `SEC-DEBT-01` | Low | `windows-latest` CI PSEC gap | GitHub Actions `windows-latest` runners are Windows Server without Windows 11 PSEC, so `duthub-sandbox`'s `security_invariants` integration test only runs on native Windows 11 PSEC hosts `[.github/workflows/crate-compile.yml:35-40]`. | Accepted platform limit |

## Open Clarifications

- `None`
