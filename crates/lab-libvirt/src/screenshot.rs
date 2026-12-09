//! Graphical display screenshot capture via libvirt's `virDomainScreenshot` stream and
//! pure-Rust PPM (P6) to PNG conversion.
//!
//! QEMU's default screenshot output is binary Netpbm PPM (`P6`, RGB24), though some display
//! backends may emit PNG directly. [`to_png`] detects PNG magic bytes and passes PNG images
//! through unchanged, or parses binary `P6` PPM and encodes a standard 8-bit RGB PNG using
//! `flate2` (zlib) and `crc32fast`.

use std::io::Write as _;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use lab_core::{LabError, LabResult};
use virt::connect::Connect;
use virt::stream::Stream;

use crate::connection::{Inner, class_of, is_active, lookup_for, not_running};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// Standard 8-byte PNG file signature.
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Maximum raw screenshot stream size accepted from libvirt (64 MiB — fits an uncompressed
/// 5K RGB24 frame while protecting `labd` from unbounded memory growth).
const MAX_RAW_SCREENSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum image width or height accepted when decoding PPM.
const MAX_DIMENSION: u32 = 16_384;

/// Chunk size used when reading from the libvirt screenshot stream.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Capture screen 0 of a running, Testlab-owned domain and return raw PNG bytes.
pub(crate) fn capture_blocking(inner: &Inner, conn: &Connect, name: &str) -> LabResult<Vec<u8>> {
    let dom = lookup_for(inner, conn, name, Access::Use)?;
    if class_of(inner, &dom, name)? != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so its screen can't be captured"),
            None,
        ));
    }
    if !is_active(&dom, name)? {
        return Err(not_running(name));
    }
    let stream = Stream::new(conn, 0)
        .map_err(|e| from_virt(&e, &format!("open a screenshot stream for '{name}'")))?;
    let mime = dom
        .screenshot(&stream, 0, 0)
        .map_err(|e| from_virt(&e, &format!("capture a screenshot of '{name}'")))?;

    let mut raw = Vec::new();
    let mut chunk = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        match stream.recv(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let n = n as usize;
                if raw.len().saturating_add(n) > MAX_RAW_SCREENSHOT_BYTES {
                    let _ = stream.abort();
                    return Err(LabError::backend(
                        format!(
                            "screenshot of '{name}' exceeded the {} MiB limit",
                            MAX_RAW_SCREENSHOT_BYTES >> 20
                        ),
                        None,
                    ));
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            Err(e) => {
                let _ = stream.abort();
                return Err(from_virt(
                    &e,
                    &format!("read screenshot data from '{name}'"),
                ));
            }
        }
    }
    stream
        .finish()
        .map_err(|e| from_virt(&e, &format!("finish the screenshot stream for '{name}'")))?;
    to_png(&raw, Some(&mime))
}

/// Convert raw screenshot bytes from libvirt (PNG or binary `P6` PPM) into a valid PNG image.
pub fn to_png(raw: &[u8], mime_hint: Option<&str>) -> LabResult<Vec<u8>> {
    if raw.starts_with(PNG_MAGIC) {
        return Ok(raw.to_vec());
    }
    if raw.starts_with(b"P6")
        && raw
            .get(2)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'#')
    {
        let (width, height, rgb) = parse_ppm_p6(raw)?;
        return encode_rgb8_png(width, height, &rgb);
    }
    let kind = mime_hint.unwrap_or("unknown");
    Err(LabError::backend(
        format!("unsupported screenshot format ({kind}) from the display backend"),
        Some("Expected PNG or binary PPM (P6) from libvirt."),
    ))
}

/// Parse a binary Netpbm `P6` image into `(width, height, rgb8_bytes)`.
fn parse_ppm_p6(raw: &[u8]) -> LabResult<(u32, u32, Vec<u8>)> {
    let mut pos = 2; // already matched "P6"
    let width = read_ppm_u32(raw, &mut pos, "width")?;
    let height = read_ppm_u32(raw, &mut pos, "height")?;
    let maxval = read_ppm_u32(raw, &mut pos, "maxval")?;

    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(LabError::backend(
            format!("invalid PPM screenshot dimensions {width}x{height}"),
            None,
        ));
    }
    if maxval == 0 || maxval > 65_535 {
        return Err(LabError::backend(
            format!("invalid PPM screenshot maxval {maxval}"),
            None,
        ));
    }
    // Netpbm specifies a single whitespace byte between maxval and binary raster data.
    if !raw.get(pos).is_some_and(u8::is_ascii_whitespace) {
        return Err(LabError::backend(
            "malformed PPM screenshot header (missing separator after maxval)",
            None,
        ));
    }
    pos += 1;

    let samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| LabError::backend("PPM screenshot dimensions overflow", None))?;
    let bytes_per_sample = if maxval > 255 { 2 } else { 1 };
    let needed = samples
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| LabError::backend("PPM screenshot byte size overflow", None))?;
    let pixels = raw.get(pos..).unwrap_or_default();
    if pixels.len() < needed {
        return Err(LabError::backend(
            format!(
                "truncated PPM screenshot payload (got {} bytes, expected {needed})",
                pixels.len()
            ),
            None,
        ));
    }
    let payload = &pixels[..needed];
    let rgb = match maxval.cmp(&255) {
        std::cmp::Ordering::Equal => payload.to_vec(),
        std::cmp::Ordering::Less => payload
            .iter()
            .map(|&v| ((u32::from(v) * 255 + maxval / 2) / maxval).min(255) as u8)
            .collect(),
        std::cmp::Ordering::Greater => payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                let v = u32::from(u16::from_be_bytes(*c));
                ((v * 255 + maxval / 2) / maxval).min(255) as u8
            })
            .collect(),
    };
    Ok((width, height, rgb))
}

fn skip_ppm_ws_and_comments(raw: &[u8], pos: &mut usize) {
    while let Some(&b) = raw.get(*pos) {
        if b.is_ascii_whitespace() {
            *pos += 1;
        } else if b == b'#' {
            while let Some(&c) = raw.get(*pos) {
                *pos += 1;
                if c == b'\n' {
                    break;
                }
            }
        } else {
            break;
        }
    }
}

fn read_ppm_u32(raw: &[u8], pos: &mut usize, field: &str) -> LabResult<u32> {
    skip_ppm_ws_and_comments(raw, pos);
    let start = *pos;
    while raw.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    if *pos == start {
        return Err(LabError::backend(
            format!("malformed PPM screenshot header (missing {field})"),
            None,
        ));
    }
    let s = std::str::from_utf8(&raw[start..*pos])
        .map_err(|_| LabError::backend(format!("invalid PPM {field}"), None))?;
    s.parse::<u32>()
        .map_err(|_| LabError::backend(format!("invalid PPM {field}: {s}"), None))
}

/// Encode 8-bit RGB raster data (`width * height * 3` bytes) into a standard PNG byte vector.
pub fn encode_rgb8_png(width: u32, height: u32, rgb: &[u8]) -> LabResult<Vec<u8>> {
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
    write_png_chunk(&mut out, *b"IHDR", &ihdr);
    write_png_chunk(&mut out, *b"IDAT", &idat);
    write_png_chunk(&mut out, *b"IEND", &[]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::ZlibDecoder;

    use super::*;

    /// Parse PNG chunks and verify every chunk's length and CRC32.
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
    fn ppm_p6_encodes_to_valid_png_with_roundtripped_pixels() {
        // 2x2 image with comments in the PPM header, plus a pixel starting with 0x20 (' ')
        // to make sure only the single separator byte after maxval is consumed.
        let pixels: [u8; 12] = [
            0x20, 0x00, 0xff, // (0,0)
            0x0a, 0x80, 0x40, // (1,0)
            0x11, 0x22, 0x33, // (0,1)
            0xfe, 0xdc, 0xba, // (1,1)
        ];
        let mut ppm = b"P6\n# QEMU screenshot\n2 2\n# maxval\n255\n".to_vec();
        ppm.extend_from_slice(&pixels);

        let png = to_png(&ppm, Some("image/x-portable-pixmap")).unwrap();
        let chunks = parse_chunks(&png);
        assert_eq!(chunks.len(), 3);
        assert_eq!(&chunks[0].0, b"IHDR");
        assert_eq!(&chunks[1].0, b"IDAT");
        assert_eq!(&chunks[2].0, b"IEND");
        assert!(chunks[2].1.is_empty());

        let ihdr = &chunks[0].1;
        assert_eq!(ihdr.len(), 13);
        assert_eq!(u32::from_be_bytes(ihdr[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(ihdr[4..8].try_into().unwrap()), 2);
        assert_eq!(&ihdr[8..13], &[8, 2, 0, 0, 0]);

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
    fn png_input_passes_through_unchanged() {
        let png = encode_rgb8_png(1, 1, &[10, 20, 30]).unwrap();
        let out = to_png(&png, Some("image/png")).unwrap();
        assert_eq!(out, png);
    }

    #[test]
    fn ppm_16bit_scales_to_rgb8() {
        let mut ppm = b"P6 1 1 65535\n".to_vec();
        ppm.extend_from_slice(&[0xff, 0xff, 0x00, 0x00, 0x80, 0x00]);
        let png = to_png(&ppm, None).unwrap();
        let chunks = parse_chunks(&png);
        let mut dec = ZlibDecoder::new(chunks[1].1.as_slice());
        let mut scanlines = Vec::new();
        dec.read_to_end(&mut scanlines).unwrap();
        assert_eq!(scanlines, vec![0, 255, 0, 128]);
    }

    #[test]
    fn rejects_truncated_or_unknown_formats() {
        assert!(to_png(b"P6\n2 2\n255\n\x00\x01", None).is_err());
        assert!(to_png(b"P6\n0 2\n255\n", None).is_err());
        assert!(to_png(b"GIF89a...", Some("image/gif")).is_err());
        assert!(to_png(b"", None).is_err());
    }
}
