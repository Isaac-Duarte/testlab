//! Mouse input primitives, PNG dimension parsing, and USB tablet coordinate scaling.
//!
//! QEMU's virtual USB tablet (`<input type='tablet' bus='usb'/>`) accepts absolute coordinates in
//! `0..=32767` along each axis via QMP `input-send-event`. [`png_dimensions`] extracts the live
//! framebuffer width and height from a PNG `IHDR` header so pixel coordinates map accurately.

use serde::{Deserialize, Serialize};

use crate::png::PNG_MAGIC;
use crate::{LabError, LabResult};

/// Maximum absolute coordinate accepted by QEMU's virtual USB tablet (`0x7fff`).
pub const TABLET_MAX: u32 = 32_767;

/// Low-level pointer button or scroll wheel event for [`crate::CuaProvider::send_mouse_sequence`].
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, ts_rs::TS, utoipa::ToSchema,
)]
#[ts(export, export_to = "../../../web/src/lib/api/types/")]
#[serde(rename_all = "kebab-case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
}

impl MouseButton {
    /// QEMU QMP `InputButton` string name.
    pub const fn qmp_name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
            Self::WheelUp => "wheel-up",
            Self::WheelDown => "wheel-down",
            Self::WheelLeft => "wheel-left",
            Self::WheelRight => "wheel-right",
        }
    }
}

/// Low-level input event delivered to a running machine's virtual pointer device.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MouseInputEvent {
    /// Move the virtual USB tablet pointer to absolute coordinates in `0..=32767`.
    AbsMove { x: u32, y: u32 },
    /// Press (`down = true`) or release (`down = false`) a mouse button or scroll wheel tick.
    Button { button: MouseButton, down: bool },
}

/// Extract `(width, height)` in pixels from a PNG's `IHDR` chunk.
///
/// Returns `None` if `png` is truncated, lacks the PNG signature or `IHDR` header, or has zero
/// width or height.
pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 {
        return None;
    }
    if &png[0..8] != PNG_MAGIC || &png[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

/// Linearly scale a pixel coordinate `0..max_dim` into QEMU USB tablet space `0..=32767`.
///
/// Rejects `max_dim == 0` or out-of-bounds `coord >= max_dim` with [`LabError::Invalid`].
pub fn scale_to_tablet(coord: u32, max_dim: u32) -> LabResult<u32> {
    if max_dim == 0 {
        return Err(LabError::invalid(
            "Screen dimension must be at least 1 pixel",
            None,
        ));
    }
    if coord >= max_dim {
        return Err(LabError::invalid(
            format!("Coordinate {coord} is outside screen dimension 0..{max_dim}"),
            Some("Pass pixel coordinates strictly within the screenshot's width and height."),
        ));
    }
    if max_dim == 1 {
        return Ok(0);
    }
    let denom = u64::from(max_dim - 1);
    let scaled = (u64::from(coord) * u64::from(TABLET_MAX) + denom / 2) / denom;
    Ok((scaled as u32).min(TABLET_MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_dimensions_parses_valid_ihdr_and_rejects_bad_headers() {
        let mut png = Vec::new();
        png.extend_from_slice(PNG_MAGIC);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), Some((1280, 800)));

        // Truncated
        assert_eq!(png_dimensions(&png[..20]), None);
        // Bad magic
        let mut bad_magic = png.clone();
        bad_magic[0] = 0;
        assert_eq!(png_dimensions(&bad_magic), None);
        // Zero dimension
        let mut zero_w = png;
        zero_w[16..20].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(png_dimensions(&zero_w), None);
    }

    #[test]
    fn scale_to_tablet_maps_endpoints_and_rejects_out_of_bounds() {
        assert_eq!(scale_to_tablet(0, 1280).unwrap(), 0);
        assert_eq!(scale_to_tablet(1279, 1280).unwrap(), TABLET_MAX);
        assert_eq!(scale_to_tablet(0, 1).unwrap(), 0);
        // Midpoint of 1280px screen is within 15 units of half of 32767.
        let mid = scale_to_tablet(640, 1280).unwrap();
        assert!((16_380..=16_410).contains(&mid), "got {mid}");

        assert_eq!(scale_to_tablet(0, 0).unwrap_err().code(), "invalid");
        assert_eq!(scale_to_tablet(1280, 1280).unwrap_err().code(), "invalid");
        assert_eq!(scale_to_tablet(2000, 1280).unwrap_err().code(), "invalid");
    }
}
