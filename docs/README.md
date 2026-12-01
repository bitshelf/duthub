# Duthub Documentation

Welcome to the Duthub v0.2 architecture and contract documentation.

## Entry Points

- [ARCHITECTURE.md](ARCHITECTURE.md) — Headless daemon (`duthubd`), thin GPUI/TUI clients, `duthub-platform` FFI isolation, `DutNode` aggregation, and Rex/Herdr SSH remote architecture.
- [DATA_MODEL.md](DATA_MODEL.md) — `DutConfig`, `DutNode`, `OpenOcdConfig`, `HidConfig`, client-local `hosts.json`, and `.duthub/` workspace layout.
- [API_CONTRACT.md](API_CONTRACT.md) — `IPC_PROTO_VERSION = 1` NDJSON wire methods/events, MCP `dut_node`/`openocd`/`hid` tools, and `.mcp.json` LAN IP resolution.
- [SECURITY.md](SECURITY.md) — Zero-TCP daemon IPC, owner-only named pipe DACLs & `0700` Unix sockets, TOFU `known_hosts`, secret zeroization, `#![forbid(unsafe_code)]`, and `mxc-sdk` sandboxing.
- [AGENTS.md](../AGENTS.md) — Repository engineering standards, regression gates, and safety rules.
