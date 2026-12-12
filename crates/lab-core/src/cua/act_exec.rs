//! Default sequential execution engine for [`super::act::GuestActRequest`].

use crate::keymap::{MAX_CHORD_KEYS, parse_key_chord, text_to_keycodes};
use crate::mouse::{png_dimensions, scale_to_tablet};
use crate::{
    CuaProvider, DisplayGeometry, KeyAction, KeyChordStep, LabError, LabResult, MouseButton,
    MouseInputEvent, MouseStep, UnicodeMode,
};

use super::act::{GuestActRequest, GuestActResponse, GuestActStep};
use super::screenshot::{ScreenshotFormat, ScreenshotMeta};

/// Default sequential fallback implementation for [`CuaProvider::execute_guest_act`].
///
/// Executes steps strictly in order, failing fast on the first error, releasing held inputs on
/// failure, and optionally capturing a final screenshot when `req.include_screenshot` is `true`.
pub async fn execute_guest_act_default<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
) -> LabResult<GuestActResponse> {
    let mut cached_geom: Option<DisplayGeometry> = match (req.screen_width, req.screen_height) {
        (None, None) => None,
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
        _ => {
            return Err(LabError::invalid(
                "screen_width and screen_height must either both be omitted or both be positive",
                None,
            ));
        }
    };

    let mut steps_executed = 0u32;
    let mut failed_step = None;
    let mut failure_error = None;

    for (idx, step) in req.steps.iter().enumerate() {
        let res = execute_single_step(provider, backend_ref, step, &mut cached_geom).await;
        match res {
            Ok(()) => {
                steps_executed = steps_executed.saturating_add(1);
            }
            Err(err) => {
                // Best-effort cleanup so failed steps do not leave stuck modifiers/buttons.
                let _ = provider.release_all_inputs(backend_ref).await;
                failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                failure_error = Some(err.to_string());
                break;
            }
        }
    }

    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        match provider.screenshot(backend_ref).await {
            Ok(png) => match png_dimensions(&png) {
                Some((w, h)) => {
                    let meta = ScreenshotMeta {
                        width: w,
                        height: h,
                        full_width: w,
                        full_height: h,
                        logical_width: w,
                        logical_height: h,
                        scale_factor: 1.0,
                        crop_x: 0,
                        crop_y: 0,
                        format: ScreenshotFormat::Png,
                    };
                    (Some(encode_base64(&png)), Some(meta))
                }
                None if failed_step.is_none() => {
                    return Err(LabError::backend(
                        "Provider returned invalid PNG screenshot data",
                        None,
                    ));
                }
                None => (None, None),
            },
            Err(err) if failed_step.is_none() => return Err(err),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    Ok(GuestActResponse {
        steps_executed,
        failed_step,
        error: failure_error,
        settle: None,
        screenshot_base64,
        screenshot_meta,
    })
}

async fn resolve_geometry<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    cached: &mut Option<DisplayGeometry>,
) -> LabResult<DisplayGeometry> {
    if let Some(geom) = *cached {
        return Ok(geom);
    }
    let geom = provider.display_geometry(backend_ref).await?;
    *cached = Some(geom);
    Ok(geom)
}

fn require_xy(x: Option<u32>, y: Option<u32>, target_ref: Option<&str>) -> LabResult<(u32, u32)> {
    match (x, y) {
        (Some(x), Some(y)) => Ok((x, y)),
        _ => {
            if target_ref.is_some() {
                Err(LabError::invalid(
                    "Step uses target_ref without resolved (x, y) coordinates",
                    Some(
                        "Resolve target_ref against the UI tree epoch cache before provider execution.",
                    ),
                ))
            } else {
                Err(LabError::invalid(
                    "Pointer step requires both x and y coordinates",
                    None,
                ))
            }
        }
    }
}

async fn run_with_modifiers<P: CuaProvider + ?Sized, F>(
    provider: &P,
    backend_ref: &str,
    modifiers: &[String],
    op: F,
) -> LabResult<()>
where
    F: std::future::Future<Output = LabResult<()>>,
{
    if modifiers.is_empty() {
        return op.await;
    }
    let mut mod_codes = Vec::new();
    for m in modifiers {
        for code in parse_key_chord(m)? {
            if !mod_codes.contains(&code) {
                mod_codes.push(code);
                if mod_codes.len() > MAX_CHORD_KEYS {
                    return Err(LabError::invalid(
                        format!("Combined modifiers exceed maximum of {MAX_CHORD_KEYS} keys"),
                        None,
                    )
                    .on_field("modifiers"));
                }
            }
        }
    }
    let down_step = KeyChordStep {
        keycodes: mod_codes.clone(),
        action: KeyAction::Down,
        delay_ms: None,
    };
    let up_step = KeyChordStep {
        keycodes: mod_codes,
        action: KeyAction::Up,
        delay_ms: None,
    };
    provider
        .send_key_sequence(backend_ref, &[down_step], 0)
        .await?;
    let res = op.await;
    let release_res = provider.send_key_sequence(backend_ref, &[up_step], 0).await;
    res?;
    release_res
}

struct PointerTarget<'a> {
    x: Option<u32>,
    y: Option<u32>,
    target_ref: Option<&'a str>,
    modifiers: &'a [String],
}

impl<'a> PointerTarget<'a> {
    fn new(
        x: Option<u32>,
        y: Option<u32>,
        target_ref: Option<&'a str>,
        modifiers: &'a [String],
    ) -> Self {
        Self {
            x,
            y,
            target_ref,
            modifiers,
        }
    }
}

struct StepCtx<'a, P: CuaProvider + ?Sized> {
    provider: &'a P,
    backend_ref: &'a str,
    cached_geom: &'a mut Option<DisplayGeometry>,
}

impl<P: CuaProvider + ?Sized> StepCtx<'_, P> {
    async fn click(
        &mut self,
        target: PointerTarget<'_>,
        button: MouseButton,
        clicks: u32,
    ) -> LabResult<()> {
        let (px, py) = require_xy(target.x, target.y, target.target_ref)?;
        let geom = resolve_geometry(self.provider, self.backend_ref, self.cached_geom).await?;
        let steps = build_click_steps(px, py, geom, button, clicks)?;
        run_with_modifiers(self.provider, self.backend_ref, target.modifiers, async {
            self.provider
                .send_mouse_sequence(self.backend_ref, &steps)
                .await
        })
        .await
    }

    async fn button_state(
        &mut self,
        target: PointerTarget<'_>,
        button: Option<MouseButton>,
        down: bool,
    ) -> LabResult<()> {
        let (px, py) = require_xy(target.x, target.y, target.target_ref)?;
        let geom = resolve_geometry(self.provider, self.backend_ref, self.cached_geom).await?;
        let tx = scale_to_tablet(px, geom.width)?;
        let ty = scale_to_tablet(py, geom.height)?;
        let btn = button.unwrap_or(MouseButton::Left);
        if matches!(
            btn,
            MouseButton::WheelUp
                | MouseButton::WheelDown
                | MouseButton::WheelLeft
                | MouseButton::WheelRight
        ) {
            return Err(LabError::invalid(
                "Scroll wheel buttons cannot be used with mouse_down or mouse_up",
                Some("Use the scroll action for wheel events, or left/middle/right for mouse_down/mouse_up."),
            )
            .on_field("button"));
        }
        let steps = vec![
            MouseStep::new(vec![MouseInputEvent::AbsMove { x: tx, y: ty }], Some(20)),
            MouseStep::new(vec![MouseInputEvent::Button { button: btn, down }], None),
        ];
        run_with_modifiers(self.provider, self.backend_ref, target.modifiers, async {
            self.provider
                .send_mouse_sequence(self.backend_ref, &steps)
                .await
        })
        .await
    }
}

async fn execute_single_step<P: CuaProvider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    step: &GuestActStep,
    cached_geom: &mut Option<DisplayGeometry>,
) -> LabResult<()> {
    let mut ctx = StepCtx {
        provider,
        backend_ref,
        cached_geom,
    };
    match step {
        GuestActStep::Click {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.click(t, MouseButton::Left, 1).await
        }
        GuestActStep::DoubleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.click(t, MouseButton::Left, 2).await
        }
        GuestActStep::TripleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.click(t, MouseButton::Left, 3).await
        }
        GuestActStep::RightClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.click(t, MouseButton::Right, 1).await
        }
        GuestActStep::MiddleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.click(t, MouseButton::Middle, 1).await
        }
        GuestActStep::Move {
            x, y, target_ref, ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(ctx.provider, ctx.backend_ref, ctx.cached_geom).await?;
            let tx = scale_to_tablet(px, geom.width)?;
            let ty = scale_to_tablet(py, geom.height)?;
            let steps = vec![MouseStep::new(
                vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
                None,
            )];
            ctx.provider
                .send_mouse_sequence(ctx.backend_ref, &steps)
                .await
        }
        GuestActStep::MouseDown {
            x,
            y,
            target_ref,
            button,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.button_state(t, *button, true).await
        }
        GuestActStep::MouseUp {
            x,
            y,
            target_ref,
            button,
            modifiers,
            ..
        } => {
            let t = PointerTarget::new(*x, *y, target_ref.as_deref(), modifiers);
            ctx.button_state(t, *button, false).await
        }
        GuestActStep::Drag {
            x,
            y,
            to_x,
            to_y,
            modifiers,
        } => {
            let geom = resolve_geometry(ctx.provider, ctx.backend_ref, ctx.cached_geom).await?;
            let steps = build_drag_steps(*x, *y, *to_x, *to_y, geom)?;
            run_with_modifiers(ctx.provider, ctx.backend_ref, modifiers, async {
                ctx.provider
                    .send_mouse_sequence(ctx.backend_ref, &steps)
                    .await
            })
            .await
        }
        GuestActStep::Scroll {
            x,
            y,
            target_ref,
            delta_y,
            delta_x,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(ctx.provider, ctx.backend_ref, ctx.cached_geom).await?;
            let steps =
                build_scroll_steps(px, py, geom, delta_y.unwrap_or(0), delta_x.unwrap_or(0))?;
            run_with_modifiers(ctx.provider, ctx.backend_ref, modifiers, async {
                ctx.provider
                    .send_mouse_sequence(ctx.backend_ref, &steps)
                    .await
            })
            .await
        }
        GuestActStep::Type {
            text,
            delay_ms,
            unicode_mode,
        } => {
            if *unicode_mode == Some(UnicodeMode::Clipboard) {
                return Err(LabError::unsupported_with_hint(
                    "Clipboard unicode_mode",
                    "Override Provider::execute_guest_act with clipboard support, or use ASCII mode.",
                ));
            }
            let chords = text_to_keycodes(text)?;
            let steps: Vec<KeyChordStep> = chords.into_iter().map(KeyChordStep::press).collect();
            ctx.provider
                .send_key_sequence(ctx.backend_ref, &steps, delay_ms.unwrap_or(40))
                .await
        }
        GuestActStep::Key { keys, delay_ms } => {
            let mut steps = Vec::with_capacity(keys.len());
            for spec in keys {
                steps.push(KeyChordStep::press(parse_key_chord(spec)?));
            }
            ctx.provider
                .send_key_sequence(ctx.backend_ref, &steps, delay_ms.unwrap_or(40))
                .await
        }
        GuestActStep::HoldKey { keys, hold_ms } => {
            let mut steps = Vec::with_capacity(keys.len());
            for spec in keys {
                steps.push(KeyChordStep {
                    keycodes: parse_key_chord(spec)?,
                    action: KeyAction::Hold { hold_ms: *hold_ms },
                    delay_ms: None,
                });
            }
            ctx.provider
                .send_key_sequence(ctx.backend_ref, &steps, 0)
                .await
        }
        GuestActStep::Sleep { ms: 0 } => Ok(()),
        GuestActStep::Sleep { ms } => Err(LabError::unsupported_with_hint(
            format!("Sleep step ({ms} ms)"),
            "Override Provider::execute_guest_act with an async timer to support non-zero Sleep steps.",
        )),
    }
}

fn build_click_steps(
    x: u32,
    y: u32,
    geom: DisplayGeometry,
    button: MouseButton,
    clicks: u32,
) -> LabResult<Vec<MouseStep>> {
    let tx = scale_to_tablet(x, geom.width)?;
    let ty = scale_to_tablet(y, geom.height)?;
    let mut steps = Vec::with_capacity((clicks as usize) * 2 + 1);
    steps.push(MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
        Some(20),
    ));
    for i in 0..clicks {
        steps.push(MouseStep::new(
            vec![MouseInputEvent::Button { button, down: true }],
            Some(25),
        ));
        let post_dwell = if i + 1 < clicks { Some(60) } else { None };
        steps.push(MouseStep::new(
            vec![MouseInputEvent::Button {
                button,
                down: false,
            }],
            post_dwell,
        ));
    }
    Ok(steps)
}

fn build_drag_steps(
    x: u32,
    y: u32,
    to_x: u32,
    to_y: u32,
    geom: DisplayGeometry,
) -> LabResult<Vec<MouseStep>> {
    const DRAG_INTERP_STEPS: u32 = 10;
    let sx = scale_to_tablet(x, geom.width)?;
    let sy = scale_to_tablet(y, geom.height)?;
    let dx = scale_to_tablet(to_x, geom.width)?;
    let dy = scale_to_tablet(to_y, geom.height)?;

    let mut steps = Vec::with_capacity((DRAG_INTERP_STEPS as usize) + 3);
    steps.push(MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: sx, y: sy }],
        Some(25),
    ));
    steps.push(MouseStep::new(
        vec![MouseInputEvent::Button {
            button: MouseButton::Left,
            down: true,
        }],
        Some(40),
    ));
    for i in 1..=DRAG_INTERP_STEPS {
        let ix = interpolate_u32(sx, dx, i, DRAG_INTERP_STEPS);
        let iy = interpolate_u32(sy, dy, i, DRAG_INTERP_STEPS);
        steps.push(MouseStep::new(
            vec![MouseInputEvent::AbsMove { x: ix, y: iy }],
            Some(15),
        ));
    }
    steps.push(MouseStep::new(
        vec![MouseInputEvent::Button {
            button: MouseButton::Left,
            down: false,
        }],
        None,
    ));
    Ok(steps)
}

fn build_scroll_steps(
    x: u32,
    y: u32,
    geom: DisplayGeometry,
    delta_y: i32,
    delta_x: i32,
) -> LabResult<Vec<MouseStep>> {
    if delta_y == 0 && delta_x == 0 {
        return Err(LabError::invalid(
            "Scroll step requires a non-zero delta_y or delta_x",
            None,
        ));
    }
    let tx = scale_to_tablet(x, geom.width)?;
    let ty = scale_to_tablet(y, geom.height)?;
    let mut steps = vec![MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
        Some(20),
    )];

    let mut push_ticks = |delta: i32, pos_btn: MouseButton, neg_btn: MouseButton| {
        let btn = if delta > 0 { pos_btn } else { neg_btn };
        let count = delta.unsigned_abs().min(20);
        for _ in 0..count {
            steps.push(MouseStep::new(
                vec![
                    MouseInputEvent::Button {
                        button: btn,
                        down: true,
                    },
                    MouseInputEvent::Button {
                        button: btn,
                        down: false,
                    },
                ],
                Some(20),
            ));
        }
    };
    if delta_y != 0 {
        push_ticks(delta_y, MouseButton::WheelUp, MouseButton::WheelDown);
    }
    if delta_x != 0 {
        push_ticks(delta_x, MouseButton::WheelRight, MouseButton::WheelLeft);
    }
    Ok(steps)
}

fn interpolate_u32(start: u32, end: u32, step: u32, total: u32) -> u32 {
    if total == 0 {
        return end;
    }
    let s = i128::from(start);
    let e = i128::from(end);
    let val = s + ((e - s) * i128::from(step)) / i128::from(total);
    u32::try_from(val.clamp(0, i128::from(u32::MAX))).unwrap_or(0)
}

/// Minimal dependency-free standard RFC 4648 base64 encoder for leaf `lab-core`.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        out.push(char::from(TABLE[(n & 0x3f) as usize]));
    }
    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encoder_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn interpolate_u32_handles_zero_total_and_large_values() {
        assert_eq!(interpolate_u32(10, 200, 1, 0), 200);
        assert_eq!(interpolate_u32(0, u32::MAX, 1, 2), u32::MAX / 2);
        assert_eq!(interpolate_u32(100, 0, 1, 2), 50);
    }
}
