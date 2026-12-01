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

## Memory Safety & Sandboxing

- All library crates (`crates/*`) and app entrypoints (`apps/*`) compile with `#![forbid(unsafe_code)]`.
- Platform FFI is confined to `platform/duthub-platform/src/win32/` with mandatory `// SAFETY:` invariants and Miri verification on cross-platform modules.
- Hosted Agent sessions execute inside OS-enforced sandboxes provided by `mxc-sdk`, validating policies prior to unit creation.
- MCP HTTP LAN listeners require explicit opt-in and enforce Bearer token authentication + per-DUT lease/grant checks before hardware dispatch.
