//! Thin GPUI desktop client library for `duthubd`.
//!
//! Strictly `#![forbid(unsafe_code)]`: all OS-specific FFI lives in
//! `duthub-platform`, and all hardware, serial recording, MCP/A2A, and Agent
//! execution live inside the headless `duthubd` daemon.

#![forbid(unsafe_code)]

pub mod alert_text;
pub mod app;
pub mod capture_ui;
pub mod components;
pub mod core_handle;
pub mod find;
pub mod fonts;
pub mod garble_ui;
pub mod highlight;
pub mod i18n;
pub mod icons;
pub mod inputs;
pub mod licenses;
pub mod monitor_window;
pub mod pages;
pub(crate) mod prewarm;
pub mod remote_ui;
pub mod settings_overlay;
pub mod settings_search;
pub mod side_panel;
pub mod switcher;
pub mod terminal_panel;
pub mod terminal_selection;
pub mod terminal_view;
pub mod theme;
pub mod tray;
pub mod tray_ui;
pub mod workbench;

#[cfg(test)]
mod gpui_tests;
