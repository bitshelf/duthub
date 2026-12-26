//! Windows-only FFI module — the sole location in the workspace where `unsafe`
//! code is permitted. Every `unsafe` block must carry an adjacent English
//! `// SAFETY:` comment and every `unsafe fn` must document `# Safety`.

pub(crate) mod clipboard;
pub(crate) mod console_probe;
#[cfg(feature = "hid")]
pub(crate) mod hid;
pub(crate) mod job;
pub(crate) mod net;
pub(crate) mod parent;
pub(crate) mod pipe;
pub(crate) mod process;
pub(crate) mod single_instance;
pub(crate) mod tray;
pub(crate) mod window;
