//! Transport-agnostic headless core (`DaemonCore`) for `duthubd`.
//!
//! Owns every hardware, protocol, agent, configuration, alert, and scheduling
//! subsystem with `#![forbid(unsafe_code)]` and zero dependencies on IPC
//! transport, platform FFI, or GPUI.

#![forbid(unsafe_code)]

pub mod a2a_host;
pub mod cleanup;
pub mod config;
pub mod core;
pub mod hold_lease;
pub mod mcp_host;
pub mod probe_host;

pub use config::{ConfigError, ConfigKind, ConfigRevisions, ConfigSnapshot, ConfigStore};
pub use core::{
    DAEMON_EVENT_CAPACITY, DaemonCore, DaemonError, DaemonEvent, DaemonOptions, DaemonStatus,
    SCHEDULER_INTERVAL, TakeoverDirError,
};
pub use hold_lease::{HoldError, HoldLeaseManager};
pub use probe_host::ProbeHost;
