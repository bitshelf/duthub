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
- **MCP / A2A / Alerts / Lifecycle**: `mcp.status`, `mcp.export_config`, `a2a.status`, `lease.release_gui`, `lease.resolve_inspection`, `media.urls`, `adb.list_devices`, `alert.pending`, `alert.ack`, `alert.suppress`, `alert.unsuppress`, `daemon.ping`, `daemon.status`, `daemon.shutdown`

## MCP Tools & `.mcp.json` LAN IP Contract

- `dut_node`: `action = "describe" | "plan" | "run"` for board topology inspection and compound recipes.
- `openocd`: `action = "halt" | "resume" | "reset_halt" | "reset_run" | "reg" | "mdw" | "mww" | "targets"` via OpenOCD Tcl RPC.
- `hid`: `action = "status" | "type_text" | "key_combo" | "mouse_move" | "mouse_click"` via USB HID injection.
- `mcp.export_config` resolves `detect_lan_ipv4()` whenever `agentAccess.lanAccess` is enabled so `.mcp.json` advertises `http://<LAN_IP>:<port>/mcp` instead of `127.0.0.1`, falling back to `127.0.0.1` only when LAN access is disabled or no LAN interface is detected.
