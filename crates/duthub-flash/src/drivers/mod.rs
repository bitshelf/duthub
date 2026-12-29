//! Registry of built-in [`FlashDriver`] implementations.

use duthub_core::model::FlashDriverKind;
use duthub_core::{DeviceError, DeviceResult};

use crate::driver::FlashDriver;

pub mod rockchip;

/// Return the static [`FlashDriver`] adapter for the given [`FlashDriverKind`].
///
/// Fails closed for unknown or unimplemented variants so adding a new `SoC`
/// family cannot silently dispatch the wrong flashing utility.
pub fn driver_for(kind: FlashDriverKind) -> DeviceResult<&'static dyn FlashDriver> {
    match kind {
        FlashDriverKind::RockchipUpgradeTool => Ok(&rockchip::RockchipUpgradeToolDriver),
        _ => Err(DeviceError::Invalid(format!(
            "unsupported flash driver: {}",
            kind.id()
        ))),
    }
}
