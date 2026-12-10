//! Pure-Rust PNG screenshot cropping and coordinate-grid overlay.
//!
//! Decodes standard 8-bit non-interlaced PNG images (RGB, RGBA, Grayscale, Grayscale+Alpha,
//! Indexed/PLTE) using `flate2`, crops to an optional `(x, y, w, h)` region, optionally overlays
//! 50px/100px alignment grid lines with embedded 5x7 bitmap labels showing **original full-screen
//! pixel coordinates**, and re-encodes via [`lab_libvirt::screenshot::encode_rgb8_png`].

use std::io::Read as _;

use flate2::read::ZlibDecoder;
use lab_core::mouse::png_dimensions;
use lab_core::{LabError, LabResult};

/// Standard 8-byte PNG signature.
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Maximum image dimension accepted when decoding a PNG screenshot.
const MAX_DIMENSION: u32 = 16_384;

/// Maximum decompressed scanline payload (64 MiB) to defend against zip-bomb PNGs.
const MAX_INFLATED_BYTES: usize = 64 * 1024 * 1024;

/// Major labeled grid spacing in full-screen pixels.
const MAJOR_GRID_STEP: u32 = 100;

/// Minor unlabeled grid spacing in full-screen pixels.
const MINOR_GRID_STEP: u32 = 50;

/// Optional crop rectangle in source full-screen pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropRegion {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Output of [`process_screenshot`], carrying both the final PNG and coordinate metadata.
#[derive(Debug, Clone)]
pub(crate) struct ProcessedScreenshot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub full_width: u32,
    pub full_height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
}

/// Apply optional crop and/or coordinate grid overlay to a raw PNG screenshot.
///
/// When `crop` is `None` and `grid` is `false`, returns the original PNG bytes untouched with
/// zero decode/re-encode overhead.
pub(crate) fn process_screenshot(
    raw_png: &[u8],
    crop: Option<CropRegion>,
    grid: bool,
) -> LabResult<ProcessedScreenshot> {
    if crop.is_none() && !grid {
        let (full_w, full_h) = png_dimensions(raw_png).unwrap_or((0, 0));
        return Ok(ProcessedScreenshot {
            png: raw_png.to_vec(),
            width: full_w,
            height: full_h,
            full_width: full_w,
            full_height: full_h,
            crop_x: 0,
            crop_y: 0,
        });
    }

    let (full_w, full_h, full_rgb) = decode_png_to_rgb8(raw_png)?;

    let (crop_x, crop_y, out_w, out_h, mut out_rgb) = if let Some(r) = crop {
        validate_crop(r, full_w, full_h)?;
        let cropped = crop_rgb8(&full_rgb, full_w, r);
        (r.x, r.y, r.w, r.h, cropped)
    } else {
        (0, 0, full_w, full_h, full_rgb)
    };

    if grid {
        draw_coordinate_grid(&mut out_rgb, out_w, out_h, crop_x, crop_y);
    }

    let png = lab_libvirt::screenshot::encode_rgb8_png(out_w, out_h, &out_rgb)?;
    Ok(ProcessedScreenshot {
        png,
        width: out_w,
        height: out_h,
        full_width: full_w,
        full_height: full_h,
        crop_x,
        crop_y,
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

/// Decode a standard 8-bit non-interlaced PNG into `(width, height, rgb8_bytes)`.
pub(crate) fn decode_png_to_rgb8(png: &[u8]) -> LabResult<(u32, u32, Vec<u8>)> {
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
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
    }

    let Some((width, height, _bit_depth, color_type)) = ihdr else {
        return Err(LabError::backend("PNG missing IHDR header", None));
    };
    let bpp: usize = match color_type {
        0 | 3 => 1, // Grayscale or Indexed
        2 => 3,     // RGB
        4 => 2,     // Grayscale + Alpha
        6 => 4,     // RGBA
        other => {
            return Err(LabError::backend(
                format!("Unsupported PNG color type {other}"),
                None,
            ));
        }
    };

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

    let mut inflated = Vec::with_capacity(expected_raw);
    let mut decoder = ZlibDecoder::new(idat.as_slice()).take((expected_raw + 1) as u64);
    decoder
        .read_to_end(&mut inflated)
        .map_err(|e| LabError::backend(format!("PNG decompression failed: {e}"), None))?;
    if inflated.len() < expected_raw {
        return Err(LabError::backend("Truncated PNG IDAT payload", None));
    }

    let mut prev_row = vec![0u8; row_bytes];
    let mut cur_row = vec![0u8; row_bytes];
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);

    for y in 0..(height as usize) {
        let base = y * (row_bytes + 1);
        let filter = inflated[base];
        let src = &inflated[base + 1..base + 1 + row_bytes];
        unfilter_scanline(filter, src, &prev_row, &mut cur_row, bpp)?;

        match color_type {
            2 => rgb.extend_from_slice(&cur_row),
            6 => {
                for px in cur_row.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&px[..3]);
                }
            }
            0 => {
                for &g in &cur_row {
                    rgb.extend_from_slice(&[g, g, g]);
                }
            }
            4 => {
                for px in cur_row.as_chunks::<2>().0 {
                    let g = px[0];
                    rgb.extend_from_slice(&[g, g, g]);
                }
            }
            3 => {
                let pal = palette
                    .as_deref()
                    .ok_or_else(|| LabError::backend("Indexed PNG missing PLTE chunk", None))?;
                for &idx in &cur_row {
                    let c = pal.get(usize::from(idx)).copied().unwrap_or([0, 0, 0]);
                    rgb.extend_from_slice(&c);
                }
            }
            _ => unreachable!(),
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

// ---- Coordinate Grid & Embedded 5x7 Bitmap Labels ----

#[inline]
fn blend_pixel(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    color: [u8; 3],
    alpha: u16,
) {
    if x >= width || y >= height {
        return;
    }
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 3;
    let inv = 255 - alpha;
    for ch in 0..3 {
        let blended = (u16::from(rgb[idx + ch]) * inv + u16::from(color[ch]) * alpha) / 255;
        rgb[idx + ch] = blended as u8;
    }
}

/// Overlay 50px minor + 100px major grid lines and full-screen pixel coordinate labels.
fn draw_coordinate_grid(rgb: &mut [u8], width: u32, height: u32, origin_x: u32, origin_y: u32) {
    const MINOR_COLOR: [u8; 3] = [0, 210, 220];
    const MAJOR_COLOR: [u8; 3] = [255, 80, 40];
    const MINOR_ALPHA: u16 = 52; // ~20%
    const MAJOR_ALPHA: u16 = 148; // ~58%

    // Vertical grid lines (aligned to full-screen multiples of 50 / 100).
    let first_x = align_up(origin_x, MINOR_GRID_STEP);
    let end_x = origin_x.saturating_add(width);
    let mut gx = first_x;
    while gx < end_x {
        let lx = gx - origin_x;
        let major = gx.is_multiple_of(MAJOR_GRID_STEP);
        let (color, alpha) = if major {
            (MAJOR_COLOR, MAJOR_ALPHA)
        } else {
            (MINOR_COLOR, MINOR_ALPHA)
        };
        for ly in 0..height {
            blend_pixel(rgb, width, height, lx, ly, color, alpha);
        }
        gx = gx.saturating_add(MINOR_GRID_STEP);
    }

    // Horizontal grid lines (aligned to full-screen multiples of 50 / 100).
    let first_y = align_up(origin_y, MINOR_GRID_STEP);
    let end_y = origin_y.saturating_add(height);
    let mut gy = first_y;
    while gy < end_y {
        let ly = gy - origin_y;
        let major = gy.is_multiple_of(MAJOR_GRID_STEP);
        let (color, alpha) = if major {
            (MAJOR_COLOR, MAJOR_ALPHA)
        } else {
            (MINOR_COLOR, MINOR_ALPHA)
        };
        for lx in 0..width {
            blend_pixel(rgb, width, height, lx, ly, color, alpha);
        }
        gy = gy.saturating_add(MINOR_GRID_STEP);
    }

    // Draw top-edge X coordinate labels at every 100px major vertical line.
    let mut gx = align_up(origin_x, MAJOR_GRID_STEP);
    while gx < end_x {
        let lx = gx - origin_x;
        let label = gx.to_string();
        draw_label_pill(rgb, width, height, lx.saturating_add(2), 2, &label);
        gx = gx.saturating_add(MAJOR_GRID_STEP);
    }

    // Draw left-edge Y coordinate labels at every 100px major horizontal line.
    let mut gy = align_up(origin_y, MAJOR_GRID_STEP);
    while gy < end_y {
        let ly = gy - origin_y;
        // Skip y=0 top-left collision with the X=0 label pill when uncropped.
        if ly >= 14 || origin_x > 0 {
            let label = gy.to_string();
            draw_label_pill(rgb, width, height, 2, ly.saturating_add(2), &label);
        }
        gy = gy.saturating_add(MAJOR_GRID_STEP);
    }
}

fn align_up(val: u32, step: u32) -> u32 {
    let rem = val % step;
    if rem == 0 {
        val
    } else {
        val.saturating_add(step - rem)
    }
}

/// 5x7 bitmap font for digits `'0'..='9'` and `','` (each row uses bits 4..=0 left-to-right).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
        ],
        _ => [0; 7],
    }
}

fn draw_label_pill(rgb: &mut [u8], width: u32, height: u32, x: u32, y: u32, text: &str) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let text_w = (chars.len() as u32) * 6 - 1;
    let pad = 2u32;
    let box_w = text_w + pad * 2;
    let box_h = 7 + pad * 2;
    if x >= width || y >= height {
        return;
    }

    // Dark translucent backdrop so labels stay readable on both white and dark desktops.
    for dy in 0..box_h {
        for dx in 0..box_w {
            blend_pixel(rgb, width, height, x + dx, y + dy, [12, 12, 16], 205);
        }
    }

    // Crisp bright yellow/white digits.
    for (ci, ch) in chars.iter().enumerate() {
        let g = glyph_5x7(*ch);
        let gx = x + pad + (ci as u32) * 6;
        for (ry, row_bits) in g.iter().enumerate() {
            for rx in 0..5u32 {
                if (row_bits & (1 << (4 - rx))) != 0 {
                    blend_pixel(
                        rgb,
                        width,
                        height,
                        gx + rx,
                        y + pad + (ry as u32),
                        [255, 245, 160],
                        255,
                    );
                }
            }
        }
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
        lab_libvirt::screenshot::encode_rgb8_png(w, h, &rgb).unwrap()
    }

    #[test]
    fn passthrough_without_crop_or_grid_returns_identical_bytes() {
        let png = make_gradient_png(64, 48);
        let res = process_screenshot(&png, None, false).unwrap();
        assert_eq!(res.png, png);
        assert_eq!((res.width, res.height), (64, 48));
        assert_eq!((res.full_width, res.full_height), (64, 48));
        assert_eq!((res.crop_x, res.crop_y), (0, 0));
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

        let (dw, dh, rgb) = decode_png_to_rgb8(&res.png).unwrap();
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
        let png = lab_libvirt::screenshot::encode_rgb8_png(400, 300, &black).unwrap();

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
        let (dw, dh, rgb) = decode_png_to_rgb8(&res.png).unwrap();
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
}
