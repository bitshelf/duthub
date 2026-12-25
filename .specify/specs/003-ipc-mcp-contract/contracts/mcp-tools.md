# MCP Tools & HTTP Endpoint Contract

Source of truth: `crates/duthub-mcp/src/server.rs`, `crates/duthub-mcp/src/http_transfer.rs`, and agent reference [`skills/duthub/references/tools-and-errors.md`](../../../../skills/duthub/references/tools-and-errors.md).

## Registered MCP Tools (`crates/duthub-mcp/src/server.rs`)

| Category | Tool Name | Source Line |
| --- | --- | ---: |
| Discovery & Status | `dut_list`, `dut_status`, `dut_control_status`, `heartbeat_get`, `list_com_ports` | L2256, L2487, L3219, L3569, L3515 |
| Serial Console | `serial_read`, `serial_exec`, `serial_set_baud`, `serial_write`, `analyze_serial` | L2481, L4636, `serial_set_baud`, L3241, L3716 |
| Logs & Export | `log_segments`, `log_segment_read`, `log_export`, `log_mark` | L2671, L2709, L2735, L3635 |
| DUT Files & Workspace | `dut_files`, `dut_file_read`, `workspace_list`, `workspace_read_text` | L2844, L2962, L2997, L3074 |
| Lease & Control | `dut_acquire_control`, `dut_renew_control`, `dut_release_control`, `dut_control` | L3116, L3173, L3199, L4053 |
| Hardware Direct / Legacy | `control_power`, `control_power_key`, `control_reset`, `relay_status`, `relay_test`, `heartbeat_set`, `flash_test`, `approval_request` | L3443, L3465, L3490, L3510, L3537, L3591, L3654, L3675 |
| `DutNode` / `OpenOCD` / HID | `dut_node`, `openocd`, `hid` | L5233, L5327, L5463 |
| ADB / HDC | `adb_list_devices`, `adb_exec`, `adb_shell` (deprecated) | L3338, L4523, L3410 |
| Media | `media_streams` | L2173 |
| Collaboration & Skill | `notify_user`, `agent_feedback`, `skill_export` | L3793, L3861, L3743 |

- `list_com_ports`: 14th Plan tool (`read_only_hint = true`, `idempotent_hint = true`, `open_world_hint = false`); returns USB metadata, non-destructive port status (`free` | `in_use` | `unknown`), and DUT binding/session state, with DUT-scoped privacy isolation (`boundPorts`, `hostHasUnboundPorts`, `hint` when a bound port is absent).
- `serial_exec`: prompt-aware tail-anchored console tool supporting `waitForPrompt`, `promptRegex`, `autoPage` (`--More--` up to 64 pages), `raw`, `wake`, sequential `commands` batching (1..=32 under one lease), and early interactive `subPrompt` return; legacy `triggerReset` is removed in favor of `reboot: "reset"`.
- `serial_set_baud`: temporary TTL-leased serial baud override (`USER_EXTRA_TOOL_NAMES`, 9th interactive tool / 23 total on user HTTP listeners; excluded from `PLAN_TOOL_NAMES` and `EVIDENCE_TOOL_NAMES`). Never modifies `duts.json`, sends zero TX bytes, supports `revert: true`, passive `verifyMs` + `revertOnGarble` rollback (`BAUD_VERIFY_GARBLED`), and binds auto-revert to explicit `leaseId`.
- `dut_node`: `action = "describe" | "plan" | "run"`.
- `openocd`: `action = "halt" | "resume" | "reset_halt" | "reset_run" | "reg" | "mdw" | "mww" | "targets"`.
- `hid`: `action = "status" | "type_text" | "key_combo" | "mouse_move" | "mouse_click"`.
- `skill_export`: returns Markdown content; GUI export writes files.

## HTTP Endpoints (Same MCP Listener Port)

- `POST/GET/DELETE /mcp`: MCP Streamable HTTP (Bearer auth required).
- `PUT /dut/{dutId}/image/{filename}`: single-request streaming image upload (`?overwrite=true`, optional `X-Content-SHA256`, `DutAction::Flash`, max 30 GiB).
- `OPTIONS|POST /dut/{dutId}/transfer` and `HEAD|PATCH|DELETE /dut/{dutId}/transfer/{uploadId}`: resumable tus 1.0.0 upload (`Tus-Resumable: 1.0.0`, `DutAction::Flash`, optional `Upload-Checksum`).
- `GET /dut/{dutId}/logs/export`: bulk archived serial log download (`DutAction::Read`, optional `sinceSegmentId`, `tailSegments`, `stripAnsi`, `format=text|gzip`).
- `GET /workspace/files/{*path}` and MCP resource `duthub://workspace/{path}`: virtual `/` workspace download (`DutAction::Read`, `Range`-capable, dot-entries/symlinks/traversal rejected).
