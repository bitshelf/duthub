# Wire Protocol & MCP API Contract

## Daemon IPC Protocol (`IPC_PROTO_VERSION = 1`)

Transport: line-delimited JSON (NDJSON, max 1 MiB per frame) over local secure IPC or SSH `exec` (`duthubd bridge`).

### Frame Types

- `ClientFrame::Hello { v, client, token, locale, features }`
- `ClientFrame::Request { v, id, method, params }`
- `ClientFrame::Ping { v, id }`
- `ServerFrame::Hello { v, daemon, epoch, proto, revision, features, host, pending_alerts }`
- `ServerFrame::Response { v, id, ok, result, error }`
- `ServerFrame::Event { v, seq, event }` (`serial`, `config_changed`, `alert`, `alert_resolved`, `agent`, `tool_progress`, `lagged`, `daemon_stopping`)
- `ServerFrame::Pong { v, id, epoch }`

### RPC Method Families

- **Sessions & Ports**: `ports.list`, `session.list`, `session.open`, `session.close`, `session.write`, `session.resize`, `session.screen`, `session.log_read`
- **Config (single-writer `baseRevision`)**: `config.get`, `config.save_settings`, `config.save_duts`, `config.upsert_dut`, `config.remove_dut`, `config.set_dut_alerts`, `config.save_agents`, `config.save_bindings`
- **Control & Relay Hold**: `control.power`, `control.reset`, `control.power_key`, `control.power_cycle`, `control.enter_download`, `relay.status`, `relay.test`, `relay.hold_start`, `relay.hold_stop`
- **DutNode / OpenOCD / HID**: `node.describe`, `node.run_recipe`, `openocd.exec`, `hid.exec`
- **Hosted Agents**: `agent.session_list`, `agent.session_start`, `agent.session_stop`, `agent.prompt`, `agent.transcript`
- **MCP / A2A / Alerts / Lifecycle**: `mcp.status`, `mcp.export_config`, `a2a.status`, `lease.release_gui`, `lease.resolve_inspection`, `media.urls`, `adb.list_devices`, `alert.pending`, `alert.ack`, `alert.suppress`, `alert.unsuppress`, `dut.takeover_dir`, `daemon.ping`, `daemon.status`, `daemon.shutdown`

### `dut.takeover_dir`

- Params `{ "dutId": "<id>" }`. Hands the folder named after the DUT over to it when its `.duthub-dut-id` marker names a DUT that is no longer configured. The condition is re-checked on execution.
- Results: `{ dutId, directory, previousOwner }` when handed over, `{ dutId }` when the DUT already owns the folder.
- Errors: `INVALID_PARAMS` for an unknown DUT, `NOT_FOUND` when the folder has no owner marker, `CONFLICT` when a configured DUT owns the folder.
- The matching alert is the `dutDirectory` source with code `dut_directory_orphaned`; it is raised at startup and on `duts.json` changes, and withdrawn once the folder is no longer orphaned.

## MCP Tools & `.mcp.json` LAN IP Contract

- `dut_node`: `action = "describe" | "plan" | "run"` for board topology inspection and compound recipes.
- `openocd`: `action = "halt" | "resume" | "reset_halt" | "reset_run" | "reg" | "mdw" | "mww" | "targets"` via OpenOCD Tcl RPC.
- `hid`: `action = "status" | "type_text" | "key_combo" | "mouse_move" | "mouse_click"` via USB HID injection.
- `mcp.export_config` resolves `detect_lan_ipv4()` for DUT-dedicated endpoints only while the global `agentAccess.lanAccess` master switch is enabled and the DUT is not listed in `duts.json` `mcpLoopbackOnlyDuts`; otherwise it advertises `127.0.0.1`. The master switch defaults to enabled and governs every MCP listener (main, extra, and DUT-dedicated). When `dutId` is omitted, an optional `credentialId` selects a specific global credential (and its bound listener port) instead of the first active global credential, and a default global credential is provisioned on demand if none exists. The response includes the plaintext `token` because `config.get` redacts `agentAccess.agents[].token`; the DTO `Debug` implementation redacts it.
- `agentAccess.enabled` is the master switch for every MCP listener (defaults to `true`; HTTP still requires Bearer authentication). While it is `false`, DUT-dedicated listeners are not served either, whatever a DUT's own MCP switch says. `agentAccess.experimentalFileUploads` also defaults to `true`.
- A credential whose `id` starts with `cred-dut-` is daemon-owned: its single grant is `DutAction::DEDICATED_ENDPOINT_ACTIONS` (`read`, `capture`, `serialWrite`, `reset`, `power`, `relay`, `adb`, `flash`) for its DUT, and duthub realigns it to that set on load. Other credentials keep the grants saved for them. MCP settings, including the credential list, live on the `MCP` page of Settings.
- `serial_read` (stream mode) carries one `[TX] <text>` line for every line or key an agent writes. These lines are this side's own echo: the `waitFor` / `waitRegex` / `expect` patterns of `serial_read` and `serial_exec` only match device output and skip them, while they are still returned in `lines` / `output`.
- `serial_exec` restarts the board before sending keys when `reboot` is set: `soft` (sends `rebootCommand`, default `reboot\r`; needs `serialWrite`), `reset` (relay reset; needs `reset`), `powerCycle` (power relay for `offMs`; needs `power`), `download` (holds the `download` boot-strap relay channel through a reset for `holdMs`; needs `relay`). `triggerReset: true` is the shorthand for `reboot: "reset"`; naming both with a different trigger is `INVALID_REBOOT`. With `reboot` and `keys`, the keys go out as soon as the trigger returns and repeat every 100 ms until `waitFor` matches or `keysRepeatMs` is spent; the response reports `rebootTriggered` and `keysRepeated`. A `reboot` on its own is a complete call. `keys` accepts the named keys plus any single printable ASCII character, case-sensitive.
- `media_streams` accepts `notifyOnBlocked`; a refused operation returns the localized block notice (`reason`, `requester`, `suggestedAction`, `humanNotified`) like `serial_exec` and `adb_exec` do.
- `workspace_list`, `workspace_read_text`, `duthub://workspace/{path}`, and `GET /workspace/files/{*path}` expose the workspace root (`workDir`) strictly as virtual `/`. Dot-entries (`.duthub`, `.duthub-dut-id`, `.git`, `.env`), traversal segments (`..`), symlinks/reparse points, Windows reserved DOS names, and unauthorized DUT directories are hidden/rejected. Global listeners (`listener_dut == None`) allow shared non-DUT files/folders in `/` for credentials holding `DutAction::Read` on any DUT; DUT-dedicated listeners (`listener_dut == Some(dutId)`) restrict virtual `/` strictly to top-level directories owned by that bound DUT (`DutOwnedOnly`).
- `serial_exec` with `reboot: "soft"` rejects supplying both `rebootCommand` and `text` with `INVALID_REBOOT`; non-`waitFor` key-repeat loops are bounded by `timeoutMs` and keep explicit `send`/`text` payloads.
- `dut_status.capabilities` (`read`, `serialWrite`, `adb`, `relay`, `power`, `powerKey`, `reset`, `flash`, `capture`, `upload`) reports **effective runnable actions** (`grant && hardware_configured` where hardware binding applies), while `dut_status.grants` preserves the raw credential action grants and `dut_status.hardware` reports bound relay/ADB presence (`hasRelay`, `hasPowerChannel`, `hasPowerKeyChannel`, `hasResetChannel`, `hasDownloadChannel`, `adbBound`, `boundAdbSerial`).
- `dut_control` returns coded error `-32000` (`data.kind = "config"`, `data.code = "RELAY_CHANNEL_NOT_CONFIGURED"`, `missingChannel`, `configuredChannels`, `hint`) when the requested relay action or channel is not configured on the DUT.
- `adb_list_devices` filters discovered devices strictly by the credential's readable DUT `adbSerial` bindings (never disclosing serials bound to other DUTs); when empty, it includes `boundSerials`, `hostHasUnboundAdbDevices` (true only when unbound host devices exist), and `hint`. `adb_exec` maps missing/offline/unready ADB bindings to coded errors `ADB_NOT_BOUND`, `ADB_DEVICE_OFFLINE` (with `boundSerial`, `hostHasUnboundAdbDevices`, `hint`), and `ADB_DEVICE_NOT_READY`.
- `notify_user` includes `uiConnected: bool` when the host tracks subscribed desktop UI clients, plus `hint` when queued without a connected UI client (`uiConnected: false`) or throttled (`dedup`, `rate`, `capacity`).
