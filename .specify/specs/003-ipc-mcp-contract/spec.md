# Baseline Specification: Daemon IPC & MCP API Contract

**Feature ID / Directory**: `.specify/specs/003-ipc-mcp-contract/`

**Status**: Baseline (source-verified)

**Owning Crates**: `crates/duthub-proto`, `crates/duthub-ipc`, `crates/duthub-mcp`, `crates/duthub-a2a`, `crates/duthub-headless`, `apps/duthubd`

**References**: [contracts/ipc-wire-v1.md](./contracts/ipc-wire-v1.md), [contracts/mcp-tools.md](./contracts/mcp-tools.md), [`skills/duthub/references/tools-and-errors.md`](../../../skills/duthub/references/tools-and-errors.md)

## Overview & Boundaries

- **Responsibilities**: Defines the transport-free `IPC_PROTO_VERSION = 1` NDJSON daemon wire protocol, RPC method families, asynchronous event stream, and the MCP Streamable HTTP + binary transfer/workspace HTTP contracts.
- **Out of Scope**: Authentication crypto, host-key pinning, and sandboxing internals (see `004-security-sandbox`).

## Domain Model & Public Contracts

- **IPC Framing**: `IPC_PROTO_VERSION = 1`, `MAX_FRAME_BYTES = 8 * 1024 * 1024` (**8 MiB**) `[crates/duthub-proto/src/lib.rs:19-22]`.
  - Note: Legacy `docs/API_CONTRACT.md` incorrectly stated 1 MiB; source code and codec tests enforce 8 MiB.
- **DTO Redaction**: `ClientFrame::Hello` and `ExportedClientConfigDto` serialize their plaintext token where required (`mcp.export_config` returns plaintext because `config.get` redacts `agentAccess.agents[].token`), while their hand-written `Debug` implementations emit `[REDACTED]` `[crates/duthub-proto/src/lib.rs:375-391,656-672]`.
- **Lease Status DTO (`temporary`)**: `LeaseStatusDto`, `LeaseStatus`, `LeaseView`, and `ControlStatusDto` carry a `temporary: bool` flag (`#[serde(default, skip_serializing_if = "std::ops::Not::not")]`, serialized camelCase) distinguishing short-lived transient GUI hardware control mutual-exclusion leases (released immediately by an RAII guard when the action finishes) from persistent GUI leases or Manual Control.
- **Virtual Workspace Root**: `workspace_list`, `workspace_read_text`, `duthub://workspace/{path}`, and `GET /workspace/files/{*path}` expose `workDir` strictly as virtual `/` via `WorkspaceRootPolicy` (`RootDomain`, `DomainScoped`, `DutScoped`) filtering both DUT folders and `/domains/*` by owner markers `[crates/duthub-core/src/workspace_fs.rs]`.

## User / Caller Scenarios & Testing

### Scenario 1 - NDJSON Handshake, Version Check & Frame Limit (Priority: P1)

**Independent Test**: `cargo test -p duthub-proto`

**Acceptance Scenarios**:

1. **Given** a valid `ClientFrame::Hello { v: 1, ... }`, **When** encoded and decoded, **Then** it roundtrips with trailing `\n` and its `Debug` output masks `token` `[crates/duthub-proto/src/lib.rs:590-606]`.
2. **Given** a frame with `v != 1`, **When** decoded, **Then** it fails with `ErrorCode::ProtoMismatch` `[crates/duthub-proto/src/lib.rs:626-629]`.
3. **Given** a frame exceeding `MAX_FRAME_BYTES` (8 MiB), **When** encoded or decoded, **Then** it fails with `ErrorCode::FrameTooLarge` `[crates/duthub-proto/src/lib.rs:530-532,631-634]`.

### Scenario 2 - `dut.takeover_dir` & Orphaned Directory Alert (Priority: P2)

**Acceptance Scenarios**:

1. **Given** a DUT folder whose `.duthub-dut-id` marker references a removed DUT, **When** `dut.takeover_dir { dutId }` runs, **Then** the daemon re-checks ownership and returns `{ dutId, directory, previousOwner }`, withdrawing the `dutDirectory` / `dut_directory_orphaned` alert.
2. **Given** a DUT that already owns the folder, **When** `dut.takeover_dir` runs, **Then** it returns `{ dutId }`.
3. **Given** an unknown DUT, missing marker, or configured-DUT owner, **Then** it returns `INVALID_PARAMS`, `NOT_FOUND`, or `CONFLICT` respectively.

### Scenario 3 - MCP Endpoint Binding, Export & Tool Contracts (Priority: P1)

**Acceptance Scenarios**:

1. **Given** `agentAccess.enabled == false`, **When** `duthubd` loads configuration, **Then** no MCP listener starts (including DUT-dedicated listeners) `[crates/duthub-core/src/agent_access.rs:80-84]`.
2. **Given** `mcp.export_config`, **When** `transport == "stdio"`, **Then** it emits a direct local-IPC `duthub mcp-stdio --dut <id> | --domain <id>` snippet with empty `url` and `token`. Otherwise when `agentAccess.lanAccess == true` and the target DUT/domain is not loopback-only, it accepts an explicit active `host` (or resolves live `preferred_lan_ipv4()`); otherwise it advertises `127.0.0.1` `[crates/duthub-core/src/net.rs]`, `[crates/duthub-proto/src/dto.rs]`.
3. **Given** a credential whose `id` starts with `cred-dut-`, **When** settings load, **Then** its single grant is realigned to `DutAction::DEDICATED_ENDPOINT_ACTIONS` (`read`, `capture`, `serialWrite`, `reset`, `power`, `relay`, `adb`, `flash`) `[crates/duthub-core/src/agent_access.rs:199+]`.
4. **Given** `serial_read` / `serial_exec` in stream mode, **When** an agent writes to the serial port, **Then** `[TX] <text>` echo lines appear in `lines` / `output` but are skipped by `waitFor` / `waitRegex` / `expect` pattern matching.
5. **Given** `serial_exec` with `reboot` (`soft` | `reset` | `powerCycle` | `download`), `keys`, or prompt-aware options (`waitForPrompt`, `promptRegex`, `autoPage`, `raw`, `wake`, `commandTag`, `commands`), **When** executed, **Then** legacy `triggerReset` is rejected as an unknown field, `soft` with both `rebootCommand` and `text` returns `INVALID_REBOOT`, valid keys repeat every 100 ms until `waitFor` matches or `keysRepeatMs` elapses, prompt-aware mode anchors to the tail line, returns early on interactive `subPrompt`, and auto-advances `--More--` pagers up to 64 pages.
6. **Given** a DUT with `serial.highlightAgentCommands == true` (default), **When** MCP dispatches a shell command via `serial_write` or `serial_exec`, **Then** duthub selects a 3-tier highlight strategy dynamically via `McpState::agent_highlight_mode`: when the live console is at a healthy OSC 3008 or OSC 133 semantic shell prompt (`AgentHighlightMode::SemanticOsc`), MCP sends the clean command **without** appending `# [agent]` and asks the VT emulator to record exact `ScreenRow.agentSpan` boundaries natively (covering single-line, wrapped, PS2 multi-line, and heredoc commands); otherwise (`AgentHighlightMode::Marker`, covering Debian 11/12, Android, BusyBox/Buildroot, U-Boot, RTOS, nested non-semantic shells, or broken `PS0`/`133;C`), MCP appends the configured shell-comment marker (default `# [agent]`, customizable via `settings.serial.agentCommandMarker`) before trailing CR/LF while skipping `raw`, `keys`, `wake`, bare `\r`, heredocs (`<<`, excluding here-strings `<<<`), control characters, dangling trailing backslashes, unclosed quotes, and interactive `subPrompt` replies. Non-POSIX consoles (such as U-Boot/RTOS) receiving multi-line commands may disable highlighting per DUT via `commandTag=false`. Prompt-aware `serial_exec` strips echoed markers cleanly so `output` and `results[].command` never leak marker tokens. Agents may toggle the per-DUT setting via `serial_exec(commandTag=false|true)`, which enables or disables both semantic and marker highlighting. `skill_export` and `skill://duthub/references/hooks.md` include an optional client-side Claude Code `PostToolUse` post-reboot `resize` reminder hook template (no resize tool or auto-resize logic exists in MCP).
7. **Given** `dut_status`, **When** inspected, **Then** `capabilities` reports effective runnable actions (`grant && hardware_configured`, including `enterDownload`), `grants` preserves raw credential grants, `hardware` reports relay/ADB binding presence (no policy-derived `bootModes` object), `serial.agentHighlightMode` reports the active tier (`"osc3008"` | `"osc133"` | `"marker"` | `"disabled"`), and `serial.terminalContext` is included only when the target emits UAPI.15 OSC 3008 (omitted on Debian 11/12, Android, BusyBox/Buildroot, U-Boot, and RTOS).
8. **Given** `serial_read`, `serial/tail`, or `logs/{segmentId}`, **When** target output splits ANSI/CSI/OSC 3008 sequences across chunk/page boundaries or sends OSC payloads up to `8 KiB` (including `BEL`, 7-bit `ST`, and UTF-8 C1 `ST` `U+009C`), **Then** `AnsiStreamStripper` strips them cleanly across chunks without leaking `3008;start=...` fragments (and suppresses oversized payloads beyond `8 KiB` through their terminator).
9. **Given** unconfigured relay channels or missing/offline/unready ADB devices, **When** `dut_control` / `adb_exec` runs, **Then** structured coded errors (`RELAY_CHANNEL_NOT_CONFIGURED`, `ADB_NOT_BOUND`, `ADB_DEVICE_OFFLINE`, `ADB_DEVICE_NOT_READY`) are returned with actionable hints; `adb_list_devices` never leaks serials bound to other DUTs.
10. **Given** flashing is split out of `dut_control` into standalone stateless MCP tools `flash_list` (`PLAN_TOOL_NAMES`, `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`) and `flash_update` (`USER_EXTRA_TOOL_NAMES`, `readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`) with no `flash_reboot`, no `flash_test`, and no implicit cross-action baseline tracker, **When** `flash_update` runs on a DUT whose `flash_list` detects zero download-mode devices (excluding driver-defined non-BootROM gadgets such as Rockchip `2207:5000` or `Maskrom` devices with non-empty `SerialNo`), **Then** it fails before entering `Protected` state with coded error `FLASH_DEVICE_NOT_IN_DOWNLOAD` (`FLASH_AMBIGUOUS_DEVICE` when multiple download-mode candidates exist without `targetId`, `FLASH_TARGET_NOT_FOUND` when explicit `targetId` is missing, `FLASH_PREFLIGHT_FAILED` when `flash_list` fails), preserving any explicit `leaseId`. `flash_list` reports `driver`, `socVendor`, `inDownload`, `targetId`, `selectionSource`, `ambiguous`, `devices`, `candidates`, and `excluded`. Once `flash_update` enters `Protected`, an RAII `ProtectedFlashGuard` guarantees clean `Protected -> Free` exit on completion, failure, or error (returning factual `ok`, `exitCode`, `stdout`, `stderr`, `leaseReleasedAfterProtected`, and `nextActionHint`, emitting `ServerEvent::LeaseChanged`, and letting the Agent decide whether to retry, switch image, or escalate via `notify_user`).

## Requirements

- **FR-001**: `duthub-proto` MUST remain runtime-free (no `tokio` dependency) and enforce `IPC_PROTO_VERSION = 1` and `MAX_FRAME_BYTES = 8 MiB` `[crates/duthub-proto/src/lib.rs:1-22]`.
- **FR-002**: `duthub-mcp` MUST enforce Plan-mode tool allowlists identically for discovery and dispatch (`plan_tool_allowed`) `[crates/duthub-mcp/src/transport.rs:99,120]`.
- **FR-003**: `media_streams` MUST support `notifyOnBlocked` and return localized block notices like `serial_exec` and `adb_exec`.
- **FR-004**: `notify_user` MUST report `uiConnected: bool` and include a `hint` when queued without connected UI clients or throttled (`dedup`, `rate`, `capacity`).
- **FR-005**: HTTP binary routes (`/dut/{dutId}/image/{filename}`, `/dut/{dutId}/transfer`, `/dut/{dutId}/logs/export`, `/domain/{domainId}/image/{filename}`, `/domain/{domainId}/transfer`, `/workspace/files/{*path}`) MUST share the MCP listener with mandatory Bearer, `Host`/`Origin`, and scope checks `[crates/duthub-mcp/src/http_transfer.rs]`, `[crates/duthub-mcp/src/domain_transfer.rs]`.
- **FR-006**: Every exposed MCP tool MUST carry explicit MCP annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), serialized `tools/list` output MUST stay under `48 KiB`, `duthubd` / `mcp-stdio` tracing MUST write strictly to `stderr` (ANSI off) emitting structured `duthub_mcp::call` events without secrets or payloads, and `mcp-stdio` MUST support `DUTHUB_MCP_WAIT_DEBUGGER` / `MCP_WAIT_DEBUGGER` attach waits `[docs/MCP_DEBUGGING.md]`.

## Error & Failure Semantics

See [contracts/ipc-wire-v1.md](./contracts/ipc-wire-v1.md) for all 12 `ErrorCode` variants and [`skills/duthub/references/tools-and-errors.md`](../../../skills/duthub/references/tools-and-errors.md) for the complete MCP recovery matrix.

## Non-Functional Constraints

- **Frame & Upload Limits**: IPC NDJSON max `8 MiB`; HTTP image upload max `30 GiB` (`MAX_IMAGE_UPLOAD_BYTES`) with bounded 4 MiB write buffer and 16-slot pipeline channel `[crates/duthub-mcp/src/http_transfer.rs:44-52]`; max `64` simultaneous in-flight tus sessions per listener `[crates/duthub-mcp/src/http_transfer.rs:48]`.
- **Slow Subscribers**: Device event bus ring buffer retains `2000` non-screen events per session; only the latest `SerialScreen` snapshot is kept so screen ticks never evict serial logs `[crates/duthub-device/src/bus.rs:18-39]`.

## Success Criteria

- **SC-001**: `cargo test -p duthub-proto` and `cargo test -p duthub-mcp --tests` pass cleanly.

## Known Debt & Deviations

> Verified against HEAD source from local `docs/MCP_TEST_REPORT.md` findings (items already resolved such as `P1-027` real ADB discovery and `P1-028` deprecated `adb_shell` gated by `require_adb_shell()` are intentionally excluded).

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `API-DEBT-01` | Medium | Legacy `serial_write` approval path | In `McpServerCore::serial_write` `[crates/duthub-mcp/src/server.rs:3311-3336]`, `lease_identity` runs **before** checking `args.approval_token` (L3317 vs L3318), so when auth is enabled without a lease the approval branch is unreachable (legacy `P1-014`; `approval_request` description at L3676 documents that approvals do not substitute for leases when auth is enabled). | Open (documented) |
| `API-DEBT-02` | Low | `proto` test message typo | `crates/duthub-proto/src/lib.rs:632` failure message still reads `"must reject > 1 MiB"` even though `MAX_FRAME_BYTES` is `8 MiB`. | Open |
| `API-DEBT-03` | Low | Legacy `docs/` drift resolved | Prior `docs/API_CONTRACT.md` stated `max 1 MiB per frame` and omitted ~40 `Method` variants; fixed in `contracts/ipc-wire-v1.md`. | Resolved |
| `API-DEBT-04` | Low | Legacy `adb_shell` tool retained | `adb_shell` remains registered at `crates/duthub-mcp/src/server.rs:3410` and delegates to `adb_shell` returning `"adb_shell is deprecated; use adb_exec instead"` `[crates/duthub-headless/src/mcp_host.rs:774-780]`. | Open (deprecated) |

## Open Clarifications

- `None`
