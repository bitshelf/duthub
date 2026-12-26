//! Transport-agnostic headless core (`DaemonCore`) for `duthubd`.
//!
//! Owns every hardware, protocol, agent, configuration, alert, and scheduling
//! subsystem with `#![forbid(unsafe_code)]` and zero dependencies on IPC
//! transport, platform FFI, or GPUI.

#![forbid(unsafe_code)]

pub mod a2a_host;
pub mod boot_learning;
pub mod cleanup;
pub mod config;
pub mod core;
pub mod domain_ops;
pub mod hold_lease;
pub mod mcp_host;
pub mod ops;
pub mod probe_host;

pub use config::{ConfigError, ConfigKind, ConfigRevisions, ConfigSnapshot, ConfigStore};
pub use core::{
    BootLearnError, DAEMON_EVENT_CAPACITY, DaemonCore, DaemonError, DaemonEvent, DaemonOptions,
    DaemonStatus, SCHEDULER_INTERVAL, TakeoverDirError, ToolStatusSnapshot, TranscriptEventEntry,
};
pub use domain_ops::{DomainDetail, DomainImageInfo, DomainMcpStatus};
pub use duthub_device::{LineEnding, SerialLogOptions, SessionKind};
pub use duthub_mcp::state::McpState;
pub use duthub_mcp::transport::serve_stdio_on_io as serve_stdio_mcp_on_io;
pub use hold_lease::{HoldError, HoldLeaseManager};
pub use probe_host::ProbeHost;

/// Detect the host's preferred non-loopback LAN IPv4 address for advertising
/// LAN-reachable MCP HTTP endpoints (returns `None` when offline or loopback-only).
#[must_use]
pub fn detect_lan_ipv4() -> Option<std::net::IpAddr> {
    let wildcard = std::net::SocketAddr::from(([0, 0, 0, 0], 1));
    let advertised = duthub_mcp::transport::advertised_endpoint(wildcard).ip();
    (!advertised.is_loopback() && !advertised.is_unspecified()).then_some(advertised)
}
