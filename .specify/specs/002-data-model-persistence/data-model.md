# Data Model Schema Reference

Source of truth: `crates/duthub-core/src/model.rs` and `crates/duthub-core/src/node.rs`. All persisted JSON objects use `#[serde(rename_all = "camelCase")]`.

## `SettingsFile` (`settings.json`)

Defined at `crates/duthub-core/src/model.rs:12-58`:

| JSON Key | Rust Type | Default / Serialization Rule |
| --- | --- | --- |
| `version` | `u32` | Required (`1`) |
| `appearance` | `Appearance` | Required (`theme`, `language`, `platform`) |
| `terminal` | `TerminalSettings` | `#[serde(default)]` |
| `commands` | `Vec<QuickCommand>` | `#[serde(default)]` |
| `flashTools` | `Vec<FlashToolPreset>` | `#[serde(default)]` (`{ id, name, driver, executable }`, seeded with `FlashToolPreset::builtin_rockchip_upgrade_tool()`) |
| `agent` | `AgentSettings` | `#[serde(default)]` |
| `tools` | `ToolsSettings` | `#[serde(default)]` (includes optional `capture` & `download`) |
| `a2a` | `Option<A2aConfig>` | Omitted when `None` (tokens stay in OS keyring) |
| `workspaceDir` | `Option<String>` | Omitted when `None` |
| `dutStorageGib` | `Option<u32>` | Omitted when `None` |
| `alerts` | `GlobalAlertSettings` | Omitted when default |
| `agentAccess` | `AgentAccessSettings` | Omitted when default (`enabled = true`, `lanAccess = true`, `httpPort = 8797`, `leaseTtlSecs = 120`, `experimentalFileUploads = true`) `[crates/duthub-core/src/agent_access.rs:134-166,224-244]` |
| `serial` | `SerialSettings` | Omitted when default (includes optional `agentCommandMarker`, `agentRuleDismissed`) |

### `serial` (`SerialSettings`)

Defined at `crates/duthub-core/src/model.rs` (all default values omitted on serialization so `serial` is omitted when equal to `SerialSettings::default()`):

| JSON Key | Rust Type | Default / Rule |
| --- | --- | --- |
| `highlightRules` | `Vec<PromptRule>` | `[]` (seeded with built-in prompt rules on load; legacy unanchored `user@host` / Android / `path` rules and superseded v1 Agent rules migrate in-place while preserving `color`, `enabled`, and `description`) |
| `backspace` | `Option<SerialBackspace>` | `None` (`0x7f` DEL; `ctrlH` = `0x08`) |
| `enterEnding` | `Option<SerialEnterEnding>` | `None` (CR; `lf` / `crlf` optional) |
| `pasteOnRightClick` | `bool` | `false` (off shows terminal context menu) |
| `copyOnSelect` | `bool` | `true` |
| `playAnimationOnCopy` | `bool` | `true` |
| `pasteOnMiddleClick` | `bool` | `true` |
| `trimTrailingWhitespaceOnPaste` | `bool` | `true` |
| `selectionForeground` | `Option<String>` | `None` (Theme); custom `#RRGGBB` / `#RRGGBBAA` |
| `selectionBackground` | `Option<String>` | `None` (Theme); custom `#RRGGBB` / `#RRGGBBAA` |
| `cursorStyle` | `TerminalCursorStyle` | `"block"` (`block` \| `underline` \| `bar` \| `hollow`) |
| `cursorForceStyle` | `bool` | `false` |
| `cursorBlink` | `bool` | `true` |
| `cursorBlinkSpeed` | `CursorBlinkSpeed` | `"system"` (`system` \| `slow` \| `normal` \| `fast` \| `custom`) |
| `cursorBlinkIntervalMs` | `u32` | `500` (clamped `100..=2000`) |
| `cursorThickness` | `f32` | `1.0` (clamped `0.5..=3.0`) |
| `cursorRoundedCorners` | `bool` | `false` |
| `cursorShader` | `CursorShader` | `"off"` (`off` \| `glow` \| `pulse` \| `smoothFade`) |
| `hideMouseWhileTyping` | `bool` | `true` |
| `smoothScrolling` | `bool` | `true` |
| `scrollSpeedMultiplier` | `f32` | `1.0` (clamped `0.2..=5.0`) |
| `scrollWithWheelClick` | `bool` | `true` |
| `ctrlScrollChangesFontSize` | `bool` | `true` |
| `scrollbackRows` | `Option<u32>` | `None` (effective default `500_000`, range `100..=10_000_000`) |
| `agentCommandMarker` | `Option<String>` | `None` (effective default `"# [agent]"`); omitted when `None` |
| `agentRuleDismissed` | `bool` | `false`; omitted when `false` |

### `tools.capture` (`CaptureSettings`)

Defined at `crates/duthub-core/src/model.rs:1275-1299`:

| JSON Key | Rust Type | Default / Rule |
| --- | --- | --- |
| `ffmpeg` | `String` | `""` |
| `ffplay` | `String` | `""` |
| `listenIp` | `String` | `""` |
| `idleSecs` | `Option<u32>` | `None` (effective default `60`, accepted range `1..=3600`); omitted when `None` |
| `keepWarmOnClose` | `bool` | `false`; omitted when `false` |
| `preWarmOnStart` | `bool` | `false`; omitted when `false` |

### `tools.download` (`ToolDownloadSettings`)

Defined at `crates/duthub-core/src/model.rs:1310-1316`:

- `proxy`: `DownloadProxySettings` (`off` | `env` | `custom` with `url`), omitted when default.
- `urls`: `BTreeMap<String, String>` archive URL overrides, omitted when empty.

## `DutConfig` (`duts.json` items)

`DutsFile` and `SerialConfig` enforce `#[serde(deny_unknown_fields)]`; removed legacy keys such as `garbledByDut` fail deserialization with an explicit error (and `store::load_duts` backs up the incompatible file).

Defined at `crates/duthub-core/src/model.rs:1640-1670`:

| JSON Key | Rust Type | Notes |
| --- | --- | --- |
| `id` | `String` | Stable DUT identifier (never regenerated on rename) |
| `name` | `String` | Display name |
| `serial` | `SerialConfig` | `host`, `port`, `baud` (default `115200`), `format` (`8N1`), `disableLogPersistence` (default `false`, omitted when `false`), `highlightAgentCommands` (default `true`, omitted when `true`; enables native OSC 3008 / OSC 133 semantic span highlighting with fallback `# [agent]` marker tagging for single-line and safe non-heredoc multi-line POSIX shell commands), `garbleGuard` (default `true`, omitted when `true`), optional `referenceLog`, `splitLogs`, `referenceSimilarity` |
| `adb` | `AdbConfig` | `mode`, `host`, `serial`, `tool` (`adb`/`hdc`) |
| `relay` | `RelayConfig` | Tagged by `mode`: `disabled` \| `usb_serial` \| `usb_board` \| `snmp_pdu` `[crates/duthub-core/src/model.rs:1884-1908]` |
| `mcp` | `McpConfig` | Tagged by `transport`: `streamable_http` \| `stdio` |
| `a2a` | `DutA2aConfig` | Omitted when default |
| `flash` | `FlashConfig` | Flash preset/tool configuration |
| `media` | `DutMediaConfig` | HDMI / camera / aux capture bindings with optional `description`; omitted when empty |
| `heartbeat` | `HeartbeatConfig` | Omitted when default (disabled) |
| `openocd` | `OpenOcdConfig` | Omitted when default |
| `hid` | `HidConfig` | Omitted when default |

### `OpenOcdConfig` (corrected from source)

Defined at `crates/duthub-core/src/model.rs:1675-1699` (all default/empty fields skipped on serialize):

| JSON Key | Rust Type | Notes |
| --- | --- | --- |
| `enabled` | `bool` | Default `false` |
| `adapter` | `String` | Interface adapter config (e.g. `cmsis-dap`, `ftdi/ft2232h`) |
| `probeSerial` | `String` | Optional USB probe serial number for multi-probe benches |
| `transport` | `String` | Debug transport (`swd` \| `jtag`) |
| `target` | `String` | Target script (e.g. `stm32f4x`, `rk3576`) |
| `speedKhz` | `Option<u32>` | Optional adapter clock speed in kHz |
| `executable` | `String` | Optional explicit `OpenOCD` binary path (falls back to `PATH`) |
| `extraArgs` | `Vec<String>` | Additional `OpenOCD` command-line arguments |

### `HidConfig` (corrected from source)

Defined at `crates/duthub-core/src/model.rs:1711-1724` (all default/empty fields skipped on serialize):

| JSON Key | Rust Type | Notes |
| --- | --- | --- |
| `enabled` | `bool` | Default `false` |
| `vendorId` | `Option<u16>` | USB VID |
| `productId` | `Option<u16>` | USB PID |
| `serial` | `String` | Optional HID device serial number |
| `usagePage` | `Option<u16>` | Optional HID usage page filter |
| `usage` | `Option<u16>` | Optional HID usage filter |

### `RelayDriverKind` & `RelayChannels`

- `RelayDriverKind` `[crates/duthub-core/src/model.rs:1503-1536]`: currently `Ch340` (`"CH340"`). `from_id` maps `""`, `"CH340"` (case-insensitive), and legacy `"usb-serial-relay"` to `Ch340`; unknown IDs return `None`.
- `RelayChannels` `[crates/duthub-core/src/model.rs:1930-1940+]`: `power`, `reset`, optional `powerKey`, optional `download`, plus custom keys (`CustomRelayKey`: `id`, `name`, `description`, `channel`).

## `DutNode` Projection (`crates/duthub-core/src/node.rs`)

- `RelayRole` (L25): `power` | `reset` | `power_key` | `download` | `custom(String)`.
- `NodeResource` (L37, `#[non_exhaustive]`, tagged `kind`): `uart`, `relay`, `snmp_power`, `adb`, `capture`, `open_ocd`, `hid`.
- `NodeCapability` (L88, `#[non_exhaustive]`): `uart_console`, `power`, `reset`, `enter_download`, `adb_shell`, `video_capture`, `flash`, `probe_debug`, `hid_inject`.
- `NodeRecipe` (L104, `#[non_exhaustive]`): `reboot`, `reboot_into_download`.
- `RecipeStep` (L132, `#[non_exhaustive]`): `power_cycle` (`DutAction::Power`), `reset` (`DutAction::Reset`), `enter_download` (`DutAction::Relay`).
