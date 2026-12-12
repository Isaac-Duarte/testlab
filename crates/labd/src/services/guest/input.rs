//! Virtual keyboard and pointer (USB tablet) input services.

use std::time::Duration;

use lab_core::keymap;
use lab_core::mouse::{png_dimensions, scale_to_tablet};
use lab_core::{
    LabError, LabResult, MouseAction, MouseButton, MouseInputEvent, MouseRequest, MouseResponse,
    Provider, SendKeysRequest, SendKeysResponse,
};
use uuid::Uuid;

use super::{load_running_guest, pause_ms};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum key chords accepted per `POST /api/machines/{id}/keys` call.
const MAX_KEYS_COUNT: usize = 64;
/// Maximum ASCII characters accepted in `SendKeysRequest::text`.
const MAX_TEXT_LEN: usize = 256;
/// Default delay between keyboard events (milliseconds).
const DEFAULT_KEY_DELAY_MS: u32 = 40;
/// Maximum delay between keyboard events (milliseconds).
const MAX_KEY_DELAY_MS: u32 = 500;
/// Maximum scroll wheel ticks per `POST /api/machines/{id}/mouse` call.
const MAX_SCROLL_DELTA: i32 = 20;

#[cfg(not(test))]
const MOUSE_MOVE_SETTLE_MS: u64 = 30;
#[cfg(test)]
const MOUSE_MOVE_SETTLE_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_CLICK_HOLD_MS: u64 = 40;
#[cfg(test)]
const MOUSE_CLICK_HOLD_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DOUBLE_CLICK_GAP_MS: u64 = 80;
#[cfg(test)]
const MOUSE_DOUBLE_CLICK_GAP_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DRAG_STEP_MS: u64 = 20;
#[cfg(test)]
const MOUSE_DRAG_STEP_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u64 = 50;
#[cfg(test)]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u64 = 0;

#[cfg(not(test))]
const MOUSE_SCROLL_GAP_MS: u64 = 25;
#[cfg(test)]
const MOUSE_SCROLL_GAP_MS: u64 = 0;

pub(super) async fn send_chord_sequence(
    provider: &dyn Provider,
    backend_ref: &str,
    chords: &[Vec<u32>],
    delay_ms: u64,
) -> LabResult<()> {
    for (idx, chord) in chords.iter().enumerate() {
        provider.send_key(backend_ref, chord).await?;
        if delay_ms > 0 && idx + 1 < chords.len() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    Ok(())
}

async fn mouse_click_once(
    provider: &dyn Provider,
    backend_ref: &str,
    button: MouseButton,
) -> LabResult<()> {
    provider
        .send_mouse(
            backend_ref,
            &[MouseInputEvent::Button { button, down: true }],
        )
        .await?;
    pause_ms(MOUSE_CLICK_HOLD_MS).await;
    provider
        .send_mouse(
            backend_ref,
            &[MouseInputEvent::Button {
                button,
                down: false,
            }],
        )
        .await?;
    Ok(())
}

/// Validate and send named keyboard chords and/or printable ASCII text to a running guest.
pub(crate) async fn send_keys(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &SendKeysRequest,
) -> LabResult<SendKeysResponse> {
    let text = req.text.as_deref().unwrap_or("");
    if req.keys.is_empty() && text.is_empty() {
        return Err(LabError::invalid(
            "Provide at least one key in `keys` or non-empty `text`",
            Some("Example: {\"keys\": [\"Enter\"]} or {\"text\": \"hello\\n\"}."),
        )
        .on_field("keys"));
    }
    if req.keys.len() > MAX_KEYS_COUNT {
        return Err(LabError::invalid(
            format!("Too many keys (at most {MAX_KEYS_COUNT} chords per request)"),
            None,
        )
        .on_field("keys"));
    }
    let text_chars = text.chars().count();
    if text_chars > MAX_TEXT_LEN {
        return Err(
            LabError::invalid(format!("Text exceeds {MAX_TEXT_LEN} characters"), None)
                .on_field("text"),
        );
    }
    let delay_ms = req.delay_ms.unwrap_or(DEFAULT_KEY_DELAY_MS);
    if delay_ms > MAX_KEY_DELAY_MS {
        return Err(LabError::invalid(
            format!("delay_ms must be between 0 and {MAX_KEY_DELAY_MS}"),
            None,
        )
        .on_field("delay_ms"));
    }

    // Parse and validate every chord and character before touching the VM.
    let mut chords = Vec::with_capacity(req.keys.len() + text_chars);
    for spec in &req.keys {
        chords.push(keymap::parse_key_chord(spec)?);
    }
    if !text.is_empty() {
        chords.extend(keymap::text_to_keycodes(text)?);
    }

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let pace = if cfg!(test) { 0 } else { u64::from(delay_ms) };
    send_chord_sequence(provider.as_ref(), &m.backend_ref, &chords, pace).await?;

    let events_sent = chords.len() as u32;
    // Never log raw `text` or key names in audit logs (caller may type sensitive input).
    audit(
        st,
        user,
        "machine.send_keys",
        &m,
        serde_json::json!({
            "key_count": req.keys.len(),
            "text_len": text_chars,
            "events_sent": events_sent,
        }),
    )
    .await?;

    Ok(SendKeysResponse { events_sent })
}

/// Validate and send virtual pointer actions in framebuffer pixel coordinates to a running guest.
pub(crate) async fn mouse(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &MouseRequest,
) -> LabResult<MouseResponse> {
    // Validate optional screen dimensions pairing upfront.
    let explicit_dims = match (req.screen_width, req.screen_height) {
        (Some(w), Some(h)) => {
            if w == 0 {
                return Err(LabError::invalid("screen_width must be at least 1", None)
                    .on_field("screen_width"));
            }
            if h == 0 {
                return Err(LabError::invalid("screen_height must be at least 1", None)
                    .on_field("screen_height"));
            }
            Some((w, h))
        }
        (None, None) => None,
        _ => {
            return Err(LabError::invalid(
                "Provide both screen_width and screen_height, or omit both to auto-detect from the display",
                None,
            )
            .on_field("screen_width"));
        }
    };

    if req.action == MouseAction::Drag && (req.to_x.is_none() || req.to_y.is_none()) {
        return Err(LabError::invalid(
            "Both to_x and to_y are required for drag",
            Some("Provide destination pixel coordinates in to_x and to_y."),
        )
        .on_field("to_x"));
    }

    let scroll_delta = if req.action == MouseAction::Scroll {
        let Some(delta) = req.scroll_delta else {
            return Err(LabError::invalid(
                "scroll_delta is required for scroll",
                Some("Pass a non-zero integer in -20..=20 (positive = up, negative = down)."),
            )
            .on_field("scroll_delta"));
        };
        if delta == 0 || !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&delta) {
            return Err(LabError::invalid(
                format!("scroll_delta must be non-zero and between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"),
                None,
            )
            .on_field("scroll_delta"));
        }
        Some(delta)
    } else {
        None
    };

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let (screen_width, screen_height) = if let Some(dims) = explicit_dims {
        dims
    } else {
        let png = provider.screenshot(&m.backend_ref).await?;
        png_dimensions(&png).ok_or_else(|| {
            LabError::backend(
                "Couldn't determine guest screen dimensions from screenshot",
                Some("Pass screen_width and screen_height explicitly."),
            )
        })?
    };

    let tx = scale_to_tablet(req.x, screen_width).map_err(|e| e.on_field("x"))?;
    let ty = scale_to_tablet(req.y, screen_height).map_err(|e| e.on_field("y"))?;
    let drag_target = match req.action {
        MouseAction::Drag => {
            let to_x = req.to_x.unwrap_or(req.x);
            let to_y = req.to_y.unwrap_or(req.y);
            let t2x = scale_to_tablet(to_x, screen_width).map_err(|e| e.on_field("to_x"))?;
            let t2y = scale_to_tablet(to_y, screen_height).map_err(|e| e.on_field("to_y"))?;
            Some((t2x, t2y))
        }
        _ => None,
    };

    // Move to the target coordinate first for every action.
    provider
        .send_mouse(&m.backend_ref, &[MouseInputEvent::AbsMove { x: tx, y: ty }])
        .await?;

    match req.action {
        MouseAction::Move => {}
        MouseAction::Click => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
        }
        MouseAction::RightClick => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Right).await?;
        }
        MouseAction::MiddleClick => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Middle).await?;
        }
        MouseAction::DoubleClick => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
            pause_ms(MOUSE_DOUBLE_CLICK_GAP_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
        }
        MouseAction::TripleClick => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
            pause_ms(MOUSE_DOUBLE_CLICK_GAP_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
            pause_ms(MOUSE_DOUBLE_CLICK_GAP_MS).await;
            mouse_click_once(provider.as_ref(), &m.backend_ref, MouseButton::Left).await?;
        }
        MouseAction::MouseDown => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: true,
                    }],
                )
                .await?;
        }
        MouseAction::MouseUp => {
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: false,
                    }],
                )
                .await?;
        }
        MouseAction::Drag => {
            const STEPS: u32 = 4;
            let (t2x, t2y) = drag_target.unwrap_or((tx, ty));
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: true,
                    }],
                )
                .await?;
            pause_ms(MOUSE_CLICK_HOLD_MS).await;
            for step in 1..=STEPS {
                let ix = (i64::from(tx)
                    + (i64::from(t2x) - i64::from(tx)) * i64::from(step) / i64::from(STEPS))
                    as u32;
                let iy = (i64::from(ty)
                    + (i64::from(t2y) - i64::from(ty)) * i64::from(step) / i64::from(STEPS))
                    as u32;
                provider
                    .send_mouse(&m.backend_ref, &[MouseInputEvent::AbsMove { x: ix, y: iy }])
                    .await?;
                if step < STEPS {
                    pause_ms(MOUSE_DRAG_STEP_MS).await;
                }
            }
            pause_ms(MOUSE_DRAG_RELEASE_SETTLE_MS).await;
            provider
                .send_mouse(
                    &m.backend_ref,
                    &[MouseInputEvent::Button {
                        button: MouseButton::Left,
                        down: false,
                    }],
                )
                .await?;
        }
        MouseAction::Scroll => {
            let delta = scroll_delta.unwrap_or(0);
            let button = if delta > 0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            let ticks = delta.unsigned_abs();
            pause_ms(MOUSE_MOVE_SETTLE_MS).await;
            for i in 0..ticks {
                provider
                    .send_mouse(
                        &m.backend_ref,
                        &[
                            MouseInputEvent::Button { button, down: true },
                            MouseInputEvent::Button {
                                button,
                                down: false,
                            },
                        ],
                    )
                    .await?;
                if i + 1 < ticks {
                    pause_ms(MOUSE_SCROLL_GAP_MS).await;
                }
            }
        }
    }

    audit(
        st,
        user,
        "machine.mouse",
        &m,
        serde_json::json!({
            "action": req.action,
            "x": req.x,
            "y": req.y,
        }),
    )
    .await?;

    Ok(MouseResponse {
        action: req.action,
        x: req.x,
        y: req.y,
        screen_width,
        screen_height,
    })
}
