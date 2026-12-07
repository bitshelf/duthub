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
- **Control & Relay Hold**: `control.power`, `control.reset`, `control.power_key`, `control.power_cycle`, `control.enter_maskrom`, `control.enter_loader`, `relay.status`, `relay.test`, `relay.hold_start`, `relay.hold_stop`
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
- `mcp.export_config` resolves `detect_lan_ipv4()` for DUT-dedicated endpoints only while the global `agentAccess.lanAccess` master switch is enabled and the DUT is not listed in `duts.json` `mcpLoopbackOnlyDuts`; otherwise it advertises `127.0.0.1`. The master switch defaults to enabled and governs every MCP listener (main, extra, and DUT-dedicated). The response includes the plaintext `token` because `config.get` redacts `agentAccess.agents[].token`; the DTO `Debug` implementation redacts it.
