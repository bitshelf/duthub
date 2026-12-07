//! Thin GPUI desktop client library for `duthubd`.
//!
//! Strictly `#![forbid(unsafe_code)]`: all OS-specific FFI lives in
//! `duthub-platform`, and all hardware, serial recording, MCP/A2A, and Agent
//! execution live inside the headless `duthubd` daemon.

#![forbid(unsafe_code)]

pub mod alert_text;
pub mod app;
pub mod core_handle;
pub mod i18n;
pub mod remote_ui;
pub mod theme;
pub mod tray;
pub mod workbench;
