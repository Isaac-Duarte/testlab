//! Pure-Rust PNG screenshot decoding, cropping, coordinate-grid overlay, aspect-preserving
//! area-average downscaling, and lossless WebP (`VP8L`) encoding.
//!
//! Decodes standard 8-bit non-interlaced PNG images (RGB, RGBA, Grayscale, Grayscale+Alpha,
//! Indexed/PLTE) using `flate2`, crops to an optional `(x, y, w, h)` region, optionally overlays
//! 50px/100px alignment grid lines with embedded 5x7 bitmap labels showing **original full-screen
//! pixel coordinates** ([`grid`]), optionally downscales to fit within `max_long_edge`, and encodes
//! to lossless PNG ([`lab_core::png::encode_rgb8_png`]) or lossless WebP ([`webp`], RFC 9649).

mod grid;
mod webp;

use std::io::Read as _;

use flate2::read::ZlibDecoder;
use lab_core::mouse::png_dimensions;
use lab_core::png::PNG_MAGIC;
use lab_core::{
    CropRegion, DisplayGeometry, LabError, LabResult, ScreenshotFormat, ScreenshotMeta,
};

use grid::draw_coordinate_grid;
use webp::encode_rgb8_webp_lossless;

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

/// Compute aspect-preserving target dimensions capped so `max(dst_w, dst_h) == max_long_edge`.
pub(crate) fn scaled_dimensions(src_w: u32, src_h: u32, max_long_edge: u32) -> (u32, u32) {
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
fn downscale_rgb8_area(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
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

/// Decode a standard 8-bit non-interlaced PNG into `(width, height, rgb8_bytes)`.
pub(crate) fn decode_png_to_rgb8(png: &[u8]) -> LabResult<(u32, u32, Vec<u8>)> {
    #[derive(Clone, Copy)]
    enum PngColor {
        Grayscale,
        Rgb,
        Indexed,
        GrayscaleAlpha,
        Rgba,
    }

    if !png.starts_with(PNG_MAGIC) {
        return Err(LabError::backend(
            "Screenshot is not a valid PNG image",
            None,
        ));
    }

    let mut pos = PNG_MAGIC.len();
    let mut ihdr: Option<(u32, u32, u8, u8)> = None;
    let mut palette: Option<Vec<[u8; 3]>> = None;
    let mut idat = Vec::new();

    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let kind = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return Err(LabError::backend("Corrupt PNG chunk length", None));
        };
        let Some(next_pos) = data_end.checked_add(4) else {
            return Err(LabError::backend("Corrupt PNG chunk bounds", None));
        };
        if next_pos > png.len() {
            return Err(LabError::backend("Truncated PNG chunk", None));
        }
        let data = &png[data_start..data_end];
        pos = next_pos;

        match kind {
            b"IHDR" => {
                if data.len() != 13 {
                    return Err(LabError::backend("Malformed PNG IHDR chunk", None));
                }
                let w = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let h = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                let bit_depth = data[8];
                let color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if w == 0 || h == 0 || w > MAX_DIMENSION || h > MAX_DIMENSION {
                    return Err(LabError::backend(
                        format!("Unsupported PNG dimensions {w}x{h}"),
                        None,
                    ));
                }
                if bit_depth != 8 || compression != 0 || filter != 0 || interlace != 0 {
                    return Err(LabError::backend(
                        format!(
                            "Unsupported PNG encoding (depth={bit_depth}, interlace={interlace})"
                        ),
                        None,
                    ));
                }
                ihdr = Some((w, h, bit_depth, color_type));
            }
            b"PLTE" => {
                if !data.len().is_multiple_of(3) {
                    return Err(LabError::backend("Malformed PNG PLTE chunk", None));
                }
                palette = Some(data.as_chunks::<3>().0.to_vec());
            }
            b"IDAT" => {
                if idat
                    .len()
                    .checked_add(data.len())
                    .is_none_or(|n| n > MAX_INFLATED_BYTES)
                {
                    return Err(LabError::backend(
                        "PNG IDAT payload exceeds maximum allowed size (64 MiB)",
                        None,
                    ));
                }
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
    }

    let Some((width, height, _bit_depth, color_type)) = ihdr else {
        return Err(LabError::backend("PNG missing IHDR header", None));
    };
    let (color, bpp): (PngColor, usize) = match color_type {
        0 => (PngColor::Grayscale, 1),
        3 => (PngColor::Indexed, 1),
        2 => (PngColor::Rgb, 3),
        4 => (PngColor::GrayscaleAlpha, 2),
        6 => (PngColor::Rgba, 4),
        other => {
            return Err(LabError::backend(
                format!("Unsupported PNG color type {other}"),
                None,
            ));
        }
    };

    let rgb_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| LabError::backend("PNG RGB buffer size overflow", None))?;
    if rgb_len > MAX_INFLATED_BYTES {
        return Err(LabError::backend(
            "Screenshot exceeds maximum decoded RGB size (64 MiB)",
            None,
        ));
    }

    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| LabError::backend("PNG row size overflow", None))?;
    let expected_raw = (row_bytes + 1)
        .checked_mul(height as usize)
        .ok_or_else(|| LabError::backend("PNG image size overflow", None))?;
    if expected_raw > MAX_INFLATED_BYTES {
        return Err(LabError::backend(
            "Screenshot exceeds maximum decoded size (64 MiB)",
            None,
        ));
    }

    // Cap initial allocation to defend against tiny forged IHDR headers pre-allocating 64 MiB.
    let initial_cap = expected_raw.min(idat.len().saturating_mul(8).max(4096));
    let mut inflated = Vec::with_capacity(initial_cap);
    let mut decoder = ZlibDecoder::new(idat.as_slice()).take((expected_raw + 1) as u64);
    decoder
        .read_to_end(&mut inflated)
        .map_err(|e| LabError::backend(format!("PNG decompression failed: {e}"), None))?;
    if inflated.len() < expected_raw {
        return Err(LabError::backend("Truncated PNG IDAT payload", None));
    }

    let mut prev_row = vec![0u8; row_bytes];
    let mut cur_row = vec![0u8; row_bytes];
    let mut rgb = Vec::with_capacity(rgb_len);

    for y in 0..(height as usize) {
        let base = y * (row_bytes + 1);
        let filter = inflated[base];
        let src = &inflated[base + 1..base + 1 + row_bytes];
        unfilter_scanline(filter, src, &prev_row, &mut cur_row, bpp)?;

        match color {
            PngColor::Rgb => rgb.extend_from_slice(&cur_row),
            PngColor::Rgba => {
                for px in cur_row.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&px[..3]);
                }
            }
            PngColor::Grayscale => {
                for &g in &cur_row {
                    rgb.extend_from_slice(&[g, g, g]);
                }
            }
            PngColor::GrayscaleAlpha => {
                for px in cur_row.as_chunks::<2>().0 {
                    let g = px[0];
                    rgb.extend_from_slice(&[g, g, g]);
                }
            }
            PngColor::Indexed => {
                let pal = palette
                    .as_deref()
                    .ok_or_else(|| LabError::backend("Indexed PNG missing PLTE chunk", None))?;
                for &idx in &cur_row {
                    let c = pal.get(usize::from(idx)).copied().unwrap_or([0, 0, 0]);
                    rgb.extend_from_slice(&c);
                }
            }
        }
        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    Ok((width, height, rgb))
}

fn unfilter_scanline(
    filter: u8,
    src: &[u8],
    prev: &[u8],
    dst: &mut [u8],
    bpp: usize,
) -> LabResult<()> {
    match filter {
        0 => dst.copy_from_slice(src),
        1 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(left);
            }
        }
        2 => {
            for i in 0..src.len() {
                dst[i] = src[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..src.len() {
                let left = if i >= bpp { dst[i - bpp] } else { 0 };
                let up = prev[i];
                dst[i] = src[i].wrapping_add(u8::midpoint(left, up));
            }
        }
        4 => {
            for i in 0..src.len() {
                let a = if i >= bpp { dst[i - bpp] } else { 0 };
                let b = prev[i];
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                dst[i] = src[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        other => {
            return Err(LabError::backend(
                format!("Unsupported PNG scanline filter type {other}"),
                None,
            ));
        }
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a_i = i32::from(a);
    let b_i = i32::from(b);
    let c_i = i32::from(c);
    let p = a_i + b_i - c_i;
    let pa = (p - a_i).abs();
    let pb = (p - b_i).abs();
    let pc = (p - c_i).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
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
    fn unfilter_handles_all_five_png_filter_types() {
        let prev = [10u8, 20, 30, 40, 50, 60];
        let raw = [15u8, 25, 35, 50, 60, 70];
        let bpp = 3;
        let mut out = [0u8; 6];

        // Sub (filter 1)
        let sub_enc = [15u8, 25, 35, 50 - 15, 60 - 25, 70 - 35];
        unfilter_scanline(1, &sub_enc, &prev, &mut out, bpp).unwrap();
        assert_eq!(out, raw);

        // Up (filter 2)
        let up_enc = [5u8, 5, 5, 10, 10, 10];
        unfilter_scanline(2, &up_enc, &prev, &mut out, bpp).unwrap();
        assert_eq!(out, raw);

        // Average (filter 3)
        let mut avg_enc = [0u8; 6];
        for i in 0..6 {
            let left = if i >= bpp { raw[i - bpp] } else { 0 };
            let up = prev[i];
            avg_enc[i] = raw[i].wrapping_sub(u8::midpoint(left, up));
        }
        unfilter_scanline(3, &avg_enc, &prev, &mut out, bpp).unwrap();
        assert_eq!(out, raw);

        // Paeth (filter 4)
        let mut paeth_enc = [0u8; 6];
        for i in 0..6 {
            let a = if i >= bpp { raw[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            paeth_enc[i] = raw[i].wrapping_sub(paeth_predictor(a, b, c));
        }
        unfilter_scanline(4, &paeth_enc, &prev, &mut out, bpp).unwrap();
        assert_eq!(out, raw);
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
