//! `duthub_daemon` library: IPC server dispatcher, CLI runner, and SSH `bridge` runtime.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod cli;
pub mod mcp_stdio;
pub mod server;

pub use server::{ServerContext, serve_connection};
