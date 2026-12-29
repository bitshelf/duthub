# IPC Wire Protocol v1 (`duthub-proto`)

Source of truth: `crates/duthub-proto/src/lib.rs` (`IPC_PROTO_VERSION = 1`, `MAX_FRAME_BYTES = 8 * 1024 * 1024`).

Transport: line-delimited JSON (NDJSON, `\n` terminated) over local owner-only Named Pipe / `0700` Unix domain socket or SSH `exec` (`duthubd bridge`).

## Frame Types

### `ClientFrame` (`crates/duthub-proto/src/lib.rs:351-373`)

Tagged with `"type"` (`snake_case`):

- `hello`: `{ v, client, token, locale, features }` (`Debug` redacts `token`)
- `req`: `{ v, id, method, params }`
- `ping`: `{ v, id }`

### `ServerFrame` (`crates/duthub-proto/src/lib.rs:463-498`)

Tagged with `"type"` (`snake_case`):

- `hello`: `{ v, daemon, epoch, proto, revision, features, host?, pending_alerts? }`
- `res`: `{ v, id, ok, result?, error? }`
- `event`: `{ v, seq, event, data? }` (flattened `ServerEvent`)
- `pong`: `{ v, id, epoch }`

### `ServerEvent` (`crates/duthub-proto/src/lib.rs:417-457`)

`serial`, `config_changed`, `alert`, `alert_resolved`, `agent`, `tool_progress`, `tool_download_bytes`, `usb_shell_screen`, `agent_transcript`, `lease_changed`, `lagged`, `daemon_stopping`.

## `ErrorCode` (`crates/duthub-proto/src/lib.rs:28-61`)

Serialized as `SCREAMING_SNAKE_CASE` (`#[non_exhaustive]`):

`UNAUTHORIZED`, `PROTO_MISMATCH`, `CONFLICT`, `HOLD_BUSY`, `NOT_FOUND`, `DENIED`, `IO`, `BUSY`, `FRAME_TOO_LARGE`, `UNSUPPORTED`, `INVALID_PARAMS`, `INTERNAL`.

## RPC `Method` Families (`crates/duthub-proto/src/lib.rs:121-345`)

- **Sessions, Ports & Heartbeat**: `session.list`, `session.open`, `session.close`, `session.write`, `session.resize`, `session.set_baud` (confirmed reopen + rollback; supports `{ dutId, baud, persist? }` and `{ dutId, revert: true }`), `session.set_ending`, `session.reconnect`, `session.reset`, `session.history`, `session.screen`, `session.log_read`, `ports.list`, `heartbeat.status`, `heartbeat.probe`, `boot.learn_start`.
- **Configuration (single-writer `baseRevision`)**: `config.get`, `config.save_settings`, `config.save_duts`, `config.upsert_dut`, `config.remove_dut`, `config.set_dut_alerts`, `config.save_agents`, `config.save_bindings`, `config.export`, `config.import`.
- **Hardware Control & Relay Hold**: `control.power`, `control.reset`, `control.power_key`, `control.power_cycle`, `control.enter_download`, `relay.status`, `relay.test`, `relay.probe_board`, `relay.hold_start`, `relay.hold_stop`.
- **Flash Tools**: `flash.test_preset`, `flash.list`, `flash.update`, `flash.reboot`.
- **`DutNode`, `OpenOCD` & HID**: `node.describe`, `node.run_recipe`, `openocd.exec`, `hid.exec`.
- **Agent Host, Sandbox & LLM Providers**: `sandbox.status`, `agent.session_list`, `agent.session_start`, `agent.session_stop`, `agent.cancel`, `agent.prompt`, `agent.transcript`, `agent.probe`, `agent.env_set`, `agent.env_delete`, `provider.test`, `provider.key_set`, `provider.key_delete`.
- **MCP & A2A**: `mcp.status`, `mcp.stdio_attach` (upgraded raw MCP stream when `Hello.features` includes `"mcp_stdio_v1"`), `mcp.export_config` (accepts optional `transport: "stdio" | "http"` and explicit `host`), `mcp.export_skill`, `mcp.credential_upsert`, `mcp.credential_rotate`, `mcp.credential_delete`, `a2a.status`, `a2a.get_token`, `a2a.rotate_token`, `a2a.export_config`.
- **`McpStatusDto` Optional Fields**: `networkInterfaces` (live sorted IPv4 adapters classified as `lan` \| `overlay` \| `other`), `stdioCommand`, and `stdioConfigDir` (omitted when default).
- **Direct Local-IPC `mcp-stdio` CLI**: `duthub mcp-stdio [--dut <id> | --domain <id>] [--config-dir <dir>] [--workdir <dir>] [--no-autostart]` (also accepted by `duthubd`) connects via `daemon.json`, negotiates `"mcp_stdio_v1"`, sends `mcp.stdio_attach`, and splices raw MCP JSON-RPC with zero HTTP bridge and zero plaintext token in `.mcp.json`.
- **Leases, Media, USB/ADB/HDC, Tools & Alerts**: `lease.status`, `lease.set_manual_control`, `lease.force_takeover`, `lease.release_gui`, `media.urls`, `media.list_devices`, `media.video_modes`, `media.start`, `media.stop`, `media.status`, `media.frame`, `media.screenshot`, `media.record_start`, `media.record_stop`, `media.preview_external`, `adb.list_devices`, `adb.screencap`, `usb.list_devices`, `usb_shell.open`, `usb_shell.close`, `usb_shell.write`, `usb_shell.resize`, `usb_shell.screen`, `tools.status`, `tools.install`, `tools.cancel`, `alert.pending`, `alert.ack`, `alert.suppress`, `alert.unsuppress`.
- **DUT Artifact Folder & Daemon Lifecycle**: `dut.takeover_dir`, `daemon.ping`, `daemon.status`, `daemon.shutdown`.
- **`LeaseStatusDto` Optional Fields**: `protectedOp` (`skip_serializing_if = "Option::is_none"`) and `temporary` (`#[serde(default, skip_serializing_if = "std::ops::Not::not")]`, `true` only for short-lived transient GUI hardware-control mutual-exclusion leases). `ControlStatusDto` exposes the same optional `temporary` flag alongside `protectedOp` and `protectedFile`. Flash completion, failure, or error always exits `Protected -> Free` via `ProtectedFlashGuard` without locking the DUT.
- **`ScreenSnapshot` Optional Fields**: `cursorStyle` (`skip_serializing_if = "Option::is_none"`, camelCase `block` \| `underline` \| `bar` \| `hollow`) carries non-default cursor shapes requested by the device via DECSCUSR; `baudOverride` (`skip_serializing_if = "Option::is_none"`) carries active temporary MCP Agent baud override metadata (`baud`, `configuredBaud`, `expiresAtUnixMs`, optional `holder`/`reason`); `terminalContext` (`skip_serializing_if = "Option::is_none"`, `TerminalContextSnapshot`) carries passive UAPI.15 OSC 3008 context (`type`, `user`, `hostname`, `cwd`, `bootId`, `machineId`, `container`, `vm`, `comm`, `lastExit`, `depth` [`u32`], `stack`; `cmdline` intentionally omitted) and is `None`/omitted on targets that do not emit OSC 3008.
- **`GarbledStats` Optional Fields**: `logGuardPaused` (omitted when `false`) and `suppressedLogBytes` (omitted when `0`) report active zero-pollution log-guard state.
- **`ScreenRow` Optional Fields**: `wrapped` (`#[serde(default, skip_serializing_if = "is_false")]`, camelCase boolean) is `true` when the physical row soft-wraps into the following row (preserving boundary spaces for logical-line highlight matching); `agentSpan` (`#[serde(default, skip_serializing_if = "Option::is_none")]`, `[startChar, endChar]`) carries the Rust character range on the row attributed to an Agent command via OSC 3008 / OSC 133 semantic boundaries. Both are omitted when absent and default safely on legacy payloads.
