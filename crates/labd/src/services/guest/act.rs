//! Batched sequential macro actions (`POST /api/machines/{id}/act`).
//!
//! Resolves epoch-scoped `target_ref` references against [`crate::state::Inner::ui_epochs`],
//! transparently rescales downscaled coordinates into authoritative framebuffer pixels, delegates
//! execution and optional visual-settle gating to `provider.execute_guest_act`, and applies
//! optional `max_long_edge` downscaling and lossless WebP encoding to the returned screenshot.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{
    DisplayGeometry, GuestActRequest, GuestActResponse, GuestActStep, LabError, LabResult,
    ScreenshotFormat,
};
use uuid::Uuid;

use super::clipboard::MAX_CLIPBOARD_BYTES;
use super::input::{rescale_downscaled_point, resolve_display_geometry};
use super::ui_tree::epoch::UiEpochStore;
use super::{emit_trajectory, load_running_guest, require_hitl_unpaused};
use crate::auth::CurrentUser;
use crate::screenshot::{ScreenshotOptions, process_screenshot_with_options};
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum atomic steps permitted in one `POST /api/machines/{id}/act` macro.
const MAX_ACT_STEPS: usize = 64;
/// Maximum sleep duration per `GuestActStep::Sleep` step (ms).
const MAX_STEP_SLEEP_MS: u32 = 30_000;
/// Maximum hold duration per `GuestActStep::HoldKey` step (ms).
const MAX_STEP_HOLD_MS: u32 = 5_000;
/// Maximum keys per `GuestActStep::Key` or `HoldKey` step.
const MAX_STEP_KEYS: usize = 64;
/// Maximum scroll ticks per axis in `GuestActStep::Scroll`.
const MAX_SCROLL_DELTA: i32 = 20;

/// Return `true` if any step in `steps` references an accessibility-tree `target_ref`.
fn steps_use_target_ref(steps: &[GuestActStep]) -> bool {
    steps.iter().any(|s| match s {
        GuestActStep::Click { target_ref, .. }
        | GuestActStep::DoubleClick { target_ref, .. }
        | GuestActStep::TripleClick { target_ref, .. }
        | GuestActStep::RightClick { target_ref, .. }
        | GuestActStep::MiddleClick { target_ref, .. }
        | GuestActStep::Move { target_ref, .. }
        | GuestActStep::MouseDown { target_ref, .. }
        | GuestActStep::MouseUp { target_ref, .. }
        | GuestActStep::Scroll { target_ref, .. } => target_ref.is_some(),
        GuestActStep::Drag { .. }
        | GuestActStep::Key { .. }
        | GuestActStep::HoldKey { .. }
        | GuestActStep::Type { .. }
        | GuestActStep::Sleep { .. } => false,
    })
}

/// Extract actual `(width, height)` from a lossless WebP (`RIFF`/`WEBP`/`VP8L`) bitstream header.
fn parse_vp8l_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 25
        || &bytes[0..4] != b"RIFF"
        || &bytes[8..12] != b"WEBP"
        || &bytes[12..16] != b"VP8L"
        || bytes[20] != 0x2f
    {
        return None;
    }
    let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
    let w = (bits & 0x3fff) + 1;
    let h = ((bits >> 14) & 0x3fff) + 1;
    Some((w, h))
}

/// Execute a sequential batch of guest input steps on the worker node with optional visual-settle
/// gating and post-action screenshot encoding.
pub(crate) async fn act(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &GuestActRequest,
) -> LabResult<GuestActResponse> {
    validate_act_request(req)?;

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let uses_target_ref = steps_use_target_ref(&req.steps);
    let geom = if uses_target_ref {
        // `target_ref` resolves in authoritative physical framebuffer pixels; require display
        // geometry so coordinates are never scaled against a mismatched caller `screen_width`.
        Some(resolve_display_geometry(st, &m, provider.as_ref()).await?)
    } else {
        resolve_display_geometry(st, &m, provider.as_ref())
            .await
            .ok()
    };

    let resolved_steps = resolve_act_steps(
        &req.steps,
        m.id,
        &st.ui_epochs,
        req.screen_width.zip(req.screen_height),
        geom,
    )?;

    let (eff_w, eff_h) = match (geom, req.screen_width, req.screen_height) {
        (Some(g), _, _) if uses_target_ref => (Some(g.width), Some(g.height)),
        (Some(g), Some(sw), Some(sh)) if sw <= g.width && sh <= g.height => {
            (Some(g.width), Some(g.height))
        }
        (_, Some(sw), Some(sh)) => (Some(sw), Some(sh)),
        (Some(g), _, _) => (Some(g.width), Some(g.height)),
        (None, _, _) => (None, None),
    };

    let worker_req = GuestActRequest {
        steps: resolved_steps,
        settle: req.settle,
        include_screenshot: req.include_screenshot,
        max_long_edge: req.max_long_edge,
        format: req.format,
        intent: None, // Keep narrative on controller side; never forward extraneous metadata.
        screen_width: eff_w,
        screen_height: eff_h,
    };

    let step_kinds: Vec<&'static str> = req.steps.iter().map(act_step_kind).collect();

    let act_res = match provider.require_cua() {
        Ok(cua) => cua.execute_guest_act(&m.backend_ref, &worker_req).await,
        Err(err) => Err(err),
    };
    let mut resp = match act_res {
        Ok(resp) => resp,
        Err(err) => {
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_act",
                req.intent.clone(),
                serde_json::json!({
                    "step_count": req.steps.len(),
                    "step_kinds": &step_kinds,
                    "include_screenshot": req.include_screenshot,
                    "format": req.format.unwrap_or(ScreenshotFormat::Png),
                }),
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };

    // Post-process any returned screenshot so `max_long_edge`, `format` (PNG/WebP), and
    // authoritative `ScreenshotMeta` (including logical dimensions and scale factor) always match
    // the caller's request, even when a worker returned raw PNG bytes.
    if let Some(ref b64) = resp.screenshot_base64 {
        let raw_bytes = B64.decode(b64).map_err(|e| {
            LabError::backend(
                format!("Worker returned invalid base64 screenshot: {e}"),
                None,
            )
        })?;
        let target_format = req.format.unwrap_or_default();
        if raw_bytes.starts_with(lab_core::png::PNG_MAGIC) {
            let max_long_edge = req.max_long_edge;
            let processed = tokio::task::spawn_blocking(move || {
                process_screenshot_with_options(
                    &raw_bytes,
                    ScreenshotOptions {
                        crop: None,
                        grid: false,
                        max_long_edge,
                        format: target_format,
                        geometry: geom,
                    },
                )
            })
            .await
            .map_err(crate::error::internal)??;
            if processed.full_width > 0 && processed.full_height > 0 {
                st.display_geometry_cache.put(
                    m.id,
                    DisplayGeometry::from_physical_with_scale(
                        processed.full_width,
                        processed.full_height,
                        processed.scale_factor,
                    ),
                );
            }
            resp.screenshot_meta = Some(processed.meta());
            resp.screenshot_base64 = Some(B64.encode(&processed.bytes));
        } else if resp.screenshot_meta.is_none() {
            // Worker already returned non-PNG encoded bytes (e.g. WebP); read actual header
            // dimensions when available instead of fabricating unscaled geometry dimensions.
            if let Some(g) = geom {
                let (actual_w, actual_h) =
                    parse_vp8l_dimensions(&raw_bytes).unwrap_or((g.width, g.height));
                resp.screenshot_meta = Some(lab_core::ScreenshotMeta {
                    width: actual_w,
                    height: actual_h,
                    full_width: g.width,
                    full_height: g.height,
                    logical_width: g.logical_width,
                    logical_height: g.logical_height,
                    scale_factor: g.scale_factor,
                    crop_x: 0,
                    crop_y: 0,
                    format: target_format,
                });
            }
        }
    }

    // Never log typed text, keys, or base64 screenshots in audit or trajectory entries.
    audit(
        st,
        user,
        "machine.act",
        &m,
        serde_json::json!({
            "step_count": req.steps.len(),
            "steps_executed": resp.steps_executed,
            "failed_step": resp.failed_step,
            "settled": resp.settle.as_ref().map(|s| s.settled),
            "include_screenshot": req.include_screenshot,
            "format": req.format.unwrap_or(ScreenshotFormat::Png),
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_act",
        req.intent.clone(),
        serde_json::json!({
            "step_count": req.steps.len(),
            "step_kinds": step_kinds,
            "steps_executed": resp.steps_executed,
            "failed_step": resp.failed_step,
            "include_screenshot": req.include_screenshot,
            "format": req.format.unwrap_or(ScreenshotFormat::Png),
        }),
        resp.settle.as_ref().map(|s| s.settled),
        resp.settle.as_ref().map(|s| s.changed_ratio),
        resp.error.clone(),
    )
    .await;

    Ok(resp)
}

const fn act_step_kind(step: &GuestActStep) -> &'static str {
    match step {
        GuestActStep::Click { .. } => "click",
        GuestActStep::DoubleClick { .. } => "double_click",
        GuestActStep::TripleClick { .. } => "triple_click",
        GuestActStep::RightClick { .. } => "right_click",
        GuestActStep::MiddleClick { .. } => "middle_click",
        GuestActStep::Move { .. } => "move",
        GuestActStep::MouseDown { .. } => "mouse_down",
        GuestActStep::MouseUp { .. } => "mouse_up",
        GuestActStep::Drag { .. } => "drag",
        GuestActStep::Scroll { .. } => "scroll",
        GuestActStep::Key { .. } => "key",
        GuestActStep::HoldKey { .. } => "hold_key",
        GuestActStep::Type { .. } => "type",
        GuestActStep::Sleep { .. } => "sleep",
    }
}

fn validate_act_request(req: &GuestActRequest) -> LabResult<()> {
    if req.steps.is_empty() {
        return Err(LabError::invalid(
            "Provide at least one step in `steps`",
            Some("Pass an array of guest actions such as click, type, key, or sleep."),
        )
        .on_field("steps"));
    }
    if req.steps.len() > MAX_ACT_STEPS {
        return Err(LabError::invalid(
            format!("Too many steps (at most {MAX_ACT_STEPS} per request)"),
            None,
        )
        .on_field("steps"));
    }
    match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) => {
            if w == 0 {
                return Err(LabError::invalid("screen_width must be at least 1", None)
                    .on_field("screen_width"));
            }
            if h == 0 {
                return Err(LabError::invalid("screen_height must be at least 1", None)
                    .on_field("screen_height"));
            }
        }
        (None, None) => {}
        _ => {
            return Err(LabError::invalid(
                "Provide both screen_width and screen_height, or omit both",
                None,
            )
            .on_field("screen_width"));
        }
    }
    if let Some(cap) = req.max_long_edge
        && (cap == 0 || cap > 16_384)
    {
        return Err(
            LabError::invalid("max_long_edge must be between 1 and 16384", None)
                .on_field("max_long_edge"),
        );
    }
    for (idx, step) in req.steps.iter().enumerate() {
        match step {
            GuestActStep::Sleep { ms } if *ms > MAX_STEP_SLEEP_MS => {
                return Err(LabError::invalid(
                    format!("step[{idx}]: sleep ms must be <= {MAX_STEP_SLEEP_MS}"),
                    None,
                )
                .on_field("steps"));
            }
            GuestActStep::HoldKey { keys, hold_ms } => {
                if keys.is_empty() || keys.len() > MAX_STEP_KEYS {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: hold_key requires 1..={MAX_STEP_KEYS} keys"),
                        None,
                    )
                    .on_field("steps"));
                }
                if *hold_ms == 0 || *hold_ms > MAX_STEP_HOLD_MS {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: hold_ms must be between 1 and {MAX_STEP_HOLD_MS}"),
                        None,
                    )
                    .on_field("steps"));
                }
            }
            GuestActStep::Key { keys, .. } => {
                if keys.is_empty() || keys.len() > MAX_STEP_KEYS {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: key requires 1..={MAX_STEP_KEYS} keys"),
                        None,
                    )
                    .on_field("steps"));
                }
            }
            GuestActStep::Type { text, .. } => {
                if text.is_empty() {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: type text must not be empty"),
                        None,
                    )
                    .on_field("steps"));
                }
                if text.len() > MAX_CLIPBOARD_BYTES {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: type text exceeds {MAX_CLIPBOARD_BYTES} bytes"),
                        None,
                    )
                    .on_field("steps"));
                }
            }
            GuestActStep::Scroll {
                delta_y, delta_x, ..
            } => {
                let dy = delta_y.unwrap_or(0);
                let dx = delta_x.unwrap_or(0);
                if dy == 0 && dx == 0 {
                    return Err(LabError::invalid(
                        format!("step[{idx}]: scroll requires non-zero delta_y or delta_x"),
                        None,
                    )
                    .on_field("steps"));
                }
                if !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&dy)
                    || !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&dx)
                {
                    return Err(LabError::invalid(
                        format!(
                            "step[{idx}]: scroll deltas must be between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"
                        ),
                        None,
                    )
                    .on_field("steps"));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Resolve every `target_ref` + `epoch` in `steps` against `ui_epochs` and transparently rescale
/// downscaled coordinates into full physical framebuffer pixels.
pub(crate) fn resolve_act_steps(
    steps: &[GuestActStep],
    machine_id: Uuid,
    ui_epochs: &UiEpochStore,
    explicit_dims: Option<(u32, u32)>,
    geom: Option<DisplayGeometry>,
) -> LabResult<Vec<GuestActStep>> {
    let resolve_pt = |idx: usize,
                      x: Option<u32>,
                      y: Option<u32>,
                      target_ref: Option<&str>,
                      epoch: Option<u64>|
     -> LabResult<(u32, u32)> {
        if let Some(r) = target_ref {
            let bounds = ui_epochs.resolve(machine_id, epoch, r)?;
            return bounds.click_point();
        }
        let (Some(px), Some(py)) = (x, y) else {
            return Err(LabError::invalid(
                format!("step[{idx}]: provide either (x, y) or (target_ref, epoch)"),
                None,
            )
            .on_field("steps"));
        };
        if let (Some((sw, sh)), Some(g)) = (explicit_dims, geom) {
            let (rx, ry, _, _) = rescale_downscaled_point(px, py, sw, sh, g.width, g.height);
            Ok((rx, ry))
        } else {
            Ok((px, py))
        }
    };

    let mut out = Vec::with_capacity(steps.len());
    for (idx, step) in steps.iter().enumerate() {
        let resolved = match step.clone() {
            GuestActStep::Click {
                x,
                y,
                target_ref,
                epoch,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::Click {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    modifiers,
                }
            }
            GuestActStep::DoubleClick {
                x,
                y,
                target_ref,
                epoch,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::DoubleClick {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    modifiers,
                }
            }
            GuestActStep::TripleClick {
                x,
                y,
                target_ref,
                epoch,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::TripleClick {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    modifiers,
                }
            }
            GuestActStep::RightClick {
                x,
                y,
                target_ref,
                epoch,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::RightClick {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    modifiers,
                }
            }
            GuestActStep::MiddleClick {
                x,
                y,
                target_ref,
                epoch,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::MiddleClick {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    modifiers,
                }
            }
            GuestActStep::Move {
                x,
                y,
                target_ref,
                epoch,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::Move {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                }
            }
            GuestActStep::MouseDown {
                x,
                y,
                target_ref,
                epoch,
                button,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::MouseDown {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    button,
                    modifiers,
                }
            }
            GuestActStep::MouseUp {
                x,
                y,
                target_ref,
                epoch,
                button,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::MouseUp {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    button,
                    modifiers,
                }
            }
            GuestActStep::Drag {
                x,
                y,
                to_x,
                to_y,
                modifiers,
            } => {
                let (rx, ry, rtx, rty) = if let (Some((sw, sh)), Some(g)) = (explicit_dims, geom) {
                    let (a, b, _, _) = rescale_downscaled_point(x, y, sw, sh, g.width, g.height);
                    let (c, d, _, _) =
                        rescale_downscaled_point(to_x, to_y, sw, sh, g.width, g.height);
                    (a, b, c, d)
                } else {
                    (x, y, to_x, to_y)
                };
                GuestActStep::Drag {
                    x: rx,
                    y: ry,
                    to_x: rtx,
                    to_y: rty,
                    modifiers,
                }
            }
            GuestActStep::Scroll {
                x,
                y,
                target_ref,
                epoch,
                delta_y,
                delta_x,
                modifiers,
            } => {
                let (rx, ry) = resolve_pt(idx, x, y, target_ref.as_deref(), epoch)?;
                GuestActStep::Scroll {
                    x: Some(rx),
                    y: Some(ry),
                    target_ref: None,
                    epoch: None,
                    delta_y,
                    delta_x,
                    modifiers,
                }
            }
            other => other,
        };
        out.push(resolved);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::services::guest::ui_tree::epoch::ElementBounds;

    #[test]
    fn resolve_act_steps_substitutes_target_refs_and_rejects_stale_epochs() {
        let store = UiEpochStore::default();
        let mid = Uuid::new_v4();
        let mut refs = HashMap::new();
        refs.insert(
            "e1".into(),
            ElementBounds {
                x: 100,
                y: 200,
                width: 80,
                height: 30,
                center_x: 140,
                center_y: 215,
            },
        );
        let epoch = store.record_snapshot(mid, refs);

        let steps = vec![
            GuestActStep::Click {
                x: None,
                y: None,
                target_ref: Some("e1".into()),
                epoch: Some(epoch),
                modifiers: vec![],
            },
            GuestActStep::Click {
                x: Some(640),
                y: Some(360),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            },
        ];
        let geom = DisplayGeometry::from_physical(1920, 1080);
        let resolved =
            resolve_act_steps(&steps, mid, &store, Some((1280, 720)), Some(geom)).unwrap();
        assert_eq!(
            resolved[0],
            GuestActStep::Click {
                x: Some(140),
                y: Some(215),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            }
        );
        assert_eq!(
            resolved[1],
            GuestActStep::Click {
                x: Some(960),
                y: Some(540),
                target_ref: None,
                epoch: None,
                modifiers: vec![],
            }
        );

        // Stale epoch fails with 409 Conflict ("stale_ref").
        let stale = vec![GuestActStep::Click {
            x: None,
            y: None,
            target_ref: Some("e1".into()),
            epoch: Some(epoch + 1),
            modifiers: vec![],
        }];
        let err = resolve_act_steps(&stale, mid, &store, None, Some(geom)).unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(err.to_string().contains("stale_ref"), "{err}");
    }
}
