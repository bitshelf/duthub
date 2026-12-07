# Security Model

## Transport Isolation (Zero Client TCP)

- `duthubd` **never** opens a client control TCP listener.
- Local IPC uses a Windows owner-only DACL Named Pipe (`\\.\pipe\duthubd-<slug>`) or a Linux `0700`-directory Unix domain socket, authenticated via a per-boot random token in `daemon.json` checked with constant-time comparison (`subtle::ConstantTimeEq`).
- Remote access tunnels exclusively over pure-Rust SSH (`russh`) executing `duthubd bridge` on the remote host.

## SSH Authentication & Host-Key Verification

- Supports SSH agent / default keys, explicit key files (with optional passphrase), and password / keyboard-interactive authentication.
- `KnownHostsStore` implements Trust-On-First-Use (TOFU) using SHA-256 public-key fingerprints; any mismatch fails closed (`HostKeyMismatch`) and blocks connection.
- Passwords and passphrases are wrapped in `zeroize::Zeroizing` (`SecretString`), redacted in `Debug` implementations, and never written to `hosts.json`, logs, or command lines. Remembered secrets live exclusively in the client OS keyring (`SecretStore`).
- Background auto-reconnect never opens an interactive password modal and never retries after a host-key mismatch.

## MCP Access & Credentials

- Every MCP listener (the general endpoint and each DUT-dedicated endpoint) requires a Bearer token and re-checks the per-DUT grant and the control lease before any hardware dispatch. The master switch in `Settings → MCP` gates all of them: while it is off, no MCP listener is opened, DUT-dedicated endpoints included.
- LAN exposure is governed by the `agentAccess.lanAccess` master switch (enabled by default). A DUT-dedicated endpoint binds to the LAN only while that switch is on, the DUT's own MCP switch is on, and the DUT is not marked loopback-only.
- There are two kinds of credentials, managed in the same list under `Settings → MCP → Credentials`:
  - **General endpoint credentials** reach every DUT through one port. Their DUT checkboxes are the control scope; a credential with every DUT ticked is an administrator.
  - **DUT-dedicated endpoint credentials** (`cred-dut-*`) are created by duthub when a DUT's MCP switch is turned on. The token holds every action for that one DUT: read, capture, serial write, reset, power, relay, ADB and flash. Turning a DUT's endpoint on hands control of that DUT to whoever holds the exported token; there is no per-action editor for it. duthub aligns an existing `cred-dut-*` credential to this full set whenever it loads the settings.
- **Manual takeover** is the operator's stop button. While it is on, agent leases are revoked and every write path is refused: relay, power, reset, serial input, ADB, flashing and image upload. Reading the console, taking screenshots and recording keep working, because watching the board is not controlling it.
- What an agent types is shown to the operator: each agent write is published as a `[TX]` line in the duthub terminal, the serial stream and the `.log` audit trail. `[TX]` lines are this side's own echo and never satisfy `waitFor` / `expect` patterns.

## Memory Safety & Sandboxing

- All library crates (`crates/*`) and app entrypoints (`apps/*`) compile with `#![forbid(unsafe_code)]`.
- Platform FFI is confined to `platform/duthub-platform/src/win32/` with mandatory `// SAFETY:` invariants and Miri verification on cross-platform modules.
- Hosted Agent sessions execute inside OS-enforced sandboxes provided by `mxc-sdk`, validating policies prior to unit creation.
- MCP HTTP listeners are opt-in (the master switch, plus each DUT's own switch for a DUT-dedicated endpoint) and enforce Bearer token authentication; see [MCP Access & Credentials](#mcp-access--credentials).
