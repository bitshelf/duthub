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

## First-Class `DutNode` Aggregation

`DutConfig` preserves 100% backward-compatible camelCase serde fields and adds optional node attachments:

- `serial`: UART port, baud, line ending, scrollback, boot reference.
- `relay`: USB serial / USB board / SNMP PDU channels (`power`, `reset`, `recovery`, `maskrom`, `powerKey`).
- `adb`: ADB / HDC device binding.
- `media`: HDMI / camera capture bindings.
- `openocd`: Optional `OpenOcdConfig` (`enabled`, `host`, `tclPort`, `configFiles`, `interface`).
- `hid`: Optional `HidConfig` (`enabled`, `backend`, `devicePath`, `vid`, `pid`).

`duthub_core::node::DutNode` aggregates all resources for one board, computes `NodeCapability` flags, validates cross-DUT resource conflicts (`validate_node_resources`), and compiles named compound recipes (`reboot`, `reboot_into_loader`, `reboot_into_maskrom`) into ordered atomic `RecipeStep`s (`plan_recipe`).
