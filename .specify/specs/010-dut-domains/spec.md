# Feature Specification: Hierarchical DUT Domains (`Domain`)

**Feature ID / Directory**: `.specify/specs/010-dut-domains/`

**Status**: Implemented (clean refactor, zero legacy compatibility shims)

**Owning Crates**: `crates/duthub-core` (`domain`, `domain_artifacts`, `agent_access`, `workspace_fs`, `lease`, `agent_config`, `store`), `crates/duthub-mcp` (`server`, `domain_transfer`, `http_transfer`, `transport`, `auth_http`), `crates/duthub-sandbox`, `crates/duthub-agent`, `crates/duthub-proto`, `crates/duthub-headless` (`domain_ops`, `core`, `cleanup`, `mcp_host`), `apps/duthubd`, `apps/desktop`

## Overview & Motivation

`duthub` organizes DUTs into a Linux cgroup-inspired hierarchical tree called **Domains** (`设备域` / `Domain`):

- Built-in immutable **`root`** (`Global Domain (root)` / `全局域 (root)`) encompasses all non-isolated DUTs on the main MCP HTTP port (`http_port`) with credential `cred-domain-root`.
- Built-in immutable sibling **`isolated`** (`Isolated` / `隔离域`, `ISOLATED_DOMAIN_ID = "isolated"`) holds DUTs that must **not** be controllable by `root` or any custom domain MCP token. It is modeled as a top-level sibling of `root` (`parentId: None`, `effectiveActions: []`, no MCP listener/token, no shared images, no domain Agent, not included in `root`'s `effectiveDutIds`, and no inherited images from `root`). A child under `root` would still be reachable by `root`'s global token; sibling isolation guarantees hard exclusion while still permitting that DUT's opt-in single-DUT dedicated endpoint (`EndpointScope::Dut`).
- Operators create nested custom domains (`dom-*`), move DUTs between `root`, `isolated`, and custom domains, reparent custom domains, and cap delegated MCP actions monotonically down the tree.
- Domains unify shared firmware storage, scoped MCP Bearer tokens, and domain-hosted Agents.
- Single-DUT dedicated endpoints (`listener-dut-*` / `cred-dut-*`) remain available alongside domain endpoints via the strongly typed `EndpointScope::{Dut, Domain}` enum.

## Design & Invariants

### 1. Hierarchy Model (`crates/duthub-core/src/domain.rs`)

- Constants: `ROOT_DOMAIN_ID = "root"`, `ISOLATED_DOMAIN_ID = "isolated"`, `DOMAIN_ID_PREFIX = "dom-"`, `MAX_DOMAIN_DEPTH = 16`.
- Persisted on `DutsFile` (with `skip_serializing_if` to preserve lossless v1 fixture roundtrips):
  - `domains: Vec<DutDomain>` (`id`, `name`, `parentId`, `description`, `allowedActions`)
  - `disabledMcpDomains: BTreeSet<String>`
  - `mcpLoopbackOnlyDomains: BTreeSet<String>`
- Persisted on `DutConfig`: `domainId: Option<String>` (`None` or `"root"` means built-in `root`; `"isolated"` means built-in sibling `isolated`).
- Validation (`validate_domains`): unique IDs, case-insensitive unique names (Unicode `.to_lowercase()`), no reserved/empty IDs (`root` and `isolated`), valid parent links (cannot parent under `isolated`), cycle detection, and depth limit `<= 16`.
- Monotonic action delegation:
  - `root` holds `DutAction::ALL_DOMAIN_ACTIONS` (all 10 actions including `probe` and `hid`).
  - `isolated` holds `[]` (`effective_actions` empty); `is_dut_isolated(dut_id)` denies access across `credential_can_access_dut`, `effective_actions_for_dut`, `authorize`, and `authorize_domain`, and excludes it from `ancestors_of_dut`.
  - A child domain's `effective_actions` is the intersection of its parent's `effective_actions` and its own `allowedActions` (when `Some`).
  - Single-DUT dedicated endpoints (`EndpointScope::Dut`) remain capped to `DutAction::DEDICATED_ENDPOINT_ACTIONS` (8 actions, excluding `probe` and `hid`).

### 2. Shared Firmware Image Storage (`crates/duthub-core/src/domain_artifacts.rs`)

- **Flat on-disk layout**: `<workDir>/domains/<domain-name>/image/` stamped with `.duthub-domain-id`. Reparenting a domain never moves multi-GB firmware images.
- Symlinks, junctions, traversal, and non-regular files are rejected via `cap_std::fs::Dir`.
- **Canonical image ID**: `domain:<domainId>/image/<filename>`.
- **Nearest-first resolution** (`resolve_dut_or_inherited_image`):
  1. DUT private `<dut>/image/<filename>`
  2. Legacy bare DUT file `<dut>/<filename>`
  3. Ancestor domains walking upward: direct domain -> parent -> ... -> `root`
  - Explicit `domain:<id>/image/<filename>` fails closed with `DomainUnauthorized` on cross-branch access.
- **Upload / download HTTP routes** (`crates/duthub-mcp/src/domain_transfer.rs`):
  - `PUT /domain/{domainId}/image/{filename}` (optional `?overwrite=true`, `X-Content-SHA256`)
  - `GET /domain/{domainId}/image/{filename}` (Range-capable streaming + `X-Content-SHA256`)
  - `OPTIONS|POST /domain/{domainId}/transfer` and `OPTIONS|HEAD|PATCH|DELETE /domain/{domainId}/transfer/{uploadId}` (tus 1.0.0)
  - Separate `domain_tus_sessions` and `ActiveDomainUploadGuard` namespaces (`domain:` vs `dut:`).
  - Cross-domain write boundary: descendants may read ancestor images; only self or ancestors with `Flash` may upload/mutate a domain's images (parent holding `Flash` may upload even when the child domain caps itself).

### 3. Domain MCP Scoping & Live Topology Updates

- `EndpointScope::{Dut { dut_id }, Domain { domain_id }}` replaces legacy `DutGrant`, `is_generic_credential`, and manual per-DUT checkbox grant matrices.
- Every `duts.json` mutation calls `auth.update_topology(DomainTopology::from_duts(duts))` and `leases.revoke_unauthorized_leases(...)` so reparenting a domain or moving a DUT immediately revokes unauthorized active leases.
- `WorkspaceRootPolicy::{RootDomain, DomainScoped, DutScoped}` filters virtual `/` and `/domains/*` by `.duthub-domain-id`.
- `PLAN_TOOL_NAMES` includes `domain_list` and `domain_files` (16 total Plan-allowed tools).
- `duthub://domain/{domainId}/image/{filename}` exposes shared domain images as MCP resources.

### 4. Domain-Hosted Agents

- Agent sessions, bindings (`AgentBindingsFile`), sandbox cells (`CellSpec::for_domain`), runtime directories (`<workDir>/agent/domain/<hex-key>`), and read-only ephemeral listeners are owned strictly by `domain_id`.
- Daemon events (`DaemonEvent::Agent`, `DaemonEvent::AgentTranscript`), IPC events (`ServerEvent::Agent`, `ServerEvent::AgentTranscript`), `AgentSessionSummaryDto`, and `agent.*` RPCs all use `domainId`.

### 5. IPC RPCs (`crates/duthub-proto`)

- Added 10 RPC methods: `domain.list`, `domain.upsert`, `domain.delete`, `domain.move`, `domain.assign_dut`, `domain.set_mcp`, `domain.images_list`, `domain.image_import`, `domain.image_delete`, `domain.takeover_dir`.
- Removed legacy `mcp.credential_upsert` and `mcp.credential_delete`; `mcp.credential_rotate` rotates `cred-domain-root`, `cred-domain-*`, and `cred-dut-*`.
- `mcp.export_config` and `mcp.export_skill` accept `domainId` (defaulting to `"root"`) or `dutId`.

### 6. Desktop UI (`apps/desktop`)

- New `Settings -> Domains` (`SettingsPage::Domains`) page, also accessible directly from the top of the workspace hamburger menu (`menu-domains`), with hierarchical tree pane (`root`, read-only sibling `isolated`, and custom `dom-*` nodes), basic settings & monotonic action cap matrix, member DUT assignment, shared/inherited images (async import, local-only open folder, delete, copy `curl -fS -T` upload command, dir takeover), domain MCP endpoint controls, and domain-hosted Agent controls.
- `Settings -> MCP` summarizes `Global Domain (root)` and custom domains (excluding `isolated`) with direct jump links to `Domains`.
- Home page adds domain filter pills (including localized `Isolated`), card domain path badges, and `Manage Domains` shortcut.
- Connection Management places **Join Device Domain** (`dut-domain-select`) permanently at the top of the **MCP Service** panel — visible both when the single-DUT dedicated endpoint switch is ON and OFF — with live dynamic domain refresh, inline `+ New` quick-create-and-join (`dut-domain-quick-create`), `Manage` shortcut (`dut-domain-manage`), and an isolation warning when assigned to `isolated`.
- Side-panel Agent drawer adds a domain switcher pill and shows an isolation hint when `isolated` is selected.

## Acceptance Verification

- `cargo test -p duthub-core --lib --test domains --test roundtrip`
- `cargo test -p duthub-sandbox --lib && cargo test -p duthub-agent --lib`
- `cargo test -p duthub-mcp --tests` (including `domain_mcp_e2e`)
- `cargo test -p duthub-proto -p duthub-headless -p duthubd -p duthub-a2a -p duthub-bench`
- `cargo test -p duthub-desktop --lib --test dependency_graph --test architecture_invariants --locked`
