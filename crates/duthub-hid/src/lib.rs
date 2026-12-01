//! Headless HID device matching, [`HidBackend`] port, and USB HID report encoders.
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`). Platform backends live in
//! `duthub-platform::hid` (Win32 HID on Windows, `/dev/hidraw*` on Linux) and
//! are injected by `apps/duthubd`.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use duthub_core::model::HidConfig;
use duthub_core::util::lock_unpoisoned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Metadata for one enumerated HID device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: String,
    pub usage_page: u16,
    pub usage: u16,
    pub product_name: String,
}

/// Typed errors returned by HID enumeration and report injection.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HidError {
    #[error("HID injection is not enabled for this DUT")]
    Disabled,
    #[error("no HID device matched the configured binding")]
    DeviceNotFound,
    #[error("permission denied opening HID device '{path}': {detail}")]
    PermissionDenied { path: String, detail: String },
    #[error("HID backend unsupported on this platform")]
    Unsupported,
    #[error("invalid HID report: {0}")]
    InvalidReport(String),
    #[error("HID I/O error: {0}")]
    Io(String),
}

/// High-level HID injection payload accepted by IPC and MCP `hid` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum HidReport {
    /// Type printable ASCII text + Enter/Tab/Backspace via USB Boot Keyboard reports.
    KeyboardText { text: String },
    /// Press and release one key with modifier bitmask (Ctrl/Shift/Alt/GUI).
    KeyPress { modifiers: u8, keycode: u8 },
    /// Relative mouse movement and button bitmask (bit 0 = left, 1 = right, 2 = middle).
    MouseMove { dx: i8, dy: i8, buttons: u8 },
    /// Write a raw HID output report (first byte = report ID, `0` if unnumbered).
    Raw { report_id: u8, data: Vec<u8> },
}

/// Platform HID backend port implemented in `duthub-platform`.
pub trait HidBackend: Send + Sync + std::fmt::Debug {
    /// Enumerate currently attached HID devices visible to this account.
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError>;

    /// Write one raw HID output report to `device_path`.
    fn write_report(&self, device_path: &str, report: &[u8]) -> Result<usize, HidError>;
}

/// Encode a single ASCII character into `(modifier_mask, hid_usage_id)`.
#[must_use]
pub fn ascii_to_hid_key(ch: char) -> Option<(u8, u8)> {
    const SHIFT: u8 = 0x02;
    match ch {
        'a'..='z' => Some((0, (ch as u8 - b'a') + 0x04)),
        'A'..='Z' => Some((SHIFT, (ch as u8 - b'A') + 0x04)),
        '1'..='9' => Some((0, (ch as u8 - b'1') + 0x1e)),
        '0' => Some((0, 0x27)),
        '\n' | '\r' => Some((0, 0x28)),
        '\x1b' => Some((0, 0x29)),
        '\x08' => Some((0, 0x2a)),
        '\t' => Some((0, 0x2b)),
        ' ' => Some((0, 0x2c)),
        '-' => Some((0, 0x2d)),
        '_' => Some((SHIFT, 0x2d)),
        '=' => Some((0, 0x2e)),
        '+' => Some((SHIFT, 0x2e)),
        '/' => Some((0, 0x38)),
        '.' => Some((0, 0x37)),
        ',' => Some((0, 0x36)),
        ':' => Some((SHIFT, 0x33)),
        ';' => Some((0, 0x33)),
        _ => None,
    }
}

/// Maximum characters accepted by a single [`HidReport::KeyboardText`] injection.
pub const MAX_HID_TEXT_CHARS: usize = 4096;

/// Encode `report` into one or more raw HID output report byte packets.
pub fn encode_report_packets(report: &HidReport) -> Result<Vec<Vec<u8>>, HidError> {
    match report {
        HidReport::KeyboardText { text } => {
            if text.chars().count() > MAX_HID_TEXT_CHARS {
                return Err(HidError::InvalidReport(format!(
                    "HID text payload exceeds maximum of {MAX_HID_TEXT_CHARS} characters"
                )));
            }
            let mut packets = Vec::with_capacity(text.len() * 2);
            for ch in text.chars() {
                let (modifier, keycode) = ascii_to_hid_key(ch).ok_or_else(|| {
                    HidError::InvalidReport(format!(
                        "unsupported character '{ch}' for boot keyboard report"
                    ))
                })?;
                // 9-byte boot keyboard report: [report_id=0, modifiers, reserved, key0..key5].
                packets.push(vec![0, modifier, 0, keycode, 0, 0, 0, 0, 0]);
                // Key release packet.
                packets.push(vec![0; 9]);
            }
            Ok(packets)
        }
        HidReport::KeyPress { modifiers, keycode } => Ok(vec![
            vec![0, *modifiers, 0, *keycode, 0, 0, 0, 0, 0],
            vec![0; 9],
        ]),
        HidReport::MouseMove { dx, dy, buttons } => Ok(vec![vec![
            0,
            *buttons,
            dx.cast_unsigned(),
            dy.cast_unsigned(),
            0,
        ]]),
        HidReport::Raw { report_id, data } => {
            if data.is_empty() || data.len() > 1024 {
                return Err(HidError::InvalidReport(
                    "raw HID report payload must be 1..=1024 bytes".into(),
                ));
            }
            let mut pkt = Vec::with_capacity(data.len() + 1);
            pkt.push(*report_id);
            pkt.extend_from_slice(data);
            Ok(vec![pkt])
        }
    }
}

/// Match a saved [`HidConfig`] against enumerated devices.
#[must_use]
pub fn match_device<'a>(
    config: &HidConfig,
    devices: &'a [HidDeviceInfo],
) -> Option<&'a HidDeviceInfo> {
    if !config.enabled {
        return None;
    }
    let serial = config.serial.trim();
    let has_vid_pid = config.vendor_id.is_some() && config.product_id.is_some();
    if !has_vid_pid && serial.is_empty() {
        return None;
    }
    devices.iter().find(|dev| {
        let vid_ok = config.vendor_id.is_none_or(|v| dev.vendor_id == v);
        let pid_ok = config.product_id.is_none_or(|p| dev.product_id == p);
        let serial_ok = serial.is_empty() || dev.serial.eq_ignore_ascii_case(serial);
        let usage_page_ok = config.usage_page.is_none_or(|u| dev.usage_page == u);
        let usage_ok = config.usage.is_none_or(|u| dev.usage == u);
        vid_ok && pid_ok && serial_ok && usage_page_ok && usage_ok
    })
}

/// Headless HID service owned by `DaemonCore`.
#[derive(Debug, Clone)]
pub struct HidService {
    backend: Arc<dyn HidBackend>,
}

impl HidService {
    #[must_use]
    pub fn new(backend: Arc<dyn HidBackend>) -> Self {
        Self { backend }
    }

    /// List all HID devices visible on the daemon host.
    pub fn list_devices(&self) -> Result<Vec<HidDeviceInfo>, HidError> {
        self.backend.enumerate()
    }

    /// Resolve the bound HID device for `config` and write all encoded packets.
    pub fn inject(&self, config: &HidConfig, report: &HidReport) -> Result<usize, HidError> {
        if !config.enabled {
            return Err(HidError::Disabled);
        }
        let devices = self.backend.enumerate()?;
        let device = match_device(config, &devices).ok_or(HidError::DeviceNotFound)?;
        let packets = encode_report_packets(report)?;
        let mut total_bytes = 0usize;
        for pkt in &packets {
            total_bytes += self.backend.write_report(&device.path, pkt)?;
        }
        Ok(total_bytes)
    }
}

/// Recording in-memory [`HidBackend`] for unit and daemon tests.
#[derive(Debug, Default)]
pub struct MockHidBackend {
    devices: Mutex<Vec<HidDeviceInfo>>,
    writes: Mutex<Vec<(String, Vec<u8>)>>,
}

impl MockHidBackend {
    #[must_use]
    pub fn with_devices(devices: Vec<HidDeviceInfo>) -> Self {
        Self {
            devices: Mutex::new(devices),
            writes: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn recorded_writes(&self) -> Vec<(String, Vec<u8>)> {
        lock_unpoisoned(&self.writes).clone()
    }
}

impl HidBackend for MockHidBackend {
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError> {
        Ok(lock_unpoisoned(&self.devices).clone())
    }

    fn write_report(&self, device_path: &str, report: &[u8]) -> Result<usize, HidError> {
        lock_unpoisoned(&self.writes).push((device_path.to_owned(), report.to_vec()));
        Ok(report.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_service_matches_device_and_writes_keyboard_and_mouse_reports() {
        let mock = Arc::new(MockHidBackend::with_devices(vec![HidDeviceInfo {
            path: "/dev/hidraw0".into(),
            vendor_id: 0x1234,
            product_id: 0x5678,
            serial: "HID-01".into(),
            usage_page: 0x01,
            usage: 0x06,
            product_name: "Bench Keyboard".into(),
        }]));
        let svc = HidService::new(mock.clone());
        let cfg = HidConfig {
            enabled: true,
            vendor_id: Some(0x1234),
            product_id: Some(0x5678),
            serial: "HID-01".into(),
            usage_page: Some(0x01),
            usage: Some(0x06),
        };
        let bytes = svc
            .inject(
                &cfg,
                &HidReport::KeyboardText {
                    text: "aA\n".into(),
                },
            )
            .unwrap();
        assert_eq!(bytes, 6 * 9);
        let writes = mock.recorded_writes();
        assert_eq!(writes.len(), 6);
        assert_eq!(writes[0].0, "/dev/hidraw0");
        assert_eq!(writes[0].1[3], 0x04); // 'a'
        assert_eq!(writes[2].1[1], 0x02); // Shift for 'A'
        assert_eq!(writes[4].1[3], 0x28); // Enter

        let mouse_bytes = svc
            .inject(
                &cfg,
                &HidReport::MouseMove {
                    dx: -5,
                    dy: 10,
                    buttons: 1,
                },
            )
            .unwrap();
        assert_eq!(mouse_bytes, 5);
    }
}
