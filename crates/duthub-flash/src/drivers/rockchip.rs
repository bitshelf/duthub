//! Rockchip `upgrade_tool` (`rkdeveloptool`-compatible) flashing driver adapter.
//!
//! All Rockchip-specific CLI flags, `ld` parsing rules, and gadget exclusions
//! are isolated here.

use std::path::Path;
use std::time::Duration;

use duthub_core::model::FlashDriverKind;
use duthub_core::process::ProcessRunner;
use duthub_core::{DeviceError, DeviceResult, ProcessResult};

use crate::driver::{
    FlashDevice, FlashDeviceExclusion, FlashDeviceMode, FlashDriver, FlashDriverSpec,
    FlashListOutcome,
};
use crate::selector::validate_target_id;

const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const FLASH_UPDATE_TIMEOUT: Duration = Duration::from_secs(600);

const EXCLUDED_VID_PIDS: &[&str] = &["2207:5000"];

/// Built-in adapter for Rockchip `upgrade_tool`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RockchipUpgradeToolDriver;

impl FlashDriver for RockchipUpgradeToolDriver {
    fn spec(&self) -> FlashDriverSpec {
        let kind = FlashDriverKind::RockchipUpgradeTool;
        FlashDriverSpec {
            kind,
            soc_vendor: kind.soc_vendor(),
            default_name: kind.default_name(),
            default_executable: kind.default_executable(),
            allowed_image_extensions: kind.allowed_image_extensions(),
            supports_target_select: kind.supports_target_select(),
        }
    }

    fn probe(&self, runner: &dyn ProcessRunner, exe: &Path) -> DeviceResult<ProcessResult> {
        let args = vec!["--help".to_owned()];
        runner.run(exe, &args, PROBE_TIMEOUT)
    }

    fn list_devices(
        &self,
        runner: &dyn ProcessRunner,
        exe: &Path,
    ) -> DeviceResult<FlashListOutcome> {
        let args = vec!["ld".to_owned()];
        let process = runner.run(exe, &args, LIST_TIMEOUT)?;
        let devices = self.parse_devices(&process.stdout, &process.stderr);
        Ok(FlashListOutcome { process, devices })
    }

    fn parse_devices(&self, stdout: &str, stderr: &str) -> Vec<FlashDevice> {
        let mut devices = parse_lines(stdout);
        if devices.is_empty() && !stderr.trim().is_empty() {
            devices = parse_lines(stderr);
        }
        devices
    }

    fn flash_image(
        &self,
        runner: &dyn ProcessRunner,
        exe: &Path,
        verified_image: &Path,
        target_id: Option<&str>,
    ) -> DeviceResult<ProcessResult> {
        let ext = verified_image
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if !ext.as_deref().is_some_and(|e| {
            FlashDriverKind::RockchipUpgradeTool
                .allowed_image_extensions()
                .contains(&e)
        }) {
            return Err(DeviceError::Invalid(
                "firmware image must have .img or .bin extension".into(),
            ));
        }
        if !verified_image.is_file() {
            return Err(DeviceError::NotFound);
        }

        let validated_target = target_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(validate_target_id)
            .transpose()?;

        let image_arg = verified_image.to_string_lossy().into_owned();
        if image_arg.starts_with('-') {
            return Err(DeviceError::Invalid(
                "firmware image path must not start with '-'".into(),
            ));
        }
        let args = match validated_target {
            Some(tid) => vec!["-s".to_owned(), tid, "uf".to_owned(), image_arg],
            None => vec!["uf".to_owned(), image_arg],
        };
        runner.run(exe, &args, FLASH_UPDATE_TIMEOUT)
    }
}

fn normalize_hex_opt(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    (!stripped.is_empty()).then(|| stripped.to_ascii_lowercase())
}

fn extract_kv_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let bytes = line.as_bytes();
    let pat = key.as_bytes();
    let mut start = 0;
    while start + pat.len() <= bytes.len() {
        let found = bytes[start..]
            .windows(pat.len())
            .position(|w| w.eq_ignore_ascii_case(pat))?;
        let idx = start + found;
        let boundary_ok =
            idx == 0 || (!bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_');
        if boundary_ok {
            let rest = &line[idx + pat.len()..];
            let val = rest
                .split(|c: char| c.is_whitespace() || c == ',')
                .next()
                .unwrap_or_default();
            return Some(val);
        }
        start = idx + 1;
    }
    None
}

fn is_rockchip_download_mode(mode_raw: &str) -> bool {
    let lower = mode_raw.trim().to_ascii_lowercase();
    lower == "loader" || lower == "maskrom"
}

fn evaluate_exclusion(
    vid: Option<&str>,
    pid: Option<&str>,
    mode_raw: &str,
    serial_no: Option<&str>,
) -> Option<FlashDeviceExclusion> {
    if let (Some(v), Some(p)) = (vid, pid) {
        let pair = format!("{v}:{p}");
        if EXCLUDED_VID_PIDS.contains(&pair.as_str()) {
            return Some(FlashDeviceExclusion::ExcludedVidPid { vid_pid: pair });
        }
    }
    if mode_raw.trim().eq_ignore_ascii_case("maskrom") && serial_no.is_some() {
        return Some(FlashDeviceExclusion::NonEmptySerial {
            mode: mode_raw.trim().to_owned(),
        });
    }
    None
}

/// Deterministically parse Rockchip `upgrade_tool ld` lines (both full and abbreviated formats)
/// without regex backtracking.
fn parse_lines(text: &str) -> Vec<FlashDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(mode_raw) = extract_kv_field(trimmed, "Mode=") else {
            continue;
        };
        if mode_raw.is_empty() {
            continue;
        }
        let dev_no = extract_kv_field(trimmed, "DevNo=").and_then(|v| v.parse::<u32>().ok());
        let vid = normalize_hex_opt(extract_kv_field(trimmed, "Vid="));
        let pid = normalize_hex_opt(extract_kv_field(trimmed, "Pid="));
        let target_id = extract_kv_field(trimmed, "LocationID=")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let serial_no = extract_kv_field(trimmed, "SerialNo=")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let is_download = is_rockchip_download_mode(mode_raw);
        let mode = if is_download {
            FlashDeviceMode::Download
        } else {
            FlashDeviceMode::Unknown
        };
        let excluded_reason = evaluate_exclusion(
            vid.as_deref(),
            pid.as_deref(),
            mode_raw,
            serial_no.as_deref(),
        );
        let flashable = excluded_reason.is_none() && mode == FlashDeviceMode::Download;
        devices.push(FlashDevice {
            dev_no,
            vid,
            pid,
            target_id,
            mode,
            mode_raw: mode_raw.to_owned(),
            serial_no,
            flashable,
            excluded_reason,
            raw_line: trimmed.to_owned(),
        });
    }
    devices
}
