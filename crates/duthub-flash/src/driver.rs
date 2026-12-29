//! Core flashing driver trait and vendor-neutral device types.
//!
//! Each `SoC` family or flashing utility implements [`FlashDriver`] in its own
//! module under `drivers/` so CLI syntax, output parsing, gadget exclusions,
//! and image validation stay isolated from higher layers.

use std::path::Path;

use duthub_core::model::FlashDriverKind;
use duthub_core::process::ProcessRunner;
use duthub_core::{DeviceResult, ProcessResult};
use serde::{Deserialize, Serialize};

/// Static capability descriptor for a built-in [`FlashDriver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashDriverSpec {
    pub kind: FlashDriverKind,
    pub soc_vendor: &'static str,
    pub default_name: &'static str,
    pub default_executable: &'static str,
    pub allowed_image_extensions: &'static [&'static str],
    pub supports_target_select: bool,
}

/// Normalized flashing mode reported by a driver's device listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FlashDeviceMode {
    /// Device is ready for firmware flashing (e.g. Rockchip Loader/MaskROM, Allwinner FEL/FES).
    Download,
    /// Unrecognized or non-flashable device state.
    Unknown,
}

/// Reason a parsed device row was excluded from flashing candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
#[non_exhaustive]
pub enum FlashDeviceExclusion {
    /// USB `VID:PID` matched a driver exclusion rule.
    ExcludedVidPid { vid_pid: String },
    /// Device reported a non-empty serial number for a mode requiring an empty serial.
    NonEmptySerial { mode: String },
    /// Driver-specific exclusion reason.
    DriverRule { reason: String },
}

/// Structured device row parsed by a [`FlashDriver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashDevice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev_no: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<String>,
    /// Tool-native device selector (e.g. Rockchip `LocationID` or `fastboot` serial).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub mode: FlashDeviceMode,
    pub mode_raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_no: Option<String>,
    pub flashable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_reason: Option<FlashDeviceExclusion>,
    pub raw_line: String,
}

/// Combined raw process result and parsed devices from [`FlashDriver::list_devices`].
#[derive(Debug, Clone)]
pub struct FlashListOutcome {
    pub process: ProcessResult,
    pub devices: Vec<FlashDevice>,
}

/// Code-isolated adapter for one `SoC` flashing tool.
pub trait FlashDriver: Send + Sync {
    /// Static metadata describing this driver's capabilities and defaults.
    fn spec(&self) -> FlashDriverSpec;

    /// Run a read-only probe verifying that the tool executable works.
    fn probe(&self, runner: &dyn ProcessRunner, exe: &Path) -> DeviceResult<ProcessResult>;

    /// Enumerate connected flashing devices and return both raw output and parsed rows.
    fn list_devices(
        &self,
        runner: &dyn ProcessRunner,
        exe: &Path,
    ) -> DeviceResult<FlashListOutcome>;

    /// Parse connected devices from captured `stdout` and `stderr`.
    fn parse_devices(&self, stdout: &str, stderr: &str) -> Vec<FlashDevice>;

    /// Flash a pre-verified firmware image onto the board (optionally targeting `target_id`).
    ///
    /// Drivers for multi-step flashing tools (e.g. Allwinner `xfel`, NXP `uuu`) own the full
    /// command sequence internally rather than exposing raw CLI templates.
    fn flash_image(
        &self,
        runner: &dyn ProcessRunner,
        exe: &Path,
        verified_image: &Path,
        target_id: Option<&str>,
    ) -> DeviceResult<ProcessResult>;
}
