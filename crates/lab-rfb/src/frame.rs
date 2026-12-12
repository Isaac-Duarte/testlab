//! RFB `PixelFormat` codec, raw rectangle unpacking to packed 8-bit RGB, and PNG encoding.

use super::RfbError;

/// RFB wire `PixelFormat` descriptor (16 bytes, RFC 6143 §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub depth: u8,
    pub big_endian: bool,
    pub true_color: bool,
    pub red_max: u16,
    pub green_max: u16,
    pub blue_max: u16,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

impl PixelFormat {
    /// Preferred 32-bit little-endian true-color `BGRA` (`0x00RRGGBB`, bytes `[B, G, R, X]`).
    pub const fn bgra32_le() -> Self {
        Self {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_color: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
        }
    }

    /// 32-bit little-endian true-color `RGBA` (`0x00BBGGRR`, bytes `[R, G, B, X]`).
    pub const fn rgba32_le() -> Self {
        Self {
            bits_per_pixel: 32,
            depth: 24,
            big_endian: false,
            true_color: true,
            red_max: 255,
            green_max: 255,
            blue_max: 255,
            red_shift: 0,
            green_shift: 8,
            blue_shift: 16,
        }
    }

    /// Bytes per pixel (`bits_per_pixel / 8`), validated to be `1`, `2`, `3`, or `4`.
    pub const fn bytes_per_pixel(self) -> Option<usize> {
        match self.bits_per_pixel {
            8 => Some(1),
            16 => Some(2),
            24 => Some(3),
            32 => Some(4),
            _ => None,
        }
    }

    /// Encode this `PixelFormat` into its 16-byte RFB wire representation.
    pub fn to_wire(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0] = self.bits_per_pixel;
        out[1] = self.depth;
        out[2] = u8::from(self.big_endian);
        out[3] = u8::from(self.true_color);
        out[4..6].copy_from_slice(&self.red_max.to_be_bytes());
        out[6..8].copy_from_slice(&self.green_max.to_be_bytes());
        out[8..10].copy_from_slice(&self.blue_max.to_be_bytes());
        out[10] = self.red_shift;
        out[11] = self.green_shift;
        out[12] = self.blue_shift;
        out
    }

    /// Decode a 16-byte RFB wire `PixelFormat`.
    pub fn from_wire(buf: &[u8; 16]) -> Self {
        Self {
            bits_per_pixel: buf[0],
            depth: buf[1],
            big_endian: buf[2] != 0,
            true_color: buf[3] != 0,
            red_max: u16::from_be_bytes([buf[4], buf[5]]),
            green_max: u16::from_be_bytes([buf[6], buf[7]]),
            blue_max: u16::from_be_bytes([buf[8], buf[9]]),
            red_shift: buf[10],
            green_shift: buf[11],
            blue_shift: buf[12],
        }
    }
}

/// Captured 8-bit RGB framebuffer (`width * height * 3` tightly packed row-major bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl RgbFrame {
    /// Encode this frame as a standard 8-bit true-color PNG using [`lab_core::png::encode_rgb8_png`].
    pub fn to_png(&self) -> Result<Vec<u8>, RfbError> {
        lab_core::png::encode_rgb8_png(self.width, self.height, &self.rgb)
            .map_err(|e| RfbError::Encode(e.to_string()))
    }
}

/// Rectangle coordinates inside an RFB framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Unpack a Raw-encoded RFB rectangle (`raw`) described by `pf` into a packed RGB8 framebuffer.
pub fn blit_raw_rect(
    dst_rgb: &mut [u8],
    fb_width: u16,
    fb_height: u16,
    rect: Rect,
    pf: PixelFormat,
    raw: &[u8],
) -> Result<(), RfbError> {
    if !pf.true_color {
        return Err(RfbError::Protocol(
            "indexed-colour RFB pixel formats are not supported".into(),
        ));
    }
    let Some(bpp) = pf.bytes_per_pixel() else {
        return Err(RfbError::Protocol(format!(
            "unsupported RFB bits_per_pixel {}",
            pf.bits_per_pixel
        )));
    };
    let fb_w = usize::from(fb_width);
    let fb_h = usize::from(fb_height);
    let rx = usize::from(rect.x);
    let ry = usize::from(rect.y);
    let rw = usize::from(rect.width);
    let rh = usize::from(rect.height);

    if rx.checked_add(rw).is_none_or(|end| end > fb_w)
        || ry.checked_add(rh).is_none_or(|end| end > fb_h)
    {
        return Err(RfbError::Protocol(format!(
            "RFB rectangle ({rx},{ry} {rw}x{rh}) exceeds framebuffer {fb_w}x{fb_h}"
        )));
    }
    let expected_raw = rw
        .checked_mul(rh)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or_else(|| RfbError::Protocol("RFB rectangle byte size overflow".into()))?;
    if raw.len() != expected_raw {
        return Err(RfbError::Protocol(format!(
            "RFB raw rectangle length {} != expected {expected_raw}",
            raw.len()
        )));
    }
    let expected_dst = fb_w
        .checked_mul(fb_h)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| RfbError::Protocol("RFB framebuffer RGB size overflow".into()))?;
    if dst_rgb.len() != expected_dst {
        return Err(RfbError::Protocol(format!(
            "RGB destination buffer length {} != expected {expected_dst}",
            dst_rgb.len()
        )));
    }
    if rw == 0 || rh == 0 {
        return Ok(());
    }

    // Fast path: 32bpp 8-bit channels on byte boundaries (covers BGRA, RGBA, ARGB, ABGR).
    if bpp == 4
        && pf.red_max == 255
        && pf.green_max == 255
        && pf.blue_max == 255
        && pf.red_shift.is_multiple_of(8)
        && pf.green_shift.is_multiple_of(8)
        && pf.blue_shift.is_multiple_of(8)
        && pf.red_shift < 32
        && pf.green_shift < 32
        && pf.blue_shift < 32
    {
        let idx = |shift: u8| -> usize {
            let byte = usize::from(shift / 8);
            if pf.big_endian { 3 - byte } else { byte }
        };
        let r_i = idx(pf.red_shift);
        let g_i = idx(pf.green_shift);
        let b_i = idx(pf.blue_shift);

        for row in 0..rh {
            let src_row = &raw[row * rw * 4..(row + 1) * rw * 4];
            let dst_start = ((ry + row) * fb_w + rx) * 3;
            let dst_row = &mut dst_rgb[dst_start..dst_start + rw * 3];
            for (src_px, dst_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
            {
                dst_px[0] = src_px[r_i];
                dst_px[1] = src_px[g_i];
                dst_px[2] = src_px[b_i];
            }
        }
        return Ok(());
    }

    // General true-color unpacking (e.g. 16-bit RGB565 or arbitrary shifts).
    for row in 0..rh {
        let src_row = &raw[row * rw * bpp..(row + 1) * rw * bpp];
        let dst_start = ((ry + row) * fb_w + rx) * 3;
        let dst_row = &mut dst_rgb[dst_start..dst_start + rw * 3];
        for (src_px, dst_px) in src_row
            .chunks_exact(bpp)
            .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
        {
            let val = read_pixel_u32(src_px, pf.big_endian);
            dst_px[0] = scale_channel(val, pf.red_shift, pf.red_max);
            dst_px[1] = scale_channel(val, pf.green_shift, pf.green_max);
            dst_px[2] = scale_channel(val, pf.blue_shift, pf.blue_max);
        }
    }
    Ok(())
}

fn read_pixel_u32(px: &[u8], big_endian: bool) -> u32 {
    match px.len() {
        1 => u32::from(px[0]),
        2 => {
            let b = [px[0], px[1]];
            u32::from(if big_endian {
                u16::from_be_bytes(b)
            } else {
                u16::from_le_bytes(b)
            })
        }
        3 => {
            if big_endian {
                (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2])
            } else {
                u32::from(px[0]) | (u32::from(px[1]) << 8) | (u32::from(px[2]) << 16)
            }
        }
        _ => {
            let b = [px[0], px[1], px[2], px[3]];
            if big_endian {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        }
    }
}

fn scale_channel(pixel: u32, shift: u8, max: u16) -> u8 {
    if max == 0 {
        return 0;
    }
    let raw = pixel.checked_shr(u32::from(shift)).unwrap_or(0) & u32::from(max);
    if max == 255 {
        return raw as u8;
    }
    ((raw * 255 + u32::from(max) / 2) / u32::from(max)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_format_wire_roundtrip() {
        let pf = PixelFormat::bgra32_le();
        let wire = pf.to_wire();
        assert_eq!(PixelFormat::from_wire(&wire), pf);
    }

    #[test]
    fn blits_bgra_rgba_and_rgb565_rects_accurately() {
        // 2x1 BGRA32 LE: pixel 0 = RGB(0x11, 0x22, 0x33), pixel 1 = RGB(0xAA, 0xBB, 0xCC).
        let raw_bgra = [0x33, 0x22, 0x11, 0xff, 0xcc, 0xbb, 0xaa, 0x00];
        let mut rgb = vec![0u8; 2 * 3];
        blit_raw_rect(
            &mut rgb,
            2,
            1,
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            },
            PixelFormat::bgra32_le(),
            &raw_bgra,
        )
        .unwrap();
        assert_eq!(rgb, vec![0x11, 0x22, 0x33, 0xaa, 0xbb, 0xcc]);

        // 2x1 RGBA32 LE.
        let raw_rgba = [0x11, 0x22, 0x33, 0xff, 0xaa, 0xbb, 0xcc, 0xff];
        let mut rgb2 = vec![0u8; 2 * 3];
        blit_raw_rect(
            &mut rgb2,
            2,
            1,
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            },
            PixelFormat::rgba32_le(),
            &raw_rgba,
        )
        .unwrap();
        assert_eq!(rgb2, vec![0x11, 0x22, 0x33, 0xaa, 0xbb, 0xcc]);

        // 1x1 RGB565 LE pure red (R=31, G=0, B=0 -> 0xF800).
        let pf565 = PixelFormat {
            bits_per_pixel: 16,
            depth: 16,
            big_endian: false,
            true_color: true,
            red_max: 31,
            green_max: 63,
            blue_max: 31,
            red_shift: 11,
            green_shift: 5,
            blue_shift: 0,
        };
        let mut rgb3 = vec![0u8; 3];
        blit_raw_rect(
            &mut rgb3,
            1,
            1,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            pf565,
            &0xf800u16.to_le_bytes(),
        )
        .unwrap();
        assert_eq!(rgb3, vec![255, 0, 0]);
    }

    #[test]
    fn rejects_out_of_bounds_rect() {
        let mut rgb = vec![0u8; 4 * 4 * 3];
        let err = blit_raw_rect(
            &mut rgb,
            4,
            4,
            Rect {
                x: 3,
                y: 0,
                width: 2,
                height: 1,
            },
            PixelFormat::bgra32_le(),
            &[0u8; 8],
        )
        .unwrap_err();
        assert!(matches!(err, RfbError::Protocol(_)));
    }
}
