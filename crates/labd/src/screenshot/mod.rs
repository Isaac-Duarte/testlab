//! Pure-Rust PNG screenshot decoding, cropping, coordinate-grid overlay, aspect-preserving
//! area-average downscaling, and lossless PNG / WebP (`VP8L`) encoding.
//!
//! Decodes PNG images via the pure-Rust `png` crate, crops to an optional `(x, y, w, h)` region,
//! optionally overlays 50px/100px alignment grid lines with embedded 5x7 bitmap labels showing
//! **original full-screen pixel coordinates** ([`grid`]), optionally downscales to fit within
//! `max_long_edge`, and encodes to lossless PNG ([`lab_core::png::encode_rgb8_png`]) or lossless
//! WebP via `image-webp`.

mod grid;

use std::io::Cursor;

use lab_core::mouse::png_dimensions;
use lab_core::png::{PNG_MAGIC, downscale_rgb8_area, scaled_dimensions};
use lab_core::{
    CropRegion, DisplayGeometry, LabError, LabResult, ScreenshotFormat, ScreenshotMeta,
};

use grid::draw_coordinate_grid;

/// Maximum image dimension accepted when decoding a PNG screenshot or encoding WebP (`VP8L` max).
pub(super) const MAX_DIMENSION: u32 = 16_384;

/// Maximum decompressed scanline payload (64 MiB) to defend against zip-bomb PNGs.
const MAX_INFLATED_BYTES: usize = 64 * 1024 * 1024;

/// Options controlling screenshot cropping, coordinate grid, downscaling, and lossless encoding.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScreenshotOptions {
    pub crop: Option<CropRegion>,
    pub grid: bool,
    pub max_long_edge: Option<u32>,
    pub format: ScreenshotFormat,
    pub geometry: Option<DisplayGeometry>,
}

/// Output of [`process_screenshot_with_options`], carrying the encoded image and coordinate metadata.
#[derive(Debug, Clone)]
pub(crate) struct ProcessedScreenshot {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub full_width: u32,
    pub full_height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub format: ScreenshotFormat,
}

impl ProcessedScreenshot {
    /// Convert into wire-level [`ScreenshotMeta`].
    pub(crate) fn meta(&self) -> ScreenshotMeta {
        ScreenshotMeta {
            width: self.width,
            height: self.height,
            full_width: self.full_width,
            full_height: self.full_height,
            logical_width: self.logical_width,
            logical_height: self.logical_height,
            scale_factor: self.scale_factor,
            crop_x: self.crop_x,
            crop_y: self.crop_y,
            format: self.format,
        }
    }
}

/// Apply optional crop and/or coordinate grid overlay to a raw PNG screenshot.
#[cfg(test)]
pub(crate) fn process_screenshot(
    raw_png: &[u8],
    crop: Option<CropRegion>,
    grid: bool,
) -> LabResult<ProcessedScreenshot> {
    process_screenshot_with_options(
        raw_png,
        ScreenshotOptions {
            crop,
            grid,
            ..ScreenshotOptions::default()
        },
    )
}

/// Apply optional crop, coordinate grid, aspect-preserving downscale, and lossless PNG/WebP
/// encoding to a raw PNG screenshot.
///
/// When `crop` is `None`, `grid` is `false`, `format` is `Png`, and `max_long_edge` does not
/// shrink the image, returns the original PNG bytes untouched with zero decode/re-encode overhead.
pub(crate) fn process_screenshot_with_options(
    raw_png: &[u8],
    opts: ScreenshotOptions,
) -> LabResult<ProcessedScreenshot> {
    if let Some(cap) = opts.max_long_edge
        && (cap == 0 || cap > MAX_DIMENSION)
    {
        return Err(LabError::invalid(
            format!("max_long_edge must be between 1 and {MAX_DIMENSION}"),
            Some("Pass a positive pixel dimension such as 1280 or 1568."),
        )
        .on_field("max_long_edge"));
    }

    let resolve_logical = |full_w: u32, full_h: u32| -> (u32, u32, f32) {
        if let Some(geom) = opts.geometry
            && geom.width == full_w
            && geom.height == full_h
            && geom.logical_width > 0
            && geom.logical_height > 0
            && geom.scale_factor.is_finite()
            && geom.scale_factor > 0.0
        {
            (geom.logical_width, geom.logical_height, geom.scale_factor)
        } else if let Some(geom) = opts.geometry
            && geom.scale_factor.is_finite()
            && geom.scale_factor > 0.0
            && full_w > 0
            && full_h > 0
        {
            let derived =
                DisplayGeometry::from_physical_with_scale(full_w, full_h, geom.scale_factor);
            (
                derived.logical_width,
                derived.logical_height,
                derived.scale_factor,
            )
        } else {
            (full_w, full_h, 1.0)
        }
    };

    if opts.crop.is_none() && !opts.grid && opts.format == ScreenshotFormat::Png {
        let Some((full_w, full_h)) = png_dimensions(raw_png) else {
            return Err(LabError::backend(
                "Screenshot is not a valid PNG image",
                None,
            ));
        };
        if full_w == 0 || full_h == 0 || full_w > MAX_DIMENSION || full_h > MAX_DIMENSION {
            return Err(LabError::backend(
                format!("Unsupported PNG dimensions {full_w}x{full_h}"),
                None,
            ));
        }
        let needs_downscale = opts
            .max_long_edge
            .is_some_and(|cap| full_w.max(full_h) > cap);
        if !needs_downscale {
            let (logical_width, logical_height, scale_factor) = resolve_logical(full_w, full_h);
            return Ok(ProcessedScreenshot {
                bytes: raw_png.to_vec(),
                width: full_w,
                height: full_h,
                full_width: full_w,
                full_height: full_h,
                logical_width,
                logical_height,
                scale_factor,
                crop_x: 0,
                crop_y: 0,
                format: ScreenshotFormat::Png,
            });
        }
    }

    let (full_w, full_h, full_rgb) = decode_png_to_rgb8(raw_png)?;

    let (crop_x, crop_y, mut out_w, mut out_h, mut out_rgb) = if let Some(r) = opts.crop {
        validate_crop(r, full_w, full_h)?;
        let cropped = crop_rgb8(&full_rgb, full_w, r);
        (r.x, r.y, r.w, r.h, cropped)
    } else {
        (0, 0, full_w, full_h, full_rgb)
    };

    if opts.grid {
        draw_coordinate_grid(&mut out_rgb, out_w, out_h, crop_x, crop_y);
    }

    if let Some(cap) = opts.max_long_edge
        && out_w.max(out_h) > cap
    {
        let (dw, dh) = scaled_dimensions(out_w, out_h, cap);
        out_rgb = downscale_rgb8_area(&out_rgb, out_w, out_h, dw, dh);
        out_w = dw;
        out_h = dh;
    }

    let bytes = match opts.format {
        ScreenshotFormat::Png => lab_core::png::encode_rgb8_png(out_w, out_h, &out_rgb)?,
        ScreenshotFormat::Webp => encode_rgb8_webp_lossless(out_w, out_h, &out_rgb)?,
    };

    let (logical_width, logical_height, scale_factor) = resolve_logical(full_w, full_h);
    Ok(ProcessedScreenshot {
        bytes,
        width: out_w,
        height: out_h,
        full_width: full_w,
        full_height: full_h,
        logical_width,
        logical_height,
        scale_factor,
        crop_x,
        crop_y,
        format: opts.format,
    })
}

fn validate_crop(r: CropRegion, full_w: u32, full_h: u32) -> LabResult<()> {
    if r.w == 0 || r.h == 0 {
        return Err(LabError::invalid(
            "Crop width (`w`) and height (`h`) must both be greater than 0",
            Some(&format!(
                "Specify a positive crop inside the {full_w}x{full_h} screenshot."
            )),
        ));
    }
    let Some(end_x) = r.x.checked_add(r.w) else {
        return Err(LabError::invalid("Crop region overflows image width", None));
    };
    let Some(end_y) = r.y.checked_add(r.h) else {
        return Err(LabError::invalid(
            "Crop region overflows image height",
            None,
        ));
    };
    if end_x > full_w || end_y > full_h {
        return Err(LabError::invalid(
            format!(
                "Crop region ({}, {}, {}x{}) exceeds screenshot bounds ({full_w}x{full_h})",
                r.x, r.y, r.w, r.h
            ),
            Some(&format!("Ensure x + w <= {full_w} and y + h <= {full_h}.")),
        ));
    }
    Ok(())
}

fn crop_rgb8(src: &[u8], src_w: u32, r: CropRegion) -> Vec<u8> {
    let dst_row_bytes = (r.w as usize) * 3;
    let src_row_bytes = (src_w as usize) * 3;
    let x_off = (r.x as usize) * 3;
    let mut dst = Vec::with_capacity(dst_row_bytes * (r.h as usize));
    for row in 0..(r.h as usize) {
        let src_start = ((r.y as usize) + row) * src_row_bytes + x_off;
        dst.extend_from_slice(&src[src_start..src_start + dst_row_bytes]);
    }
    dst
}

/// Encode 8-bit RGB raster data (`width * height * 3` bytes) into lossless WebP (`VP8L`).
fn encode_rgb8_webp_lossless(width: u32, height: u32, rgb: &[u8]) -> LabResult<Vec<u8>> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(LabError::invalid(
            format!("Invalid WebP dimensions {width}x{height} (must be 1..={MAX_DIMENSION})"),
            None,
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| LabError::backend("WebP RGB buffer size overflow", None))?;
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
    image_webp::WebPEncoder::new(&mut out)
        .encode(rgb, width, height, image_webp::ColorType::Rgb8)
        .map_err(|e| LabError::backend(format!("WebP encoding failed: {e}"), None))?;
    Ok(out)
}

/// Decode a PNG image into `(width, height, rgb8_bytes)`.
pub(crate) fn decode_png_to_rgb8(png_bytes: &[u8]) -> LabResult<(u32, u32, Vec<u8>)> {
    if !png_bytes.starts_with(PNG_MAGIC) {
        return Err(LabError::backend(
            "Screenshot is not a valid PNG image",
            None,
        ));
    }
    // Check IHDR dimensions and decoded RGB8 memory ceiling before initializing zlib.
    if let Some((w, h)) = png_dimensions(png_bytes) {
        if w == 0 || h == 0 || w > MAX_DIMENSION || h > MAX_DIMENSION {
            return Err(LabError::backend(
                format!("Unsupported PNG dimensions {w}x{h}"),
                None,
            ));
        }
        let rgb_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| LabError::backend("PNG RGB buffer size overflow", None))?;
        if rgb_len > MAX_INFLATED_BYTES {
            return Err(LabError::backend(
                "Screenshot exceeds maximum decoded RGB size (64 MiB)",
                None,
            ));
        }
    }

    let limits = png::Limits {
        bytes: MAX_INFLATED_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(png_bytes), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| LabError::backend(format!("PNG decode failed: {e}"), None))?;
    let (width, height) = (reader.info().width, reader.info().height);
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(LabError::backend(
            format!("Unsupported PNG dimensions {width}x{height}"),
            None,
        ));
    }
    let out_size = reader
        .output_buffer_size()
        .ok_or_else(|| LabError::backend("PNG buffer size overflow", None))?;
    if out_size > MAX_INFLATED_BYTES {
        return Err(LabError::backend(
            "Screenshot exceeds maximum decoded size (64 MiB)",
            None,
        ));
    }
    let mut buf = vec![0u8; out_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| LabError::backend(format!("PNG decompression failed: {e}"), None))?;
    let pixels = &buf[..info.buffer_size()];

    let rgb = match info.color_type {
        png::ColorType::Rgb => pixels.to_vec(),
        png::ColorType::Rgba => pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g]).collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|px| [px[0], px[0], px[0]])
            .collect(),
        other @ png::ColorType::Indexed => {
            return Err(LabError::backend(
                format!("Unsupported decoded PNG color type {other:?}"),
                None,
            ));
        }
    };

    Ok((width, height, rgb))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_gradient_png(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for y in 0..h {
            for x in 0..w {
                rgb.push((x % 251) as u8);
                rgb.push((y % 251) as u8);
                rgb.push(((x + y) % 251) as u8);
            }
        }
        lab_core::png::encode_rgb8_png(w, h, &rgb).unwrap()
    }

    #[test]
    fn passthrough_without_crop_or_grid_returns_identical_bytes() {
        let png = make_gradient_png(64, 48);
        let res = process_screenshot(&png, None, false).unwrap();
        assert_eq!(res.bytes, png);
        assert_eq!((res.width, res.height), (64, 48));
        assert_eq!((res.full_width, res.full_height), (64, 48));
        assert_eq!((res.logical_width, res.logical_height), (64, 48));
        assert!((res.scale_factor - 1.0).abs() < f32::EPSILON);
        assert_eq!((res.crop_x, res.crop_y), (0, 0));
        assert_eq!(res.format, ScreenshotFormat::Png);
    }

    #[test]
    fn downscale_preserves_aspect_ratio_and_reports_full_vs_image_dimensions() {
        let png = make_gradient_png(1920, 1080);
        let geom = DisplayGeometry::from_physical_with_scale(1920, 1080, 2.0);
        let res = process_screenshot_with_options(
            &png,
            ScreenshotOptions {
                max_long_edge: Some(1280),
                format: ScreenshotFormat::Png,
                geometry: Some(geom),
                ..ScreenshotOptions::default()
            },
        )
        .unwrap();
        assert_eq!((res.width, res.height), (1280, 720));
        assert_eq!((res.full_width, res.full_height), (1920, 1080));
        assert_eq!((res.logical_width, res.logical_height), (960, 540));
        assert!((res.scale_factor - 2.0).abs() < f32::EPSILON);
        assert_eq!(png_dimensions(&res.bytes), Some((1280, 720)));

        // Portrait orientation caps height.
        assert_eq!(scaled_dimensions(800, 1600, 400), (200, 400));
        // Smaller than cap is unchanged.
        assert_eq!(scaled_dimensions(640, 480, 1280), (640, 480));
        // Zero max_long_edge is rejected.
        assert!(
            process_screenshot_with_options(
                &png,
                ScreenshotOptions {
                    max_long_edge: Some(0),
                    ..ScreenshotOptions::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn crop_extracts_exact_pixels_and_validates_bounds() {
        let png = make_gradient_png(300, 200);
        let res = process_screenshot(
            &png,
            Some(CropRegion {
                x: 50,
                y: 40,
                w: 120,
                h: 80,
            }),
            false,
        )
        .unwrap();
        assert_eq!((res.width, res.height), (120, 80));
        assert_eq!((res.full_width, res.full_height), (300, 200));
        assert_eq!((res.crop_x, res.crop_y), (50, 40));

        let (dw, dh, rgb) = decode_png_to_rgb8(&res.bytes).unwrap();
        assert_eq!((dw, dh), (120, 80));
        // Local pixel (10, 15) must equal source pixel (60, 55).
        let idx = (15 * 120 + 10) * 3;
        assert_eq!(&rgb[idx..idx + 3], &[60, 55, 115]);

        // Zero width/height and out-of-bounds rejected.
        for bad in [
            CropRegion {
                x: 0,
                y: 0,
                w: 0,
                h: 10,
            },
            CropRegion {
                x: 0,
                y: 0,
                w: 10,
                h: 0,
            },
            CropRegion {
                x: 250,
                y: 0,
                w: 51,
                h: 10,
            },
            CropRegion {
                x: 0,
                y: 150,
                w: 10,
                h: 51,
            },
            CropRegion {
                x: u32::MAX,
                y: 0,
                w: 1,
                h: 1,
            },
        ] {
            assert!(
                process_screenshot(&png, Some(bad), false).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn grid_on_cropped_region_aligns_to_fullscreen_coordinates() {
        // Solid black 400x300 screenshot so any drawn grid pixel is unmistakable.
        let black = vec![0u8; 400 * 300 * 3];
        let png = lab_core::png::encode_rgb8_png(400, 300, &black).unwrap();

        // Crop starting at (150, 50) of size 200x200 -> full-screen 200 & 300 land at local x=50, 150;
        // full-screen 100 & 200 land at local y=50, 150.
        let res = process_screenshot(
            &png,
            Some(CropRegion {
                x: 150,
                y: 50,
                w: 200,
                h: 200,
            }),
            true,
        )
        .unwrap();
        let (dw, dh, rgb) = decode_png_to_rgb8(&res.bytes).unwrap();
        assert_eq!((dw, dh), (200, 200));

        let px = |x: usize, y: usize| -> [u8; 3] {
            let i = (y * 200 + x) * 3;
            [rgb[i], rgb[i + 1], rgb[i + 2]]
        };

        // Untouched interior pixel (local 75, 75 -> full 225, 125) stays pure black.
        assert_eq!(px(75, 75), [0, 0, 0]);
        // Major vertical line at local x=50 (full x=200) has red-orange major tint.
        let major_v = px(50, 125);
        assert!(major_v[0] > 100 && major_v[0] > major_v[2], "{major_v:?}");
        // Major horizontal line at local y=50 (full y=100) has red-orange major tint.
        let major_h = px(125, 50);
        assert!(major_h[0] > 100 && major_h[0] > major_h[2], "{major_h:?}");
        // Minor line at local x=100 (full x=250) has subtle cyan minor tint.
        let minor_v = px(100, 125);
        assert!(minor_v[2] > 20 && minor_v[0] == 0, "{minor_v:?}");
    }

    #[test]
    fn webp_lossless_encoding_roundtrips_and_validates_inputs() {
        let png = make_gradient_png(96, 64);
        let (_, _, expected_rgb) = decode_png_to_rgb8(&png).unwrap();
        let res = process_screenshot_with_options(
            &png,
            ScreenshotOptions {
                format: ScreenshotFormat::Webp,
                ..ScreenshotOptions::default()
            },
        )
        .unwrap();
        assert_eq!(res.format, ScreenshotFormat::Webp);
        assert!(res.bytes.starts_with(b"RIFF") && &res.bytes[8..12] == b"WEBP");

        let mut dec = image_webp::WebPDecoder::new(Cursor::new(&res.bytes)).unwrap();
        assert_eq!(dec.dimensions(), (96, 64));
        let mut decoded = vec![0u8; dec.output_buffer_size().unwrap()];
        dec.read_image(&mut decoded).unwrap();
        assert_eq!(decoded, expected_rgb);

        assert!(encode_rgb8_webp_lossless(0, 1, &[]).is_err());
        assert!(encode_rgb8_webp_lossless(MAX_DIMENSION + 1, 1, &[]).is_err());
        assert!(encode_rgb8_webp_lossless(2, 2, &[0u8; 3]).is_err());
    }

    #[test]
    fn invalid_png_passthrough_and_rgb_amplification_cap_return_err() {
        // Corrupt non-PNG bytes must return Err even in fast PNG passthrough mode.
        assert!(process_screenshot(b"not a png at all", None, false).is_err());

        // Craft a minimal valid-header grayscale 6000x6000 PNG: 1 bpp -> 36 MB raw (< 64 MiB),
        // but 6000 * 6000 * 3 = 108 MB RGB (> MAX_INFLATED_BYTES = 64 MiB) -> must reject!
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(PNG_MAGIC);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&6000u32.to_be_bytes());
        ihdr.extend_from_slice(&6000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale
        fake_png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&ihdr);
        fake_png.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC (ignored by decoder)
        let err = decode_png_to_rgb8(&fake_png).unwrap_err();
        assert!(
            err.to_string().contains("64 MiB"),
            "expected 64 MiB RGB cap error, got: {err}"
        );
    }

    #[test]
    fn cropped_100_100_grid_does_not_overlap_top_left_labels() {
        let black = vec![0u8; 400 * 400 * 3];
        let png = lab_core::png::encode_rgb8_png(400, 400, &black).unwrap();
        // Crop at (100, 100) vs (100, 0): both have X=100 at local (2, 2); the Y=100 label at
        // local y=0 must be suppressed so it never overwrites the X=100 label pill.
        let crop_100_100 = process_screenshot(
            &png,
            Some(CropRegion {
                x: 100,
                y: 100,
                w: 200,
                h: 200,
            }),
            true,
        )
        .unwrap();
        let crop_100_0 = process_screenshot(
            &png,
            Some(CropRegion {
                x: 100,
                y: 0,
                w: 200,
                h: 200,
            }),
            true,
        )
        .unwrap();
        let (_, _, rgb_a) = decode_png_to_rgb8(&crop_100_100.bytes).unwrap();
        let (_, _, rgb_b) = decode_png_to_rgb8(&crop_100_0.bytes).unwrap();
        // Top-left label box (x in 2..24, y in 2..13) must be identical (only X="100", no double-blend).
        for y in 2..13usize {
            for x in 2..24usize {
                let i = (y * 200 + x) * 3;
                assert_eq!(
                    &rgb_a[i..i + 3],
                    &rgb_b[i..i + 3],
                    "top-left pill mismatch at ({x}, {y}) — Y=100 overlapped X=100"
                );
            }
        }
    }
}
