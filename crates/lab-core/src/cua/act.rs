//! Batched sequential macro actions (`guest_act`) and visual-settle reporting contracts.

use crate::keymap::{parse_key_chord, text_to_keycodes};
use crate::mouse::{png_dimensions, scale_to_tablet};
use crate::{
    DisplayGeometry, KeyAction, KeyChordStep, LabError, LabResult, MouseButton, MouseInputEvent,
    MouseStep, Provider, UnicodeMode,
};

use super::screenshot::{CropRegion, ScreenshotFormat, ScreenshotMeta};

/// Default visual-settle grace period before first framebuffer diff poll (ms).
pub const DEFAULT_SETTLE_GRACE_MS: u32 = 100;
/// Default visual-settle poll cadence between consecutive frames (ms).
pub const DEFAULT_SETTLE_POLL_MS: u32 = 75;
/// Default consecutive quiet duration required to declare the screen settled (ms).
pub const DEFAULT_SETTLE_STABLE_MS: u32 = 300;
/// Default visual-settle upper bound timeout (ms).
pub const DEFAULT_SETTLE_TIMEOUT_MS: u32 = 3_000;
/// Default changed-pixel fraction below which consecutive frames count as stable.
pub const DEFAULT_SETTLE_THRESHOLD: f32 = 0.002;

api_type! {
    /// Visual-settle gating parameters executed on the worker node after actions complete.
    #[derive(Copy, Default)]
    pub struct SettleOptions {
        /// Initial wait before the first framebuffer poll in milliseconds (default 100).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub grace_ms: Option<u32>,
        /// Interval between consecutive framebuffer diff polls in milliseconds (default 75).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub poll_ms: Option<u32>,
        /// Required consecutive stable duration in milliseconds to declare settled (default 300).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub stable_ms: Option<u32>,
        /// Maximum total settle wait cap in milliseconds (default 3000).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub timeout_ms: Option<u32>,
        /// Fraction of changed pixels (`0.0..=1.0`) below which frames count as stable (default 0.002).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub threshold: Option<f32>,
    }

    /// Summary of visual-settle observation after executing guest action(s).
    pub struct SettleReport {
        /// `true` if the screen stabilized before `timeout_ms` elapsed.
        pub settled: bool,
        /// Fraction of pixels (`0.0..=1.0`) that changed between pre-action and post-action frames.
        pub changed_ratio: f32,
        /// Total milliseconds spent waiting for visual settle.
        pub elapsed_ms: u64,
        /// Bounding box of the changed framebuffer region in full-screen pixels, if any change occurred.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub changed_bbox: Option<CropRegion>,
    }

    /// One atomic step in a batched [`GuestActRequest`].
    #[serde(tag = "action", rename_all = "snake_case")]
    pub enum GuestActStep {
        /// Left-click at `(x, y)` or an epoch-scoped `target_ref`.
        Click {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Double-click at `(x, y)` or an epoch-scoped `target_ref`.
        DoubleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Triple-click (select line/paragraph) at `(x, y)` or an epoch-scoped `target_ref`.
        TripleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Right-click at `(x, y)` or an epoch-scoped `target_ref`.
        RightClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Middle-click at `(x, y)` or an epoch-scoped `target_ref`.
        MiddleClick {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Move the pointer to `(x, y)` or an epoch-scoped `target_ref`.
        Move {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
        },
        /// Press and hold a mouse button (defaults to left) at `(x, y)` or `target_ref`.
        MouseDown {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            button: Option<MouseButton>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Release a held mouse button (defaults to left) at `(x, y)` or `target_ref`.
        MouseUp {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            button: Option<MouseButton>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Drag from `(x, y)` to `(to_x, to_y)` with smooth interpolation.
        Drag {
            x: u32,
            y: u32,
            to_x: u32,
            to_y: u32,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Scroll vertically (`delta_y`, positive = up) and/or horizontally (`delta_x`, positive = right).
        Scroll {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            x: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            y: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            target_ref: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            epoch: Option<u64>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delta_y: Option<i32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delta_x: Option<i32>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            #[ts(as = "Option<Vec<String>>", optional)]
            modifiers: Vec<String>,
        },
        /// Type text into the focused guest input field.
        Type {
            text: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delay_ms: Option<u32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            unicode_mode: Option<UnicodeMode>,
        },
        /// Press one or more named key chords sequentially (e.g. `["Ctrl+A", "Backspace"]`).
        Key {
            keys: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            #[ts(optional)]
            delay_ms: Option<u32>,
        },
        /// Hold a named key chord for `hold_ms` milliseconds, then release.
        HoldKey {
            keys: Vec<String>,
            hold_ms: u32,
        },
        /// Wait `ms` milliseconds between steps.
        Sleep {
            ms: u32,
        },
    }

    /// `POST /api/machines/{id}/act`: execute a sequential macro of input steps on the worker,
    /// optionally gated by visual settle and returning a single post-action screenshot.
    #[derive(Default)]
    pub struct GuestActRequest {
        /// Ordered sequence of actions executed strictly sequentially, failing fast on first error.
        pub steps: Vec<GuestActStep>,
        /// Optional visual-settle gating parameters evaluated after the final step.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settle: Option<SettleOptions>,
        /// When `true`, attach a post-action (or fail-fast) screenshot in [`GuestActResponse`].
        #[serde(default)]
        #[ts(as = "Option<bool>", optional)]
        pub include_screenshot: bool,
        /// Optional maximum long-edge pixel dimension for the returned screenshot (e.g. `1280`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub max_long_edge: Option<u32>,
        /// Optional image encoding format (`png` or `webp`) for the returned screenshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub format: Option<ScreenshotFormat>,
        /// Optional intent narrative recorded in trajectory logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub intent: Option<String>,
        /// Optional framebuffer width hint paired with `screen_height` for coordinate scaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screen_width: Option<u32>,
        /// Optional framebuffer height hint paired with `screen_width` for coordinate scaling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screen_height: Option<u32>,
    }

    /// Response of `POST /api/machines/{id}/act`.
    pub struct GuestActResponse {
        /// Number of steps completed cleanly before finishing or failing fast.
        pub steps_executed: u32,
        /// Zero-based index of the first step that failed when execution stopped early.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub failed_step: Option<u32>,
        /// Error message for `failed_step`, if execution stopped early.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub error: Option<String>,
        /// Visual-settle report when settle gating was requested or performed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub settle: Option<SettleReport>,
        /// Standard base64-encoded screenshot when `include_screenshot` was `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screenshot_base64: Option<String>,
        /// Coordinate and format metadata for `screenshot_base64`, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub screenshot_meta: Option<ScreenshotMeta>,
    }
}

impl SettleOptions {
    /// Effective grace period in milliseconds.
    #[must_use]
    pub const fn effective_grace_ms(&self) -> u32 {
        match self.grace_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_GRACE_MS,
        }
    }

    /// Effective poll interval in milliseconds.
    #[must_use]
    pub const fn effective_poll_ms(&self) -> u32 {
        match self.poll_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_POLL_MS,
        }
    }

    /// Effective consecutive stable window in milliseconds.
    #[must_use]
    pub const fn effective_stable_ms(&self) -> u32 {
        match self.stable_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_STABLE_MS,
        }
    }

    /// Effective maximum settle timeout in milliseconds.
    #[must_use]
    pub const fn effective_timeout_ms(&self) -> u32 {
        match self.timeout_ms {
            Some(v) => v,
            None => DEFAULT_SETTLE_TIMEOUT_MS,
        }
    }

    /// Effective changed-pixel fraction threshold.
    #[must_use]
    pub const fn effective_threshold(&self) -> f32 {
        match self.threshold {
            Some(v) => v,
            None => DEFAULT_SETTLE_THRESHOLD,
        }
    }
}

/// Default sequential fallback implementation for [`Provider::execute_guest_act`].
///
/// Executes steps strictly in order, failing fast on the first error, releasing held inputs on
/// failure, and optionally capturing a final screenshot when `req.include_screenshot` is `true`.
pub async fn execute_guest_act_default<P: Provider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    req: &GuestActRequest,
) -> LabResult<GuestActResponse> {
    let mut cached_geom: Option<DisplayGeometry> = match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(DisplayGeometry::from_physical(w, h)),
        _ => None,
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
                let _ = provider.release_all_inputs(backend_ref).await;
                failed_step = Some(u32::try_from(idx).unwrap_or(u32::MAX));
                failure_error = Some(err.to_string());
                break;
            }
        }
    }

    let (screenshot_base64, screenshot_meta) = if req.include_screenshot {
        match provider.screenshot(backend_ref).await {
            Ok(png) => {
                let (w, h) = png_dimensions(&png).unwrap_or((0, 0));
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

async fn resolve_geometry<P: Provider + ?Sized>(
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

async fn run_with_modifiers<P: Provider + ?Sized, F>(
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

async fn execute_single_step<P: Provider + ?Sized>(
    provider: &P,
    backend_ref: &str,
    step: &GuestActStep,
    cached_geom: &mut Option<DisplayGeometry>,
) -> LabResult<()> {
    match step {
        GuestActStep::Click {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_click_steps(px, py, geom, MouseButton::Left, 1)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::DoubleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_click_steps(px, py, geom, MouseButton::Left, 2)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::TripleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_click_steps(px, py, geom, MouseButton::Left, 3)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::RightClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_click_steps(px, py, geom, MouseButton::Right, 1)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::MiddleClick {
            x,
            y,
            target_ref,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_click_steps(px, py, geom, MouseButton::Middle, 1)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::Move {
            x, y, target_ref, ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let tx = scale_to_tablet(px, geom.width)?;
            let ty = scale_to_tablet(py, geom.height)?;
            let steps = vec![MouseStep::new(
                vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
                None,
            )];
            provider.send_mouse_sequence(backend_ref, &steps).await
        }
        GuestActStep::MouseDown {
            x,
            y,
            target_ref,
            button,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let tx = scale_to_tablet(px, geom.width)?;
            let ty = scale_to_tablet(py, geom.height)?;
            let btn = button.unwrap_or(MouseButton::Left);
            let steps = vec![
                MouseStep::new(vec![MouseInputEvent::AbsMove { x: tx, y: ty }], Some(20)),
                MouseStep::new(
                    vec![MouseInputEvent::Button {
                        button: btn,
                        down: true,
                    }],
                    None,
                ),
            ];
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::MouseUp {
            x,
            y,
            target_ref,
            button,
            modifiers,
            ..
        } => {
            let (px, py) = require_xy(*x, *y, target_ref.as_deref())?;
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let tx = scale_to_tablet(px, geom.width)?;
            let ty = scale_to_tablet(py, geom.height)?;
            let btn = button.unwrap_or(MouseButton::Left);
            let steps = vec![
                MouseStep::new(vec![MouseInputEvent::AbsMove { x: tx, y: ty }], Some(20)),
                MouseStep::new(
                    vec![MouseInputEvent::Button {
                        button: btn,
                        down: false,
                    }],
                    None,
                ),
            ];
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::Drag {
            x,
            y,
            to_x,
            to_y,
            modifiers,
        } => {
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps = build_drag_steps(*x, *y, *to_x, *to_y, geom)?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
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
            let geom = resolve_geometry(provider, backend_ref, cached_geom).await?;
            let steps =
                build_scroll_steps(px, py, geom, delta_y.unwrap_or(0), delta_x.unwrap_or(0))?;
            run_with_modifiers(provider, backend_ref, modifiers, async {
                provider.send_mouse_sequence(backend_ref, &steps).await
            })
            .await
        }
        GuestActStep::Type { text, delay_ms, .. } => {
            let chords = text_to_keycodes(text)?;
            let steps: Vec<KeyChordStep> = chords.into_iter().map(KeyChordStep::press).collect();
            provider
                .send_key_sequence(backend_ref, &steps, delay_ms.unwrap_or(40))
                .await
        }
        GuestActStep::Key { keys, delay_ms } => {
            let mut steps = Vec::with_capacity(keys.len());
            for spec in keys {
                steps.push(KeyChordStep::press(parse_key_chord(spec)?));
            }
            provider
                .send_key_sequence(backend_ref, &steps, delay_ms.unwrap_or(40))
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
            provider.send_key_sequence(backend_ref, &steps, 0).await
        }
        GuestActStep::Sleep { .. } => {
            // Leaf `lab-core` carries no async timer runtime; worker backends override
            // `Provider::execute_guest_act` to honor `Sleep` with `tokio::time::sleep`.
            Ok(())
        }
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
    let s = i64::from(start);
    let e = i64::from(end);
    let val = s + ((e - s) * i64::from(step)) / i64::from(total);
    u32::try_from(val.max(0)).unwrap_or(0)
}

/// Minimal dependency-free standard RFC 4648 base64 encoder for leaf `lab-core`.
fn encode_base64(input: &[u8]) -> String {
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
    fn guest_act_request_serde_round_trip_covers_all_step_variants() {
        let req = GuestActRequest {
            steps: vec![
                GuestActStep::Click {
                    x: Some(100),
                    y: Some(200),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec!["Ctrl".into()],
                },
                GuestActStep::DoubleClick {
                    x: None,
                    y: None,
                    target_ref: Some("e5".into()),
                    epoch: Some(3),
                    modifiers: vec![],
                },
                GuestActStep::TripleClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::RightClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::MiddleClick {
                    x: Some(10),
                    y: Some(20),
                    target_ref: None,
                    epoch: None,
                    modifiers: vec![],
                },
                GuestActStep::Move {
                    x: Some(30),
                    y: Some(40),
                    target_ref: None,
                    epoch: None,
                },
                GuestActStep::MouseDown {
                    x: Some(30),
                    y: Some(40),
                    target_ref: None,
                    epoch: None,
                    button: Some(MouseButton::Left),
                    modifiers: vec![],
                },
                GuestActStep::MouseUp {
                    x: Some(50),
                    y: Some(60),
                    target_ref: None,
                    epoch: None,
                    button: Some(MouseButton::Left),
                    modifiers: vec![],
                },
                GuestActStep::Drag {
                    x: 10,
                    y: 20,
                    to_x: 300,
                    to_y: 400,
                    modifiers: vec![],
                },
                GuestActStep::Scroll {
                    x: Some(100),
                    y: Some(100),
                    target_ref: None,
                    epoch: None,
                    delta_y: Some(-3),
                    delta_x: Some(2),
                    modifiers: vec![],
                },
                GuestActStep::Type {
                    text: "hello".into(),
                    delay_ms: Some(20),
                    unicode_mode: Some(UnicodeMode::Auto),
                },
                GuestActStep::Key {
                    keys: vec!["Enter".into()],
                    delay_ms: None,
                },
                GuestActStep::HoldKey {
                    keys: vec!["Space".into()],
                    hold_ms: 400,
                },
                GuestActStep::Sleep { ms: 150 },
            ],
            settle: Some(SettleOptions {
                grace_ms: Some(100),
                poll_ms: Some(50),
                stable_ms: Some(250),
                timeout_ms: Some(2000),
                threshold: Some(0.005),
            }),
            include_screenshot: true,
            max_long_edge: Some(1280),
            format: Some(ScreenshotFormat::Webp),
            intent: Some("fill login form".into()),
            screen_width: Some(1920),
            screen_height: Some(1080),
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: GuestActRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }
}
