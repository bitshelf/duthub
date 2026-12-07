//! Win32 HID device enumeration (`SetupDi*` + `HidD_GetAttributes`).

use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use duthub_hid::{HidDeviceInfo, HidError};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetProductString,
    HidD_GetSerialNumberString,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::core::HSTRING;

struct OwnedDevInfo(HDEVINFO);

impl Drop for OwnedDevInfo {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid device information set created by `SetupDiGetClassDevsW`.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

pub(crate) fn enumerate() -> Result<Vec<HidDeviceInfo>, HidError> {
    const IFACE_SIZE: u32 = {
        assert!(size_of::<SP_DEVICE_INTERFACE_DATA>() <= u32::MAX as usize);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "size_of::<SP_DEVICE_INTERFACE_DATA>() is statically asserted <= u32::MAX"
        )]
        {
            size_of::<SP_DEVICE_INTERFACE_DATA>() as u32
        }
    };
    const DETAIL_HDR_SIZE: u32 = {
        assert!(size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() <= u32::MAX as usize);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() is statically asserted <= u32::MAX"
        )]
        {
            size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32
        }
    };
    const ATTRS_SIZE: u32 = {
        assert!(size_of::<HIDD_ATTRIBUTES>() <= u32::MAX as usize);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "size_of::<HIDD_ATTRIBUTES>() is statically asserted <= u32::MAX"
        )]
        {
            size_of::<HIDD_ATTRIBUTES>() as u32
        }
    };

    // SAFETY: `HidD_GetHidGuid` returns the static HID device interface class GUID.
    let hid_guid = unsafe { HidD_GetHidGuid() };
    // SAFETY: `hid_guid` is initialized; returned `HDEVINFO` is owned by `OwnedDevInfo`.
    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            Some(&raw const hid_guid),
            None,
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }
    .map_err(|err| HidError::Io(format!("SetupDiGetClassDevsW failed: {err}")))?;
    let dev_info = OwnedDevInfo(dev_info);

    let mut devices = Vec::new();
    let mut index = 0u32;
    loop {
        let mut iface = SP_DEVICE_INTERFACE_DATA {
            cbSize: IFACE_SIZE,
            ..Default::default()
        };
        // SAFETY: `dev_info.0` is live and `iface.cbSize` matches `SP_DEVICE_INTERFACE_DATA`.
        let ok = unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_info.0,
                None,
                &raw const hid_guid,
                index,
                &raw mut iface,
            )
        };
        if ok.is_err() {
            break;
        }
        index = index.saturating_add(1);

        let mut required = 0u32;
        // SAFETY: First call queries required buffer size into `required` (expected to return
        // `ERROR_INSUFFICIENT_BUFFER`).
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info.0,
                &raw const iface,
                None,
                0,
                Some(&raw mut required),
                None,
            )
        };
        if required < DETAIL_HDR_SIZE {
            continue;
        }
        let u32_words = usize::try_from(required)
            .unwrap_or(0)
            .div_ceil(size_of::<u32>());
        let mut storage = vec![0u32; u32_words];
        let Some(detail_ptr) = storage
            .as_mut_ptr()
            .try_cast_aligned::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>()
        else {
            continue;
        };
        // SAFETY: `try_cast_aligned` verified alignment for `SP_DEVICE_INTERFACE_DETAIL_DATA_W`
        // and `storage` has at least `required >= DETAIL_HDR_SIZE` bytes allocated.
        unsafe {
            (*detail_ptr).cbSize = DETAIL_HDR_SIZE;
        }
        // SAFETY: `detail_ptr` points to a writable buffer of size `required` with valid `cbSize`.
        let detail_ok = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_info.0,
                &raw const iface,
                Some(detail_ptr),
                required,
                None,
                None,
            )
        };
        if detail_ok.is_err() {
            continue;
        }
        // SAFETY: `SetupDiGetDeviceInterfaceDetailW` wrote a NUL-terminated UTF-16 path
        // starting at `DevicePath` within the `required`-byte `storage` buffer.
        let path_str = unsafe {
            let start = (&raw const (*detail_ptr).DevicePath).cast::<u16>();
            let max_units = (usize::try_from(required)
                .unwrap_or(0)
                .saturating_sub(size_of::<u32>()))
                / size_of::<u16>();
            let slice = std::slice::from_raw_parts(start, max_units);
            let wide = slice
                .split_once(|&c| c == 0)
                .map_or(slice, |(head, _)| head);
            OsString::from_wide(wide).to_string_lossy().into_owned()
        };
        if path_str.is_empty() {
            continue;
        }

        // Open with zero access rights (`dwDesiredAccess = 0`) strictly to query metadata.
        let wide_path = HSTRING::from(&path_str);
        // SAFETY: `wide_path` is a valid NUL-terminated UTF-16 string; opening with access 0
        // queries metadata without claiming exclusive I/O on system keyboards/mice.
        let raw_handle = unsafe {
            CreateFileW(
                &wide_path,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        };
        let Ok(handle) = raw_handle else {
            continue;
        };
        // SAFETY: `CreateFileW` returned a valid file handle owned here until drop.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        let h = HANDLE(owned.as_raw_handle());

        let mut attrs = HIDD_ATTRIBUTES {
            Size: ATTRS_SIZE,
            ..Default::default()
        };
        // SAFETY: `h` is a live HID handle and `attrs.Size` matches `HIDD_ATTRIBUTES`.
        if unsafe { HidD_GetAttributes(h, &raw mut attrs) } == 0 {
            continue;
        }

        let product_name = read_hid_string(h, HidD_GetProductString);
        let serial = read_hid_string(h, HidD_GetSerialNumberString);

        devices.push(HidDeviceInfo {
            path: path_str,
            vendor_id: attrs.VendorID,
            product_id: attrs.ProductID,
            serial,
            usage_page: 0,
            usage: 0,
            product_name,
        });
    }

    Ok(devices)
}

fn read_hid_string(
    handle: HANDLE,
    query: unsafe fn(HANDLE, *mut core::ffi::c_void, u32) -> u8,
) -> String {
    const BUF_BYTES: u32 = {
        assert!(128 * size_of::<u16>() <= u32::MAX as usize);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "256-byte buffer fits in u32"
        )]
        {
            (128 * size_of::<u16>()) as u32
        }
    };
    let mut buf = [0u16; 128];
    // SAFETY: `handle` is live and `buf` is a writable 256-byte buffer matching `BUF_BYTES`.
    let ok = unsafe {
        query(
            handle,
            buf.as_mut_ptr().cast::<core::ffi::c_void>(),
            BUF_BYTES,
        )
    };
    if ok == 0 {
        return String::new();
    }
    let wide = buf
        .as_slice()
        .split_once(|&c| c == 0)
        .map_or(buf.as_slice(), |(head, _)| head);
    OsString::from_wide(wide).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "invokes Win32 SetupDi/HID FFI")]
    fn enumerate_hid_devices_succeeds_without_panicking() {
        let _devices = enumerate().expect("Win32 HID enumeration must succeed");
    }
}
