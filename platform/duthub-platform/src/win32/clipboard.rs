//! Win32 clipboard image writer (`CF_DIB` + registered `"PNG"` format).

use std::sync::OnceLock;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_DIB;
use windows::core::w;

struct ClipboardGuard;

impl ClipboardGuard {
    fn open() -> Result<Self, String> {
        let mut last_err = None;
        for attempt in 0..5 {
            // SAFETY: `OpenClipboard(None)` associates the open clipboard with the current
            // task without binding an HWND; paired with `CloseClipboard` in `Drop`.
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 4 {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        Err(format!(
            "OpenClipboard failed: {}",
            last_err.map_or_else(|| "unknown error".to_owned(), |e| e.to_string())
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: `ClipboardGuard` is only constructed after a successful `OpenClipboard` call,
        // and `Drop` runs exactly once to release the clipboard lock.
        let _ = unsafe { CloseClipboard() };
    }
}

fn png_clipboard_format() -> Option<u32> {
    static PNG_FORMAT: OnceLock<u32> = OnceLock::new();
    let format = *PNG_FORMAT.get_or_init(|| {
        // SAFETY: `w!("PNG")` is a static null-terminated UTF-16 string literal.
        unsafe { RegisterClipboardFormatW(w!("PNG")) }
    });
    (format != 0).then_some(format)
}

fn set_clipboard_bytes(format: u32, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Err("cannot write empty clipboard payload".to_owned());
    }

    // SAFETY: `GlobalAlloc(GMEM_MOVEABLE, data.len())` allocates a movable global memory
    // object of `data.len()` bytes; every error path below frees `hglobal` until
    // `SetClipboardData` succeeds and transfers ownership to the OS.
    let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }
        .map_err(|err| format!("GlobalAlloc failed: {err}"))?;

    // SAFETY: `hglobal` is a freshly allocated valid `HGLOBAL` of `data.len()` bytes.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        // SAFETY: `hglobal` has not been transferred to `SetClipboardData` and must be freed.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err("GlobalLock returned null".to_owned());
    }

    // SAFETY: `ptr` points to a locked writable allocation of at least `data.len()` bytes
    // that does not overlap with `data`.
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast::<u8>(), data.len());
    }

    // Ignore `GlobalUnlock`'s return value: Windows returns FALSE with `NO_ERROR`
    // when the lock count drops to zero, which `windows` maps to `Err`.
    // SAFETY: `hglobal` was locked by the matching `GlobalLock` call above.
    let _ = unsafe { GlobalUnlock(hglobal) };

    // SAFETY: `hglobal` is an unlocked movable `HGLOBAL` owned locally; on success
    // Windows assumes ownership and frees it on the next `EmptyClipboard`.
    if let Err(err) = unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) } {
        // SAFETY: `SetClipboardData` failed, so ownership remained local and we must free it.
        let _ = unsafe { GlobalFree(Some(hglobal)) };
        return Err(format!(
            "SetClipboardData failed for format {format}: {err}"
        ));
    }

    Ok(())
}

pub(crate) fn write_dib_and_png(dib: &[u8], png: Option<&[u8]>) -> Result<(), String> {
    let _guard = ClipboardGuard::open()?;
    // SAFETY: Clipboard is open in this thread via `_guard`; `EmptyClipboard` clears
    // prior entries before writing the new image formats.
    unsafe { EmptyClipboard() }.map_err(|err| format!("EmptyClipboard failed: {err}"))?;

    set_clipboard_bytes(u32::from(CF_DIB.0), dib)?;

    if let Some(png_bytes) = png.filter(|bytes| !bytes.is_empty())
        && let Some(format) = png_clipboard_format()
    {
        set_clipboard_bytes(format, png_bytes)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "writes to the live Windows clipboard"]
    fn write_image_bgra_populates_live_windows_clipboard() {
        let bgra = [
            0x00, 0x00, 0xFF, 0xFF, 0x00, 0xFF, 0x00, 0xFF, //
            0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, //
        ];
        crate::clipboard::write_image_bgra(2, 2, &bgra, None).expect("write image to clipboard");
    }
}
