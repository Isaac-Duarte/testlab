//! Async loopback RFB 3.8 TCP client for framebuffer capture and HID input injection.

mod handshake;
mod keyboard;
mod pointer;

#[cfg(test)]
mod tests;

use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;

use self::handshake::validate_dimensions;
use super::frame::{PixelFormat, Rect, RgbFrame, blit_raw_rect};
use super::{MAX_SERVER_CUT_TEXT_LEN, RfbError, RfbPointerState};

pub use keyboard::encode_key_event;
pub use pointer::{encode_pointer_event, mouse_button_to_rfb_bit, tablet_to_pixel};

// Client-to-server RFB message types (RFC 6143 §7.5).
pub(super) const MSG_SET_PIXEL_FORMAT: u8 = 0;
pub(super) const MSG_SET_ENCODINGS: u8 = 2;
pub(super) const MSG_FRAMEBUFFER_UPDATE_REQUEST: u8 = 3;
pub(super) const MSG_KEY_EVENT: u8 = 4;
pub(super) const MSG_POINTER_EVENT: u8 = 5;

// Server-to-client RFB message types (RFC 6143 §7.6).
const SRV_FRAMEBUFFER_UPDATE: u8 = 0;
const SRV_SET_COLOUR_MAP_ENTRIES: u8 = 1;
const SRV_BELL: u8 = 2;
const SRV_SERVER_CUT_TEXT: u8 = 3;

// RFB encodings (RFC 6143 §7.7 / §7.8).
pub(super) const ENCODING_RAW: i32 = 0;
pub(super) const ENCODING_DESKTOP_SIZE: i32 = -223;

/// Default per-operation RFB I/O timeout.
pub const DEFAULT_RFB_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Pure-Rust loopback RFB 3.8 client with held-modifier & mouse button RAII cleanup.
pub struct RfbClient {
    pub(super) reader: BufReader<TcpStream>,
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) pixel_format: PixelFormat,
    pub(super) desktop_name: String,
    pub(super) io_timeout: Duration,
    pub(super) pointer_state: RfbPointerState,
    pub(super) held_keysyms: Vec<u32>,
}

impl std::fmt::Debug for RfbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RfbClient")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("desktop_name", &self.desktop_name)
            .field("pointer_state", &self.pointer_state)
            .field("held_keys_count", &self.held_keysyms.len())
            .finish_non_exhaustive()
    }
}

impl RfbClient {
    /// Current framebuffer dimensions `(width, height)` in pixels.
    pub const fn framebuffer_dimensions(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    /// Server-advertised desktop name from `ServerInit`.
    pub fn desktop_name(&self) -> &str {
        &self.desktop_name
    }

    /// Active wire [`PixelFormat`] requested from the server.
    pub const fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    /// Last sent pointer coordinates and button bitmask.
    pub const fn pointer_state(&self) -> RfbPointerState {
        self.pointer_state
    }

    /// Currently held X11 keysyms (pressed without a matching release yet).
    pub fn held_keysyms(&self) -> &[u32] {
        &self.held_keysyms
    }

    /// Override per-operation I/O timeout.
    pub const fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout;
    }

    /// Capture one complete framebuffer via non-incremental `FramebufferUpdateRequest` (Raw
    /// encoding) and return tightly packed 8-bit RGB raster data.
    pub async fn capture_rgb_frame(&mut self) -> Result<RgbFrame, RfbError> {
        let timeout = self.io_timeout;
        tokio::time::timeout(timeout, self.capture_rgb_frame_inner())
            .await
            .map_err(|_| RfbError::Timeout("waiting for RFB FramebufferUpdate".into()))?
    }

    async fn capture_rgb_frame_inner(&mut self) -> Result<RgbFrame, RfbError> {
        self.send_framebuffer_update_request(false).await?;

        let mut fb_w = self.width;
        let mut fb_h = self.height;
        let mut rgb = alloc_rgb_buffer(fb_w, fb_h)?;
        let mut coverage = PixelCoverage::new(fb_w, fb_h);
        let Some(bpp) = self.pixel_format.bytes_per_pixel() else {
            return Err(RfbError::Protocol("invalid client pixel format".into()));
        };

        loop {
            let msg_type = self.reader.read_u8().await?;
            match msg_type {
                SRV_FRAMEBUFFER_UPDATE => {
                    let _pad = self.reader.read_u8().await?;
                    let rect_count = self.reader.read_u16().await?;
                    let mut resized = false;

                    for _ in 0..rect_count {
                        let x = self.reader.read_u16().await?;
                        let y = self.reader.read_u16().await?;
                        let w = self.reader.read_u16().await?;
                        let h = self.reader.read_u16().await?;
                        let encoding = self.reader.read_i32().await?;

                        match encoding {
                            ENCODING_RAW => {
                                if x.checked_add(w).is_none_or(|end| end > fb_w)
                                    || y.checked_add(h).is_none_or(|end| end > fb_h)
                                {
                                    return Err(RfbError::Protocol(format!(
                                        "RFB rectangle ({x},{y} {w}x{h}) exceeds framebuffer {fb_w}x{fb_h}"
                                    )));
                                }
                                let byte_len = usize::from(w)
                                    .checked_mul(usize::from(h))
                                    .and_then(|n| n.checked_mul(bpp))
                                    .ok_or_else(|| {
                                        RfbError::Protocol("RFB raw rect size overflow".into())
                                    })?;
                                let mut raw = vec![0u8; byte_len];
                                self.reader.read_exact(&mut raw).await?;
                                let rect = Rect {
                                    x,
                                    y,
                                    width: w,
                                    height: h,
                                };
                                blit_raw_rect(&mut rgb, fb_w, fb_h, rect, self.pixel_format, &raw)?;
                                coverage.mark_rect(rect);
                            }
                            ENCODING_DESKTOP_SIZE => {
                                validate_dimensions(w, h)?;
                                self.width = w;
                                self.height = h;
                                fb_w = w;
                                fb_h = h;
                                rgb = alloc_rgb_buffer(fb_w, fb_h)?;
                                coverage = PixelCoverage::new(fb_w, fb_h);
                                resized = true;
                            }
                            other => {
                                return Err(RfbError::Protocol(format!(
                                    "server sent unrequested RFB encoding {other}"
                                )));
                            }
                        }
                    }

                    if resized {
                        self.send_framebuffer_update_request(false).await?;
                        continue;
                    }
                    if coverage.is_complete() {
                        return Ok(RgbFrame {
                            width: u32::from(fb_w),
                            height: u32::from(fb_h),
                            rgb,
                        });
                    }
                }
                SRV_SET_COLOUR_MAP_ENTRIES => {
                    let _pad = self.reader.read_u8().await?;
                    let _first = self.reader.read_u16().await?;
                    let count = usize::from(self.reader.read_u16().await?);
                    drain_exact(&mut self.reader, count * 6).await?;
                }
                SRV_BELL => {}
                SRV_SERVER_CUT_TEXT => {
                    let mut pad = [0u8; 3];
                    self.reader.read_exact(&mut pad).await?;
                    let len = self.reader.read_u32().await? as usize;
                    if len > MAX_SERVER_CUT_TEXT_LEN {
                        return Err(RfbError::Protocol(format!(
                            "ServerCutText length {len} exceeds cap {MAX_SERVER_CUT_TEXT_LEN}"
                        )));
                    }
                    drain_exact(&mut self.reader, len).await?;
                }
                other => {
                    return Err(RfbError::Protocol(format!(
                        "unexpected RFB server message type {other}"
                    )));
                }
            }
        }
    }

    /// Capture one complete framebuffer and encode it as a standard 8-bit RGB PNG.
    pub async fn capture_png(&mut self) -> Result<Vec<u8>, RfbError> {
        let frame = self.capture_rgb_frame().await?;
        frame.to_png()
    }

    async fn send_framebuffer_update_request(&mut self, incremental: bool) -> Result<(), RfbError> {
        let mut req = [0u8; 10];
        req[0] = MSG_FRAMEBUFFER_UPDATE_REQUEST;
        req[1] = u8::from(incremental);
        req[2..4].copy_from_slice(&0u16.to_be_bytes());
        req[4..6].copy_from_slice(&0u16.to_be_bytes());
        req[6..8].copy_from_slice(&self.width.to_be_bytes());
        req[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.write_and_flush(&req).await
    }

    pub(super) async fn write_and_flush(&mut self, data: &[u8]) -> Result<(), RfbError> {
        let timeout = self.io_timeout;
        let stream = self.reader.get_mut();
        tokio::time::timeout(timeout, async {
            stream.write_all(data).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| RfbError::Timeout("writing RFB message".into()))??;
        Ok(())
    }
}

fn alloc_rgb_buffer(width: u16, height: u16) -> Result<Vec<u8>, RfbError> {
    let bytes = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| RfbError::Protocol("RFB framebuffer RGB buffer overflow".into()))?;
    Ok(vec![0u8; bytes])
}

async fn drain_exact(
    reader: &mut BufReader<TcpStream>,
    mut remaining: usize,
) -> Result<(), RfbError> {
    let mut scratch = [0u8; 4096];
    while remaining > 0 {
        let take = remaining.min(scratch.len());
        reader.read_exact(&mut scratch[..take]).await?;
        remaining -= take;
    }
    Ok(())
}

/// Tracks full-framebuffer pixel coverage across one or more tiled `FramebufferUpdate` rectangles.
struct PixelCoverage {
    width: usize,
    height: usize,
    total_pixels: usize,
    covered_pixels: usize,
    full: bool,
    /// Lazily allocated bitset used only when a server splits the frame into multiple tiles.
    bits: Vec<u64>,
}

impl PixelCoverage {
    fn new(width: u16, height: u16) -> Self {
        let w = usize::from(width);
        let h = usize::from(height);
        Self {
            width: w,
            height: h,
            total_pixels: w * h,
            covered_pixels: 0,
            full: false,
            bits: Vec::new(),
        }
    }

    const fn is_complete(&self) -> bool {
        self.full || self.covered_pixels >= self.total_pixels
    }

    fn mark_rect(&mut self, rect: Rect) {
        if self.full || rect.width == 0 || rect.height == 0 {
            return;
        }
        let rx = usize::from(rect.x);
        let ry = usize::from(rect.y);
        let rw = usize::from(rect.width);
        let rh = usize::from(rect.height);
        if rx == 0 && ry == 0 && rw == self.width && rh == self.height {
            self.full = true;
            self.covered_pixels = self.total_pixels;
            return;
        }
        if self.bits.is_empty() {
            self.bits = vec![0u64; self.total_pixels.div_ceil(64)];
        }
        for row in ry..ry + rh {
            let base = row * self.width + rx;
            for col in 0..rw {
                let idx = base + col;
                let word = idx / 64;
                let mask = 1u64 << (idx % 64);
                if (self.bits[word] & mask) == 0 {
                    self.bits[word] |= mask;
                    self.covered_pixels += 1;
                }
            }
        }
    }
}
