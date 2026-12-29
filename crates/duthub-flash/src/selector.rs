//! Stateless flashing target selection and strict target-identifier validation.

use duthub_core::{DeviceError, DeviceResult};
use serde::{Deserialize, Serialize};

use crate::driver::{FlashDevice, FlashDeviceMode};

const MAX_TARGET_ID_LEN: usize = 64;

/// How [`select_flash_target`] arrived at its selection decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FlashSelectionSource {
    ExplicitTarget,
    SingleCandidate,
    Ambiguous,
    None,
}

/// Outcome of stateless target selection from a parsed device list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashTargetResolution {
    pub devices: Vec<FlashDevice>,
    pub candidates: Vec<FlashDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<FlashDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub in_download: bool,
    pub ambiguous: bool,
    pub selection_source: FlashSelectionSource,
}

/// Validate a tool-native target identifier (e.g. `LocationID` or device serial) strictly to
/// prevent CLI option injection or shell metacharacters.
pub fn validate_target_id(raw: &str) -> DeviceResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TARGET_ID_LEN {
        return Err(DeviceError::Invalid(
            "target device ID must be 1..=64 characters".into(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(DeviceError::Invalid(
            "target device ID must not start with '-'".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(DeviceError::Invalid(
            "target device ID contains disallowed characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Select the unique flashing target from `devices` without retaining hidden server state.
///
/// - When `explicit_target_id` is provided, it must match a flashable candidate's `target_id`
///   case-insensitively.
/// - Otherwise, exactly one flashable candidate is selected automatically; zero returns `None`
///   and two or more return `Ambiguous` (never defaulting to the first device).
#[must_use]
pub fn select_flash_target(
    devices: Vec<FlashDevice>,
    explicit_target_id: Option<&str>,
) -> FlashTargetResolution {
    let candidates: Vec<FlashDevice> = devices.iter().filter(|d| d.flashable).cloned().collect();

    let (selected, ambiguous, selection_source) =
        if let Some(req) = explicit_target_id.map(str::trim).filter(|s| !s.is_empty()) {
            let matches: Vec<&FlashDevice> = candidates
                .iter()
                .filter(|d| {
                    d.target_id
                        .as_deref()
                        .is_some_and(|tid| tid.eq_ignore_ascii_case(req))
                })
                .collect();
            match matches.as_slice() {
                [only] => (
                    Some((*only).clone()),
                    false,
                    FlashSelectionSource::ExplicitTarget,
                ),
                [_, _, ..] => (None, true, FlashSelectionSource::Ambiguous),
                [] => (None, false, FlashSelectionSource::None),
            }
        } else {
            match candidates.as_slice() {
                [only] => (
                    Some(only.clone()),
                    false,
                    FlashSelectionSource::SingleCandidate,
                ),
                [_, _, ..] => (None, true, FlashSelectionSource::Ambiguous),
                [] => (None, false, FlashSelectionSource::None),
            }
        };

    let target_id = selected.as_ref().and_then(|d| d.target_id.clone());
    let in_download = selected
        .as_ref()
        .is_some_and(|d| d.mode == FlashDeviceMode::Download);

    FlashTargetResolution {
        devices,
        candidates,
        selected,
        target_id,
        in_download,
        ambiguous,
        selection_source,
    }
}
