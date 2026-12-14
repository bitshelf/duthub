//! OS clipboard image adapter.
//!
//! Builds standard bottom-up 32-bit `CF_DIB` payloads from BGRA pixel buffers in
//! pure safe Rust and delegates native Win32 clipboard writes to [`crate::win32::clipboard`].

/// Build a bottom-up 32-bit `BI_RGB` Device-Independent Bitmap (`CF_DIB`) from
/// top-down `width * height * 4` BGRA pixels, normalizing alpha to `0xFF`.
pub fn build_dib_from_bgra(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
    const HEADER_LEN: usize = 40;
    const BI_RGB: u32 = 0;

    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_owned());
    }
    let bi_width = i32::try_from(width).map_err(|_| "image width exceeds i32::MAX".to_owned())?;
    let bi_height =
        i32::try_from(height).map_err(|_| "image height exceeds i32::MAX".to_owned())?;
    let width_usize =
        usize::try_from(width).map_err(|_| "image width exceeds usize::MAX".to_owned())?;
    let height_usize =
        usize::try_from(height).map_err(|_| "image height exceeds usize::MAX".to_owned())?;
    let row_bytes = width_usize
        .checked_mul(4)
        .ok_or_else(|| "image row size overflows usize".to_owned())?;
    let expected_len = height_usize
        .checked_mul(row_bytes)
        .ok_or_else(|| "image byte size overflows usize".to_owned())?;
    if bgra.len() != expected_len {
        return Err(format!(
            "BGRA buffer length {} does not match {width}x{height} ({expected_len} bytes)",
            bgra.len()
        ));
    }
    let bi_size_image = u32::try_from(bgra.len())
        .map_err(|_| "DIB pixel payload exceeds 4 GiB limit".to_owned())?;
    let total_len = HEADER_LEN
        .checked_add(bgra.len())
        .ok_or_else(|| "DIB total size overflows usize".to_owned())?;

    let mut dib = Vec::with_capacity(total_len);
    // 40-byte BITMAPINFOHEADER in little-endian layout.
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&bi_width.to_le_bytes()); // biWidth
    dib.extend_from_slice(&bi_height.to_le_bytes()); // biHeight (positive => bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&bi_size_image.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for row in bgra.chunks_exact(row_bytes).rev() {
        for px in row.as_chunks::<4>().0 {
            dib.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
        }
    }
    Ok(dib)
}

/// Write a top-down BGRA image (and optional encoded PNG bytes) to the native OS clipboard.
pub fn write_image_bgra(
    width: u32,
    height: u32,
    bgra: &[u8],
    png: Option<&[u8]>,
) -> Result<(), String> {
    let dib = build_dib_from_bgra(width, height, bgra)?;
    #[cfg(windows)]
    {
        crate::win32::clipboard::write_dib_and_png(&dib, png)
    }
    #[cfg(not(windows))]
    {
        let _ = (dib, png);
        Err("native clipboard image write is only implemented on Windows".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_dib_from_bgra_writes_bottom_up_header_and_pixels() {
        // Top row: (B=1, G=2, R=3, A=0), (B=4, G=5, R=6, A=128)
        // Bottom row: (B=7, G=8, R=9, A=1), (B=10, G=11, R=12, A=255)
        let bgra = [
            1, 2, 3, 0, 4, 5, 6, 128, // top row
            7, 8, 9, 1, 10, 11, 12, 255, // bottom row
        ];
        let dib = build_dib_from_bgra(2, 2, &bgra).expect("build DIB");
        assert_eq!(dib.len(), 40 + 16);

        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(dib[20..24].try_into().unwrap()), 16);

        // Bottom-up DIB places original bottom row first, with alpha normalized to 0xFF.
        assert_eq!(
            &dib[40..],
            &[
                7, 8, 9, 0xFF, 10, 11, 12, 0xFF, // bottom row first
                1, 2, 3, 0xFF, 4, 5, 6, 0xFF, // top row second
            ]
        );
    }

    #[test]
    fn build_dib_from_bgra_rejects_invalid_dimensions_and_length() {
        assert!(build_dib_from_bgra(0, 2, &[]).is_err());
        assert!(build_dib_from_bgra(2, 0, &[]).is_err());
        assert!(build_dib_from_bgra(2, 2, &[0; 12]).is_err());
        assert!(build_dib_from_bgra(u32::MAX, 1, &[0; 4]).is_err());
    }
}
