//! PNG signature constant and feature-gated pure-Rust 8-bit RGB PNG encoder & area downscaler.
//!
//! `encode_rgb8_png`, `scaled_dimensions`, and `downscale_rgb8_area` are gated behind the `png`
//! Cargo feature so leaf consumers such as `labctl`, `lab-mcp`, and `lab-guac` do not pull in
//! `png` through `lab-core`.

/// Standard 8-byte PNG file signature.
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Encode 8-bit RGB raster data (`width * height * 3` bytes) into a standard PNG byte vector.
#[cfg(feature = "png")]
pub fn encode_rgb8_png(width: u32, height: u32, rgb: &[u8]) -> crate::LabResult<Vec<u8>> {
    use crate::LabError;

    const MAX_PNG_DIM: u32 = i32::MAX as u32;
    if width == 0 || height == 0 || width > MAX_PNG_DIM || height > MAX_PNG_DIM {
        return Err(LabError::invalid(
            format!("invalid PNG dimensions {width}x{height} (must be 1..={MAX_PNG_DIM})"),
            None,
        ));
    }

    let expected = (width as usize)
        .checked_mul(3)
        .and_then(|r| r.checked_mul(height as usize))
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

    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::NoFilter);
    let mut writer = encoder
        .write_header()
        .map_err(|e| LabError::backend(format!("PNG header encoding failed: {e}"), None))?;
    writer
        .write_image_data(rgb)
        .map_err(|e| LabError::backend(format!("PNG compression failed: {e}"), None))?;
    writer
        .finish()
        .map_err(|e| LabError::backend(format!("PNG finalization failed: {e}"), None))?;
    Ok(out)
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
    use std::io::Cursor;

    use super::*;

    #[test]
    fn encodes_valid_rgb8_png_with_roundtripped_pixels() {
        let pixels: [u8; 12] = [
            0x20, 0x00, 0xff, // (0,0)
            0x0a, 0x80, 0x40, // (1,0)
            0x11, 0x22, 0x33, // (0,1)
            0xfe, 0xdc, 0xba, // (1,1)
        ];
        let encoded = encode_rgb8_png(2, 2, &pixels).unwrap();
        assert!(encoded.starts_with(PNG_MAGIC));
        assert_eq!(crate::mouse::png_dimensions(&encoded), Some((2, 2)));

        let mut reader = png::Decoder::new(Cursor::new(&encoded))
            .read_info()
            .unwrap();
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(&buf[..info.buffer_size()], &pixels);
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
