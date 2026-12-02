//! Thin GPUI desktop client library for `duthubd`.
//!
//! Strictly `#![forbid(unsafe_code)]`: all OS-specific FFI lives in
//! `duthub-platform`, and all hardware, serial recording, MCP/A2A, and Agent
//! execution live inside the headless `duthubd` daemon.

#![forbid(unsafe_code)]

pub mod alert_text;
pub mod app;
pub mod connection_modal;
pub mod core_handle;
pub mod i18n;
pub mod icons;
pub mod remote_ui;
pub mod settings_overlay;
pub mod switcher;
pub mod terminal_view;
pub mod theme;
pub mod tray;
pub mod workbench;
