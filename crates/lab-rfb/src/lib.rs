//! Pure-Rust loopback RFB 3.8 (VNC) client, HID input injector, and visual-settle frame differ
//! shared by Testlab worker crates (`lab-tart` and `lab-libvirt`).
//!
//! Never linked into `labd` (ADR-0007 / ADR-0009): all loopback VNC connections and frame diffing
//! run strictly on worker nodes.
//!
//! Security & safety invariants:
//! - Strictly loopback-only dialing (`127.0.0.1` / `::1`) via [`RfbClient::connect_loopback`].
//! - Zero `unsafe` code (`#![forbid(unsafe_code)]`).
//! - Held-modifier and button tracking with both async [`RfbClient::release_all_inputs`] and
//!   non-blocking `Drop` RAII release so dropped or cancelled sessions never leave stuck keys.

#![forbid(unsafe_code)]

pub mod act;
pub mod auth;
pub mod client;
pub mod diff;
pub mod frame;
pub mod keysym;
pub mod pool;

use std::net::SocketAddr;
use std::time::Duration;

use lab_core::LabError;

pub use act::{
    ActStepsOutcome, RfbActSession, encode_act_png, encode_act_rgb_frame, execute_guest_act_steps,
    execute_guest_act_with_rfb_session, step_needs_geometry,
};
pub use auth::{SecurityType, vnc_des_decrypt_challenge, vnc_des_encrypt_challenge};
pub use client::{DEFAULT_RFB_IO_TIMEOUT, RfbClient};
pub use diff::{
    DEFAULT_PIXEL_DELTA_THRESHOLD, FrameDiff, dhash_hamming_distance, dhash64, dhash64_hex,
    diff_frames, format_dhash64, wait_for_visual_settle, wait_for_visual_settle_from,
};
pub use frame::{PixelFormat, Rect, RgbFrame, blit_raw_rect};
pub use keysym::{chord_to_keysyms, evdev_to_keysym, is_modifier_evdev, unicode_to_keysym};
pub use pool::RfbSessionPool;

/// RFB 3.8 protocol banner (`"RFB 003.008\n"`).
pub const RFB_VERSION_3_8: &[u8; 12] = b"RFB 003.008\n";
/// RFB 3.7 protocol banner (`"RFB 003.007\n"`).
pub const RFB_VERSION_3_7: &[u8; 12] = b"RFB 003.007\n";
/// RFB 3.3 protocol banner (`"RFB 003.003\n"`).
pub const RFB_VERSION_3_3: &[u8; 12] = b"RFB 003.003\n";

/// Maximum framebuffer width or height accepted from a server (`8192` px) to prevent OOM.
pub const MAX_FRAMEBUFFER_DIM: u16 = 8192;
/// Maximum `ServerInit` desktop name length accepted (`64 KiB`).
pub const MAX_DESKTOP_NAME_LEN: usize = 64 * 1024;
/// Maximum `ServerCutText` payload length drained from a server (`16 MiB`).
pub const MAX_SERVER_CUT_TEXT_LEN: usize = 16 * 1024 * 1024;

/// RFB pointer button bitmask constants (RFC 6143 §7.5.5).
pub mod button_mask {
    /// Left mouse button (button 1).
    pub const LEFT: u8 = 1 << 0;
    /// Middle mouse button (button 2).
    pub const MIDDLE: u8 = 1 << 1;
    /// Right mouse button (button 3).
    pub const RIGHT: u8 = 1 << 2;
    /// Scroll wheel up (button 4).
    pub const WHEEL_UP: u8 = 1 << 3;
    /// Scroll wheel down (button 5).
    pub const WHEEL_DOWN: u8 = 1 << 4;
    /// Scroll wheel left / horizontal negative (button 6).
    pub const WHEEL_LEFT: u8 = 1 << 5;
    /// Scroll wheel right / horizontal positive (button 7).
    pub const WHEEL_RIGHT: u8 = 1 << 6;
}

/// Primary mouse button selector for high-level [`RfbMouseAction`] calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfbMouseButton {
    Left,
    Middle,
    Right,
}

impl RfbMouseButton {
    /// Corresponding RFB `PointerEvent` button bitmask bit.
    pub const fn mask(self) -> u8 {
        match self {
            Self::Left => button_mask::LEFT,
            Self::Middle => button_mask::MIDDLE,
            Self::Right => button_mask::RIGHT,
        }
    }
}

/// One explicit X11 keysym press or release event for [`RfbClient::send_key_events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RfbKeyEvent {
    pub keysym: u32,
    pub down: bool,
}

/// Tracked RFB pointer coordinates (clamped pixel space) and currently pressed button bitmask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RfbPointerState {
    pub x: u16,
    pub y: u16,
    pub button_mask: u8,
}

/// High-level pixel-space pointer actions supported directly by [`RfbClient::send_mouse_action`].
///
/// Coordinates are automatically clamped to `0..framebuffer_width` and `0..framebuffer_height`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RfbMouseAction {
    /// Move the cursor to `(x, y)` without changing held buttons.
    Move { x: u32, y: u32 },
    /// Move to `(x, y)` and press+release `button` with `hold` dwell.
    Click {
        x: u32,
        y: u32,
        button: RfbMouseButton,
        hold: Duration,
    },
    /// Move to `(x, y)` and double-click the left button.
    DoubleClick {
        x: u32,
        y: u32,
        hold: Duration,
        gap: Duration,
    },
    /// Move to `(x, y)` and triple-click the left button.
    TripleClick {
        x: u32,
        y: u32,
        hold: Duration,
        gap: Duration,
    },
    /// Move to `(x, y)` and press+release the right button.
    RightClick { x: u32, y: u32, hold: Duration },
    /// Move to `(x, y)` and press+release the middle button.
    MiddleClick { x: u32, y: u32, hold: Duration },
    /// Move to `(x, y)` and press `button` without releasing.
    ButtonDown {
        x: u32,
        y: u32,
        button: RfbMouseButton,
    },
    /// Move to `(x, y)` and release `button`.
    ButtonUp {
        x: u32,
        y: u32,
        button: RfbMouseButton,
    },
    /// Smooth interpolated drag from `(from_x, from_y)` to `(to_x, to_y)` with dwell + release.
    Drag {
        from_x: u32,
        from_y: u32,
        to_x: u32,
        to_y: u32,
        button: RfbMouseButton,
        steps: u32,
        dwell: Duration,
        step_delay: Duration,
        release_dwell: Duration,
    },
    /// Scroll vertically (`delta_y`: positive = up, negative = down) and/or horizontally
    /// (`delta_x`: positive = right, negative = left) at `(x, y)` via RFB buttons 4–7.
    Scroll {
        x: u32,
        y: u32,
        delta_y: i32,
        delta_x: i32,
        step_delay: Duration,
    },
}

/// Errors returned by [`RfbClient`] and its helpers.
#[derive(Debug)]
pub enum RfbError {
    /// Refused to dial a non-loopback address (SSRF protection).
    NonLoopback(SocketAddr),
    /// Timed out connecting or waiting for an RFB server reply.
    Timeout(String),
    /// Underlying TCP read/write error (retryable on a stale cached connection).
    Io(std::io::Error),
    /// Server rejected authentication or offered no supported security type.
    AuthFailed(String),
    /// Malformed or unsupported RFB protocol frame.
    Protocol(String),
    /// Caller supplied an invalid input (e.g. unmapped evdev keycode).
    InvalidInput(String),
    /// PNG encoding failed.
    Encode(String),
}

impl std::fmt::Display for RfbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonLoopback(addr) => {
                write!(f, "refusing to dial non-loopback RFB address {addr}")
            }
            Self::Timeout(msg) => write!(f, "RFB operation timed out: {msg}"),
            Self::Io(e) => write!(f, "RFB I/O error: {e}"),
            Self::AuthFailed(msg) => write!(f, "RFB authentication failed: {msg}"),
            Self::Protocol(msg) => write!(f, "RFB protocol error: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid RFB input: {msg}"),
            Self::Encode(msg) => write!(f, "PNG encoding failed: {msg}"),
        }
    }
}

impl std::error::Error for RfbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for RfbError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl RfbError {
    /// Whether this error indicates a broken, timed-out, or desynchronized transport where
    /// evicting and reconnecting a cached RFB session may succeed.
    pub const fn is_transport_error(&self) -> bool {
        matches!(self, Self::Io(_) | Self::Timeout(_) | Self::Protocol(_))
    }

    /// Map into a [`LabError`] preserving invalid-input vs timeout vs backend semantics.
    pub fn into_lab_error(self) -> LabError {
        match self {
            Self::NonLoopback(addr) => LabError::invalid(
                format!("Refusing to dial non-loopback RFB address {addr}"),
                None,
            ),
            Self::InvalidInput(msg) => LabError::invalid(msg, None),
            Self::Timeout(msg) => {
                LabError::backend(format!("RFB operation timed out: {msg}"), None)
            }
            Self::AuthFailed(msg) => LabError::backend(
                format!("VNC authentication failed: {msg}"),
                Some("Restart the VM or check `vnc_mode` (`experimental` uses standard RFB auth)."),
            ),
            Self::Io(e) => LabError::backend(format!("RFB I/O error: {e}"), None),
            Self::Protocol(msg) => LabError::backend(format!("RFB protocol error: {msg}"), None),
            Self::Encode(msg) => LabError::backend(format!("Screenshot encode error: {msg}"), None),
        }
    }
}
