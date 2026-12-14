//! Headless video capture engine, device parser, demand ledger, and device
//! disconnect watcher for `duthubd`.
//!
//! Zero GPUI dependency and `#![forbid(unsafe_code)]`. Desktop inline video
//! preview (`RenderImage` decoding of the daemon's HTTP MPEG-TS stream) lives
//! in `apps/desktop`.

#![forbid(unsafe_code)]

pub mod backend;
pub mod capture;
pub mod device_watch;
pub mod manager;
pub mod parse;
pub mod preview_sampler;

pub use capture::{Capture, MediaUrls, Source, VideoModes, list_devices, parse_video_modes};
pub use device_watch::{
    DeviceProbe, DeviceWatchEvent, DeviceWatchService, MediaDeviceSnapshot, RealDeviceProbe,
    WatchedMedia, WatchedUsb,
};
pub use manager::{
    MediaManager, MediaOpQueueHandle, MediaStreamStatus, MediaTeardown, parse_source,
    validate_bindings,
};
pub use preview_sampler::{PreviewFrame, PreviewFrameSampler};
