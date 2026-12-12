//! Batched input sequencing, key actions, Unicode typing modes, and display geometry contracts.

use serde::{Deserialize, Serialize};

use crate::MouseInputEvent;

api_type! {
    /// How a keyboard chord or key step is delivered to the virtual keyboard.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum KeyAction {
        /// Press and release the chord atomically (default).
        #[default]
        Press,
        /// Press and keep the key(s) held down until a matching [`Self::Up`] or `release_all`.
        Down,
        /// Release previously held key(s).
        Up,
        /// Press, hold for `hold_ms` milliseconds, then release.
        Hold {
            /// Hold duration in milliseconds.
            hold_ms: u32,
        },
    }

    /// Strategy for typing text in [`crate::SendKeysRequest::text`] and [`crate::GuestActStep::Type`].
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum UnicodeMode {
        /// Direct US QWERTY evdev keycode synthesis (printable ASCII only; default).
        #[default]
        Ascii,
        /// Save guest clipboard, write text, paste, and restore the prior clipboard contents.
        Clipboard,
        /// Use direct keycodes for short printable ASCII and clipboard paste for non-ASCII or long text.
        Auto,
    }

    /// Authoritative framebuffer and logical display geometry for a running machine.
    #[derive(Copy)]
    pub struct DisplayGeometry {
        /// Physical framebuffer width in pixels.
        pub width: u32,
        /// Physical framebuffer height in pixels.
        pub height: u32,
        /// Logical (`1x`) coordinate-space width in pixels.
        pub logical_width: u32,
        /// Logical (`1x`) coordinate-space height in pixels.
        pub logical_height: u32,
        /// Physical-to-logical pixel scale factor (e.g. `1.0` standard, `2.0` Retina/`HiDPI`).
        pub scale_factor: f32,
    }
}

impl DisplayGeometry {
    /// Construct a `1x` display geometry where physical and logical dimensions match.
    #[must_use]
    pub const fn from_physical(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            logical_width: width,
            logical_height: height,
            scale_factor: 1.0,
        }
    }

    /// Construct a display geometry from physical dimensions and an explicit scale factor.
    #[must_use]
    pub fn from_physical_with_scale(width: u32, height: u32, scale_factor: f32) -> Self {
        let scale = if scale_factor.is_finite() && (0.1..=16.0).contains(&scale_factor) {
            scale_factor
        } else {
            1.0
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scale is bounded in 0.1..=16.0 and output is clamped to u32::MAX"
        )]
        let logical_width = if width == 0 {
            0
        } else {
            (f64::from(width) / f64::from(scale))
                .round()
                .clamp(1.0, f64::from(u32::MAX)) as u32
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scale is bounded in 0.1..=16.0 and output is clamped to u32::MAX"
        )]
        let logical_height = if height == 0 {
            0
        } else {
            (f64::from(height) / f64::from(scale))
                .round()
                .clamp(1.0, f64::from(u32::MAX)) as u32
        };
        Self {
            width,
            height,
            logical_width,
            logical_height,
            scale_factor: scale,
        }
    }
}

/// One step in a batched node-side keyboard input sequence ([`crate::CuaProvider::send_key_sequence`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyChordStep {
    /// Simultaneous Linux evdev keycodes (`VIR_KEYCODE_SET_LINUX`) for this step.
    pub keycodes: Vec<u32>,
    /// Key press/down/up/hold behavior (defaults to [`KeyAction::Press`]).
    #[serde(default)]
    pub action: KeyAction,
    /// Optional pause in milliseconds after this step before the next step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u32>,
}

impl KeyChordStep {
    /// Construct an atomic press-and-release step for `keycodes`.
    #[must_use]
    pub const fn press(keycodes: Vec<u32>) -> Self {
        Self {
            keycodes,
            action: KeyAction::Press,
            delay_ms: None,
        }
    }
}

/// One step in a batched node-side pointer input sequence ([`crate::CuaProvider::send_mouse_sequence`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MouseStep {
    /// Atomic batch of virtual pointer events emitted in this step.
    pub events: Vec<MouseInputEvent>,
    /// Optional dwell duration in milliseconds after emitting `events` before the next step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dwell_ms: Option<u32>,
}

impl MouseStep {
    /// Construct a pointer step with an optional post-step dwell duration in milliseconds.
    #[must_use]
    pub const fn new(events: Vec<MouseInputEvent>, dwell_ms: Option<u32>) -> Self {
        Self { events, dwell_ms }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_action_and_unicode_mode_serde_round_trip() {
        for (action, expected) in [
            (KeyAction::Press, r#""press""#),
            (KeyAction::Down, r#""down""#),
            (KeyAction::Up, r#""up""#),
            (
                KeyAction::Hold { hold_ms: 250 },
                r#"{"hold":{"hold_ms":250}}"#,
            ),
        ] {
            let json = serde_json::to_string(&action).unwrap();
            assert_eq!(json, expected);
            let decoded: KeyAction = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, action);
        }

        for (mode, expected) in [
            (UnicodeMode::Ascii, r#""ascii""#),
            (UnicodeMode::Clipboard, r#""clipboard""#),
            (UnicodeMode::Auto, r#""auto""#),
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, expected);
            assert_eq!(serde_json::from_str::<UnicodeMode>(&json).unwrap(), mode);
        }
    }

    #[test]
    fn display_geometry_computes_logical_dimensions_from_scale() {
        let std = DisplayGeometry::from_physical(1280, 800);
        assert_eq!(std.logical_width, 1280);
        assert_eq!(std.logical_height, 800);
        assert!((std.scale_factor - 1.0).abs() < f32::EPSILON);

        let retina = DisplayGeometry::from_physical_with_scale(2880, 1800, 2.0);
        assert_eq!(retina.logical_width, 1440);
        assert_eq!(retina.logical_height, 900);
        assert!((retina.scale_factor - 2.0).abs() < f32::EPSILON);

        // Non-positive, non-finite, or subnormal scale safely falls back to 1.0 without overflow.
        for bad_scale in [0.0, -2.0, f32::NAN, f32::INFINITY, 1e-38, 100.0] {
            let bad = DisplayGeometry::from_physical_with_scale(1920, 1080, bad_scale);
            assert_eq!(bad.logical_width, 1920, "scale={bad_scale}");
            assert_eq!(bad.logical_height, 1080, "scale={bad_scale}");
            assert!((bad.scale_factor - 1.0).abs() < f32::EPSILON);
        }

        // 0x0 displays keep logical dimensions at 0x0 (matching from_physical).
        let zero = DisplayGeometry::from_physical_with_scale(0, 0, 2.0);
        assert_eq!((zero.logical_width, zero.logical_height), (0, 0));
    }
}
