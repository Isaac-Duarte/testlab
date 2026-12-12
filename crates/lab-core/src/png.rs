//! PNG signature constant and feature-gated pure-Rust 8-bit RGB PNG encoder & area downscaler.
//!
//! `encode_rgb8_png`, `scaled_dimensions`, and `downscale_rgb8_area` are gated behind the `png`
//! Cargo feature so leaf crates such as `labctl`, `lab-mcp`, and `lab-guac` do not pull in
//! `flate2` or `crc32fast`.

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

/// Compute aspect-preserving target dimensions capped so `max(dst_w, dst_h) == max_long_edge`.
#[cfg(feature = "png")]
pub fn scaled_dimensions(src_w: u32, src_h: u32, max_long_edge: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || src_w.max(src_h) <= max_long_edge {
        return (src_w, src_h);
    }
    if src_w >= src_h {
        let dst_w = max_long_edge.max(1);
        let dst_h = ((u64::from(src_h) * u64::from(dst_w) + u64::from(src_w) / 2)
            / u64::from(src_w))
        .max(1) as u32;
        (dst_w, dst_h)
    } else {
        let dst_h = max_long_edge.max(1);
        let dst_w = ((u64::from(src_w) * u64::from(dst_h) + u64::from(src_h) / 2)
            / u64::from(src_h))
        .max(1) as u32;
        (dst_w, dst_h)
    }
}

/// Aspect-preserving area-average (box filter) RGB8 downscaler for sharp UI text and edges.
#[cfg(feature = "png")]
pub fn downscale_rgb8_area(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut dst = vec![0u8; dw * dh * 3];

    let scale_x = (sw as f64) / (dw as f64);
    let scale_y = (sh as f64) / (dh as f64);

    for dy in 0..dh {
        let sy0 = (dy as f64) * scale_y;
        let sy1 = ((dy + 1) as f64) * scale_y;
        let iy0 = (sy0.floor() as usize).min(sh - 1);
        let iy1 = (sy1.ceil() as usize).min(sh).max(iy0 + 1);

        for dx in 0..dw {
            let sx0 = (dx as f64) * scale_x;
            let sx1 = ((dx + 1) as f64) * scale_x;
            let ix0 = (sx0.floor() as usize).min(sw - 1);
            let ix1 = (sx1.ceil() as usize).min(sw).max(ix0 + 1);

            let mut acc = [0.0f64; 3];
            let mut weight_sum = 0.0f64;

            for sy in iy0..iy1 {
                let wy = ((sy + 1) as f64).min(sy1) - (sy as f64).max(sy0);
                if wy <= 0.0 {
                    continue;
                }
                let row_base = sy * sw;
                for sx in ix0..ix1 {
                    let wx = ((sx + 1) as f64).min(sx1) - (sx as f64).max(sx0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    let idx = (row_base + sx) * 3;
                    acc[0] += f64::from(src[idx]) * w;
                    acc[1] += f64::from(src[idx + 1]) * w;
                    acc[2] += f64::from(src[idx + 2]) * w;
                    weight_sum += w;
                }
            }

            let out_idx = (dy * dw + dx) * 3;
            if weight_sum > 0.0 {
                for ch in 0..3 {
                    dst[out_idx + ch] = (acc[ch] / weight_sum).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    dst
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

    #[test]
    fn scaled_dimensions_preserves_aspect_ratio_and_handles_edge_cases() {
        // Landscape caps width.
        assert_eq!(scaled_dimensions(1920, 1080, 1280), (1280, 720));
        // Portrait caps height.
        assert_eq!(scaled_dimensions(800, 1600, 400), (200, 400));
        // Smaller than or equal to cap is unchanged.
        assert_eq!(scaled_dimensions(640, 480, 1280), (640, 480));
        assert_eq!(scaled_dimensions(1280, 720, 1280), (1280, 720));
        // Zero dimensions pass through untouched.
        assert_eq!(scaled_dimensions(0, 100, 50), (0, 100));
        assert_eq!(scaled_dimensions(100, 0, 50), (100, 0));
        // Extreme aspect ratios clamp short edge to at least 1.
        assert_eq!(scaled_dimensions(10_000, 1, 100), (100, 1));
        assert_eq!(scaled_dimensions(1, 10_000, 100), (1, 100));
    }

    #[test]
    fn downscale_rgb8_area_averages_2x2_blocks_and_handles_identity_and_zero() {
        // 2x2 -> 1x1 averages all 4 pixels cleanly.
        let src: [u8; 12] = [
            0, 100, 200, // (0, 0)
            100, 100, 200, // (1, 0)
            100, 200, 200, // (0, 1)
            200, 200, 200, // (1, 1)
        ];
        assert_eq!(downscale_rgb8_area(&src, 2, 2, 1, 1), vec![100, 150, 200]);

        // Identity fast-path returns exact copy.
        assert_eq!(downscale_rgb8_area(&src, 2, 2, 2, 2), src.to_vec());

        // Non-integer scale ratio (3x1 -> 2x1) preserves fractional area weighting:
        // dst[0] covers [0.0, 1.5] => 1.0 * px0 + 0.5 * px1
        // dst[1] covers [1.5, 3.0] => 0.5 * px1 + 1.0 * px2
        let strip: [u8; 9] = [0, 0, 0, 120, 60, 180, 240, 120, 0];
        assert_eq!(
            downscale_rgb8_area(&strip, 3, 1, 2, 1),
            vec![40, 20, 60, 200, 100, 60]
        );

        // Zero source or destination dimensions produce an empty buffer.
        assert!(downscale_rgb8_area(&[], 0, 2, 1, 1).is_empty());
        assert!(downscale_rgb8_area(&src, 2, 2, 0, 1).is_empty());
    }
}
