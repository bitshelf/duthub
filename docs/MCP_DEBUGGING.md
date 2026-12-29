# MCP Observability and Debugging

Practical workflow for inspecting, tracing, and debugging `duthub`'s MCP servers on Windows without adding heavy telemetry daemons or changing the production data path.

## 1. Built-In Structured Logging (`stderr` Only)

Both `duthubd` / `duthub mcp-stdio` and `duthub` desktop write structured logs exclusively to `stderr` with ANSI disabled so MCP `stdio` framing on `stdout` is never corrupted.

Set `RUST_LOG` before launching:

```powershell
$env:RUST_LOG = "rmcp=debug,duthub_mcp=debug,duthub_daemon=debug"
.\duthub.exe mcp-stdio --dut <dutId>
```

For daemon-side diagnostics (including HTTP MCP endpoints):

```powershell
$env:RUST_LOG = "rmcp=debug,duthub_mcp=debug,duthub_daemon=info"
.\duthubd.exe --workdir <workdir>
```

Every `tools/call` emits a structured `duthub_mcp::call` event with:

- `tool` — tool name
- `dut_id` — target DUT ID (when present)
- `duration_ms` — handler wall time
- `request_bytes` / `response_bytes` — serialized payload sizes
- `outcome` — `ok`, `denied`, or `error`
- `error_code` — structured error `data.code` when present, otherwise `-`

Secrets, Bearer tokens, and raw command/serial payloads are never logged.

## 2. Interactive Inspection (stdio & Streamable HTTP)

### MCP Inspector

Inspect a single-DUT stdio session:

```powershell
npx @modelcontextprotocol/inspector .\duthub.exe mcp-stdio --dut <dutId>
```

Inspect a domain stdio session:

```powershell
npx @modelcontextprotocol/inspector .\duthub.exe mcp-stdio --domain root
```

Inspect a Streamable HTTP endpoint (pass your Bearer token in the UI header field):

```text
Transport: Streamable HTTP
URL:       http://127.0.0.1:8797/mcp
Header:    Authorization: Bearer <TOKEN>
```

Do **not** send a browser `Origin` header from CLI tools; `duthub` rejects cross-origin requests with `403`.

### MCPJam Inspector

MCPJam Inspector can attach to either the same `duthub.exe mcp-stdio --dut <dutId>` command or the Streamable HTTP URL above to compare `tools/list` annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), serialized schema size, and interactive call latency.

## 3. Attach a Native Debugger to `mcp-stdio`

Because MCP clients spawn `duthub.exe mcp-stdio` as a subprocess, set `DUTHUB_MCP_WAIT_DEBUGGER` (or `MCP_WAIT_DEBUGGER`) to pause startup and print the PID to `stderr`:

```powershell
$env:DUTHUB_MCP_WAIT_DEBUGGER = "15"   # 1..60 seconds ("1"/"true" defaults to 10s)
.\duthub.exe mcp-stdio --dut <dutId>
```

Output on `stderr`:

```text
[duthub mcp-stdio] pid=12345 waiting 15s for debugger attach
```

Attach VS Code (CodeLLDB / C++ Windows debugger) or WinDbg to that PID before the timer expires.

## 4. Optional External Trace Proxy (Keep `duthubd` Lean)

When you need distributed traces, prompt/tool replay, or long-term dashboards:

- **Agentgateway + Phoenix / Langfuse**: place Agentgateway in front of `http://127.0.0.1:<PORT>/mcp` to emit OpenTelemetry traces to Phoenix or Langfuse without adding OTel/gRPC dependencies to `duthubd`.
- **mcpproxy-go**: useful when aggregating multiple MCP servers or inspecting JSON-RPC traffic across tools while keeping `duthub`'s own Bearer auth enforced upstream.

Remember to add loopback/LAN hosts to `NO_PROXY` when corporate HTTP proxies are active, and avoid exposing non-loopback proxies without authentication.

## 5. Tool Metadata & Schema Budget Contract

All exposed MCP tools carry explicit MCP annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`):

- Read-only discovery/inspection tools (including `flash_list`) mark `readOnlyHint: true`, `destructiveHint: false`.
- Destructive hardware/flash writers (including `flash_update`, `dut_control`, `serial_exec`, `adb_exec`, `dut_node`, `openocd`, `hid`) mark `readOnlyHint: false`, `destructiveHint: true`.
- Serialized `tools/list` JSON is budgeted under `48 KiB` so agent context overhead stays predictable.

## 6. Windows Sandbox (`mxc-sdk`) Troubleshooting with Procmon

When a sandboxed tool or child process fails with `ACCESS DENIED` or fails to launch inside an MXC unit:

1. Start **Sysinternals Process Monitor (Procmon)**.
2. Filter on `Process Name is duthub.exe` (or the child tool such as `upgrade_tool.exe`) and `Result is ACCESS DENIED` (or `PATH NOT FOUND`).
3. Verify the unit inherits `SYSTEMROOT` and points `LOCALAPPDATA` inside the unit directory.
4. Confirm the target firmware image, `.duthub/tools/` executable, and COM/USB device node are explicitly granted by policy rather than relaxing sandbox isolation.
