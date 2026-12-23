//! Virtual keyboard and pointer (USB tablet) input services, batched sequencing,
//! Unicode clipboard paste, and per-machine display geometry caching.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lab_core::keymap;
use lab_core::mouse::scale_to_tablet;
use lab_core::{
    DisplayGeometry, KeyAction, KeyChordStep, LabError, LabResult, Machine, MouseAction,
    MouseButton, MouseInputEvent, MouseRequest, MouseResponse, MouseStep, Provider,
    SendKeysRequest, SendKeysResponse, UnicodeMode,
};
use uuid::Uuid;

use super::clipboard::{self, CLIPBOARD_PASTE_SETTLE_MS, MAX_CLIPBOARD_BYTES};
use super::{emit_trajectory, load_running_guest, pause_ms, require_hitl_unpaused};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Maximum key chords accepted per `POST /api/machines/{id}/keys` call.
const MAX_KEYS_COUNT: usize = 64;
/// Maximum ASCII characters accepted in `SendKeysRequest::text` in direct `Ascii` mode.
const MAX_TEXT_LEN: usize = 256;
/// Character threshold above which `UnicodeMode::Auto` switches to clipboard paste.
const AUTO_CLIPBOARD_CHAR_THRESHOLD: usize = 64;
/// Default delay between keyboard events (milliseconds).
const DEFAULT_KEY_DELAY_MS: u32 = 40;
/// Maximum delay between keyboard events (milliseconds).
const MAX_KEY_DELAY_MS: u32 = 500;
/// Maximum key hold duration accepted per request (milliseconds).
const MAX_KEY_HOLD_MS: u32 = 5_000;
/// Maximum scroll wheel ticks per axis per `POST /api/machines/{id}/mouse` call.
const MAX_SCROLL_DELTA: i32 = 20;
/// Number of interpolated drag waypoints (smooth 8–12 step drags).
const DRAG_STEPS: u32 = 10;

/// Maximum entries retained in [`DisplayGeometryCache`].
const MAX_GEOMETRY_CACHE_ENTRIES: usize = 512;
/// TTL for cached display geometry entries before re-querying the worker node.
const GEOMETRY_CACHE_TTL: Duration = Duration::from_secs(30);

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_MOVE_SETTLE_MS: u32 = 30;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_MOVE_SETTLE_MS: u32 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_CLICK_HOLD_MS: u32 = 40;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_CLICK_HOLD_MS: u32 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_DOUBLE_CLICK_GAP_MS: u32 = 80;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_DOUBLE_CLICK_GAP_MS: u32 = 0;

/// Initial press dwell before moving on drag (40ms in production).
#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_DRAG_PRESS_DWELL_MS: u32 = 40;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_DRAG_PRESS_DWELL_MS: u32 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_DRAG_STEP_MS: u32 = 15;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_DRAG_STEP_MS: u32 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u32 = 50;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_DRAG_RELEASE_SETTLE_MS: u32 = 0;

#[cfg(not(any(test, feature = "test-support")))]
const MOUSE_SCROLL_GAP_MS: u32 = 25;
#[cfg(any(test, feature = "test-support"))]
const MOUSE_SCROLL_GAP_MS: u32 = 0;

#[derive(Debug, Clone, Copy)]
struct CachedGeometry {
    geometry: DisplayGeometry,
    cached_at: Instant,
}

#[derive(Debug, Default)]
struct GeometryCacheInner {
    entries: HashMap<Uuid, CachedGeometry>,
    lru: VecDeque<Uuid>,
}

/// Bounded in-memory cache of authoritative per-machine [`DisplayGeometry`].
///
/// Updated on every screenshot and `display_geometry` query, avoiding hidden screenshot dumps on
/// `guest_mouse` / `guest_act`, and invalidated on stop, revert, reboot, or resize.
#[derive(Debug, Default)]
pub struct DisplayGeometryCache {
    inner: Mutex<GeometryCacheInner>,
}

impl DisplayGeometryCache {
    /// Return a fresh cached [`DisplayGeometry`] for `machine_id`, if within TTL.
    pub fn get(&self, machine_id: Uuid) -> Option<DisplayGeometry> {
        let mut inner = crate::lock_unpoison(&self.inner);
        let entry = inner.entries.get(&machine_id).copied()?;
        if entry.cached_at.elapsed() >= GEOMETRY_CACHE_TTL {
            inner.entries.remove(&machine_id);
            if let Some(pos) = inner.lru.iter().position(|&id| id == machine_id) {
                inner.lru.remove(pos);
            }
            return None;
        }
        Some(entry.geometry)
    }

    /// Store or refresh `geometry` for `machine_id`.
    pub fn put(&self, machine_id: Uuid, geometry: DisplayGeometry) {
        if geometry.width == 0 || geometry.height == 0 {
            return;
        }
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.entries.insert(
            machine_id,
            CachedGeometry {
                geometry,
                cached_at: Instant::now(),
            },
        );
        if let Some(pos) = inner.lru.iter().position(|&id| id == machine_id) {
            inner.lru.remove(pos);
        }
        inner.lru.push_back(machine_id);
        while inner.entries.len() > MAX_GEOMETRY_CACHE_ENTRIES {
            if let Some(oldest) = inner.lru.pop_front() {
                if oldest == machine_id {
                    inner.lru.push_back(oldest);
                    break;
                }
                inner.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Invalidate cached geometry for `machine_id` (e.g. on stop, revert, reboot, or resize).
    pub fn invalidate(&self, machine_id: Uuid) {
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.entries.remove(&machine_id);
        if let Some(pos) = inner.lru.iter().position(|&id| id == machine_id) {
            inner.lru.remove(pos);
        }
    }
}

/// Resolve authoritative [`DisplayGeometry`] for a running guest without taking a hidden
/// screenshot: uses [`DisplayGeometryCache`] first (skipped in unit tests where mock screens may
/// change mid-test) and falls back to the lightweight `Provider::display_geometry` RPC.
pub(crate) async fn resolve_display_geometry(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
) -> LabResult<DisplayGeometry> {
    if !cfg!(test)
        && let Some(cached) = st.display_geometry_cache.get(m.id)
    {
        return Ok(cached);
    }
    let geom = provider
        .require_cua()?
        .display_geometry(&m.backend_ref)
        .await?;
    st.display_geometry_cache.put(m.id, geom);
    Ok(geom)
}

/// Rescale `(x, y)` from a downscaled/logical coordinate space `(src_w, src_h)` into authoritative
/// physical framebuffer coordinates `(full_w, full_h)` when `(src_w, src_h)` is a strict downscale
/// of `(full_w, full_h)`.
#[must_use]
pub(crate) fn rescale_downscaled_point(
    x: u32,
    y: u32,
    src_w: u32,
    src_h: u32,
    full_w: u32,
    full_h: u32,
) -> (u32, u32, u32, u32) {
    if src_w == 0
        || src_h == 0
        || full_w == 0
        || full_h == 0
        || (src_w == full_w && src_h == full_h)
        || src_w > full_w
        || src_h > full_h
    {
        return (x, y, src_w, src_h);
    }
    let rx = ((f64::from(x) * f64::from(full_w)) / f64::from(src_w))
        .round()
        .clamp(0.0, f64::from(full_w - 1)) as u32;
    let ry = ((f64::from(y) * f64::from(full_h)) / f64::from(src_h))
        .round()
        .clamp(0.0, f64::from(full_h - 1)) as u32;
    (rx, ry, full_w, full_h)
}

/// Send a sequence of key chords via a single batched `provider.send_key_sequence` RPC.
pub(super) async fn send_chord_sequence(
    provider: &dyn Provider,
    backend_ref: &str,
    chords: &[Vec<u32>],
    delay_ms: u64,
) -> LabResult<()> {
    if chords.is_empty() {
        return Ok(());
    }
    let steps: Vec<KeyChordStep> = chords.iter().cloned().map(KeyChordStep::press).collect();
    let default_delay_ms = u32::try_from(delay_ms).unwrap_or(MAX_KEY_DELAY_MS);
    provider
        .require_cua()?
        .send_key_sequence(backend_ref, &steps, default_delay_ms)
        .await
}

/// Decide whether `text` should be delivered via save->set->paste->restore clipboard path.
pub(crate) fn should_use_clipboard_paste(text: &str, mode: UnicodeMode) -> bool {
    if text.is_empty() {
        return false;
    }
    match mode {
        UnicodeMode::Ascii => false,
        UnicodeMode::Clipboard => true,
        UnicodeMode::Auto => {
            !text.is_ascii()
                || text.chars().count() > AUTO_CLIPBOARD_CHAR_THRESHOLD
                || keymap::text_to_keycodes(text).is_err()
        }
    }
}

/// Atomically save guest clipboard and write `text`, send the OS paste chord, and best-effort
/// restore the prior clipboard when it differs from `text`. Never logs `text` or clipboard
/// contents anywhere.
pub(super) async fn paste_text_via_clipboard(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    text: &str,
) -> LabResult<()> {
    let saved = clipboard::swap_clipboard_raw(st, m, provider, text).await?;
    pause_ms(CLIPBOARD_PASTE_SETTLE_MS).await;
    let paste_step = KeyChordStep::press(clipboard::paste_chord(m.os));
    let paste_res = match provider.require_cua() {
        Ok(cua) => {
            cua.send_key_sequence(&m.backend_ref, &[paste_step], 0)
                .await
        }
        Err(e) => Err(e),
    };
    if let Some(prev) = saved
        && prev != text
    {
        pause_ms(CLIPBOARD_PASTE_SETTLE_MS).await;
        let _ = clipboard::set_clipboard_raw(st, m, provider, &prev).await;
    }
    paste_res
}

/// Validate and send named keyboard chords and/or text to a running guest via batched RPC.
pub(crate) async fn send_keys(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &SendKeysRequest,
) -> LabResult<SendKeysResponse> {
    let text = req.text.as_deref().unwrap_or("");
    let release_all = req.release_all.unwrap_or(false);

    if req.keys.is_empty() && text.is_empty() && !release_all {
        return Err(LabError::invalid(
            "Provide at least one key in `keys`, non-empty `text`, or `release_all: true`",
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

    let unicode_mode = req.unicode_mode.unwrap_or_default();
    let use_clipboard = should_use_clipboard_paste(text, unicode_mode);
    let text_chars = text.chars().count();

    if use_clipboard {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(LabError::invalid(
                format!("Text exceeds {MAX_CLIPBOARD_BYTES} bytes for clipboard paste"),
                None,
            )
            .on_field("text"));
        }
    } else if text_chars > MAX_TEXT_LEN {
        return Err(LabError::invalid(
            format!("Text exceeds {MAX_TEXT_LEN} characters"),
            Some("Pass unicode_mode: \"auto\" or \"clipboard\" to paste longer text."),
        )
        .on_field("text"));
    }

    let delay_ms = req.delay_ms.unwrap_or(DEFAULT_KEY_DELAY_MS);
    if delay_ms > MAX_KEY_DELAY_MS {
        return Err(LabError::invalid(
            format!("delay_ms must be between 0 and {MAX_KEY_DELAY_MS}"),
            None,
        )
        .on_field("delay_ms"));
    }

    let key_action = resolve_key_action(req.action, req.hold_ms)?;

    // Parse and validate every chord and ASCII character before touching the VM.
    let mut steps = Vec::with_capacity(req.keys.len() + if use_clipboard { 0 } else { text_chars });
    for spec in &req.keys {
        steps.push(KeyChordStep {
            keycodes: keymap::parse_key_chord(spec)?,
            action: key_action,
            delay_ms: None,
        });
    }
    if !text.is_empty() && !use_clipboard {
        for chord in keymap::text_to_keycodes(text)? {
            steps.push(KeyChordStep::press(chord));
        }
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let traj_args = serde_json::json!({
        "key_count": req.keys.len(),
        "text_len": text_chars,
        "unicode_mode": unicode_mode,
        "clipboard_paste": use_clipboard,
        "release_all": release_all,
        "action": req.action,
        "hold_ms": req.hold_ms,
    });

    let send_res: LabResult<u32> = async {
        let cua = provider.require_cua()?;
        if release_all {
            cua.release_all_inputs(&m.backend_ref).await?;
        }

        let pace = if cfg!(test) { 0 } else { delay_ms };
        if !steps.is_empty() {
            cua.send_key_sequence(&m.backend_ref, &steps, pace).await?;
        }

        let mut events_sent = steps.len() as u32;
        if use_clipboard {
            paste_text_via_clipboard(st, &m, provider.as_ref(), text).await?;
            events_sent = events_sent.saturating_add(1);
        }
        Ok(events_sent)
    }
    .await;

    let events_sent = match send_res {
        Ok(n) => n,
        Err(err) => {
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_send_keys",
                req.intent.clone(),
                traj_args,
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };

    // Never log raw `text`, clipboard contents, or key names in audit or trajectory logs.
    audit(
        st,
        user,
        "machine.send_keys",
        &m,
        serde_json::json!({
            "key_count": req.keys.len(),
            "text_len": text_chars,
            "events_sent": events_sent,
            "unicode_mode": unicode_mode,
            "clipboard_paste": use_clipboard,
            "release_all": release_all,
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_send_keys",
        req.intent.clone(),
        serde_json::json!({
            "key_count": req.keys.len(),
            "text_len": text_chars,
            "events_sent": events_sent,
            "unicode_mode": unicode_mode,
            "clipboard_paste": use_clipboard,
            "release_all": release_all,
            "action": req.action,
            "hold_ms": req.hold_ms,
        }),
        None,
        None,
        None,
    )
    .await;

    Ok(SendKeysResponse { events_sent })
}

fn resolve_key_action(action: Option<KeyAction>, hold_ms: Option<u32>) -> LabResult<KeyAction> {
    if let Some(h) = hold_ms
        && (h == 0 || h > MAX_KEY_HOLD_MS)
    {
        return Err(LabError::invalid(
            format!("hold_ms must be between 1 and {MAX_KEY_HOLD_MS}"),
            None,
        )
        .on_field("hold_ms"));
    }
    match (action, hold_ms) {
        (Some(KeyAction::Hold { hold_ms: h }), _) => {
            if h == 0 || h > MAX_KEY_HOLD_MS {
                return Err(LabError::invalid(
                    format!("hold_ms must be between 1 and {MAX_KEY_HOLD_MS}"),
                    None,
                )
                .on_field("hold_ms"));
            }
            Ok(KeyAction::Hold { hold_ms: h })
        }
        (None | Some(KeyAction::Press), Some(h)) => Ok(KeyAction::Hold { hold_ms: h }),
        (Some(a), _) => Ok(a),
        (None, None) => Ok(KeyAction::Press),
    }
}

/// Release all held virtual keyboard keys, modifiers, and mouse buttons on a running guest.
pub(crate) async fn release_inputs(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<()> {
    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();
    let release_res = match provider.require_cua() {
        Ok(cua) => cua.release_all_inputs(&m.backend_ref).await,
        Err(err) => Err(err),
    };
    if let Err(err) = release_res {
        emit_trajectory(
            st,
            user,
            m.id,
            "guest_release_inputs",
            None,
            serde_json::json!({}),
            None,
            None,
            Some(err.to_string()),
        )
        .await;
        return Err(err);
    }
    audit(
        st,
        user,
        "machine.release_inputs",
        &m,
        serde_json::json!({}),
    )
    .await?;
    emit_trajectory(
        st,
        user,
        m.id,
        "guest_release_inputs",
        None,
        serde_json::json!({}),
        None,
        None,
        None,
    )
    .await;
    Ok(())
}

/// Build the batched [`MouseStep`] list for a pointer action in tablet coordinates (`0..=32767`).
pub(crate) fn build_mouse_steps(
    action: MouseAction,
    tx: u32,
    ty: u32,
    drag_target: Option<(u32, u32)>,
    scroll_dy: i32,
    scroll_dx: i32,
) -> Vec<MouseStep> {
    let opt_dwell = |ms: u32| (ms > 0).then_some(ms);
    let move_dwell = if action == MouseAction::Move {
        None
    } else {
        opt_dwell(MOUSE_MOVE_SETTLE_MS)
    };
    let mut steps = vec![MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
        move_dwell,
    )];

    let push_click = |steps: &mut Vec<MouseStep>, button: MouseButton, gap_after: Option<u32>| {
        steps.push(MouseStep::new(
            vec![MouseInputEvent::Button { button, down: true }],
            opt_dwell(MOUSE_CLICK_HOLD_MS),
        ));
        steps.push(MouseStep::new(
            vec![MouseInputEvent::Button {
                button,
                down: false,
            }],
            gap_after,
        ));
    };

    match action {
        MouseAction::Move => {}
        MouseAction::Click => push_click(&mut steps, MouseButton::Left, None),
        MouseAction::RightClick => push_click(&mut steps, MouseButton::Right, None),
        MouseAction::MiddleClick => push_click(&mut steps, MouseButton::Middle, None),
        MouseAction::DoubleClick => {
            push_click(
                &mut steps,
                MouseButton::Left,
                opt_dwell(MOUSE_DOUBLE_CLICK_GAP_MS),
            );
            push_click(&mut steps, MouseButton::Left, None);
        }
        MouseAction::TripleClick => {
            push_click(
                &mut steps,
                MouseButton::Left,
                opt_dwell(MOUSE_DOUBLE_CLICK_GAP_MS),
            );
            push_click(
                &mut steps,
                MouseButton::Left,
                opt_dwell(MOUSE_DOUBLE_CLICK_GAP_MS),
            );
            push_click(&mut steps, MouseButton::Left, None);
        }
        MouseAction::MouseDown => {
            steps.push(MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                }],
                None,
            ));
        }
        MouseAction::MouseUp => {
            steps.push(MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                }],
                None,
            ));
        }
        MouseAction::Drag => {
            let (t2x, t2y) = drag_target.unwrap_or((tx, ty));
            steps.push(MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                }],
                opt_dwell(MOUSE_DRAG_PRESS_DWELL_MS),
            ));
            for step in 1..=DRAG_STEPS {
                let ix = (i64::from(tx)
                    + (i64::from(t2x) - i64::from(tx)) * i64::from(step) / i64::from(DRAG_STEPS))
                    as u32;
                let iy = (i64::from(ty)
                    + (i64::from(t2y) - i64::from(ty)) * i64::from(step) / i64::from(DRAG_STEPS))
                    as u32;
                let dwell = if step < DRAG_STEPS {
                    opt_dwell(MOUSE_DRAG_STEP_MS)
                } else {
                    opt_dwell(MOUSE_DRAG_RELEASE_SETTLE_MS)
                };
                steps.push(MouseStep::new(
                    vec![MouseInputEvent::AbsMove { x: ix, y: iy }],
                    dwell,
                ));
            }
            steps.push(MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                }],
                None,
            ));
        }
        MouseAction::Scroll => {
            let push_wheel =
                |steps: &mut Vec<MouseStep>, button: MouseButton, ticks: u32, more: bool| {
                    for i in 0..ticks {
                        let has_next = (i + 1 < ticks) || more;
                        steps.push(MouseStep::new(
                            vec![
                                MouseInputEvent::Button { button, down: true },
                                MouseInputEvent::Button {
                                    button,
                                    down: false,
                                },
                            ],
                            if has_next {
                                opt_dwell(MOUSE_SCROLL_GAP_MS)
                            } else {
                                None
                            },
                        ));
                    }
                };
            if scroll_dy != 0 {
                let btn = if scroll_dy > 0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                };
                push_wheel(&mut steps, btn, scroll_dy.unsigned_abs(), scroll_dx != 0);
            }
            if scroll_dx != 0 {
                let btn = if scroll_dx > 0 {
                    MouseButton::WheelRight
                } else {
                    MouseButton::WheelLeft
                };
                push_wheel(&mut steps, btn, scroll_dx.unsigned_abs(), false);
            }
        }
    }

    steps
}

fn parse_modifier_keycodes(modifiers: &[String]) -> LabResult<Vec<u32>> {
    let mut codes = Vec::new();
    for spec in modifiers {
        for code in keymap::parse_key_chord(spec).map_err(|e| e.on_field("modifiers"))? {
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
    }
    Ok(codes)
}

/// Drop guard ensuring held modifier keys are released if the caller cancels the HTTP future
/// mid-operation (e.g. during a multi-step drag).
struct ModifierReleaseGuard {
    provider: Arc<dyn Provider>,
    backend_ref: String,
    armed: bool,
}

impl Drop for ModifierReleaseGuard {
    fn drop(&mut self) {
        if self.armed {
            let provider = self.provider.clone();
            let backend_ref = self.backend_ref.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Some(cua) = provider.as_cua() {
                        let _ = cua.release_all_inputs(&backend_ref).await;
                    }
                });
            }
        }
    }
}

/// Execute `op` while holding `modifier_codes` down via `KeyAction::Down` -> `op` -> `KeyAction::Up`.
/// On any failure or future cancellation, invokes `provider.release_all_inputs` best-effort so
/// modifiers never stick down in the guest.
async fn with_modifiers<F>(
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    modifier_codes: &[u32],
    op: F,
) -> LabResult<()>
where
    F: std::future::Future<Output = LabResult<()>>,
{
    if modifier_codes.is_empty() {
        return op.await;
    }
    let down = KeyChordStep {
        keycodes: modifier_codes.to_vec(),
        action: KeyAction::Down,
        delay_ms: None,
    };
    let up = KeyChordStep {
        keycodes: modifier_codes.to_vec(),
        action: KeyAction::Up,
        delay_ms: None,
    };
    let cua = provider.require_cua()?;
    cua.send_key_sequence(backend_ref, &[down], 0).await?;
    let mut guard = ModifierReleaseGuard {
        provider: provider.clone(),
        backend_ref: backend_ref.to_owned(),
        armed: true,
    };
    let res = op.await;
    if let Err(err) = res {
        guard.armed = false;
        let _ = cua.release_all_inputs(backend_ref).await;
        return Err(err);
    }
    guard.armed = false;
    if let Err(err) = cua.send_key_sequence(backend_ref, &[up], 0).await {
        let _ = cua.release_all_inputs(backend_ref).await;
        return Err(err);
    }
    Ok(())
}

/// Validate and send virtual pointer actions in framebuffer pixel coordinates (or epoch-scoped
/// `target_ref`) to a running guest via a single batched `send_mouse_sequence` RPC.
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

    let (scroll_dy, scroll_dx) = if req.action == MouseAction::Scroll {
        let dy = req.scroll_delta.unwrap_or(0);
        let dx = req.scroll_dx.unwrap_or(0);
        if dy == 0 && dx == 0 {
            return Err(LabError::invalid(
                "scroll_delta or scroll_dx must be non-zero for scroll",
                Some("Pass scroll_delta (vertical) and/or scroll_dx (horizontal) in -20..=20."),
            )
            .on_field("scroll_delta"));
        }
        if !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&dy) {
            return Err(LabError::invalid(
                format!("scroll_delta must be between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"),
                None,
            )
            .on_field("scroll_delta"));
        }
        if !(-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&dx) {
            return Err(LabError::invalid(
                format!("scroll_dx must be between -{MAX_SCROLL_DELTA} and {MAX_SCROLL_DELTA}"),
                None,
            )
            .on_field("scroll_dx"));
        }
        (dy, dx)
    } else {
        (0, 0)
    };

    let modifier_codes = parse_modifier_keycodes(&req.modifiers)?;

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    // Resolve `target_ref` + `epoch` when supplied (returns 409 Conflict with "stale_ref" on mismatch).
    let ref_point = if let Some(ref target_ref) = req.target_ref {
        let bounds = st.ui_epochs.resolve(m.id, req.epoch, target_ref)?;
        Some(bounds.click_point()?)
    } else {
        None
    };

    // Query lightweight display_geometry (cached or worker RPC — no hidden screenshot dump!).
    let (raw_x, raw_y, screen_width, screen_height, drag_pixels) = if let Some((rx, ry)) = ref_point
    {
        let geom = resolve_display_geometry(st, &m, provider.as_ref()).await?;
        let drag = match req.action {
            MouseAction::Drag => {
                let to_x = req.to_x.unwrap_or(rx);
                let to_y = req.to_y.unwrap_or(ry);
                if let Some((sw, sh)) = explicit_dims {
                    scale_to_tablet(to_x, sw).map_err(|e| e.on_field("to_x"))?;
                    scale_to_tablet(to_y, sh).map_err(|e| e.on_field("to_y"))?;
                    let (ftx, fty, _, _) =
                        rescale_downscaled_point(to_x, to_y, sw, sh, geom.width, geom.height);
                    Some((ftx, fty))
                } else {
                    Some((to_x, to_y))
                }
            }
            _ => None,
        };
        (rx, ry, geom.width, geom.height, drag)
    } else if let Some((sw, sh)) = explicit_dims {
        // Validate inbound coordinates in the caller's declared image space first.
        scale_to_tablet(req.x, sw).map_err(|e| e.on_field("x"))?;
        scale_to_tablet(req.y, sh).map_err(|e| e.on_field("y"))?;
        if req.action == MouseAction::Drag {
            scale_to_tablet(req.to_x.unwrap_or(req.x), sw).map_err(|e| e.on_field("to_x"))?;
            scale_to_tablet(req.to_y.unwrap_or(req.y), sh).map_err(|e| e.on_field("to_y"))?;
        }

        // Transparently rescale when (sw, sh) represents a downscaled screenshot of a larger display.
        let geom_opt = resolve_display_geometry(st, &m, provider.as_ref())
            .await
            .ok();
        let (fx, fy, fw, fh) = if let Some(geom) = geom_opt {
            rescale_downscaled_point(req.x, req.y, sw, sh, geom.width, geom.height)
        } else {
            (req.x, req.y, sw, sh)
        };
        let drag = match req.action {
            MouseAction::Drag => {
                let to_x = req.to_x.unwrap_or(req.x);
                let to_y = req.to_y.unwrap_or(req.y);
                let (ftx, fty, _, _) = if let Some(geom) = geom_opt {
                    rescale_downscaled_point(to_x, to_y, sw, sh, geom.width, geom.height)
                } else {
                    (to_x, to_y, sw, sh)
                };
                Some((ftx, fty))
            }
            _ => None,
        };
        (fx, fy, fw, fh, drag)
    } else {
        let geom = resolve_display_geometry(st, &m, provider.as_ref()).await?;
        let drag = match req.action {
            MouseAction::Drag => {
                let to_x = req.to_x.unwrap_or(req.x);
                let to_y = req.to_y.unwrap_or(req.y);
                Some((to_x, to_y))
            }
            _ => None,
        };
        (req.x, req.y, geom.width, geom.height, drag)
    };

    let tx = scale_to_tablet(raw_x, screen_width).map_err(|e| e.on_field("x"))?;
    let ty = scale_to_tablet(raw_y, screen_height).map_err(|e| e.on_field("y"))?;
    let drag_target = match drag_pixels {
        Some((to_x, to_y)) => {
            let t2x = scale_to_tablet(to_x, screen_width).map_err(|e| e.on_field("to_x"))?;
            let t2y = scale_to_tablet(to_y, screen_height).map_err(|e| e.on_field("to_y"))?;
            Some((t2x, t2y))
        }
        None => None,
    };

    let steps = build_mouse_steps(req.action, tx, ty, drag_target, scroll_dy, scroll_dx);

    let traj_args = serde_json::json!({
        "action": req.action,
        "x": raw_x,
        "y": raw_y,
        "to_x": req.to_x,
        "to_y": req.to_y,
        "scroll_delta": req.scroll_delta,
        "scroll_dx": req.scroll_dx,
        "modifiers": req.modifiers,
        "target_ref": req.target_ref,
        "epoch": req.epoch,
    });

    if let Err(err) = with_modifiers(&provider, &m.backend_ref, &modifier_codes, async {
        provider
            .require_cua()?
            .send_mouse_sequence(&m.backend_ref, &steps)
            .await
    })
    .await
    {
        emit_trajectory(
            st,
            user,
            m.id,
            "guest_mouse",
            req.intent.clone(),
            traj_args,
            None,
            None,
            Some(err.to_string()),
        )
        .await;
        return Err(err);
    }

    audit(
        st,
        user,
        "machine.mouse",
        &m,
        serde_json::json!({
            "action": req.action,
            "x": raw_x,
            "y": raw_y,
            "used_target_ref": req.target_ref.is_some(),
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_mouse",
        req.intent.clone(),
        traj_args,
        None,
        None,
        None,
    )
    .await;

    Ok(MouseResponse {
        action: req.action,
        x: raw_x,
        y: raw_y,
        screen_width,
        screen_height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rescale_downscaled_point_maps_downscaled_to_full_framebuffer() {
        // 1920x1080 downscaled to 1280x720 -> (640, 360) maps to (960, 540).
        assert_eq!(
            rescale_downscaled_point(640, 360, 1280, 720, 1920, 1080),
            (960, 540, 1920, 1080)
        );
        // Exact match is identity.
        assert_eq!(
            rescale_downscaled_point(100, 200, 1280, 800, 1280, 800),
            (100, 200, 1280, 800)
        );
        // Larger caller space than framebuffer (e.g. fake 1x1) is not squashed.
        assert_eq!(
            rescale_downscaled_point(100, 200, 1280, 800, 1, 1),
            (100, 200, 1280, 800)
        );
    }

    #[test]
    fn build_mouse_steps_generates_smooth_drag_triple_click_and_horizontal_scroll() {
        // Smooth drag uses 8..=12 interpolated move steps (10 moves + initial move + down + up = 13).
        let drag = build_mouse_steps(MouseAction::Drag, 0, 0, Some((32767, 32767)), 0, 0);
        assert_eq!(drag.len(), (DRAG_STEPS as usize) + 3);
        assert!((8..=12).contains(&DRAG_STEPS));
        assert_eq!(
            drag[1].events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: true,
            }]
        );
        assert_eq!(
            drag[drag.len() - 2].events,
            vec![MouseInputEvent::AbsMove { x: 32767, y: 32767 }]
        );
        assert_eq!(
            drag.last().unwrap().events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false,
            }]
        );

        // Triple click = 1 move + 3 * (down + up) = 7 steps.
        let triple = build_mouse_steps(MouseAction::TripleClick, 100, 200, None, 0, 0);
        assert_eq!(triple.len(), 7);

        // Horizontal + vertical scroll emits WheelDown + WheelLeft.
        let scroll = build_mouse_steps(MouseAction::Scroll, 500, 500, None, -1, -2);
        assert_eq!(scroll.len(), 4);
        assert_eq!(
            scroll[1].events[0],
            MouseInputEvent::Button {
                button: MouseButton::WheelDown,
                down: true,
            }
        );
        assert_eq!(
            scroll[2].events[0],
            MouseInputEvent::Button {
                button: MouseButton::WheelLeft,
                down: true,
            }
        );
    }

    #[test]
    fn unicode_mode_routing_handles_ascii_clipboard_and_auto() {
        assert!(!should_use_clipboard_paste("hello", UnicodeMode::Ascii));
        assert!(!should_use_clipboard_paste("café", UnicodeMode::Ascii));
        assert!(should_use_clipboard_paste("hello", UnicodeMode::Clipboard));
        assert!(!should_use_clipboard_paste("hello", UnicodeMode::Auto));
        assert!(should_use_clipboard_paste("café", UnicodeMode::Auto));
        assert!(should_use_clipboard_paste(
            &"a".repeat(65),
            UnicodeMode::Auto
        ));
    }

    #[test]
    fn display_geometry_cache_stores_and_invalidates() {
        let cache = DisplayGeometryCache::default();
        let mid = Uuid::new_v4();
        let geom = DisplayGeometry::from_physical_with_scale(2880, 1800, 2.0);
        assert!(cache.get(mid).is_none());
        cache.put(mid, geom);
        assert_eq!(cache.get(mid), Some(geom));
        cache.invalidate(mid);
        assert!(cache.get(mid).is_none());

        // Expired entries removed by `get` must also be removed from `lru` (no leak).
        let stale_id = Uuid::new_v4();
        {
            let mut inner = crate::lock_unpoison(&cache.inner);
            inner.entries.insert(
                stale_id,
                CachedGeometry {
                    geometry: geom,
                    cached_at: Instant::now()
                        .checked_sub(GEOMETRY_CACHE_TTL + Duration::from_secs(1))
                        .unwrap(),
                },
            );
            inner.lru.push_back(stale_id);
        }
        assert!(cache.get(stale_id).is_none());
        let inner = crate::lock_unpoison(&cache.inner);
        assert!(!inner.lru.contains(&stale_id));
    }

    fn fake_machine(os: lab_core::OsFamily, backend_ref: &str) -> Machine {
        let now = time::OffsetDateTime::now_utc();
        Machine {
            id: Uuid::new_v4(),
            name: "clip-test-vm".into(),
            owner_id: Uuid::new_v4(),
            owner_login: "alice@example.com".into(),
            os,
            os_variant: match os {
                lab_core::OsFamily::Windows => "win11-24h2".into(),
                lab_core::OsFamily::Linux => "ubuntu-24.04".into(),
                lab_core::OsFamily::MacOs => "macos-15".into(),
            },
            provider: lab_core::ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "local".into(),
            backend_ref: backend_ref.into(),
            state: lab_core::MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 32,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: now,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: now,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::normal(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        }
    }

    #[tokio::test]
    async fn paste_text_via_clipboard_uses_atomic_swap_and_minimizes_interactive_calls() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as B64;
        use lab_core::{ExecOutput, OsFamily};

        let app = crate::test_support::test_app().await;
        let machine = fake_machine(OsFamily::Linux, "vm-clip-lin");
        app.provider.add_ours(
            &machine.backend_ref,
            lab_core::MachineState::Running,
            machine.resources.clone(),
        );

        let install_linux_handler = |prior_stdout: Option<String>| {
            let calls = Arc::new(Mutex::new(Vec::<String>::new()));
            let calls_ref = Arc::clone(&calls);
            *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
                let mut list = calls_ref.lock().unwrap();
                let call_idx = list.len();
                list.push(args.join(" "));
                let stdout = if call_idx == 0 {
                    prior_stdout.clone().unwrap_or_default()
                } else {
                    String::new()
                };
                Some(ExecOutput {
                    exit_code: 0,
                    stdout,
                    stderr: String::new(),
                })
            }));
            calls
        };

        // 1. Prior clipboard differs from pasted text: 2 interactive calls (swap + restore),
        //    down from 3 (get + set + restore).
        let prior = "prior clipboard value";
        let pasted = "日本語テスト 🚀";
        let calls = install_linux_handler(Some(format!(
            "{}{}\n",
            clipboard::CLIPBOARD_B64_PREFIX,
            B64.encode(prior)
        )));
        app.provider.sent_keys.lock().unwrap().clear();
        paste_text_via_clipboard(&app.state, &machine, app.provider.as_ref(), pasted)
            .await
            .expect("swap + paste + restore succeeds");
        assert_eq!(
            calls.lock().unwrap().len(),
            2,
            "expected 2 interactive calls (swap + restore), not 3"
        );
        assert_eq!(
            app.provider.sent_keys.lock().unwrap().len(),
            1,
            "expected single Ctrl+V paste chord"
        );

        // 2. Prior clipboard already equals pasted text: 1 interactive call (swap only, skip restore).
        let calls = install_linux_handler(Some(format!(
            "{}{}\n",
            clipboard::CLIPBOARD_B64_PREFIX,
            B64.encode(pasted)
        )));
        app.provider.sent_keys.lock().unwrap().clear();
        paste_text_via_clipboard(&app.state, &machine, app.provider.as_ref(), pasted)
            .await
            .expect("swap + paste without redundant restore succeeds");
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "expected 1 interactive call when prior == text"
        );
        assert_eq!(app.provider.sent_keys.lock().unwrap().len(), 1);

        // 3. Empty prior clipboard (`TESTLAB_CLIP_B64:\n`): restores empty clipboard (2 calls).
        let calls = install_linux_handler(Some(format!("{}\n", clipboard::CLIPBOARD_B64_PREFIX)));
        app.provider.sent_keys.lock().unwrap().clear();
        paste_text_via_clipboard(&app.state, &machine, app.provider.as_ref(), pasted)
            .await
            .expect("empty prior clipboard swap + restore succeeds");
        assert_eq!(
            calls.lock().unwrap().len(),
            2,
            "expected swap + restore to clear empty prior clipboard"
        );
        assert_eq!(app.provider.sent_keys.lock().unwrap().len(), 1);

        // 4. Prior clipboard unavailable (no marker emitted, write still succeeds): 1 interactive call.
        let calls = install_linux_handler(None);
        app.provider.sent_keys.lock().unwrap().clear();
        paste_text_via_clipboard(&app.state, &machine, app.provider.as_ref(), pasted)
            .await
            .expect("unavailable prior clipboard tolerates missing marker");
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "expected 1 interactive call when prior clipboard could not be read"
        );
        assert_eq!(app.provider.sent_keys.lock().unwrap().len(), 1);

        // 5. Windows atomic swap + restore uses 2 interactive calls when prior != text, 1 when equal,
        //    and never leaks clipboard content when the swap exits non-zero.
        let win_machine = fake_machine(OsFamily::Windows, "vm-clip-win");
        app.provider.add_ours(
            &win_machine.backend_ref,
            lab_core::MachineState::Running,
            win_machine.resources.clone(),
        );
        let win_calls = Arc::new(Mutex::new(0usize));
        let win_calls_ref = Arc::clone(&win_calls);
        let prior_line = format!("{}{}\n", clipboard::CLIPBOARD_B64_PREFIX, B64.encode(prior));
        *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
            let mut n = win_calls_ref.lock().unwrap();
            let idx = *n;
            *n += 1;
            let stdout_b64 = if idx == 0 {
                B64.encode(&prior_line)
            } else {
                String::new()
            };
            let wrap = serde_json::json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": stdout_b64,
                "stderr_b64": "",
            });
            Some(ExecOutput {
                exit_code: 0,
                stdout: format!("{}{wrap}\n", super::super::session::WIN_IX_RESULT_PREFIX),
                stderr: String::new(),
            })
        }));
        app.provider.sent_keys.lock().unwrap().clear();
        paste_text_via_clipboard(&app.state, &win_machine, app.provider.as_ref(), pasted)
            .await
            .expect("Windows swap + paste + restore succeeds");
        assert_eq!(*win_calls.lock().unwrap(), 2);
        assert_eq!(app.provider.sent_keys.lock().unwrap().len(), 1);

        // Swap failure never echoes clipboard text in the returned error.
        let secret = "TOP_SECRET_CLIPBOARD_VALUE_42";
        *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
            let wrap = serde_json::json!({
                "timed_out": false,
                "exit_code": 1,
                "stdout_b64": B64.encode(secret),
                "stderr_b64": B64.encode(secret),
            });
            Some(ExecOutput {
                exit_code: 0,
                stdout: format!("{}{wrap}\n", super::super::session::WIN_IX_RESULT_PREFIX),
                stderr: String::new(),
            })
        }));
        let err = paste_text_via_clipboard(&app.state, &win_machine, app.provider.as_ref(), secret)
            .await
            .expect_err("non-zero swap exit code must fail");
        assert!(
            !err.to_string().contains(secret),
            "clipboard secret must never leak in error message: {err}"
        );
    }
}
