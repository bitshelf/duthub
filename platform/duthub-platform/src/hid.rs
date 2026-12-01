//! Native OS [`duthub_hid::HidBackend`] implementation.
//!
//! - Windows: delegates enumeration to `crate::win32::hid` and writes reports to
//!   the enumerated Win32 HID device interface path.
//! - Linux: pure safe Rust reading `/sys/class/hidraw/hidraw*/device/uevent` and
//!   writing reports to `/dev/hidraw*`.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;

use duthub_hid::{HidBackend, HidDeviceInfo, HidError};

/// Native OS HID backend for `duthubd`.
#[derive(Debug, Default)]
pub struct NativeHidBackend;

impl NativeHidBackend {
    #[must_use]
    pub fn boxed() -> Arc<dyn HidBackend> {
        Arc::new(Self)
    }
}

impl HidBackend for NativeHidBackend {
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError> {
        #[cfg(windows)]
        {
            crate::win32::hid::enumerate()
        }
        #[cfg(target_os = "linux")]
        {
            enumerate_linux_hidraw()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Err(HidError::Unsupported)
        }
    }

    fn write_report(&self, device_path: &str, report: &[u8]) -> Result<usize, HidError> {
        let mut file = OpenOptions::new()
            .write(true)
            .open(device_path)
            .map_err(|err| map_open_error(device_path, &err))?;
        file.write(report)
            .map_err(|err| HidError::Io(format!("write to HID device '{device_path}': {err}")))
    }
}

fn map_open_error(path: &str, err: &std::io::Error) -> HidError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        HidError::PermissionDenied {
            path: path.to_owned(),
            detail: err.to_string(),
        }
    } else {
        HidError::Io(format!("open HID device '{path}': {err}"))
    }
}

/// Parse one Linux `/sys/class/hidraw/hidrawN/device/uevent` file into [`HidDeviceInfo`].
#[must_use]
pub fn parse_linux_hidraw_uevent(dev_path: &str, uevent: &str) -> Option<HidDeviceInfo> {
    let mut vendor_id = 0u16;
    let mut product_id = 0u16;
    let mut product_name = String::new();
    let mut serial = String::new();
    let mut saw_id = false;
    for line in uevent.lines() {
        if let Some(id_val) = line.strip_prefix("HID_ID=") {
            // Format: BBBB:VVVVVVVV:PPPPPPPP (hex)
            let mut parts = id_val.split(':');
            let _bus = parts.next();
            if let (Some(vid_hex), Some(pid_hex)) = (parts.next(), parts.next())
                && let (Ok(vid), Ok(pid)) = (
                    u32::from_str_radix(vid_hex.trim(), 16),
                    u32::from_str_radix(pid_hex.trim(), 16),
                )
            {
                vendor_id = u16::try_from(vid & 0xffff).unwrap_or(0);
                product_id = u16::try_from(pid & 0xffff).unwrap_or(0);
                saw_id = true;
            }
        } else if let Some(name) = line.strip_prefix("HID_NAME=") {
            name.trim().clone_into(&mut product_name);
        } else if let Some(uniq) = line.strip_prefix("HID_UNIQ=") {
            uniq.trim().clone_into(&mut serial);
        }
    }
    saw_id.then_some(HidDeviceInfo {
        path: dev_path.to_owned(),
        vendor_id,
        product_id,
        serial,
        usage_page: 0,
        usage: 0,
        product_name,
    })
}

#[cfg(target_os = "linux")]
fn enumerate_linux_hidraw() -> Result<Vec<HidDeviceInfo>, HidError> {
    let entries = std::fs::read_dir("/sys/class/hidraw")
        .map_err(|err| HidError::Io(format!("read /sys/class/hidraw: {err}")))?;
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let uevent_path = entry.path().join("device").join("uevent");
        if let Ok(uevent) = std::fs::read_to_string(&uevent_path) {
            let dev_path = format!("/dev/{name_str}");
            if let Some(info) = parse_linux_hidraw_uevent(&dev_path, &uevent) {
                devices.push(info);
            }
        }
    }
    devices.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_hidraw_uevent_pure() {
        let sample = "DRIVER=hid-generic\nHID_ID=0003:00001234:00005678\nHID_NAME=Bench HID Injector\nHID_UNIQ=SN-42\n";
        let info = parse_linux_hidraw_uevent("/dev/hidraw0", sample).expect("valid uevent");
        assert_eq!(info.path, "/dev/hidraw0");
        assert_eq!(info.vendor_id, 0x1234);
        assert_eq!(info.product_id, 0x5678);
        assert_eq!(info.product_name, "Bench HID Injector");
        assert_eq!(info.serial, "SN-42");
    }
}
