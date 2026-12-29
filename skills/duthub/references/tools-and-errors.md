# Duthub MCP — Complete Parameters, `dutState` & Error Recovery Matrix

## 1. Key Tool Parameter Schemas (`camelCase`)

### `domain_list` (Read-Only, Plan-Allowed)
Takes no parameters (`{}`). Returns `{ scope, domains: [{ domainId, name, parentId, path, description, directDutIds, effectiveDutIds, childDomainIds, effectiveActions, imageUploadUrl, tusUploadUrl }] }`. Note that DUTs placed in the built-in sibling **`isolated`** domain (`隔离域`) are excluded from `root` and every custom domain token (they have no domain endpoint, no shared images, and are only reachable via an opt-in single-DUT dedicated endpoint).

### `domain_files` (Read-Only, Plan-Allowed)
| Field | Type | Notes |
|---|---|---|
| `domainId` | `string` | Target domain ID (`"root"` or custom `dom-*`; `"isolated"` has no shared images). Defaults to the listener's domain (or DUT's owning domain on a DUT-scoped listener). |
| `includeAncestors` | `boolean` | Include shared images inherited from ancestor domains (default `true`). |
| `offset` | `number` | Pagination offset (default `0`). |
| `limit` | `number` | Page size (`1..=200`, default `80`). |

Returns `{ domainId, files: [{ id, filename, domainId, domainName, bytes, mtimeUnixMs, sha256, resourceUri, inherited }], total, nextOffset }`. Returned `id` values (`domain:<domainId>/image/<filename>`) can be passed directly to `flash_update`.

### `dut_files` (Read-Only, Plan-Allowed)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` | Omit on a multi-DUT listener to discover visible DUT folders. |
| `category` | `string` | Optional exact filter: `image` \| `TEST` \| `压力&老化` \| `串口日志` \| `misc` \| `feedback`. |
| `includeShared` | `boolean` | Include inherited shared domain images when listing all files or `category="image"` (default `true`). |
| `offset` / `limit` | `number` | Pagination (`limit`: `1..=200`, default `80`). |

### `dut_status` Optional Serial Context (`serial.terminalContext`)
On modern systemd (`>= 257`) targets that emit UAPI.15 OSC 3008 sequences, `dut_status.serial.terminalContext` exposes `{ type?, user?, hostname?, cwd?, bootId?, machineId?, container?, vm?, comm?, lastExit?, depth, stack }` (raw `cmdline` is always omitted). On Debian 11/12 (`systemd <= 252`), Android, BusyBox/Buildroot, U-Boot, and RTOS consoles, the field is omitted. `dut_status.serial.agentHighlightMode` reports the active highlight tier (`"osc3008"` | `"osc133"` | `"marker"` | `"disabled"`).

### `serial_read` (Read-Only, Plan-Allowed; ANSI Color/Highlight Codes Stripped)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `mode` | `"stream" \| "screen"` | Default `"stream"` (plain ANSI-free incremental chunks; cross-chunk CSI/OSC 3008 sequences stripped cleanly). `"screen"` returns the rendered VT100 terminal screen (and `resourceUri`) with progress-bar overwrites resolved. |
| `sinceSeq` | `number` | Cursor from previous `last_seq` / `lastSeq`. Preserves zero-gap continuity when combined with `waitFor` / `waitRegex`. |
| `limit` | `number` | Max chunks returned (`1..=400`, default `80`). |
| `tail` | `number` | Return newest `1..=400` chunks (or last `tail` lines in `mode="screen"`). Ignores `sinceSeq`. |
| `waitFor` | `string` | Read-only wait until live output (OSC-stripped or fully ANSI-stripped) contains this substring. |
| `waitRegex` | `string` | Read-only wait until bounded regex matches (≤256 chars, size-limited against ReDoS). |
| `timeoutMs` | `number` | Wait budget when `waitFor` or `waitRegex` is set (`100..=30000`, default `5000`). |

Response additions in wait/screen modes: `mode`, `matched`, `matchedBy` (`"waitFor" | "waitRegex" | "timeout"`), `elapsedMs`, and `screen` (always in `"screen"` mode or on wait timeout).

### `list_com_ports` (Read-Only, Plan-Allowed)
| Field | Type | Notes |
|---|---|---|
| `probeStatus` | `boolean` | Run a non-destructive open test on ports not locked by `duthub` (default `true`). Active `duthub` session ports are reported `in_use` without reopening. |

Returns `{ count, ports: [{ portName, kind, status, description?, manufacturer?, product?, serialNumber?, vidPid?, boundDutId?, boundDutName?, sessionOpen? }] }` (plus `boundPorts`, `hostHasUnboundPorts`, and `hint` for DUT-scoped principals when a bound port is absent).

### `serial_exec` (`serialWrite`, plus `reset` / `power` / `relay` for the matching `reboot` trigger)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `text` | `string` | Text/command to send immediately (≤4096 bytes). For `reboot: "soft"` it is the reboot command itself. |
| `commands` | `string[]` | Sequential commands (1..=32) executed in prompt-aware mode under one lease. Stops early on timeout, non-pager `subPrompt`, or truncation. |
| `raw` | `boolean` | Send `text` (or `commands`) verbatim without appending a line ending (for control chars or sub-prompt replies). |
| `wake` | `boolean` | Send a bare CR (`\r`) before waiting to elicit a prompt/banner on an idle serial console. |
| `waitForPrompt` | `boolean` | Match the tail line against `promptRegex` or the default CLI/U-Boot/switch prompt regex, exiting early on interactive sub-prompts (`Password:`, `Username:`, `login:`, `[confirm]`, `[yes/no]`, `(yes/no)`). |
| `promptRegex` | `string` | Custom bounded regex overriding the default tail-line prompt regex (implies `waitForPrompt: true`). |
| `autoPage` | `boolean` | Auto-advance `--More--` pagers with a space in prompt-aware mode (default `true`, capped at 64 pages). |
| `keys` | `string[]` | Logical keys sent as raw bytes (≤64 keys). Allowed: `enter`/`return`/`cr`, `tab`, `space`, `esc`/`escape`, `backspace`/`bs`, `up`, `down`, `left`, `right`, `home`, `end`, `ctrl+a`..`ctrl+z`, or any single printable ASCII character (`s`, `2`, case-sensitive). Different SoCs enter flashing mode on different keys. |
| `reboot` | `string` | How to restart before `keys` are repeated: `soft` (send `rebootCommand` on the console), `reset` (relay reset), `powerCycle` (power relay for `offMs`), `download` (hold the download boot-strap relay channel through a reset). |
| `rebootCommand` | `string` | Command for `reboot: "soft"` (default `"reboot\r"`). |
| `offMs` / `holdMs` | `number` | Power-off time for `powerCycle` / boot-strap hold time for `download` (`200..=10000`, default `1500`). |
| `keysRepeatMs` | `number` | With `reboot` and `keys`: send the key as soon as the trigger returns and again every 100 ms until `waitFor` matches or this budget is spent (`500..=10000`, default `3000`). |
| `waitFor` | `string` | Device-output substring to wait for before sending `send` (e.g. `"=>"` for the U-Boot prompt). `[TX] ` lines are this side's own echo and never match. |
| `send` | `string` | Payload sent after `waitFor` matches (defaults to `"\r"` if `keys` not set). |
| `thenSend` | `string` | Follow-up command sent ~250ms after `send`. |
| `expect` | `string` | Literal completion marker to wait for after sending (device output only). |
| `expectRegex` | `string` | Bounded regex completion marker (≤256 chars, device output only). |
| `settleMs` | `number` | Quiet-settle window (`200..=5000` ms): completes once output arrives and stays silent for `settleMs`. |
| `stallTimeoutMs` | `number` | Zero-byte stall detection threshold (`200..=30000` ms, default `3000`). |
| `timeoutMs` | `number` | Overall wait budget (`200..=30000` ms, default `5000`). |
| `markLabel` | `string` | Writes `[mark] <label>` log boundary (can be called alone with `read` permission). |
| `requestId` | `string` | Idempotency key (`1..=128` printable ASCII chars). |
| `commandTag` | `boolean` | Turn per-DUT Agent command highlighting (default on) off or on; persists per DUT. On shells emitting OSC 3008 (systemd `>= 257`) or OSC 133 semantic prompt boundaries, duthub tracks commands natively without appending any suffix (including heredocs and multi-line commands); on legacy targets (Debian 11/12, Android, BusyBox/Buildroot, U-Boot, RTOS) or nested non-semantic shells, it falls back to appending `# [agent]` for single-line and safe multi-line commands (skipped for heredocs, `raw`, `keys`, `wake`, and interactive sub-prompt replies). On non-POSIX consoles (such as U-Boot/RTOS) receiving multi-line commands, pass `commandTag: false` to suppress `# [agent]` suffixes. Can be sent alone or with a command. In prompt-aware mode, any echoed marker is stripped from `output`. |
| `leaseId` / `sessionName` / `waitMs` / `notifyOnBlocked` | lease controls | Reuse an acquired lease or wait in FIFO queue (`waitMs` default `5000`, max `60000`). |

Response diagnostics: `rebootTriggered` (`"soft" | "reset" | "powerCycle" | "download"`), `matchedBy` (`"prompt" | "subPrompt" | "expect" | "expectRegex" | "settled" | "immediate" | "timeout"`), `bytesObserved` (device bytes only), `stalled`, `keysSent` (when `keys` used), `keysRepeated` (when keys were repeated), `screenTail` (last 30 rendered lines whenever `matchedBy == "timeout"` or `stalled == true`), `commandTag` (when toggled), plus `output` and `lastSeq`.

### `serial_set_baud` (`serialWrite`, interactive HTTP listeners only)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `baud` | `number` | Temporary baud rate (`1..=10000000`, e.g. `1500000`). Never modifies `duts.json`. Mutually exclusive with `revert`. |
| `revert` | `boolean` | Revert active temporary override back to human-configured baseline. |
| `ttlSecs` | `number` | Lease TTL (`15..=600`, default `180`). Auto-reverts on expiry. |
| `verifyMs` | `number` | Passive zero-TX RX verification window (`0..=3000`, default `300`). |
| `revertOnGarble` | `boolean` | Auto-revert when verification sees `garbled` RX (default `true`; returns `BAUD_VERIFY_GARBLED`). |
| `reason` | `string` | Optional short banner note (≤80 chars). |
| `leaseId` / `sessionName` / `waitMs` / `notifyOnBlocked` | lease controls | When explicit `leaseId` is provided, override also auto-reverts when that lease ends. |

### `log_export` (Read-Only, Plan-Allowed)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `sinceSegmentId` | `string` | Optional exclusive lower bound: export segments newer than this segment ID. |
| `tailSegments` | `number` | Optional count keeping only the newest `N` segments. |
| `stripAnsi` | `boolean` | Default `true` (strips ANSI color/highlight escape codes). |
| `inline` | `boolean` | Return `inlineText` directly when payload ≤ 256 KiB (default `true` for small exports). |

Response: `segmentCount`, `totalRawBytes`, `exportBytes`, `sha256`, `snapshotAtUnixMs`, `downloadUrl`, `gzipDownloadUrl`, and optional `inlineText`. For large multi-MB logs, download `downloadUrl` or `gzipDownloadUrl` in one HTTP `GET` with `Authorization: Bearer <TOKEN>`.

### `flash_list` (Read-Only, Plan-Allowed, `idempotentHint: true`)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `presetId` | `string` | Optional preset ID from `dut_status.flashPresets`. |

Stateless probe via the configured `FlashDriver`. Excludes driver-defined non-BootROM gadgets (e.g., Rockchip `2207:5000` and `Maskrom` devices with non-empty `SerialNo`) and returns `{ driver, socVendor, inDownload, targetId, selectionSource, ambiguous, devices, candidates, excluded, stdout, stderr, exitCode }`.

### `flash_update` (`flash`, Destructive, `destructiveHint: true`, `idempotentHint: false`)
| Field | Type | Notes |
|---|---|---|
| `dutId` | `string` (required) | Target DUT ID. |
| `fileId` | `string` (required) | Image from `dut_files(category="image")` or `domain_files`: explicit DUT-private `"image/update.img"`, explicit shared `"domain:<domainId>/image/update.img"` (must be an ancestor of `dutId`), or bare `"update.img"` (resolved nearest-first: DUT private `image/` → legacy bare → ancestor domains → `root`). |
| `presetId` | `string` | Optional preset ID from `dut_status.flashPresets`. |
| `targetId` | `string` | Optional tool-native target selector (e.g., Rockchip `LocationID`) from `flash_list`. Required when multiple download-mode boards are attached. |
| `leaseId` / `sessionName` / `waitMs` / `notifyOnBlocked` | lease controls | Reuse an acquired lease or wait in FIFO queue. |

Large 1.5–5.5 GB images take 45–240s — set MCP HTTP client timeout ≥ 300s. Runs `flash_list` preflight and target selection before entering `Protected`; responses report factual `ok`, `driver`, `targetId`, `selectionSource`, `exitCode`, `elapsedMs`, `stdout`, `stderr`, `waitedMs`, `leaseReleasedAfterProtected`, and `nextActionHint`. `Protected` always exits cleanly back to `Free` on completion, failure, or error — the Agent decides whether to retry, switch image, or escalate via `notify_user`. Missing image returns `IMAGE_NOT_FOUND`, non-ancestor domain returns `DOMAIN_IMAGE_UNAUTHORIZED`, missing/excluded device returns `FLASH_DEVICE_NOT_IN_DOWNLOAD`, multiple ambiguous devices return `FLASH_AMBIGUOUS_DEVICE` (never defaulting to `DevNo=1`), and an unknown explicit `targetId` returns `FLASH_TARGET_NOT_FOUND` (`FLASH_PREFLIGHT_FAILED` if `flash_list` fails) without entering `Protected`.

### `dut_control` (`power` / `reset` / `relay`)
- `action`: `power_on` | `power_off` | `power_cycle` | `reset` | `power_key_short` | `power_key_long` | `enter_download` | `custom_key` | `relay_test` | `acquire_lease` | `renew_lease` | `release_lease`.
- `custom_key`: pass `keyId` (from `dut_status.relay.keys` or `dut_list`) and optional `holdMs` (`200..=10000`, default `1500`).
- **`acquire_lease` requires `sessionName`** (non-empty, ≤128 chars, no control characters). Records `acquiredAtUnixMs` so other Agents see `sessionName` and `occupiedSecs` in `dut_list` / `dut_status`.

### HTTP Binary Transfer & Bulk Export Endpoints (Same MCP Port)
- **Streaming `PUT` (DUT / Domain)**: `PUT /dut/{dutId}/image/{filename}` and `PUT /domain/{domainId}/image/{filename}` (`?overwrite=true` optional, `X-Content-SHA256: <64-hex>` optional). Requires `DutAction::Flash` grant; accepts `.img`, `.bin`, `.iso` up to 30 GiB; returns `201 Created` with `fileId` and `sha256`. Shared domain downloads use `GET /domain/{domainId}/image/{filename}` (readable by self and descendants).
- **Resumable tus 1.0.0 (`ztus` / `curl`)**: `OPTIONS|POST /dut/{dutId}/transfer` / `HEAD|PATCH|DELETE /dut/{dutId}/transfer/{uploadId}` and `/domain/{domainId}/transfer[/{uploadId}]`. Requires `Tus-Resumable: 1.0.0`, `Content-Type: application/offset+octet-stream` on `PATCH` (`415` otherwise), and `DutAction::Flash` grant. For DUT uploads: `Upload-Metadata: filename <base64>` and optional `Upload-Checksum: sha256 <hex|base64>`. For domain uploads: `Upload-Metadata: filename <base64>[,overwrite <base64>,sha256 <base64>]` (malformed `sha256` returns `400 invalid_checksum_metadata`; mismatch returns `460`).
- **Domain Tools (Read-Only, Plan-Allowed)**: `domain_list` returns the hierarchical domain tree (`root` + custom `dom-*` domains, direct/effective DUTs, effective actions, and upload URLs). `domain_files` lists shared images under `domains/<name>/image/` (including ancestor images when `includeAncestors=true`). `dut_files` includes inherited shared images (`includeShared=true` by default), and `flash_update` accepts explicit `domain:<domainId>/image/<filename>` references or resolves bare filenames nearest-first (DUT private -> legacy bare -> ancestor domains -> `root`). Resource template: `duthub://domain/{domainId}/image/{filename}`.
- **Bulk log download**: `GET /dut/{dutId}/logs/export` (`?sinceSegmentId=&tailSegments=&stripAnsi=true&format=text|gzip`). Requires `DutAction::Read` grant; returns `X-Duthub-Segments`, `X-Duthub-Total-Bytes`, `X-Duthub-Sha256`.
- **Workspace file download**: `GET /workspace/files/{path}` (virtual root `/`, forced Bearer + `DutAction::Read`, Range-capable streaming, returns `X-Content-SHA256`). Complements `workspace_list` (`path`, `recursive`, `maxDepth`, `offset`, `limit`) and `workspace_read_text` (`path`, `offset`, `maxBytes`) plus `duthub://workspace/{path}` resource reads. Dot-entries (`.duthub`), traversal, symlinks/junctions, and unauthorized DUT/domain folders are always hidden/rejected.

### `dut_files` Six Standard Categories
- `image` — firmware images (`image/*`, legacy `images/data/*`, and root `.img`/`.bin`/`.iso`)
- `TEST` — test artifacts and scripts
- `压力&老化` — stress and burn-in logs/outputs
- `串口日志` — segmented/continuous serial logs (`.log`; legacy archives may contain `.bin`)
- `misc` — miscellaneous captures, ADB pulls, and other files
- `feedback` — structured Markdown feedback recorded via `agent_feedback`

---

## 2. Error Code Recovery Matrix

| Error Code / Prefix | Cause | Deterministic Recovery |
|---|---|---|
| `SESSION_NOT_OPEN` | Serial port is not open in `duthub.exe` | Read history with `log_segments`, or call `notify_user` asking operator to open the port. |
| `DUT_BUSY` (`holder` = GUI) | Desktop user explicitly enabled Manual Control (bottom-right toggle), holds a persistent non-temporary GUI lease, or is running a short-lived transient GUI hardware control action (e.g., relay/power press, marked `temporary: true`; typing on a free DUT does not claim a lease; auto-notifies desktop when `notifyOnBlocked != false`) | **Do not retry-loop.** Read-only tools still work. Transient GUI hardware actions release automatically via RAII guard, so Agents can queue in FIFO order using `waitMs`. If held by Manual Control or a persistent GUI lease, call `notify_user` to ask the operator to release it from the bottom-right Manual Control toggle, Connection footer, or the `AgentNotice` alert dialog. |
| `DUT_BUSY` (`holder` = Agent) | Another Agent holds lease (`sessionName`, `occupiedSecs`, `queueLen` returned in error `data`) | Increase `waitMs` (up to `60000`, or `120000` for `acquire_lease`) to queue in FIFO order; if `occupiedSecs` looks stuck, call `notify_user`. |
| `SESSION_NAME_REQUIRED` | `acquire_lease` called without valid `sessionName` | Retry with a concise descriptive `sessionName` (e.g. `"ci-flash-rk3576"`). |
| `INVALID_KEY` | Unknown logical key in `serial_exec.keys` (zero bytes sent) | Fix the key name to the allowed list (`ctrl+c`, `esc`, `enter`, `up`, etc.) or a single printable ASCII character, and retry. |
| `INVALID_REBOOT` | Conflicting `reboot: "soft"` arguments (both `rebootCommand` and `text` supplied) | Supply either `rebootCommand` or `text`, not both. |
| `INVALID_REGEX` | Malformed or oversized regex in `waitRegex` / `expectRegex` | Simplify pattern (≤256 chars) and retry. |
| `DUT_PROTECTED` | Active protected operation (e.g. `flash_update`) | Wait and poll `dut_status` until `dutState == "ready"`. Note: uploading a **different** image filename is allowed concurrently while flashing. |
| `FILE_IN_USE` / `IMAGE_IN_USE` (`409`) | Attempted to upload/overwrite the exact per-DUT (`FILE_IN_USE`) or domain-shared (`IMAGE_IN_USE`) image currently being flashed (`activeFlashFile`) | Upload under a different filename to run concurrently, or wait until `flash_update` completes. |
| `UPLOAD_IN_PROGRESS` (`409` / MCP) | Same `(dutId, filename)` or `(domainId, filename)` already has an active upload, or `flash_update` targeted an image still being uploaded | Wait for the active upload to finish before flashing or re-uploading that filename (different filenames can run concurrently). |
| `domain_not_found` (`404` HTTP) | Target `domainId` does not exist in workspace topology | Call `domain_list` to discover valid `domainId` values (`"root"` or `dom-*`). |
| `DOMAIN_IMAGE_UNAUTHORIZED` | `flash_update` referenced `domain:<domainId>/image/<file>` where `<domainId>` is not an ancestor of `dutId` | Use `dut_files(dutId, category="image")` or `domain_files(domainId)` to pick a shared image from an ancestor domain (or upload to this DUT/domain). |
| `MANUAL_CONTROL` | Human Manual Takeover is enabled | Stop all write/control calls (relay, power, serial input, ADB, flash, upload). Reading the console, screenshots and recording keep working. Wait until the operator turns off Manual Takeover. |
| `FLASH_DEVICE_NOT_IN_DOWNLOAD` / `FLASH_AMBIGUOUS_DEVICE` / `FLASH_TARGET_NOT_FOUND` / `FLASH_PREFLIGHT_FAILED` | `flash_update` preflight detected zero download-mode devices, multiple ambiguous devices, a missing explicit `targetId`, or a `flash_list` error before entering `Protected` (DUT NOT locked, explicit lease preserved) | Enter download mode explicitly (`dut_control(action="enter_download")`, `adb_exec(op="reboot_loader")`, or relay-reset + U-Boot), confirm `targetId` via `flash_list`, and pass `targetId` when multiple download-mode boards are attached. |
| `INVALID_FILE_ID` / `IMAGE_NOT_FOUND` | Bad image filename/path or image not staged inside the DUT folder | Pass a plain filename or `image/<name>` (`.img`/`.bin`/`.iso`) from `dut_files(category="image")`; if absent, upload via `PUT /dut/{dutId}/image/{filename}` (`curl -T`) or tus 1.0.0 `/dut/{dutId}/transfer` (`ztus`). |
| `DUT_DIR_OWNED_BY_ANOTHER` (`data.directory`, `data.ownerDutId`, `data.humanNotified`) | The folder named after the DUT carries the owner marker of another DUT: a removed one (`humanNotified: true`, the operator got a desktop decision alert) or a configured DUT with the same name | **Do not retry.** Wait for the operator to take the folder over, or ask them to rename the DUT that owns it. `agent_feedback` still succeeds and reports `stored: "workspace"`. |
| `PLAN_MODE_ONLY` / `UNAUTHORIZED` | Credential lacks the required DUT/domain/action grant. A `reboot` trigger needs the grant of the channel it drives on top of `serialWrite` (`reset`, `power` or `relay`). | Do not brute-force retries. Inspect `dut_status.grants`, `dut_status.capabilities`, and `domain_list`. Switch to a token covering that domain/DUT (e.g. a DUT-dedicated endpoint holds the 8 standard actions for that DUT), or ask the operator to adjust the domain's allowed actions / token under `Settings → Domains`. |
| `RELAY_CHANNEL_NOT_CONFIGURED` (`data.missingChannel`, `data.configuredChannels`, `data.hint`) | Action requires a relay channel (such as `power`, `reset`, `powerKey`, `download`, or a `customKey`) that is not wired on this DUT | Check `dut_status.capabilities` and `data.configuredChannels` (e.g., use `dut_control(action="reset")` or `serial_exec(text="reboot\r")` when `power` is unwired). Do not retry the missing action. |
| `ADB_NOT_BOUND` | DUT has no `adbSerial` configured in duthub | Ask the operator via `notify_user` to configure the ADB serial, or use `serial_exec` instead. |
| `ADB_DEVICE_OFFLINE` (`data.boundSerial`, `data.hostHasUnboundAdbDevices`, `data.hint`) | Bound ADB serial is not currently attached (either board is off/in Loader, USB disconnected, or host has an unbound/mismatched ADB serial) | **Do not retry-loop `adb_exec`.** If `hostHasUnboundAdbDevices == true` (or `flash_list` shows a different serial), send one `notify_user` asking the operator to verify/rebind the ADB serial and fall back to `serial_exec`. |
| `ADB_DEVICE_NOT_READY` (`data.boundSerial`) | Bound ADB device is attached but in `unauthorized` / `offline` state | Notify the operator via `notify_user` (e.g., accept RSA prompt / reconnect USB) and use `serial_exec` in the meantime. |
| `REQUEST_ID_CONFLICT` | Same `requestId` reused with a different payload | Generate a fresh `requestId` for the new payload. |

---

## 3. HTTP Transport Troubleshooting

| HTTP Status | Typical Cause | Resolution |
|---|---|---|
| `401 Unauthorized` | Missing/invalid/disabled Bearer token, or wrong listener port | Verify `Authorization: Bearer <TOKEN>` and the listener port. If nothing listens at all, the MCP master switch (`Settings → MCP`) is off: it stops every endpoint, DUT-dedicated ones included. |
| `403 Forbidden: Host header is not allowed` | Request `Host` is not loopback, detected host LAN IP/hostname (when `lanAccess` is enabled), or listed in `agentAccess.allowedHosts` | Enable `lanAccess` for LAN IPs, or add custom hostnames/reverse-proxy authorities to `agentAccess.allowedHosts` in `.duthub/settings.json` and restart `duthub.exe`. |
| `403 Forbidden: Origin header is not allowed` | Client sent a browser `Origin` header | Omit `Origin` from CLI/agent HTTP requests (duthub rejects browser cross-origin requests by design). |
| `403 Forbidden (UNAUTHORIZED)` on upload/export | Valid token lacks `flash` (for upload) or `read` (for log export), targets a different DUT/domain, or attempts to write to an ancestor domain | Check `dut_status.capabilities` and `domain_list`; ask the operator to adjust domain permissions under `Settings → Domains` (or use the owning domain/DUT token) instead of retrying. |
| `409 Conflict` on upload | Image already exists without `?overwrite=true`, tus `Upload-Offset` mismatch, or DUT is in `manual_takeover`/`flashing` | For `PUT`, use a new filename or `?overwrite=true`; for tus, query `HEAD` for the server's `Upload-Offset`; for DUT lock states, wait or call `notify_user`. |
| `422` / `460` on upload | Uploaded bytes did not match declared `X-Content-SHA256` / `Upload-Checksum` | Re-compute SHA-256 and re-upload cleanly (the corrupt temp file was discarded automatically). |
| `429 Too Many Requests` | Repeated failed Bearer attempts from this source IP | Stop probing; wait for `Retry-After` (60s) and fix the token before retrying. |
| `502 Bad Gateway` (with `Proxy-Connection`) | Client-side HTTP proxy intercepted the LAN request | Add the duthub LAN IP to `NO_PROXY`. duthub itself never emits `Proxy-Connection`. |
