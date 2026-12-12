//! Pure-Rust PNG screenshot decoding, cropping, coordinate-grid overlay, aspect-preserving
//! area-average downscaling, and lossless WebP (`VP8L`) encoding.
//!
//! Decodes standard 8-bit non-interlaced PNG images (RGB, RGBA, Grayscale, Grayscale+Alpha,
//! Indexed/PLTE) using `flate2`, crops to an optional `(x, y, w, h)` region, optionally overlays
//! 50px/100px alignment grid lines with embedded 5x7 bitmap labels showing **original full-screen
//! pixel coordinates**, optionally downscales to fit within `max_long_edge`, and encodes to
//! lossless PNG ([`lab_core::png::encode_rgb8_png`]) or lossless WebP (`VP8L`, RFC 9649).

use std::io::Read as _;

use flate2::read::ZlibDecoder;
use lab_core::mouse::png_dimensions;
use lab_core::png::PNG_MAGIC;
use lab_core::{
    CropRegion, DisplayGeometry, LabError, LabResult, ScreenshotFormat, ScreenshotMeta,
};

/// Maximum image dimension accepted when decoding a PNG screenshot or encoding WebP (`VP8L` max).
const MAX_DIMENSION: u32 = 16_384;

/// Maximum decompressed scanline payload (64 MiB) to defend against zip-bomb PNGs.
const MAX_INFLATED_BYTES: usize = 64 * 1024 * 1024;

/// Major labeled grid spacing in full-screen pixels.
const MAJOR_GRID_STEP: u32 = 100;

/// Minor unlabeled grid spacing in full-screen pixels.
const MINOR_GRID_STEP: u32 = 50;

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
        let (full_w, full_h) = png_dimensions(raw_png).unwrap_or((0, 0));
        let needs_downscale = opts
            .max_long_edge
            .is_some_and(|cap| full_w.max(full_h) > cap && full_w > 0 && full_h > 0);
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

// ---- Pure-Rust Lossless WebP (VP8L, RFC 9649) Encoder ----

/// Code-length-code permutation order from RFC 9649 §4.2.
const VP8L_CODE_LENGTH_ORDER: [usize; 19] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];

/// Maximum LZ77 match length representable by VP8L's 24 length prefix codes.
const VP8L_MAX_MATCH_LEN: usize = 4096;

/// Maximum 1D scanline distance kept in our LZ77 hash window (well inside 40 distance codes).
const VP8L_MAX_LZ77_DIST: usize = 65_536;

/// LSB-first bitstream writer for VP8L.
struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, nbits: u32) {
        if nbits == 0 {
            return;
        }
        let mask = if nbits == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << nbits) - 1
        };
        self.acc |= (u64::from(value) & mask) << self.bits;
        self.bits += nbits;
        while self.bits >= 8 {
            self.buf.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.acc & 0xff) as u8);
        }
        self.buf
    }
}

#[derive(Clone, Copy)]
enum Vp8lToken {
    Literal { r: u8, g: u8, b: u8 },
    BackRef { len: u16, dist: u32 },
}

/// Encode a VP8L length or distance value (`>= 1`) into `(prefix_code, extra_bits, extra_val)`.
#[inline]
fn vp8l_prefix_code(value: u32) -> (usize, u32, u32) {
    debug_assert!(value >= 1);
    if value <= 4 {
        return ((value - 1) as usize, 0, 0);
    }
    let v = value - 1;
    let highest_bit = v.ilog2();
    let extra_bits = highest_bit - 1;
    let second_bit = (v >> extra_bits) & 1;
    let prefix = (2 * highest_bit + second_bit) as usize;
    let extra_val = v & ((1u32 << extra_bits) - 1);
    (prefix, extra_bits, extra_val)
}

/// Reverse the lowest `bits` bits of `code` for LSB-first canonical Huffman emission.
#[inline]
fn reverse_bits(code: u32, bits: u8) -> u32 {
    if bits == 0 {
        return 0;
    }
    code.reverse_bits() >> (32 - u32::from(bits))
}

/// Build length-limited canonical Huffman code lengths (`<= max_bits`, Kraft sum == 1) for `freqs`.
fn build_huffman_lengths(freqs: &[u64], max_bits: u8) -> Vec<u8> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    #[derive(Clone, Copy)]
    enum Node {
        Leaf(usize),
        Internal(usize, usize),
    }

    let mut active: Vec<(usize, u64)> = freqs
        .iter()
        .enumerate()
        .filter_map(|(sym, &f)| (f > 0).then_some((sym, f)))
        .collect();
    let mut lengths = vec![0u8; freqs.len()];

    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0].0] = 1;
        return lengths;
    }
    if active.len() == 2 {
        lengths[active[0].0] = 1;
        lengths[active[1].0] = 1;
        return lengths;
    }

    // Build an initial Huffman tree using a simple binary min-heap (deterministic tie-breaking).
    let mut nodes: Vec<Node> = Vec::with_capacity(active.len() * 2);
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(active.len());
    for &(sym, freq) in &active {
        let idx = nodes.len();
        nodes.push(Node::Leaf(sym));
        heap.push(Reverse((freq, idx)));
    }
    while heap.len() > 1 {
        let Reverse((f1, i1)) = heap.pop().expect("heap has >= 2");
        let Reverse((f2, i2)) = heap.pop().expect("heap has >= 1");
        let idx = nodes.len();
        nodes.push(Node::Internal(i1, i2));
        heap.push(Reverse((f1.saturating_add(f2), idx)));
    }
    let root = heap.pop().expect("non-empty").0.1;

    // Walk tree to record raw depths.
    let mut stack = vec![(root, 0u8)];
    let mut overflow = false;
    while let Some((idx, depth)) = stack.pop() {
        match nodes[idx] {
            Node::Leaf(sym) => {
                if depth > max_bits {
                    overflow = true;
                }
                lengths[sym] = depth.min(max_bits).max(1);
            }
            Node::Internal(l, r) => {
                stack.push((l, depth.saturating_add(1)));
                stack.push((r, depth.saturating_add(1)));
            }
        }
    }

    if overflow {
        // Restore Kraft equality sum(2^(max_bits - len)) == 2^max_bits by lengthening the
        // least-frequent symbols (and shortening if ever undersubscribed).
        let target: u64 = 1u64 << u32::from(max_bits);
        let kraft = |lens: &[u8]| -> u64 {
            lens.iter()
                .filter(|&&l| l > 0)
                .map(|&l| 1u64 << u32::from(max_bits - l))
                .sum()
        };
        // Sort ascending by frequency so least-frequent symbols absorb extra bit length.
        active.sort_by_key(|&(sym, freq)| (freq, sym));
        let mut sum = kraft(&lengths);
        while sum > target {
            let mut changed = false;
            for &(sym, _) in &active {
                let l = lengths[sym];
                if l < max_bits {
                    let delta = 1u64 << u32::from(max_bits - l - 1);
                    lengths[sym] = l + 1;
                    sum -= delta;
                    changed = true;
                    if sum <= target {
                        break;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        // Sort descending by frequency so most-frequent symbols reclaim any spare Kraft budget.
        while sum < target {
            let mut changed = false;
            for &(sym, _) in active.iter().rev() {
                let l = lengths[sym];
                if l > 1 {
                    let delta = 1u64 << u32::from(max_bits - l);
                    if sum + delta <= target {
                        lengths[sym] = l - 1;
                        sum += delta;
                        changed = true;
                        if sum == target {
                            break;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    lengths
}

/// Convert canonical code lengths into bit-reversed codes ready for [`BitWriter::write_bits`].
fn canonical_codes(lengths: &[u8], max_bits: u8) -> Vec<u32> {
    let mut bl_count = vec![0u32; usize::from(max_bits) + 1];
    for &len in lengths {
        if len > 0 {
            bl_count[usize::from(len)] += 1;
        }
    }
    let mut next_code = vec![0u32; usize::from(max_bits) + 1];
    let mut code = 0u32;
    for bits in 1..=usize::from(max_bits) {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u32; lengths.len()];
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let c = next_code[usize::from(len)];
            next_code[usize::from(len)] += 1;
            codes[sym] = reverse_bits(c, len);
        }
    }
    codes
}

/// Prefix-code table for one VP8L channel.
struct PrefixTable {
    lengths: Vec<u8>,
    codes: Vec<u32>,
}

impl PrefixTable {
    fn from_freqs(freqs: &[u64]) -> Self {
        let active: Vec<usize> = freqs
            .iter()
            .enumerate()
            .filter_map(|(s, &f)| (f > 0).then_some(s))
            .collect();

        if active.is_empty() {
            // Unused alphabet (e.g. distance when no back-refs): single dummy symbol 0 with 0 bits.
            return Self {
                lengths: vec![0; freqs.len()],
                codes: vec![0; freqs.len()],
            };
        }
        if active.len() == 1 && active[0] < 256 {
            // Simple 1-symbol tree: 0 bits per emitted symbol.
            return Self {
                lengths: vec![0; freqs.len()],
                codes: vec![0; freqs.len()],
            };
        }
        if active.len() == 2 && active[0] < 256 && active[1] < 256 {
            let mut lengths = vec![0u8; freqs.len()];
            let mut codes = vec![0u32; freqs.len()];
            lengths[active[0]] = 1;
            codes[active[0]] = 0;
            lengths[active[1]] = 1;
            codes[active[1]] = 1;
            return Self { lengths, codes };
        }

        let mut adjusted = freqs.to_vec();
        if active.len() == 1 {
            // Single symbol >= 256 cannot use Simple code; pair with symbol 0 so Normal code
            // has >= 2 symbols and exact Kraft sum 1.
            adjusted[0] = 1;
        }
        let lengths = build_huffman_lengths(&adjusted, 15);
        let codes = canonical_codes(&lengths, 15);
        Self { lengths, codes }
    }

    fn write_header(&self, bw: &mut BitWriter, freqs: &[u64]) {
        let active: Vec<usize> = freqs
            .iter()
            .enumerate()
            .filter_map(|(s, &f)| (f > 0).then_some(s))
            .collect();

        if active.is_empty() {
            // Simple 1-symbol tree for symbol 0.
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(0, 1); // num_symbols - 1 = 0
            bw.write_bits(0, 1); // is_first_8bits = 0
            bw.write_bits(0, 1); // sym0 = 0
            return;
        }
        if active.len() == 1 && active[0] < 256 {
            let s0 = active[0] as u32;
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(0, 1); // 1 symbol
            if s0 <= 1 {
                bw.write_bits(0, 1);
                bw.write_bits(s0, 1);
            } else {
                bw.write_bits(1, 1);
                bw.write_bits(s0, 8);
            }
            return;
        }
        if active.len() == 2 && active[0] < 256 && active[1] < 256 {
            let s0 = active[0] as u32;
            let s1 = active[1] as u32;
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(1, 1); // 2 symbols
            if s0 <= 1 {
                bw.write_bits(0, 1);
                bw.write_bits(s0, 1);
            } else {
                bw.write_bits(1, 1);
                bw.write_bits(s0, 8);
            }
            bw.write_bits(s1, 8);
            return;
        }

        // Normal code-length-code encoding.
        bw.write_bits(0, 1); // is_simple = 0

        // RLE-encode `self.lengths` using symbols 0..=18.
        let mut rle: Vec<(usize, u32, u32)> = Vec::with_capacity(self.lengths.len());
        let mut i = 0;
        let mut prev_nonzero = 8u8;
        while i < self.lengths.len() {
            let len = self.lengths[i];
            let mut run = 1usize;
            while i + run < self.lengths.len() && self.lengths[i + run] == len {
                run += 1;
            }
            if len == 0 {
                let mut rem = run;
                while rem >= 11 {
                    let take = rem.min(138);
                    rle.push((18, 7, (take - 11) as u32));
                    rem -= take;
                }
                if rem >= 3 {
                    rle.push((17, 3, (rem - 3) as u32));
                    rem = 0;
                }
                while rem > 0 {
                    rle.push((0, 0, 0));
                    rem -= 1;
                }
            } else {
                rle.push((usize::from(len), 0, 0));
                prev_nonzero = len;
                let mut rem = run - 1;
                while rem >= 3 {
                    let take = rem.min(6);
                    rle.push((16, 2, (take - 3) as u32));
                    rem -= take;
                }
                while rem > 0 {
                    rle.push((usize::from(len), 0, 0));
                    rem -= 1;
                }
            }
            let _ = prev_nonzero;
            i += run;
        }

        let mut cl_freqs = [0u64; 19];
        for &(sym, _, _) in &rle {
            cl_freqs[sym] += 1;
        }
        // Guarantee at least 2 symbols in the code-length-code tree so `build_huffman_lengths`
        // produces a non-degenerate tree with Kraft sum == 1.
        let nonzero_cl = cl_freqs.iter().filter(|&&f| f > 0).count();
        if nonzero_cl == 1 {
            let dummy = usize::from(cl_freqs[0] > 0);
            cl_freqs[dummy] = 1;
        }

        let cl_lengths = build_huffman_lengths(&cl_freqs, 7);
        let cl_codes = canonical_codes(&cl_lengths, 7);

        let mut num_code_lengths = 4usize;
        for (idx, &sym) in VP8L_CODE_LENGTH_ORDER.iter().enumerate() {
            if cl_lengths[sym] > 0 {
                num_code_lengths = (idx + 1).max(4);
            }
        }
        bw.write_bits((num_code_lengths - 4) as u32, 4);
        for &sym in &VP8L_CODE_LENGTH_ORDER[..num_code_lengths] {
            bw.write_bits(u32::from(cl_lengths[sym]), 3);
        }

        // use_max_symbol = 0 -> read full alphabet_size lengths.
        bw.write_bits(0, 1);

        for &(sym, extra_bits, extra_val) in &rle {
            bw.write_bits(cl_codes[sym], u32::from(cl_lengths[sym]));
            bw.write_bits(extra_val, extra_bits);
        }
    }

    #[inline]
    fn write_symbol(&self, bw: &mut BitWriter, sym: usize) {
        let len = self.lengths[sym];
        if len > 0 {
            bw.write_bits(self.codes[sym], u32::from(len));
        }
    }
}

/// Encode opaque RGB8 pixel data into a valid RFC 9649 lossless WebP (`RIFF`/`WEBP`/`VP8L`).
///
/// Applies the VP8L Subtract-Green transform, fast single-pass LZ77 backward-reference matching
/// (with a direct-mapped pixel-pair hash table for desktop flat regions), and canonical Huffman
/// coding across the 5 VP8L channels.
pub(crate) fn encode_rgb8_webp_lossless(width: u32, height: u32, rgb: &[u8]) -> LabResult<Vec<u8>> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;

    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(LabError::backend(
            format!("Unsupported WebP dimensions {width}x{height}"),
            None,
        ));
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| LabError::backend("WebP pixel count overflow", None))?;
    if rgb.len() != pixel_count * 3 {
        return Err(LabError::backend(
            "WebP encoder received mismatched RGB8 buffer length",
            None,
        ));
    }

    // Apply VP8L Subtract-Green transform: (R - G, G, B - G) mod 256.
    let mut pixels: Vec<[u8; 3]> = Vec::with_capacity(pixel_count);
    for px in rgb.as_chunks::<3>().0 {
        let r = px[0].wrapping_sub(px[1]);
        let g = px[1];
        let b = px[2].wrapping_sub(px[1]);
        pixels.push([r, g, b]);
    }

    // Fast LZ77 tokenization over transformed pixels.
    let mut hash_table = vec![u32::MAX; HASH_SIZE];
    let hash_px = |p: [u8; 3]| -> usize {
        let v = u32::from(p[0]) | (u32::from(p[1]) << 8) | (u32::from(p[2]) << 16);
        ((v.wrapping_mul(0x1e35_a7bd)) >> (32 - HASH_BITS)) as usize
    };

    let mut tokens: Vec<Vp8lToken> = Vec::with_capacity(pixel_count / 2 + 16);
    let mut green_freqs = [0u64; 280];
    let mut red_freqs = [0u64; 256];
    let mut blue_freqs = [0u64; 256];
    let mut alpha_freqs = [0u64; 256];
    let mut dist_freqs = [0u64; 40];

    let mut pos = 0usize;
    while pos < pixel_count {
        let cur = pixels[pos];
        let h = hash_px(cur);
        let prev = hash_table[h];
        hash_table[h] = pos as u32;

        // Check immediate run (dist=1), row-above match (dist=width), and hash candidate.
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        let max_len = (pixel_count - pos).min(VP8L_MAX_MATCH_LEN);
        if max_len >= 2 {
            let candidates = [
                (pos >= 1).then(|| pos - 1),
                (pos >= width as usize).then(|| pos - width as usize),
                (prev != u32::MAX).then_some(prev as usize),
            ];
            for cand_opt in candidates {
                let Some(cand) = cand_opt else {
                    continue;
                };
                if cand >= pos {
                    continue;
                }
                let dist = pos - cand;
                if dist > VP8L_MAX_LZ77_DIST {
                    continue;
                }
                if pixels[cand] != cur {
                    continue;
                }
                let mut mlen = 1usize;
                while mlen < max_len && pixels[cand + mlen] == pixels[pos + mlen] {
                    mlen += 1;
                }
                if mlen > best_len {
                    best_len = mlen;
                    best_dist = dist;
                    if best_len == max_len {
                        break;
                    }
                }
            }
        }

        // Only emit a back-reference if it saves symbols (>= 2 pixels).
        if best_len >= 2 {
            let len_u16 = best_len as u16;
            let dist_u32 = best_dist as u32;
            let (len_prefix, _, _) = vp8l_prefix_code(u32::from(len_u16));
            let (dist_prefix, _, _) = vp8l_prefix_code(dist_u32 + 120);
            green_freqs[256 + len_prefix] += 1;
            dist_freqs[dist_prefix] += 1;
            tokens.push(Vp8lToken::BackRef {
                len: len_u16,
                dist: dist_u32,
            });
            // Update hash table for the tail of small matches to catch subsequent repeats.
            let step_end = pos + best_len;
            if best_len <= 16 {
                for p in (pos + 1)..step_end {
                    hash_table[hash_px(pixels[p])] = p as u32;
                }
            } else {
                hash_table[hash_px(pixels[step_end - 1])] = (step_end - 1) as u32;
            }
            pos = step_end;
        } else {
            red_freqs[usize::from(cur[0])] += 1;
            green_freqs[usize::from(cur[1])] += 1;
            blue_freqs[usize::from(cur[2])] += 1;
            alpha_freqs[255] += 1;
            tokens.push(Vp8lToken::Literal {
                r: cur[0],
                g: cur[1],
                b: cur[2],
            });
            pos += 1;
        }
    }

    let green_tbl = PrefixTable::from_freqs(&green_freqs);
    let red_tbl = PrefixTable::from_freqs(&red_freqs);
    let blue_tbl = PrefixTable::from_freqs(&blue_freqs);
    let alpha_tbl = PrefixTable::from_freqs(&alpha_freqs);
    let dist_tbl = PrefixTable::from_freqs(&dist_freqs);

    let mut bw = BitWriter::with_capacity(pixel_count / 2 + 64);

    // VP8L bitstream header (5 bytes = 40 bits).
    bw.write_bits(0x2f, 8); // signature
    bw.write_bits(width - 1, 14);
    bw.write_bits(height - 1, 14);
    bw.write_bits(0, 1); // alpha_is_used = 0
    bw.write_bits(0, 3); // version_number = 0

    // Transform: Subtract-Green (type 2 = 0b10), then 0 (no further transforms).
    bw.write_bits(1, 1);
    bw.write_bits(2, 2);
    bw.write_bits(0, 1);

    // No color cache, no meta prefix codes.
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    // Five prefix code headers in RFC 9649 order: Green, Red, Blue, Alpha, Distance.
    green_tbl.write_header(&mut bw, &green_freqs);
    red_tbl.write_header(&mut bw, &red_freqs);
    blue_tbl.write_header(&mut bw, &blue_freqs);
    alpha_tbl.write_header(&mut bw, &alpha_freqs);
    dist_tbl.write_header(&mut bw, &dist_freqs);

    // Image pixel / back-reference stream.
    for tok in tokens {
        match tok {
            Vp8lToken::Literal { r, g, b } => {
                green_tbl.write_symbol(&mut bw, usize::from(g));
                red_tbl.write_symbol(&mut bw, usize::from(r));
                blue_tbl.write_symbol(&mut bw, usize::from(b));
                alpha_tbl.write_symbol(&mut bw, 255);
            }
            Vp8lToken::BackRef { len, dist } => {
                let (lp, leb, lev) = vp8l_prefix_code(u32::from(len));
                let (dp, deb, dev) = vp8l_prefix_code(dist + 120);
                green_tbl.write_symbol(&mut bw, 256 + lp);
                bw.write_bits(lev, leb);
                dist_tbl.write_symbol(&mut bw, dp);
                bw.write_bits(dev, deb);
            }
        }
    }

    let vp8l = bw.finish();
    let vp8l_len = u32::try_from(vp8l.len())
        .map_err(|_| LabError::backend("Encoded WebP exceeds RIFF size limit", None))?;
    let pad = usize::from(!vp8l.len().is_multiple_of(2));
    let riff_size = 4u32
        .checked_add(8)
        .and_then(|v| v.checked_add(vp8l_len))
        .and_then(|v| v.checked_add(pad as u32))
        .ok_or_else(|| LabError::backend("Encoded WebP RIFF size overflow", None))?;

    let mut out = Vec::with_capacity(20 + vp8l.len() + pad);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_len.to_le_bytes());
    out.extend_from_slice(&vp8l);
    if pad == 1 {
        out.push(0);
    }
    Ok(out)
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
        lab_core::png::encode_rgb8_png(w, h, &rgb).unwrap()
    }

    /// Minimal pure-Rust VP8L lossless WebP decoder for round-trip verification in unit tests.
    fn decode_vp8l_test(webp: &[u8]) -> (u32, u32, Vec<u8>) {
        struct BitReader<'a> {
            data: &'a [u8],
            bit_pos: usize,
        }
        impl BitReader<'_> {
            fn read(&mut self, n: u32) -> u32 {
                let mut val = 0u32;
                for i in 0..n {
                    let byte = self.data[self.bit_pos / 8];
                    let bit = (byte >> (self.bit_pos % 8)) & 1;
                    val |= u32::from(bit) << i;
                    self.bit_pos += 1;
                }
                val
            }
        }

        enum Tree {
            Single(usize),
            Table {
                max_len: u8,
                // (len, symbol) indexed by reversed code
                entries: Vec<(u8, usize)>,
            },
        }
        impl Tree {
            fn from_lengths(lengths: &[u8]) -> Self {
                let active: Vec<usize> = lengths
                    .iter()
                    .enumerate()
                    .filter_map(|(s, &l)| (l > 0).then_some(s))
                    .collect();
                if active.is_empty() {
                    return Self::Single(0);
                }
                let max_len = *lengths.iter().max().unwrap();
                let codes = canonical_codes(lengths, max_len);
                let mut entries = vec![(0u8, 0usize); 1 << usize::from(max_len)];
                for (sym, &len) in lengths.iter().enumerate() {
                    if len == 0 {
                        continue;
                    }
                    let base = codes[sym] as usize;
                    let step = 1usize << usize::from(len);
                    let mut idx = base;
                    while idx < entries.len() {
                        entries[idx] = (len, sym);
                        idx += step;
                    }
                }
                Self::Table { max_len, entries }
            }

            fn read_sym(&self, br: &mut BitReader<'_>) -> usize {
                match self {
                    Self::Single(s) => *s,
                    Self::Table { max_len, entries } => {
                        let save = br.bit_pos;
                        let mut peek = 0usize;
                        for i in 0..usize::from(*max_len) {
                            let bp = save + i;
                            if bp / 8 < br.data.len() {
                                let bit = (br.data[bp / 8] >> (bp % 8)) & 1;
                                peek |= usize::from(bit) << i;
                            }
                        }
                        let (len, sym) = entries[peek];
                        assert!(len > 0, "invalid Huffman code");
                        br.bit_pos = save + usize::from(len);
                        sym
                    }
                }
            }
        }

        fn read_prefix_tree(br: &mut BitReader<'_>, alphabet: usize) -> Tree {
            let is_simple = br.read(1);
            if is_simple == 1 {
                let num_minus_1 = br.read(1);
                let first_8 = br.read(1);
                let s0 = br.read(if first_8 == 1 { 8 } else { 1 }) as usize;
                if num_minus_1 == 0 {
                    return Tree::Single(s0);
                }
                let s1 = br.read(8) as usize;
                let mut lengths = vec![0u8; alphabet];
                lengths[s0] = 1;
                lengths[s1] = 1;
                // Note: Simple 2-symbol codes assign s0 -> 0 and s1 -> 1 regardless of ordering.
                return Tree::Table {
                    max_len: 1,
                    entries: vec![(1, s0), (1, s1)],
                };
            }
            let num_cl = (br.read(4) + 4) as usize;
            let mut cl_lens = [0u8; 19];
            for &sym in &VP8L_CODE_LENGTH_ORDER[..num_cl] {
                cl_lens[sym] = br.read(3) as u8;
            }
            let cl_tree = Tree::from_lengths(&cl_lens);
            let use_max = br.read(1);
            assert_eq!(use_max, 0);
            let mut lens = vec![0u8; alphabet];
            let mut i = 0;
            let mut prev_nz = 8u8;
            while i < alphabet {
                let sym = cl_tree.read_sym(br);
                match sym {
                    0..=15 => {
                        lens[i] = sym as u8;
                        if sym > 0 {
                            prev_nz = sym as u8;
                        }
                        i += 1;
                    }
                    16 => {
                        let rep = (br.read(2) + 3) as usize;
                        for _ in 0..rep {
                            lens[i] = prev_nz;
                            i += 1;
                        }
                    }
                    17 => {
                        let rep = (br.read(3) + 3) as usize;
                        i += rep;
                    }
                    18 => {
                        let rep = (br.read(7) + 11) as usize;
                        i += rep;
                    }
                    _ => panic!("bad cl sym {sym}"),
                }
            }
            Tree::from_lengths(&lens)
        }

        fn decode_prefix_val(br: &mut BitReader<'_>, prefix: usize) -> u32 {
            if prefix < 4 {
                return (prefix + 1) as u32;
            }
            let extra_bits = ((prefix - 2) >> 1) as u32;
            let offset = (2 + (prefix & 1)) << extra_bits;
            (offset as u32) + br.read(extra_bits) + 1
        }

        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert_eq!(&webp[12..16], b"VP8L");
        let chunk_len = u32::from_le_bytes(webp[16..20].try_into().unwrap()) as usize;
        let payload = &webp[20..20 + chunk_len];

        let mut br = BitReader {
            data: payload,
            bit_pos: 0,
        };
        assert_eq!(br.read(8), 0x2f);
        let width = br.read(14) + 1;
        let height = br.read(14) + 1;
        let _alpha = br.read(1);
        assert_eq!(br.read(3), 0);

        let mut subtract_green = false;
        while br.read(1) == 1 {
            let kind = br.read(2);
            assert_eq!(kind, 2, "only subtract-green transform expected");
            subtract_green = true;
        }
        assert_eq!(br.read(1), 0); // no color cache
        assert_eq!(br.read(1), 0); // no meta prefix

        let g_tree = read_prefix_tree(&mut br, 280);
        let r_tree = read_prefix_tree(&mut br, 256);
        let b_tree = read_prefix_tree(&mut br, 256);
        let a_tree = read_prefix_tree(&mut br, 256);
        let d_tree = read_prefix_tree(&mut br, 40);

        let total = (width as usize) * (height as usize);
        let mut pixels: Vec<[u8; 3]> = Vec::with_capacity(total);
        while pixels.len() < total {
            let g = g_tree.read_sym(&mut br);
            if g < 256 {
                let r = r_tree.read_sym(&mut br) as u8;
                let b = b_tree.read_sym(&mut br) as u8;
                let a = a_tree.read_sym(&mut br) as u8;
                assert_eq!(a, 255);
                pixels.push([r, g as u8, b]);
            } else {
                let len = decode_prefix_val(&mut br, g - 256) as usize;
                let dp = d_tree.read_sym(&mut br);
                let dist_code = decode_prefix_val(&mut br, dp) as usize;
                assert!(dist_code > 120);
                let dist = dist_code - 120;
                for _ in 0..len {
                    let px = pixels[pixels.len() - dist];
                    pixels.push(px);
                }
            }
        }

        let mut rgb = Vec::with_capacity(total * 3);
        for [r, g, b] in pixels {
            if subtract_green {
                rgb.push(r.wrapping_add(g));
                rgb.push(g);
                rgb.push(b.wrapping_add(g));
            } else {
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        (width, height, rgb)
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
    fn lossless_webp_round_trip_matches_every_pixel() {
        use std::io::Write as _;

        // Test solid color (1-symbol trees), 2-color checkerboard (2-symbol trees),
        // rich gradient + desktop UI strips (full Huffman + LZ77 back-refs).
        let cases: Vec<(u32, u32, Vec<u8>)> = vec![
            (32, 24, vec![42u8; 32 * 24 * 3]),
            (
                17,
                13,
                (0..17 * 13)
                    .flat_map(|i| {
                        if i % 2 == 0 {
                            [10, 20, 30]
                        } else {
                            [200, 210, 220]
                        }
                    })
                    .collect(),
            ),
            {
                let (w, h) = (160u32, 120u32);
                let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
                for y in 0..h {
                    for x in 0..w {
                        if y < 24 {
                            // Solid desktop toolbar strip (exercises LZ77 runs).
                            rgb.extend_from_slice(&[24, 24, 28]);
                        } else if (40..90).contains(&x) && (40..70).contains(&y) {
                            // Repeated button rectangle.
                            rgb.extend_from_slice(&[240, 242, 245]);
                        } else {
                            rgb.push(((x * 3 + y) % 256) as u8);
                            rgb.push(((y * 5 + x) % 256) as u8);
                            rgb.push(((x ^ y) % 256) as u8);
                        }
                    }
                }
                (w, h, rgb)
            },
        ];

        for (w, h, expected_rgb) in cases {
            let png = lab_core::png::encode_rgb8_png(w, h, &expected_rgb).unwrap();
            let res = process_screenshot_with_options(
                &png,
                ScreenshotOptions {
                    format: ScreenshotFormat::Webp,
                    ..ScreenshotOptions::default()
                },
            )
            .unwrap();
            assert_eq!(res.format, ScreenshotFormat::Webp);
            assert_eq!((res.width, res.height), (w, h));
            let (dw, dh, decoded_rgb) = decode_vp8l_test(&res.bytes);
            assert_eq!((dw, dh), (w, h));
            assert_eq!(decoded_rgb, expected_rgb, "pixel mismatch on {w}x{h}");

            // When Pillow (libwebp) is installed on the test host, also cross-verify RFC 9649
            // interoperability byte-for-pixel against an independent decoder.
            if let Ok(mut child) = std::process::Command::new("python3")
                .args([
                    "-c",
                    "import io, sys; from PIL import Image; img = Image.open(io.BytesIO(sys.stdin.buffer.read())).convert('RGB'); sys.stdout.buffer.write(img.tobytes())",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&res.bytes);
                }
                if let Ok(out) = child.wait_with_output()
                    && out.status.success()
                {
                    assert_eq!(
                        out.stdout, expected_rgb,
                        "libwebp/Pillow pixel mismatch on {w}x{h}"
                    );
                }
            }
        }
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
}
