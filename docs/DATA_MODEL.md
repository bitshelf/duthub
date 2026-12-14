# Data Model & Persistence

## Workspace & Config Directory Layout

- Configuration directory: `<workdir>/.duthub/` (priority: `--workdir`, saved `workspaceDir`, executable directory).
- Runtime artifacts & snapshots: `<workdir>/.duthub/data/`.
- Downloaded tool assets: `<workdir>/.duthub/tools/` (resolution order: explicit path, downloaded path, `PATH`).
- Per-DUT logs & archives remain at `<workdir>/<dut-dir>/`.

## Core Configuration Files

| File | Scope | Owner |
| --- | --- | --- |
| `.duthub/settings.json` | Target daemon | `duthubd` (`ConfigStore`, optimistic `baseRevision`) |
| `.duthub/duts.json` | Target daemon | `duthubd` (`ConfigStore`, optimistic `baseRevision`) |
| `.duthub/agents.json` / `agent-bindings.json` | Target daemon | `duthubd` |
| `.duthub/daemon.json` | Target daemon runtime | `duthubd` (PID, epoch, endpoint, random IPC token) |
| `.duthub/hosts.json` | Client-local | Thin clients (`apps/desktop`, `apps/duthub-tui`) |
| `.duthub/known_hosts` | Client-local | `duthub-remote` TOFU SHA-256 host-key fingerprints |

## Capture Settings (`tools.capture`)

`settings.json` may carry a `tools.capture` section. The keys below are
optional and omitted when unset, so the default file shape is unchanged.

```json
{
  "tools": {
    "capture": {
      "keepWarmOnClose": true,
      "preWarmOnStart": true,
      "idleSecs": 90
    }
  }
}
```

- `keepWarmOnClose` (default `false`): keep the capture device and the 30 fps
  preview sampler alive for `idleSecs` after the desktop closes the monitor
  panel. Reopening within the window reuses the already-locked
  HDMI/DirectShow device (about 0.1–0.2 s to the first frame) instead of
  re-opening it and waiting for the signal to re-lock. When disabled, closing
  the panel stops the capture immediately.
- `preWarmOnStart` (default `false`): open the active DUT's first bound capture
  source when the desktop connects and whenever the active DUT changes. The
  first monitor click then reuses a locked device instead of paying the
  DirectShow open and HDMI re-lock. The capture stays open until the monitor
  takes it over, the DUT or target changes, or the app exits.
- `idleSecs` (default `60`, accepted range `1..=3600`): idle window before a
  kept-warm capture is reclaimed.

While kept warm or pre-warmed the capture keeps the device open (continuous USB
bandwidth and encoding), so leave these flags off where that idle cost matters.
The settings live in the daemon's `settings.json`, so a remote daemon shared by
several desktops pre-warms for every connected client.

## First-Class `DutNode` Aggregation

`DutConfig` preserves 100% backward-compatible camelCase serde fields and adds optional node attachments:

- `serial`: UART port, baud, line ending, scrollback, boot reference.
- `relay`: USB serial / USB board / SNMP PDU channels (`power`, `reset`, `powerKey`, `download`, `descriptions`, `customKeys`). A relay board `driver` must resolve through `RelayDriverKind` (`CH340` today; empty, `ch340`, and the legacy `usb-serial-relay` fallback map to it, unknown ids are rejected).
- `adb`: ADB / HDC device binding.
- `media`: HDMI / camera / custom capture bindings with optional `description`.
- `openocd`: Optional `OpenOcdConfig` (`enabled`, `host`, `tclPort`, `configFiles`, `interface`).
- `hid`: Optional `HidConfig` (`enabled`, `backend`, `devicePath`, `vid`, `pid`).

`duthub_core::node::DutNode` aggregates all resources for one board, computes `NodeCapability` flags, validates cross-DUT resource conflicts (`validate_node_resources`), and compiles named compound recipes (`reboot`, `reboot_into_download`) into ordered atomic `RecipeStep`s (`plan_recipe`).
