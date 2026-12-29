# Baseline Specification: Data Model & Persistence

**Feature ID / Directory**: `.specify/specs/002-data-model-persistence/`

**Status**: Baseline (source-verified)

**Owning Crates**: `crates/duthub-core` (`model`, `store`, `node`, `agent_config`, `dut_artifacts`, `dut_quota`, `log_archive`)

**Fixtures**: [`docs/examples/settings.json`](../../../docs/examples/settings.json), [`docs/examples/duts.json`](../../../docs/examples/duts.json)

## Overview & Boundaries

- **Responsibilities**: Defines the portable `.duthub/` workspace directory resolution, configuration file ownership and optimistic concurrency (`baseRevision`), atomic persistence, `DutConfig`/`SettingsFile` camelCase schemas, `tools.capture` flags, and first-class `DutNode` resource aggregation and compound recipe planning.
- **Out of Scope**: IPC transport framing (`003-ipc-mcp-contract`) and credential/token enforcement (`004-security-sandbox`).

## Domain Model & Public Contracts

Detailed field tables live in [data-model.md](./data-model.md).

### Workspace & Directory Layout

Verified in `crates/duthub-core/src/store.rs:18-169`:

- **Configuration directory**: `<workdir>/.duthub/` (`CONFIG_DIR = ".duthub"`, line 18).
- **Workspace root priority**: `--workdir` CLI flag > saved `settings.workspaceDir` > executable directory (`resolve_portable_work_dir_in`, line 135).
- **Runtime artifacts & snapshots**: `<workdir>/.duthub/data/` (`DATA_SUBDIR = "data"`, line 20). Legacy `duthub-data/` (`LEGACY_WORK_DIR`, line 22) is read-only discovery for the stdio bridge only.
- **Downloaded tool assets**: `<workdir>/.duthub/tools/` (resolution order: explicit path, downloaded path, `PATH`).
- **Per-Domain Agent directory**: `<work_dir>/agent/domain/<hex-encoded-domain-id>` (`agent_domain_dir`), with UTF-8 hex encoding (`agent_domain_key`) to avoid reserved names and case collisions.
- **Per-Domain shared images**: `<workdir>/domains/<domain-name>/image/` stamped with `.duthub-domain-id` (flat on disk so reparenting never moves multi-GB images).
- **Per-DUT user logs & archives**: `<workdir>/<dut-dir>/` (ownership marked via `.duthub-dut-id`).

### Core Configuration Files

| File | Scope | Owner |
| --- | --- | --- |
| `.duthub/settings.json` | Target daemon | `duthubd` (`ConfigStore`, optimistic `baseRevision`) |
| `.duthub/duts.json` | Target daemon | `duthubd` (`ConfigStore`, optimistic `baseRevision`) |
| `.duthub/agents.json` / `agent-bindings.json` | Target daemon | `duthubd` |
| `.duthub/daemon.json` | Target daemon runtime | `duthubd` (PID, epoch, endpoint, random IPC token) |
| `.duthub/hosts.json` | Client-local | Thin clients (`apps/desktop`, `apps/duthub-tui`) |
| `.duthub/known_hosts` | Client-local | `duthub-remote` TOFU SHA-256 host-key fingerprints |

### First-Class `DutNode` Aggregation

`duthub_core::node::DutNode` `[crates/duthub-core/src/node.rs:1-160]` projects a saved `DutConfig` together with its owning `DutsFile` into unified hardware resources (`NodeResource`), derives `NodeCapability` flags, validates cross-DUT resource conflicts (`validate_node_resources`), and compiles named compound recipes (`NodeRecipe::{Reboot, RebootIntoDownload}`) into ordered atomic `RecipeStep`s (`plan_recipe`) with minimum authorization mapping (`required_actions`).

## User / Caller Scenarios & Testing

### Scenario 1 - Lossless v1 Fixture Roundtrip & Forward Compatibility (Priority: P1)

**Independent Test**: `cargo test -p duthub-core --test roundtrip --test dut_node --test capture_settings_roundtrip --test tools_download_roundtrip --test duts_garbled_roundtrip`

**Acceptance Scenarios**:

1. **Given** `docs/examples/settings.json` and `docs/examples/duts.json`, **When** deserialized into `SettingsFile` / `DutsFile` and re-serialized, **Then** output equals input semantically with default optional sections (`alerts`, `agentAccess`, `serial`, `a2a`, `openocd`, `hid`, `tools.capture`, `tools.download`) omitted `[crates/duthub-core/tests/roundtrip.rs:30-41]`, `[crates/duthub-core/tests/dut_node.rs:45-53]`.
2. **Given** a v1 JSON file containing unknown future keys, **When** deserialized, **Then** unknown keys are tolerated without error `[crates/duthub-core/tests/roundtrip.rs:85-91]`.
3. **Given** `duts.json` saved with an empty `duts` array, **When** persisted and reloaded, **Then** the empty list is preserved as a valid state.

### Scenario 2 - Capture Warm-Keep Configuration (Priority: P2)

**Acceptance Scenarios**:

1. **Given** `tools.capture` omitted in `settings.json`, **When** loaded, **Then** `keepWarmOnClose = false`, `preWarmOnStart = false`, and `idleSecs` defaults to `60` (accepted range `1..=3600`) `[crates/duthub-core/src/model.rs:566-594]`.
2. **Given** `keepWarmOnClose: true` or `preWarmOnStart: true`, **When** persisted, **Then** only non-default keys serialize and remote daemons apply the policy for connected clients.

### Scenario 3 - `DutNode` Aggregation, Recipe Planning & Conflict Detection (Priority: P1)

**Independent Test**: `cargo test -p duthub-core --test dut_node`

**Acceptance Scenarios**:

1. **Given** a `DutConfig` bound to UART, `UsbBoard` relay channels, ADB, HDMI capture, `OpenOCD`, and HID, **When** projected into `DutNode`, **Then** `capabilities()` reports the derived capability flags and `plan_recipe(Reboot)` / `plan_recipe(RebootIntoDownload)` return ordered `RecipeStep`s with `required_actions` `[crates/duthub-core/tests/dut_node.rs:56-161]`.
2. **Given** a bare DUT without relay channels, **When** `plan_recipe(RebootIntoDownload)` runs, **Then** it returns `RecipeError::Unavailable` `[crates/duthub-core/tests/dut_node.rs:164-180]`.
3. **Given** two DUTs sharing the same UART port, relay channel, or `OpenOCD` probe serial, **When** `validate_node_resources` executes, **Then** it reports `DuplicateUart`, `DuplicateRelayChannel`, and `DuplicateOpenOcdProbe` `[crates/duthub-core/tests/dut_node.rs:183-237]`.

## Requirements

- **FR-001**: Missing files inside `.duthub/` MUST be initialized individually with defaults without overwriting existing files `[crates/duthub-core/src/store.rs:70-111]`.
- **FR-002**: Directory creation inside `.duthub/` and agent directories MUST reject symlinks and junctions via `cap_std` (`ensure_plain_child_dir`) `[crates/duthub-core/src/store.rs:177-197]`.
- **FR-003**: Relay board `driver` IDs MUST resolve through `RelayDriverKind::from_id` (`""`, `"ch340"`, `"usb-serial-relay"` -> `Ch340`; unknown IDs rejected) `[crates/duthub-core/src/model.rs:789-822]`.
- **FR-004**: Persisted JSON keys MUST stay `camelCase` with `skip_serializing_if` omitting default optional sections to keep v1 example roundtrips lossless.
- **FR-005**: `FlashToolPreset` stores `{ id, name, driver, executable }`, where `driver` is `FlashDriverKind` (currently `rockchip_upgrade_tool`; future SoC adapters add a variant and driver module under `crates/duthub-flash/src/drivers/`). CLI syntax, device-list parsing, gadget exclusions, image extension validation, and failure classification live inside `FlashDriver` implementations rather than user-facing regex/marker fields. `PromptRule::SUFFIX_PATTERN` uses anchored prompt prefixes (`(?P<highlight>[$#])[ \t]*$`) and `load_settings` migrates legacy `OLD_SUFFIX_PATTERN` in-place.

## Error & Failure Semantics

| Error | Trigger | Recovery |
| --- | --- | --- |
| `DeviceError::Invalid("Duplicate --workdir")` | Multiple `--workdir` flags passed | Pass a single `--workdir` flag |
| `DeviceError::Invalid("Workspace is not writable: ...")` | Target workspace fails writability check | Choose a writable directory or fix permissions |
| `RecipeError::Unavailable` | DUT lacks required hardware bindings for recipe | Configure relay/hardware binding before invoking recipe |
| `RelayDriverKind::from_id` -> `None` | Unknown relay driver string | Use `"CH340"` (or legacy `"usb-serial-relay"` / empty) |

## Non-Functional Constraints

- **Atomicity**: Writes use `NamedTempFile` in the target directory + `sync_all()` + atomic rename/persist (`persist_noclobber` for initial defaults) `[crates/duthub-core/src/store.rs:100-107]`.
- **Purity**: `duthub-core` contains zero async runtime, UI, or FFI dependencies (`#![forbid(unsafe_code)]`).

## Success Criteria

- **SC-001**: All roundtrip and `dut_node` tests in `crates/duthub-core/tests/` pass with zero diffs against `docs/examples/*.json`.

## Known Debt & Deviations

| ID | Severity | Area | Description & Source Ref | Status |
| --- | --- | --- | --- | --- |
| `DATA-DEBT-01` | Low | Chinese error messages in `store.rs` | `crates/duthub-core/src/store.rs:110,196,205,234` emit Chinese `DeviceError::Invalid` strings, conflicting with Constitution §3 (English-only diagnostics). | Open |
| `DATA-DEBT-02` | Low | Legacy doc drift resolved | Prior `docs/DATA_MODEL.md` listed obsolete `OpenOcdConfig` (`host`, `tclPort`, `configFiles`, `interface`) and `HidConfig` (`backend`, `devicePath`, `vid`, `pid`); corrected in `data-model.md` to match `crates/duthub-core/src/model.rs:958-1007`. | Resolved |

## Open Clarifications

- `None`
