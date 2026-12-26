//! OS platform adapters for `duthub`.
//!
//! This crate is the **only** workspace crate allowed to contain `unsafe` FFI,
//! and all `unsafe` blocks are strictly confined to `win32` on Windows.
//! Non-Windows modules and all exported APIs are safe Rust.

pub mod clipboard;
#[cfg(feature = "hid")]
pub mod hid;
pub mod job;
pub mod net;
pub mod parent_watch;
pub mod pipe;
pub mod process;
pub mod secrets;
pub mod single_instance;
pub mod tray;
pub mod window;

#[cfg(windows)]
mod win32;
