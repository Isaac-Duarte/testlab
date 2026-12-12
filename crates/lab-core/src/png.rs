//! PNG signature constant and feature-gated pure-Rust 8-bit RGB PNG encoder.
//!
//! `encode_rgb8_png` is gated behind the `png` Cargo feature so leaf crates such as `labctl`,
//! `lab-mcp`, and `lab-guac` do not pull in `flate2` or `crc32fast`.

/// Standard 8-byte PNG file signature.
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Encode 8-bit RGB raster data (`width * height * 3` bytes) into a standard PNG byte vector.
#[cfg(feature = "png")]
pub fn encode_rgb8_png(width: u32, height: u32, rgb: &[u8]) -> crate::LabResult<Vec<u8>> {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use crate::LabError;

    const MAX_PNG_DIM: u32 = i32::MAX as u32;
    if width == 0 || height == 0 || width > MAX_PNG_DIM || height > MAX_PNG_DIM {
        return Err(LabError::invalid(
            format!("invalid PNG dimensions {width}x{height} (must be 1..={MAX_PNG_DIM})"),
            None,
        ));
    }

    let row_bytes = (width as usize)
        .checked_mul(3)
        .ok_or_else(|| LabError::backend("PNG row width overflow", None))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| LabError::backend("PNG buffer size overflow", None))?;
    if rgb.len() != expected {
        return Err(LabError::backend(
            format!(
                "RGB buffer length {} does not match {}x{} ({expected} bytes)",
                rgb.len(),
                width,
                height
            ),
            None,
        ));
    }

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth: 8 bits per channel
    ihdr[9] = 2; // color type: Truecolor (RGB)
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive
    ihdr[12] = 0; // interlace: none

    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
    for row in rgb.chunks_exact(row_bytes) {
        zlib.write_all(&[0u8]) // filter type 0 (None)
            .and_then(|()| zlib.write_all(row))
            .map_err(|e| LabError::backend(format!("PNG compression failed: {e}"), None))?;
    }
    let idat = zlib
        .finish()
        .map_err(|e| LabError::backend(format!("PNG compression failed: {e}"), None))?;

    let mut out = Vec::with_capacity(8 + 25 + 12 + idat.len() + 12);
    out.extend_from_slice(PNG_MAGIC);
    write_png_chunk(&mut out, *b"IHDR", &ihdr)?;
    write_png_chunk(&mut out, *b"IDAT", &idat)?;
    write_png_chunk(&mut out, *b"IEND", &[])?;
    Ok(out)
}

#[cfg(feature = "png")]
fn write_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) -> crate::LabResult<()> {
    let len = u32::try_from(data.len())
        .map_err(|_| crate::LabError::invalid("PNG chunk length exceeds 32-bit maximum", None))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
    Ok(())
}

#[cfg(test)]
#[cfg(feature = "png")]
mod tests {
    use std::io::Read as _;

    use flate2::read::ZlibDecoder;

    use super::*;

    fn parse_chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert!(png.starts_with(PNG_MAGIC), "missing PNG signature");
        let mut pos = PNG_MAGIC.len();
        let mut chunks = Vec::new();
        while pos < png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = png[pos + 4..pos + 8].try_into().unwrap();
            let data = png[pos + 8..pos + 8 + len].to_vec();
            let got_crc =
                u32::from_be_bytes(png[pos + 8 + len..pos + 12 + len].try_into().unwrap());
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&kind);
            hasher.update(&data);
            assert_eq!(got_crc, hasher.finalize(), "CRC mismatch for {kind:?}");
            chunks.push((kind, data));
            pos += 12 + len;
        }
        assert_eq!(pos, png.len());
        chunks
    }

    #[test]
    fn encodes_valid_rgb8_png_with_roundtripped_pixels() {
        let pixels: [u8; 12] = [
            0x20, 0x00, 0xff, // (0,0)
            0x0a, 0x80, 0x40, // (1,0)
            0x11, 0x22, 0x33, // (0,1)
            0xfe, 0xdc, 0xba, // (1,1)
        ];
        let png = encode_rgb8_png(2, 2, &pixels).unwrap();
        assert_eq!(crate::mouse::png_dimensions(&png), Some((2, 2)));

        let chunks = parse_chunks(&png);
        assert_eq!(chunks.len(), 3);
        assert_eq!(&chunks[0].0, b"IHDR");
        assert_eq!(&chunks[1].0, b"IDAT");
        assert_eq!(&chunks[2].0, b"IEND");
        assert!(chunks[2].1.is_empty());

        let mut dec = ZlibDecoder::new(chunks[1].1.as_slice());
        let mut scanlines = Vec::new();
        dec.read_to_end(&mut scanlines).unwrap();
        assert_eq!(
            scanlines,
            vec![
                0, 0x20, 0x00, 0xff, 0x0a, 0x80, 0x40, // row 0
                0, 0x11, 0x22, 0x33, 0xfe, 0xdc, 0xba, // row 1
            ]
        );
    }

    #[test]
    fn rejects_mismatched_rgb_buffer_length() {
        assert!(encode_rgb8_png(2, 2, &[0u8; 3]).is_err());
    }

    #[test]
    fn rejects_zero_and_oversized_dimensions() {
        let oversized = (i32::MAX as u32) + 1;
        for (w, h) in [
            (0, 0),
            (0, 4),
            (4, 0),
            (oversized, 1),
            (1, oversized),
            (u32::MAX, 1),
        ] {
            let err = encode_rgb8_png(w, h, &[]).expect_err(&format!("expected error for {w}x{h}"));
            assert_eq!(err.code(), "invalid", "unexpected error for {w}x{h}: {err}");
        }
    }
}
