//! Tool-agnostic flashing execution, device-list parsing, directed set-difference target
//! discovery, and read-only probe allowlisting.
//!
//! All execution uses explicit argv arrays with zero shell interpolation. Device-list parsing
//! and exclusion rules come from each [`FlashToolPreset`]'s [`FlashListParser`].

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use duthub_core::model::{FlashListParser, FlashToolPreset};
use duthub_core::process::{ProcessRunner, RealProcessRunner, resolve_executable};
use duthub_core::{DeviceError, DeviceResult, ProcessResult};
use serde::{Deserialize, Serialize};

const TEST_TIMEOUT: Duration = Duration::from_secs(12);
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const REBOOT_TIMEOUT: Duration = Duration::from_secs(15);
const FLASH_UPDATE_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_LINE_REGEX_LEN: usize = 512;
const REGEX_BACKTRACK_LIMIT: usize = 10_000;
const MAX_TARGET_ID_LEN: usize = 64;

/// Allowed image file extensions for workdir-fenced firmware flashing.
const ALLOWED_IMAGE_EXTENSIONS: [&str; 2] = ["img", "bin"];

/// Allowlist of read-only probe flags (`.specify/specs/004-security-sandbox/spec.md` #4).
pub const SAFE_ARGS: [&str; 6] = ["--help", "-h", "--version", "-V", "-v", "-?"];

/// Normalized mode reported by a flashing tool's device listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashDeviceMode {
    Loader,
    Maskrom,
    Unknown,
}

/// Reason a parsed device row was excluded from flashing candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum FlashDeviceExclusion {
    /// USB `VID:PID` matched the preset's `excludeVidPids` list.
    ExcludedVidPid { vid_pid: String },
    /// `Maskrom` device had a non-empty serial number while `maskromRequiresEmptySerial` was set.
    MaskromNonEmptySerial,
}

/// Structured device row parsed from a flashing tool's `listArgs` output.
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

/// How [`resolve_flash_target`] arrived at its selection decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashSelectionSource {
    ExplicitTarget,
    BaselineDiff,
    LockedTarget,
    SingleCandidate,
    Ambiguous,
    None,
}

/// Outcome of parsing and selecting a flashing target from `listArgs` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashTargetResolution {
    pub devices: Vec<FlashDevice>,
    pub candidates: Vec<FlashDevice>,
    pub added_devices: Vec<FlashDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<FlashDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub in_loader: bool,
    pub in_maskrom: bool,
    pub ambiguous: bool,
    pub selection_source: FlashSelectionSource,
}

#[must_use]
pub fn is_safe_args(args: &[String]) -> bool {
    !args.is_empty() && args.iter().all(|a| SAFE_ARGS.contains(&a.as_str()))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hay = haystack.as_bytes();
    let pat = needle.as_bytes();
    if pat.is_empty() || hay.len() < pat.len() {
        return false;
    }
    hay.windows(pat.len())
        .any(|win| win.eq_ignore_ascii_case(pat))
}

fn normalize_hex_opt(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    (!stripped.is_empty()).then(|| stripped.to_ascii_lowercase())
}

fn normalize_vid_pid(raw: &str) -> Option<String> {
    let (vid, pid) = raw.trim().split_once(':')?;
    let v = normalize_hex_opt(Some(vid))?;
    let p = normalize_hex_opt(Some(pid))?;
    Some(format!("{v}:{p}"))
}

fn classify_mode(mode_raw: &str, parser: &FlashListParser) -> FlashDeviceMode {
    let lower = mode_raw.trim().to_ascii_lowercase();
    let loader_defaults: &[&str] = &["loader"];
    let maskrom_defaults: &[&str] = &["maskrom"];
    let has_custom = !parser.loader_modes.is_empty() || !parser.maskrom_modes.is_empty();

    let is_loader = if has_custom {
        parser
            .loader_modes
            .iter()
            .any(|m| !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(&lower))
    } else {
        loader_defaults.iter().any(|m| *m == lower)
    };
    if is_loader {
        return FlashDeviceMode::Loader;
    }
    let is_maskrom = if has_custom {
        parser
            .maskrom_modes
            .iter()
            .any(|m| !m.trim().is_empty() && m.trim().eq_ignore_ascii_case(&lower))
    } else {
        maskrom_defaults.iter().any(|m| *m == lower)
    };
    if is_maskrom {
        return FlashDeviceMode::Maskrom;
    }
    FlashDeviceMode::Unknown
}

fn evaluate_exclusion(
    vid: Option<&str>,
    pid: Option<&str>,
    mode: FlashDeviceMode,
    serial_no: Option<&str>,
    parser: &FlashListParser,
) -> Option<FlashDeviceExclusion> {
    if let (Some(v), Some(p)) = (vid, pid) {
        let pair = format!("{v}:{p}");
        if parser
            .exclude_vid_pids
            .iter()
            .filter_map(|entry| normalize_vid_pid(entry))
            .any(|excluded| excluded == pair)
        {
            return Some(FlashDeviceExclusion::ExcludedVidPid { vid_pid: pair });
        }
    }
    if mode == FlashDeviceMode::Maskrom
        && parser.maskrom_requires_empty_serial
        && serial_no.is_some()
    {
        return Some(FlashDeviceExclusion::MaskromNonEmptySerial);
    }
    None
}

fn parse_device_lines_with_regex(
    regex: &fancy_regex::Regex,
    text: &str,
    parser: &FlashListParser,
) -> Vec<FlashDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Some(caps)) = regex.captures(trimmed) else {
            continue;
        };
        let dev_no = caps
            .name("dev_no")
            .and_then(|m| m.as_str().trim().parse::<u32>().ok());
        let vid = normalize_hex_opt(caps.name("vid").map(|m| m.as_str()));
        let pid = normalize_hex_opt(caps.name("pid").map(|m| m.as_str()));
        let target_id = caps
            .name("target")
            .or_else(|| caps.name("location_id"))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mode_raw = caps
            .name("mode")
            .map_or_else(String::new, |m| m.as_str().trim().to_owned());
        let serial_no = caps
            .name("serial")
            .or_else(|| caps.name("serial_no"))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mode = classify_mode(&mode_raw, parser);
        let excluded_reason = evaluate_exclusion(
            vid.as_deref(),
            pid.as_deref(),
            mode,
            serial_no.as_deref(),
            parser,
        );
        let flashable = excluded_reason.is_none()
            && matches!(mode, FlashDeviceMode::Loader | FlashDeviceMode::Maskrom);
        devices.push(FlashDevice {
            dev_no,
            vid,
            pid,
            target_id,
            mode,
            mode_raw,
            serial_no,
            flashable,
            excluded_reason,
            raw_line: trimmed.to_owned(),
        });
    }
    devices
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
        let boundary_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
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

fn parse_fallback_minimal_lines(text: &str, parser: &FlashListParser) -> Vec<FlashDevice> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(mode_raw) = extract_kv_field(trimmed, "Mode=") else {
            continue;
        };
        let mode = classify_mode(mode_raw, parser);
        if mode == FlashDeviceMode::Unknown {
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
        let excluded_reason = evaluate_exclusion(
            vid.as_deref(),
            pid.as_deref(),
            mode,
            serial_no.as_deref(),
            parser,
        );
        let flashable = excluded_reason.is_none();
        out.push(FlashDevice {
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
    out
}

fn parse_keyword_fallback(text: &str, parser: &FlashListParser) -> Vec<FlashDevice> {
    let loader_keys: Vec<&str> = if parser.loader_modes.is_empty() {
        vec!["loader"]
    } else {
        parser
            .loader_modes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let maskrom_keys: Vec<&str> = if parser.maskrom_modes.is_empty() {
        vec!["maskrom"]
    } else {
        parser
            .maskrom_modes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let mut devices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_loader = loader_keys.iter().any(|k| contains_ascii_ci(trimmed, k));
        let is_maskrom = maskrom_keys.iter().any(|k| contains_ascii_ci(trimmed, k));
        let (mode, mode_raw) = match (is_loader, is_maskrom) {
            (true, _) => (FlashDeviceMode::Loader, "loader"),
            (false, true) => (FlashDeviceMode::Maskrom, "maskrom"),
            (false, false) => continue,
        };
        devices.push(FlashDevice {
            dev_no: None,
            vid: None,
            pid: None,
            target_id: None,
            mode,
            mode_raw: mode_raw.to_owned(),
            serial_no: None,
            flashable: true,
            excluded_reason: None,
            raw_line: trimmed.to_owned(),
        });
    }
    devices
}

/// Parse connected flashing devices from `stdout` / `stderr` using the preset's [`FlashListParser`].
#[must_use]
pub fn parse_flash_devices(
    parser: &FlashListParser,
    stdout: &str,
    stderr: &str,
) -> Vec<FlashDevice> {
    let pattern = parser.line_regex.trim();
    if !pattern.is_empty() && pattern.len() <= MAX_LINE_REGEX_LEN {
        if let Ok(regex) = fancy_regex::RegexBuilder::new(pattern)
            .backtrack_limit(REGEX_BACKTRACK_LIMIT)
            .build()
        {
            let mut devices = parse_device_lines_with_regex(&regex, stdout, parser);
            if devices.is_empty() && !stderr.trim().is_empty() {
                devices = parse_device_lines_with_regex(&regex, stderr, parser);
            }
            if !devices.is_empty() {
                return devices;
            }
        }
        // Fallback for abbreviated tool/fixture lines such as `DevNo=1\tMode=Loader`.
        let mut minimal = parse_fallback_minimal_lines(stdout, parser);
        if minimal.is_empty() && !stderr.trim().is_empty() {
            minimal = parse_fallback_minimal_lines(stderr, parser);
        }
        return minimal;
    }
    let mut devices = parse_keyword_fallback(stdout, parser);
    if devices.is_empty() && !stderr.trim().is_empty() {
        devices = parse_keyword_fallback(stderr, parser);
    }
    devices
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DeviceIdentity {
    Structured {
        target_id: Option<String>,
        vid: Option<String>,
        pid: Option<String>,
        mode_raw: String,
        serial_no: Option<String>,
    },
    RawLine(String),
}

fn device_identity(dev: &FlashDevice) -> DeviceIdentity {
    if dev.target_id.is_some() || dev.vid.is_some() || dev.pid.is_some() {
        DeviceIdentity::Structured {
            target_id: dev.target_id.as_deref().map(str::to_ascii_lowercase),
            vid: dev.vid.as_deref().map(str::to_ascii_lowercase),
            pid: dev.pid.as_deref().map(str::to_ascii_lowercase),
            mode_raw: dev.mode_raw.to_ascii_lowercase(),
            serial_no: dev.serial_no.clone(),
        }
    } else {
        DeviceIdentity::RawLine(dev.raw_line.clone())
    }
}

/// Directed multiset difference (`current_flashable \ baseline`): returns only flashable devices
/// newly present in `current` that were not already in `baseline`.
///
/// Unlike symmetric XOR (`A ^ B`), disconnecting a bystander device in `A \ B` never appears as
/// a newly entered target, while mode transitions on the same port (e.g. `Loader` -> `Maskrom`)
/// are detected because `mode_raw` is part of the identity tuple.
#[must_use]
pub fn diff_new_flash_devices(
    baseline: &[FlashDevice],
    current: &[FlashDevice],
) -> Vec<FlashDevice> {
    let mut counts: HashMap<DeviceIdentity, usize> = HashMap::new();
    for dev in baseline {
        *counts.entry(device_identity(dev)).or_insert(0) += 1;
    }
    let mut added = Vec::new();
    for dev in current.iter().filter(|d| d.flashable) {
        let key = device_identity(dev);
        if let Some(count) = counts.get_mut(&key)
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        added.push(dev.clone());
    }
    added
}

/// Resolve the unique flashing target from `listArgs` output using explicit override, directed
/// baseline diff, previously locked target ID, or single-candidate selection.
#[must_use]
pub fn resolve_flash_target(
    parser: &FlashListParser,
    stdout: &str,
    stderr: &str,
    baseline: Option<&[FlashDevice]>,
    locked_target_id: Option<&str>,
    explicit_target_id: Option<&str>,
) -> FlashTargetResolution {
    let devices = parse_flash_devices(parser, stdout, stderr);
    let candidates: Vec<FlashDevice> = devices.iter().filter(|d| d.flashable).cloned().collect();
    let added_devices = baseline.map_or_default(|base| diff_new_flash_devices(base, &devices));

    let (selected, ambiguous, selection_source) =
        if let Some(req) = explicit_target_id.map(str::trim).filter(|s| !s.is_empty()) {
            let found = candidates
                .iter()
                .find(|d| {
                    d.target_id
                        .as_deref()
                        .is_some_and(|tid| tid.eq_ignore_ascii_case(req))
                })
                .cloned();
            if let Some(dev) = found {
                (Some(dev), false, FlashSelectionSource::ExplicitTarget)
            } else {
                (None, false, FlashSelectionSource::None)
            }
        } else if baseline.is_some() {
            match added_devices.as_slice() {
                [only] => (
                    Some(only.clone()),
                    false,
                    FlashSelectionSource::BaselineDiff,
                ),
                [_, _, ..] => (None, true, FlashSelectionSource::Ambiguous),
                [] => {
                    let locked_match = locked_target_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .and_then(|loc| {
                            candidates
                                .iter()
                                .find(|d| {
                                    d.target_id
                                        .as_deref()
                                        .is_some_and(|tid| tid.eq_ignore_ascii_case(loc))
                                })
                                .cloned()
                        });
                    if let Some(dev) = locked_match {
                        (Some(dev), false, FlashSelectionSource::LockedTarget)
                    } else {
                        (None, false, FlashSelectionSource::None)
                    }
                }
            }
        } else {
            let locked_match = locked_target_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|loc| {
                    let matches: Vec<&FlashDevice> = candidates
                        .iter()
                        .filter(|d| {
                            d.target_id
                                .as_deref()
                                .is_some_and(|tid| tid.eq_ignore_ascii_case(loc))
                        })
                        .collect();
                    matches.first().filter(|_| matches.len() == 1).copied()
                });
            if let Some(dev) = locked_match {
                (Some(dev.clone()), false, FlashSelectionSource::LockedTarget)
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
            }
        };

    let target_id = selected.as_ref().and_then(|d| d.target_id.clone());
    let in_loader = selected
        .as_ref()
        .is_some_and(|d| d.mode == FlashDeviceMode::Loader);
    let in_maskrom = selected
        .as_ref()
        .is_some_and(|d| d.mode == FlashDeviceMode::Maskrom);

    FlashTargetResolution {
        devices,
        candidates,
        added_devices,
        selected,
        target_id,
        in_loader,
        in_maskrom,
        ambiguous,
        selection_source,
    }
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

/// Expand a preset command template into explicit argv tokens without shell interpolation.
///
/// Supported placeholders:
/// - `{targetArgs}`: expands `target_select_template` inline when `target_id` is present.
/// - `{target}`: replaced with the validated `target_id`.
/// - `{image}`: replaced with `image_path`.
///
/// If `target_id` is present and `target_select_template` is non-empty, and `template` did not
/// explicitly mention `{targetArgs}` or `{target}`, the expanded target-selection tokens are
/// prepended automatically.
pub fn expand_command_args(
    template: &str,
    target_select_template: &str,
    target_id: Option<&str>,
    image_path: Option<&str>,
) -> DeviceResult<Vec<String>> {
    if template.contains(['\r', '\n', '\0']) || target_select_template.contains(['\r', '\n', '\0'])
    {
        return Err(DeviceError::Invalid(
            "flash command template must not contain newlines or NUL bytes".into(),
        ));
    }
    let validated_target = target_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(validate_target_id)
        .transpose()?;

    let target_tokens: Vec<String> = match validated_target.as_deref() {
        Some(tid) if !target_select_template.trim().is_empty() => target_select_template
            .split_whitespace()
            .map(|tok| tok.replace("{target}", tid))
            .collect(),
        _ => Vec::new(),
    };

    let mut used_target_placeholder = false;
    let mut args = Vec::new();
    for tok in template.split_whitespace() {
        if tok == "{targetArgs}" {
            used_target_placeholder = true;
            args.extend(target_tokens.iter().cloned());
            continue;
        }
        let mut expanded = tok.to_owned();
        if expanded.contains("{target}") {
            used_target_placeholder = true;
            let Some(tid) = validated_target.as_deref() else {
                continue;
            };
            expanded = expanded.replace("{target}", tid);
        }
        if expanded.contains("{image}") {
            let Some(img) = image_path else {
                return Err(DeviceError::Invalid(
                    "flash command template requires an image path".into(),
                ));
            };
            expanded = expanded.replace("{image}", img);
        }
        if !expanded.is_empty() {
            args.push(expanded);
        }
    }

    if args.is_empty() {
        return Err(DeviceError::Invalid(
            "flash command template expanded to empty argv".into(),
        ));
    }

    if !used_target_placeholder && !target_tokens.is_empty() {
        let mut combined = target_tokens;
        combined.extend(args);
        return Ok(combined);
    }
    Ok(args)
}

pub struct FlashTester {
    runner: Arc<dyn ProcessRunner>,
}

impl std::fmt::Debug for FlashTester {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlashTester").finish_non_exhaustive()
    }
}

impl FlashTester {
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }

    #[must_use]
    pub fn real() -> Self {
        Self::new(Arc::new(RealProcessRunner))
    }

    /// Empty preset arguments request a version probe. Never launch a tool implicitly without flags.
    pub fn run_preset_test(
        &self,
        executable: &str,
        test_args: &str,
    ) -> DeviceResult<ProcessResult> {
        let args = if test_args.trim().is_empty() {
            vec!["--version".into()]
        } else {
            test_args.split_whitespace().map(str::to_owned).collect()
        };
        self.run_test(executable, &args)
    }

    /// Run a read-only test using allowlisted flags and return the real `ProcessResult` for UI display.
    pub fn run_test(&self, executable_spec: &str, args: &[String]) -> DeviceResult<ProcessResult> {
        if !is_safe_args(args) {
            return Err(DeviceError::Invalid(format!(
                "test arguments must be in {SAFE_ARGS:?}"
            )));
        }
        let exe = resolve_executable(executable_spec)?;
        self.runner.run(&exe, args, TEST_TIMEOUT)
    }

    /// List connected flashing devices using the preset's configured `listArgs`.
    pub fn list_devices_preset(&self, preset: &FlashToolPreset) -> DeviceResult<ProcessResult> {
        if !preset.has_list() {
            return Err(DeviceError::Invalid(format!(
                "flash preset '{}' does not define listArgs",
                preset.name
            )));
        }
        let args = expand_command_args(&preset.list_args, "", None, None)?;
        let exe = resolve_executable(&preset.executable)?;
        self.runner.run(&exe, &args, LIST_TIMEOUT)
    }

    /// Reboot a connected flashing device using the preset's `rebootArgs` and optional target ID.
    pub fn reboot_device_preset(
        &self,
        preset: &FlashToolPreset,
        target_id: Option<&str>,
    ) -> DeviceResult<ProcessResult> {
        if !preset.has_reboot() {
            return Err(DeviceError::Invalid(format!(
                "flash preset '{}' does not define rebootArgs",
                preset.name
            )));
        }
        let args = expand_command_args(
            &preset.reboot_args,
            &preset.target_select_args,
            target_id,
            None,
        )?;
        let exe = resolve_executable(&preset.executable)?;
        self.runner.run(&exe, &args, REBOOT_TIMEOUT)
    }

    /// Flash a pre-verified firmware image located inside a DUT's owned directory using the
    /// preset's `flashArgs` and optional target ID (zero shell interpolation).
    pub fn upgrade_firmware_preset(
        &self,
        preset: &FlashToolPreset,
        verified_image: &Path,
        target_id: Option<&str>,
    ) -> DeviceResult<ProcessResult> {
        if !preset.has_flash() {
            return Err(DeviceError::Invalid(format!(
                "flash preset '{}' does not define flashArgs",
                preset.name
            )));
        }
        let ext = verified_image
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if !ext
            .as_deref()
            .is_some_and(|e| ALLOWED_IMAGE_EXTENSIONS.contains(&e))
        {
            return Err(DeviceError::Invalid(
                "firmware image must have .img or .bin extension".into(),
            ));
        }
        if !verified_image.is_file() {
            return Err(DeviceError::NotFound);
        }
        let image_arg = verified_image.to_string_lossy().into_owned();
        let args = expand_command_args(
            &preset.flash_args,
            &preset.target_select_args,
            target_id,
            Some(&image_arg),
        )?;
        let exe = resolve_executable(&preset.executable)?;
        self.runner.run(&exe, &args, FLASH_UPDATE_TIMEOUT)
    }

    /// List connected Rockusb/MaskROM/Loader devices using the built-in `upgrade_tool` arguments.
    pub fn list_devices(&self, executable_spec: &str) -> DeviceResult<ProcessResult> {
        let mut preset = FlashToolPreset::builtin_upgrade_tool();
        executable_spec.clone_into(&mut preset.executable);
        self.list_devices_preset(&preset)
    }

    /// Reboot a connected Rockusb/Loader device back to normal boot using `upgrade_tool rd`.
    pub fn reboot_device(&self, executable_spec: &str) -> DeviceResult<ProcessResult> {
        let mut preset = FlashToolPreset::builtin_upgrade_tool();
        executable_spec.clone_into(&mut preset.executable);
        self.reboot_device_preset(&preset, None)
    }

    /// Flash a pre-verified firmware image using the built-in `upgrade_tool` arguments.
    pub fn upgrade_firmware(
        &self,
        executable_spec: &str,
        verified_image: &Path,
    ) -> DeviceResult<ProcessResult> {
        let mut preset = FlashToolPreset::builtin_upgrade_tool();
        executable_spec.clone_into(&mut preset.executable);
        self.upgrade_firmware_preset(&preset, verified_image, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
    }

    impl ProcessRunner for MockRunner {
        fn run(
            &self,
            exe: &Path,
            args: &[String],
            _timeout: Duration,
        ) -> DeviceResult<ProcessResult> {
            self.calls
                .lock()
                .unwrap()
                .push((exe.to_string_lossy().to_string(), args.to_vec()));
            Ok(ProcessResult {
                exit_code: Some(0),
                stdout: "upgrade_tool 2.46\n".into(),
                stderr: String::new(),
                elapsed_ms: 30,
            })
        }
    }

    #[test]
    fn whitelist_accepts_only_readonly_flags() {
        let ok: Vec<Vec<String>> = vec![
            vec!["--help".into()],
            vec!["-h".into()],
            vec!["--version".into()],
            vec!["-V".into()],
            vec!["-v".into()],
            vec!["-?".into()],
        ];
        for args in &ok {
            assert!(is_safe_args(args), "{args:?} should be allowed");
        }
        let bad: Vec<Vec<String>> = vec![
            vec![],
            vec!["--list".into()],
            vec!["--help".into(), "RK3576".into()],
            vec!["-w".into(), "image.img".into()],
        ];
        for args in &bad {
            assert!(!is_safe_args(args), "{args:?} must be rejected");
        }
    }

    #[test]
    fn tester_rejects_nonwhitelist_before_spawn() {
        let mock = Arc::new(MockRunner::default());
        let tester = FlashTester::new(mock.clone());
        let err = tester
            .run_test("upgrade_tool", &["--list".to_string()])
            .unwrap_err();
        assert!(matches!(err, DeviceError::Invalid(_)));
        assert!(
            mock.calls.lock().unwrap().is_empty(),
            "rejected arguments must not spawn a process"
        );
    }

    #[test]
    fn tester_runs_whitelisted() {
        let mock = Arc::new(MockRunner::default());
        let tester = FlashTester::new(mock.clone());
        let executable = std::env::current_exe().unwrap();
        let result = tester
            .run_test(executable.to_str().unwrap(), &["--help".to_string()])
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("upgrade_tool"));
        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls[0].1, vec!["--help".to_string()]);
    }

    #[test]
    fn tester_reports_missing_executable() {
        let mock = Arc::new(MockRunner::default());
        let tester = FlashTester::new(mock);
        let err = tester
            .run_test(
                "definitely-not-a-real-flash-tool-xyz",
                &["--help".to_string()],
            )
            .unwrap_err();
        assert!(matches!(err, DeviceError::NotFound));
    }

    #[test]
    fn preset_test_uses_a_readonly_default_and_preserves_configured_flags() {
        let runner = Arc::new(MockRunner::default());
        let tester = FlashTester::new(runner.clone());
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap();

        tester.run_preset_test(exe, "  ").unwrap();
        tester.run_preset_test(exe, "-h").unwrap();
        assert!(tester.run_preset_test(exe, "-h -w image.img").is_err());

        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, ["--version"]);
        assert_eq!(calls[1].1, ["-h"]);
    }

    #[test]
    fn upgrade_tool_parser_excludes_openharmony_gadget_and_selects_bootrom_via_diff() {
        let preset = FlashToolPreset::builtin_upgrade_tool();
        let before_ld = "List of rockusb connected(1)\r\nDevNo=1\tVid=0x2207,Pid=0x5000,LocationID=212\tMode=Maskrom\tSerialNo=ff01ff123456\r\n";
        let after_ld = "List of rockusb connected(2)\r\nDevNo=1\tVid=0x2207,Pid=0x5000,LocationID=212\tMode=Maskrom\tSerialNo=ff01ff123456\r\nDevNo=2\tVid=0x2207,Pid=0x350b,LocationID=3133\tMode=Maskrom\tSerialNo=\r\n";

        // Before entering MaskROM: only OpenHarmony gadget exists -> NOT flashable.
        let pre = resolve_flash_target(&preset.list_parser, before_ld, "", None, None, None);
        assert_eq!(pre.devices.len(), 1);
        assert_eq!(pre.candidates, [] as [FlashDevice; 0]);
        assert!(!pre.in_maskrom);
        assert!(!pre.in_loader);
        assert_eq!(
            pre.devices[0].excluded_reason,
            Some(FlashDeviceExclusion::ExcludedVidPid {
                vid_pid: "2207:5000".into()
            })
        );

        // After entering MaskROM: BootROM device is selected via directed diff (`LocationID=3133`).
        let baseline = parse_flash_devices(&preset.list_parser, before_ld, "");
        let post = resolve_flash_target(
            &preset.list_parser,
            after_ld,
            "",
            Some(&baseline),
            None,
            None,
        );
        assert_eq!(post.devices.len(), 2);
        assert_eq!(post.candidates.len(), 1);
        assert_eq!(post.added_devices.len(), 1);
        assert!(post.in_maskrom);
        assert!(!post.in_loader);
        assert_eq!(post.target_id.as_deref(), Some("3133"));
        assert_eq!(post.selection_source, FlashSelectionSource::BaselineDiff);
    }

    #[test]
    fn maskrom_non_empty_serial_excluded_while_loader_serial_allowed() {
        let preset = FlashToolPreset::builtin_upgrade_tool();
        let ld = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=101\tMode=Maskrom\tSerialNo=gadget99\n\
                  DevNo=2\tVid=0x2207,Pid=0x350e,LocationID=202\tMode=Loader\tSerialNo=abc123\n";
        let res = resolve_flash_target(&preset.list_parser, ld, "", None, None, None);
        assert_eq!(res.devices.len(), 2);
        assert_eq!(
            res.devices[0].excluded_reason,
            Some(FlashDeviceExclusion::MaskromNonEmptySerial)
        );
        assert!(res.devices[1].flashable);
        assert_eq!(res.target_id.as_deref(), Some("202"));
        assert!(res.in_loader);
        assert!(!res.in_maskrom);
    }

    #[test]
    fn directed_diff_ignores_removed_bystander_and_detects_mode_transition() {
        let preset = FlashToolPreset::builtin_upgrade_tool();
        let base_ld = "DevNo=1\tVid=0x2207,Pid=0x350e,LocationID=101\tMode=Loader\tSerialNo=s1\n\
                       DevNo=2\tVid=0x2207,Pid=0x350b,LocationID=202\tMode=Maskrom\tSerialNo=\n";
        // Bystander 101 unplugged; 202 unchanged -> zero newly added devices.
        let removed_ld = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=202\tMode=Maskrom\tSerialNo=\n";
        let baseline = parse_flash_devices(&preset.list_parser, base_ld, "");
        let after_remove = resolve_flash_target(
            &preset.list_parser,
            removed_ld,
            "",
            Some(&baseline),
            None,
            None,
        );
        assert_eq!(after_remove.added_devices, [] as [FlashDevice; 0]);
        assert!(after_remove.selected.is_none());

        // Port 101 transitions from Loader to Maskrom -> detected as newly entered.
        let transitioned_ld = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=101\tMode=Maskrom\tSerialNo=\n\
             DevNo=2\tVid=0x2207,Pid=0x350b,LocationID=202\tMode=Maskrom\tSerialNo=\n";
        let after_trans = resolve_flash_target(
            &preset.list_parser,
            transitioned_ld,
            "",
            Some(&baseline),
            None,
            None,
        );
        assert_eq!(after_trans.added_devices.len(), 1);
        assert_eq!(after_trans.target_id.as_deref(), Some("101"));
        assert!(after_trans.in_maskrom);
    }

    #[test]
    fn custom_non_rockchip_preset_parses_and_expands_target_args() {
        let preset = FlashToolPreset {
            id: "preset-fastboot".into(),
            name: "fastboot".into(),
            executable: "fastboot".into(),
            test_args: "--version".into(),
            list_args: "devices".into(),
            reboot_args: "reboot".into(),
            flash_args: "update {image}".into(),
            target_select_args: "-s {target}".into(),
            list_parser: FlashListParser {
                line_regex: r"^(?P<target>[0-9A-Za-z._:-]+)\s+(?P<mode>fastboot|bootloader)$"
                    .into(),
                loader_modes: vec!["fastboot".into(), "bootloader".into()],
                maskrom_modes: Vec::new(),
                exclude_vid_pids: Vec::new(),
                maskrom_requires_empty_serial: false,
            },
            no_device_markers: vec!["waiting for any device".into()],
        };
        let out = "0123456789ABCDEF\tfastboot\n";
        let res = resolve_flash_target(&preset.list_parser, out, "", None, None, None);
        assert!(res.in_loader);
        assert_eq!(res.target_id.as_deref(), Some("0123456789ABCDEF"));

        let args = expand_command_args(
            &preset.flash_args,
            &preset.target_select_args,
            res.target_id.as_deref(),
            Some("C:\\images\\update.img"),
        )
        .unwrap();
        assert_eq!(
            args,
            vec!["-s", "0123456789ABCDEF", "update", "C:\\images\\update.img"]
        );
    }

    #[test]
    fn preset_runner_passes_dash_s_target_and_rejects_injection() {
        let mock = Arc::new(MockRunner::default());
        let tester = FlashTester::new(mock.clone());
        let mut preset = FlashToolPreset::builtin_upgrade_tool();
        preset.executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let dir = std::env::temp_dir().join(format!("duthub-flash-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("update.img");
        std::fs::write(&img, b"img").unwrap();

        tester
            .upgrade_firmware_preset(&preset, &img, Some("3133"))
            .unwrap();
        tester.reboot_device_preset(&preset, Some("3133")).unwrap();

        let calls = mock.calls.lock().unwrap();
        assert_eq!(
            calls[0].1,
            vec![
                "-s".to_owned(),
                "3133".to_owned(),
                "uf".to_owned(),
                img.to_string_lossy().into_owned()
            ]
        );
        assert_eq!(calls[1].1, vec!["-s", "3133", "rd"]);

        assert!(validate_target_id("-evil").is_err());
        assert!(validate_target_id("3133;reboot").is_err());
        assert!(validate_target_id("../bad").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
