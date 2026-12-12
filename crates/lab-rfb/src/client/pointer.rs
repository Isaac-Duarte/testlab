//! RFB pointer / mouse input injection, coordinate scaling, and wire encoding.

use std::time::Duration;

use lab_core::mouse::TABLET_MAX;
use lab_core::{MouseButton, MouseInputEvent, MouseStep};

use super::{MSG_POINTER_EVENT, RfbClient};
use crate::{RfbError, RfbMouseAction, RfbPointerState, button_mask};

/// Maximum scroll wheel ticks accepted per axis in a single [`RfbMouseAction::Scroll`].
pub(super) const MAX_SCROLL_TICKS: u32 = 1_000;

/// Maximum interpolation steps accepted in a single [`RfbMouseAction::Drag`].
pub(super) const MAX_DRAG_STEPS: u32 = 1_000;

impl RfbClient {
    /// Send a single raw RFB `PointerEvent` (type 5) with `(x, y)` clamped to the framebuffer.
    pub async fn send_pointer_event(
        &mut self,
        button_mask_bits: u8,
        x: u16,
        y: u16,
    ) -> Result<(), RfbError> {
        let (cx, cy) = self.clamp_coords(u32::from(x), u32::from(y));
        let frame = encode_pointer_event(button_mask_bits, cx, cy);
        self.write_and_flush(&frame).await?;
        self.pointer_state = RfbPointerState {
            x: cx,
            y: cy,
            button_mask: button_mask_bits,
        };
        Ok(())
    }

    /// Deliver a batch of [`MouseInputEvent`]s (`0..=32767` tablet space and mouse buttons / wheel
    /// ticks) as RFB `PointerEvent` wire frames, preserving pointer position and button state across
    /// calls.
    pub async fn send_mouse_events(&mut self, events: &[MouseInputEvent]) -> Result<(), RfbError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut state = self.pointer_state;
        let mut buf = Vec::with_capacity(events.len() * 6);
        for ev in events {
            match *ev {
                MouseInputEvent::AbsMove { x, y } => {
                    state.x = tablet_to_pixel(x, self.width);
                    state.y = tablet_to_pixel(y, self.height);
                }
                MouseInputEvent::Button { button, down } => {
                    let bit = mouse_button_to_rfb_bit(button);
                    if down {
                        state.button_mask |= bit;
                    } else {
                        state.button_mask &= !bit;
                    }
                }
            }
            buf.extend_from_slice(&encode_pointer_event(state.button_mask, state.x, state.y));
        }
        self.write_and_flush(&buf).await?;
        self.pointer_state = state;
        Ok(())
    }

    /// Execute a sequence of [`MouseStep`]s, honoring each step's optional post-step `dwell_ms`.
    pub async fn send_mouse_steps(&mut self, steps: &[MouseStep]) -> Result<(), RfbError> {
        for step in steps {
            if !step.events.is_empty() {
                self.send_mouse_events(&step.events).await?;
            }
            if let Some(dwell_ms) = step.dwell_ms
                && dwell_ms > 0
            {
                tokio::time::sleep(Duration::from_millis(u64::from(dwell_ms))).await;
            }
        }
        Ok(())
    }

    /// Execute a high-level pixel-space [`RfbMouseAction`] (`Move`, `Click`, `DoubleClick`,
    /// `TripleClick`, `RightClick`, `MiddleClick`, `ButtonDown`, `ButtonUp`, `Drag`, `Scroll`).
    ///
    /// All coordinates are clamped to `0..framebuffer_width` and `0..framebuffer_height`.
    pub async fn send_mouse_action(&mut self, action: &RfbMouseAction) -> Result<(), RfbError> {
        match *action {
            RfbMouseAction::Move { x, y } => {
                let (cx, cy) = self.clamp_coords(x, y);
                self.send_pointer_event(self.pointer_state.button_mask, cx, cy)
                    .await
            }
            RfbMouseAction::Click { x, y, button, hold } => {
                self.click_at(x, y, button.mask(), hold).await
            }
            RfbMouseAction::RightClick { x, y, hold } => {
                self.click_at(x, y, button_mask::RIGHT, hold).await
            }
            RfbMouseAction::MiddleClick { x, y, hold } => {
                self.click_at(x, y, button_mask::MIDDLE, hold).await
            }
            RfbMouseAction::DoubleClick { x, y, hold, gap } => {
                self.click_at(x, y, button_mask::LEFT, hold).await?;
                if !gap.is_zero() {
                    tokio::time::sleep(gap).await;
                }
                self.click_at(x, y, button_mask::LEFT, hold).await
            }
            RfbMouseAction::TripleClick { x, y, hold, gap } => {
                for i in 0..3 {
                    self.click_at(x, y, button_mask::LEFT, hold).await?;
                    if i < 2 && !gap.is_zero() {
                        tokio::time::sleep(gap).await;
                    }
                }
                Ok(())
            }
            RfbMouseAction::ButtonDown { x, y, button } => {
                let (cx, cy) = self.clamp_coords(x, y);
                let mask = self.pointer_state.button_mask | button.mask();
                self.send_pointer_event(mask, cx, cy).await
            }
            RfbMouseAction::ButtonUp { x, y, button } => {
                let (cx, cy) = self.clamp_coords(x, y);
                let mask = self.pointer_state.button_mask & !button.mask();
                self.send_pointer_event(mask, cx, cy).await
            }
            RfbMouseAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
                dwell,
                step_delay,
                release_dwell,
            } => {
                if steps > MAX_DRAG_STEPS {
                    return Err(RfbError::InvalidInput(format!(
                        "drag steps {steps} exceeds maximum {MAX_DRAG_STEPS}"
                    )));
                }
                let (sx, sy) = self.clamp_coords(from_x, from_y);
                let (ex, ey) = self.clamp_coords(to_x, to_y);
                let base_mask = self.pointer_state.button_mask;
                let btn_bit = button.mask();
                let release_mask = base_mask & !btn_bit;
                let drag_mask = release_mask | btn_bit;
                let steps = steps.max(1);

                // Move to start, press button, dwell before dragging.
                self.send_pointer_event(base_mask, sx, sy).await?;
                self.send_pointer_event(drag_mask, sx, sy).await?;
                if !dwell.is_zero() {
                    tokio::time::sleep(dwell).await;
                }

                // Interpolate smoothly from start to target; release button on any failure.
                for step in 1..=steps {
                    let ix = interpolate_u16(sx, ex, step, steps);
                    let iy = interpolate_u16(sy, ey, step, steps);
                    if let Err(err) = self.send_pointer_event(drag_mask, ix, iy).await {
                        let _ = self
                            .send_pointer_event(
                                release_mask,
                                self.pointer_state.x,
                                self.pointer_state.y,
                            )
                            .await;
                        return Err(err);
                    }
                    if step < steps && !step_delay.is_zero() {
                        tokio::time::sleep(step_delay).await;
                    }
                }

                if !release_dwell.is_zero() {
                    tokio::time::sleep(release_dwell).await;
                }
                self.send_pointer_event(release_mask, ex, ey).await
            }
            RfbMouseAction::Scroll {
                x,
                y,
                delta_y,
                delta_x,
                step_delay,
            } => {
                let y_ticks = delta_y.unsigned_abs();
                let x_ticks = delta_x.unsigned_abs();
                if y_ticks > MAX_SCROLL_TICKS || x_ticks > MAX_SCROLL_TICKS {
                    return Err(RfbError::InvalidInput(format!(
                        "scroll ticks ({delta_x}, {delta_y}) exceeds maximum ±{MAX_SCROLL_TICKS}"
                    )));
                }
                let (cx, cy) = self.clamp_coords(x, y);
                let base_mask = self.pointer_state.button_mask;
                self.send_pointer_event(base_mask, cx, cy).await?;

                if y_ticks != 0 {
                    let bit = if delta_y > 0 {
                        button_mask::WHEEL_UP
                    } else {
                        button_mask::WHEEL_DOWN
                    };
                    self.scroll_ticks(cx, cy, base_mask, bit, y_ticks, step_delay)
                        .await?;
                }
                if x_ticks != 0 {
                    let bit = if delta_x > 0 {
                        button_mask::WHEEL_RIGHT
                    } else {
                        button_mask::WHEEL_LEFT
                    };
                    let cur_mask = self.pointer_state.button_mask;
                    self.scroll_ticks(cx, cy, cur_mask, bit, x_ticks, step_delay)
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn click_at(
        &mut self,
        x: u32,
        y: u32,
        btn_bit: u8,
        hold: Duration,
    ) -> Result<(), RfbError> {
        let (cx, cy) = self.clamp_coords(x, y);
        let base_mask = self.pointer_state.button_mask;
        let release_mask = base_mask & !btn_bit;
        self.send_pointer_event(release_mask, cx, cy).await?;
        self.send_pointer_event(release_mask | btn_bit, cx, cy)
            .await?;
        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }
        self.send_pointer_event(release_mask, cx, cy).await
    }

    async fn scroll_ticks(
        &mut self,
        cx: u16,
        cy: u16,
        base_mask: u8,
        wheel_bit: u8,
        ticks: u32,
        step_delay: Duration,
    ) -> Result<(), RfbError> {
        let release_mask = base_mask & !wheel_bit;
        if release_mask != base_mask {
            self.send_pointer_event(release_mask, cx, cy).await?;
        }
        for i in 0..ticks {
            let mut batch = [0u8; 12];
            batch[0..6].copy_from_slice(&encode_pointer_event(release_mask | wheel_bit, cx, cy));
            batch[6..12].copy_from_slice(&encode_pointer_event(release_mask, cx, cy));
            self.write_and_flush(&batch).await?;
            self.pointer_state = RfbPointerState {
                x: cx,
                y: cy,
                button_mask: release_mask,
            };
            if i + 1 < ticks && !step_delay.is_zero() {
                tokio::time::sleep(step_delay).await;
            }
        }
        Ok(())
    }

    pub(super) fn clamp_coords(&self, x: u32, y: u32) -> (u16, u16) {
        let max_x = u32::from(self.width.saturating_sub(1));
        let max_y = u32::from(self.height.saturating_sub(1));
        (x.min(max_x) as u16, y.min(max_y) as u16)
    }
}

/// Encode a 6-byte RFB `PointerEvent` (message type 5).
pub const fn encode_pointer_event(button_mask_bits: u8, x: u16, y: u16) -> [u8; 6] {
    let xb = x.to_be_bytes();
    let yb = y.to_be_bytes();
    [
        MSG_POINTER_EVENT,
        button_mask_bits,
        xb[0],
        xb[1],
        yb[0],
        yb[1],
    ]
}

/// Map a [`MouseButton`] to its RFB `PointerEvent` button bitmask bit.
pub const fn mouse_button_to_rfb_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => button_mask::LEFT,
        MouseButton::Middle => button_mask::MIDDLE,
        MouseButton::Right => button_mask::RIGHT,
        MouseButton::WheelUp => button_mask::WHEEL_UP,
        MouseButton::WheelDown => button_mask::WHEEL_DOWN,
        MouseButton::WheelLeft => button_mask::WHEEL_LEFT,
        MouseButton::WheelRight => button_mask::WHEEL_RIGHT,
    }
}

/// Convert a QEMU USB tablet coordinate (`0..=32767`) back to a clamped RFB framebuffer pixel
/// coordinate (`0..fb_dim`). Exact inverse of [`lab_core::mouse::scale_to_tablet`].
pub const fn tablet_to_pixel(coord: u32, fb_dim: u16) -> u16 {
    if fb_dim <= 1 {
        return 0;
    }
    let clamped = if coord > TABLET_MAX {
        TABLET_MAX
    } else {
        coord
    };
    let max_idx = (fb_dim - 1) as u64;
    let scaled = (clamped as u64 * max_idx + (TABLET_MAX as u64) / 2) / (TABLET_MAX as u64);
    if scaled > max_idx {
        fb_dim - 1
    } else {
        scaled as u16
    }
}

fn interpolate_u16(start: u16, end: u16, step: u32, total_steps: u32) -> u16 {
    if total_steps == 0 {
        return end;
    }
    let s = i64::from(start);
    let e = i64::from(end);
    let val = s + (e - s) * i64::from(step) / i64::from(total_steps);
    val.clamp(0, i64::from(u16::MAX)) as u16
}
