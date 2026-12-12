//! Desktop UI accessibility-tree inspection (`POST /api/machines/{id}/ui-tree`) and window focus
//! (`POST /api/machines/{id}/focus-window`) services across Windows, Linux (X11 + Wayland), and
//! macOS (`AXUIElement`).

pub(crate) mod epoch;
pub(crate) mod linux;
pub(crate) mod macos;
pub(crate) mod windows;
pub(crate) mod yaml;

use std::time::Duration;

use lab_core::{
    ExecShell, FocusWindowRequest, LabError, LabResult, Machine, OsFamily, Provider, UiElement,
    UiTreeFormat, UiTreeRequest, UiTreeResponse,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::input::resolve_display_geometry;
use super::{emit_trajectory, load_running_guest, require_hitl_unpaused, session};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Marker prefix printed by UI tree scripts before the compact JSON payload.
pub(crate) const UITREE_JSON_PREFIX: &str = "TESTLAB_UITREE_JSON:";

/// Marker prefix printed by focus-window scripts before their compact JSON payload.
pub(crate) const FOCUS_JSON_PREFIX: &str = "TESTLAB_FOCUS_JSON:";

/// Default / clamped bounds for `POST /api/machines/{id}/ui-tree`.
const DEFAULT_UI_TREE_MAX_DEPTH: u32 = 3;
const MIN_UI_TREE_MAX_DEPTH: u32 = 1;
const MAX_UI_TREE_MAX_DEPTH: u32 = 6;
const DEFAULT_UI_TREE_MAX_ELEMENTS: u32 = 150;
const MIN_UI_TREE_MAX_ELEMENTS: u32 = 1;
const MAX_UI_TREE_MAX_ELEMENTS: u32 = 500;
const MAX_UI_WINDOW_FILTER_LEN: usize = 256;

/// Maximum absolute coordinate or dimension magnitude (in pixels) accepted for a UI window or
/// element. AT-SPI returns `INT_MIN` (`-2147483648`, sometimes offset by relative child coords)
/// for offscreen/unmapped widgets; any real desktop coordinate is well within ±1,000,000 px.
pub(crate) const MAX_VALID_UI_COORD: i32 = 1_000_000;

/// Response of `POST /api/machines/{id}/focus-window`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct FocusWindowResponse {
    /// `true` when a matching window was focused and raised.
    pub focused: bool,
    /// Title of the window that received focus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Owning process name of the focused window, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
}

fn has_valid_bounds(x: i32, y: i32, width: i32, height: i32) -> bool {
    (1..=MAX_VALID_UI_COORD).contains(&width)
        && (1..=MAX_VALID_UI_COORD).contains(&height)
        && (-MAX_VALID_UI_COORD..=MAX_VALID_UI_COORD).contains(&x)
        && (-MAX_VALID_UI_COORD..=MAX_VALID_UI_COORD).contains(&y)
}

fn retain_valid_elements(elements: &mut Vec<UiElement>) {
    elements.retain_mut(|el| {
        if !has_valid_bounds(el.x, el.y, el.width, el.height) {
            return false;
        }
        retain_valid_elements(&mut el.children);
        true
    });
}

/// Enforce `max_elements` across the full hierarchical element tree, setting `truncated = true`
/// if any node is dropped.
fn clamp_element_tree(elements: &mut Vec<UiElement>, max_elements: usize) -> bool {
    let mut remaining = max_elements;
    clamp_element_tree_rec(elements, &mut remaining)
}

fn clamp_element_tree_rec(elements: &mut Vec<UiElement>, remaining: &mut usize) -> bool {
    let mut truncated = false;
    let mut kept = Vec::with_capacity(elements.len().min(*remaining));
    for mut el in std::mem::take(elements) {
        if *remaining == 0 {
            truncated = true;
            break;
        }
        *remaining -= 1;
        if !el.children.is_empty() && clamp_element_tree_rec(&mut el.children, remaining) {
            truncated = true;
        }
        kept.push(el);
    }
    *elements = kept;
    truncated
}

/// Multiply every window and element coordinate in `resp` by `scale` (used when macOS AX returned
/// logical points on a Retina display whose `DisplayGeometry::scale_factor > 1.0`).
fn scale_ui_tree_coords(resp: &mut UiTreeResponse, scale: f32) {
    if !scale.is_finite() || (scale - 1.0).abs() <= f32::EPSILON || scale <= 0.0 {
        return;
    }
    let s = f64::from(scale);
    let scale_i32 = |v: i32| -> i32 {
        (f64::from(v) * s)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    };
    for w in &mut resp.windows {
        w.x = scale_i32(w.x);
        w.y = scale_i32(w.y);
        w.width = scale_i32(w.width).max(1);
        w.height = scale_i32(w.height).max(1);
        w.center_x = w.x.saturating_add(w.width / 2);
        w.center_y = w.y.saturating_add(w.height / 2);
    }
    scale_elements_rec(&mut resp.elements, s);
}

fn scale_elements_rec(elements: &mut [UiElement], s: f64) {
    let scale_i32 = |v: i32| -> i32 {
        (f64::from(v) * s)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
    };
    for el in elements {
        el.x = scale_i32(el.x);
        el.y = scale_i32(el.y);
        el.width = scale_i32(el.width).max(1);
        el.height = scale_i32(el.height).max(1);
        el.center_x = el.x.saturating_add(el.width / 2);
        el.center_y = el.y.saturating_add(el.height / 2);
        if !el.children.is_empty() {
            scale_elements_rec(&mut el.children, s);
        }
    }
}

/// Extract optional `backing_scale_factor` reported by the macOS guest probe so we never
/// double-scale coordinates that the JXA script already scaled to physical pixels.
fn extract_guest_backing_scale(stdout: &str) -> Option<f32> {
    let json_str = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(UITREE_JSON_PREFIX))?;
    let val: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let scale = val.get("backing_scale_factor")?.as_f64()? as f32;
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

/// Fetch and parse a guest UI tree without recording audit entries (reused by `wait_for`).
pub(crate) async fn fetch_ui_tree_raw(
    st: &AppState,
    m: &Machine,
    provider: &dyn Provider,
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
    format: UiTreeFormat,
) -> LabResult<UiTreeResponse> {
    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            windows::build_ui_tree_script(window_filter, max_depth, max_elements),
        ),
        OsFamily::Linux => (
            ExecShell::Sh,
            linux::build_ui_tree_script(window_filter, max_depth, max_elements),
        ),
        OsFamily::MacOs => (
            ExecShell::Sh,
            macos::build_ui_tree_script(window_filter, max_depth, max_elements),
        ),
    };

    let out = match session::run_interactive_script(
        st,
        m,
        provider,
        shell,
        &script,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(st, m, e).await),
    };

    if m.os == OsFamily::MacOs && out.stdout.contains(macos::MACOS_TCC_DENIED_MARKER) {
        return Err(LabError::unsupported_with_hint(
            "UI tree inspection on macOS requires Accessibility (TCC) permission",
            "Enable Accessibility permission for the guest agent in System Settings → Privacy & Security → Accessibility, or use guest_screenshot.",
        ));
    }

    let mut resp = parse_ui_tree_output(&out.stdout, &out.stderr, out.exit_code)?;
    // On macOS Retina displays, `System Events` / `AXUIElement` reports logical points while
    // `UiEpochStore` / `guest_mouse` / `guest_act` operate in physical framebuffer pixels.
    // If the guest probe did not already apply `backingScaleFactor > 1.0`, scale via `DisplayGeometry`.
    if m.os == OsFamily::MacOs {
        let guest_scale = extract_guest_backing_scale(&out.stdout).unwrap_or(1.0);
        if guest_scale <= 1.0
            && let Ok(geom) = resolve_display_geometry(st, m, provider).await
            && geom.scale_factor > 1.0
        {
            scale_ui_tree_coords(&mut resp, geom.scale_factor);
        }
    }
    if clamp_element_tree(&mut resp.elements, max_elements as usize) {
        resp.truncated = true;
    }
    let refs = epoch::assign_refs(&mut resp.elements);
    resp.epoch = st.ui_epochs.record_snapshot(m.id, refs);
    if format == UiTreeFormat::Yaml {
        resp.yaml = Some(yaml::serialize_ui_tree(&resp));
    }
    Ok(resp)
}

/// Inspect visible desktop windows and interactive UI elements inside the active guest desktop.
pub(crate) async fn ui_tree(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UiTreeRequest,
) -> LabResult<UiTreeResponse> {
    let window_filter = req
        .window
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(w) = window_filter
        && w.len() > MAX_UI_WINDOW_FILTER_LEN
    {
        return Err(LabError::invalid(
            format!("window filter exceeds {MAX_UI_WINDOW_FILTER_LEN} bytes"),
            None,
        )
        .on_field("window"));
    }
    let max_depth = req
        .max_depth
        .unwrap_or(DEFAULT_UI_TREE_MAX_DEPTH)
        .clamp(MIN_UI_TREE_MAX_DEPTH, MAX_UI_TREE_MAX_DEPTH);
    let max_elements = req
        .max_elements
        .unwrap_or(DEFAULT_UI_TREE_MAX_ELEMENTS)
        .clamp(MIN_UI_TREE_MAX_ELEMENTS, MAX_UI_TREE_MAX_ELEMENTS);
    let format = req.format.unwrap_or_default();

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let resp = match fetch_ui_tree_raw(
        st,
        &m,
        provider.as_ref(),
        window_filter,
        max_depth,
        max_elements,
        format,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_ui_tree",
                None,
                serde_json::json!({
                    "window": window_filter,
                    "format": format,
                    "max_depth": max_depth,
                    "max_elements": max_elements,
                }),
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };

    let element_count = count_elements(&resp.elements);
    audit(
        st,
        user,
        "machine.ui_tree",
        &m,
        serde_json::json!({
            "window_count": resp.windows.len(),
            "element_count": element_count,
            "truncated": resp.truncated,
            "epoch": resp.epoch,
            "format": format,
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_ui_tree",
        None,
        serde_json::json!({
            "window": window_filter,
            "format": format,
            "max_depth": max_depth,
            "max_elements": max_elements,
            "window_count": resp.windows.len(),
            "element_count": element_count,
            "truncated": resp.truncated,
            "epoch": resp.epoch,
        }),
        None,
        None,
        None,
    )
    .await;

    Ok(resp)
}

/// Focus and raise a visible desktop window matching `title` and/or `process_name`.
pub(crate) async fn focus_window(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &FocusWindowRequest,
) -> LabResult<FocusWindowResponse> {
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let process_name = req
        .process_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if title.is_none() && process_name.is_none() {
        return Err(LabError::invalid(
            "Provide at least one of `title` or `process_name`",
            Some("Pass a window title substring or owning process name to focus."),
        )
        .on_field("title"));
    }
    if let Some(t) = title
        && t.len() > MAX_UI_WINDOW_FILTER_LEN
    {
        return Err(LabError::invalid(
            format!("title filter exceeds {MAX_UI_WINDOW_FILTER_LEN} bytes"),
            None,
        )
        .on_field("title"));
    }
    if let Some(p) = process_name
        && p.len() > MAX_UI_WINDOW_FILTER_LEN
    {
        return Err(LabError::invalid(
            format!("process_name filter exceeds {MAX_UI_WINDOW_FILTER_LEN} bytes"),
            None,
        )
        .on_field("process_name"));
    }

    let m = load_running_guest(st, user, id).await?;
    require_hitl_unpaused(st, m.id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            windows::build_focus_window_script(title, process_name),
        ),
        OsFamily::Linux => (
            ExecShell::Sh,
            linux::build_focus_window_script(title, process_name),
        ),
        OsFamily::MacOs => (
            ExecShell::Sh,
            macos::build_focus_window_script(title, process_name),
        ),
    };

    let out = match session::run_interactive_script(
        st,
        &m,
        provider.as_ref(),
        shell,
        &script,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            let err = crate::guest::explain_no_agent(st, &m, e).await;
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_focus_window",
                req.intent.clone(),
                serde_json::json!({
                    "title": title,
                    "process_name": process_name,
                }),
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };

    if m.os == OsFamily::MacOs && out.stdout.contains(macos::MACOS_TCC_DENIED_MARKER) {
        return Err(LabError::unsupported_with_hint(
            "Focusing windows on macOS requires Accessibility (TCC) permission",
            "Enable Accessibility permission for the guest agent in System Settings → Privacy & Security → Accessibility.",
        ));
    }

    let resp = match parse_focus_window_output(&out.stdout, &out.stderr, out.exit_code) {
        Ok(resp) => resp,
        Err(err) => {
            emit_trajectory(
                st,
                user,
                m.id,
                "guest_focus_window",
                req.intent.clone(),
                serde_json::json!({
                    "title": title,
                    "process_name": process_name,
                }),
                None,
                None,
                Some(err.to_string()),
            )
            .await;
            return Err(err);
        }
    };
    if !resp.focused {
        let err = LabError::conflict(
            "window_not_found: no visible desktop window matched the requested filter",
            Some("Call guest_ui_tree to inspect open window titles and process names."),
        );
        emit_trajectory(
            st,
            user,
            m.id,
            "guest_focus_window",
            req.intent.clone(),
            serde_json::json!({
                "title": title,
                "process_name": process_name,
                "focused": false,
            }),
            None,
            None,
            Some(err.to_string()),
        )
        .await;
        return Err(err);
    }

    // Focusing a window alters foreground z-order, so invalidate prior UI refs.
    st.ui_epochs.invalidate(m.id);

    audit(
        st,
        user,
        "machine.focus_window",
        &m,
        serde_json::json!({
            "focused": resp.focused,
            "has_title_filter": title.is_some(),
            "has_process_filter": process_name.is_some(),
        }),
    )
    .await?;

    emit_trajectory(
        st,
        user,
        m.id,
        "guest_focus_window",
        req.intent.clone(),
        serde_json::json!({
            "title": title,
            "process_name": process_name,
            "focused": resp.focused,
        }),
        None,
        None,
        None,
    )
    .await;

    Ok(resp)
}

fn count_elements(elements: &[UiElement]) -> usize {
    elements
        .iter()
        .map(|el| 1 + count_elements(&el.children))
        .sum()
}

pub(crate) fn parse_ui_tree_output(
    stdout: &str,
    stderr: &str,
    exit_code: i32,
) -> LabResult<UiTreeResponse> {
    let Some(json_str) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(UITREE_JSON_PREFIX))
    else {
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("UI tree inspection failed inside guest (exit {exit_code})")
        } else {
            format!("UI tree inspection failed inside guest: {detail}")
        };
        return Err(LabError::backend(
            msg,
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    let mut resp = serde_json::from_str::<UiTreeResponse>(json_str).map_err(|e| {
        LabError::backend(format!("Unreadable UI tree response from guest: {e}"), None)
    })?;
    resp.windows
        .retain(|w| has_valid_bounds(w.x, w.y, w.width, w.height));
    retain_valid_elements(&mut resp.elements);
    Ok(resp)
}

fn parse_focus_window_output(
    stdout: &str,
    stderr: &str,
    exit_code: i32,
) -> LabResult<FocusWindowResponse> {
    let Some(json_str) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(FOCUS_JSON_PREFIX))
    else {
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("Focus window failed inside guest (exit {exit_code})")
        } else {
            format!("Focus window failed inside guest: {detail}")
        };
        return Err(LabError::backend(
            msg,
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    serde_json::from_str::<FocusWindowResponse>(json_str).map_err(|e| {
        LabError::backend(
            format!("Unreadable focus-window response from guest: {e}"),
            None,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ui_tree_filters_int_min_and_invalid_bounds_recursively() {
        let payload = serde_json::json!({
            "windows": [
                {
                    "title": "Terminal",
                    "class_name": null,
                    "process_name": "gnome-terminal",
                    "x": 100, "y": 80, "width": 800, "height": 600,
                    "center_x": 500, "center_y": 380,
                    "active": true
                },
                {
                    "title": "Offscreen",
                    "class_name": null,
                    "process_name": null,
                    "x": i32::MIN, "y": i32::MIN, "width": 200, "height": 100,
                    "center_x": i32::MIN + 100, "center_y": i32::MIN + 50,
                    "active": false
                },
                {
                    "title": "LeftMonitor",
                    "class_name": null,
                    "process_name": null,
                    "x": -1200, "y": 40, "width": 800, "height": 600,
                    "center_x": -800, "center_y": 340,
                    "active": false
                }
            ],
            "elements": [
                {
                    "name": "OK",
                    "control_type": "push button",
                    "automation_id": null,
                    "x": 200, "y": 300, "width": 80, "height": 32,
                    "center_x": 240, "center_y": 316,
                    "enabled": true,
                    "children": [
                        {
                            "name": "BadChild",
                            "control_type": "label",
                            "x": i32::MIN, "y": 10, "width": 20, "height": 10,
                            "center_x": i32::MIN + 10, "center_y": 15,
                            "enabled": true
                        }
                    ]
                },
                {
                    "name": "OffscreenBoth",
                    "control_type": "label",
                    "automation_id": null,
                    "x": i32::MIN, "y": i32::MIN, "width": 50, "height": 20,
                    "center_x": i32::MIN + 25, "center_y": i32::MIN + 10,
                    "enabled": true
                },
                {
                    "name": "NegativeMonitorButton",
                    "control_type": "push button",
                    "automation_id": null,
                    "x": -500, "y": 20, "width": 100, "height": 30,
                    "center_x": -450, "center_y": 35,
                    "enabled": true
                }
            ],
            "truncated": false
        });
        let stdout = format!("{UITREE_JSON_PREFIX}{payload}\n");
        let resp = parse_ui_tree_output(&stdout, "", 0).expect("valid parse");

        let win_titles: Vec<&str> = resp.windows.iter().map(|w| w.title.as_str()).collect();
        assert_eq!(win_titles, vec!["Terminal", "LeftMonitor"]);

        let el_names: Vec<&str> = resp.elements.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(el_names, vec!["OK", "NegativeMonitorButton"]);
        assert!(resp.elements[0].children.is_empty());
    }

    #[test]
    fn os_probe_scripts_include_expected_capabilities() {
        let lin = linux::build_ui_tree_script(None, 3, 150);
        assert!(lin.contains(&format!("MAX_COORD = {MAX_VALID_UI_COORD}")));
        assert!(lin.contains("WAYLAND_DISPLAY"));
        assert!(lin.contains("STATE_FOCUSED"));
        assert!(lin.contains("hyprctl"));
        assert!(lin.contains("MAX_RAW_DEPTH = 32"));
        assert!(lin.contains("emitted_depth"));

        let win = windows::build_ui_tree_script(None, 3, 150);
        assert!(win.contains("HasKeyboardFocus"));
        assert!(win.contains("ValuePattern"));
        assert!(win.contains("TogglePattern"));
        assert!(win.contains("IsPassword"));
        assert!(win.contains("ConvertTo-Json -Depth 16 -Compress"));

        let win_deep = windows::build_ui_tree_script(None, 6, 500);
        assert!(win_deep.contains("ConvertTo-Json -Depth 16 -Compress"));
        let win_deeper = windows::build_ui_tree_script(None, 8, 500);
        assert!(win_deeper.contains("ConvertTo-Json -Depth 20 -Compress"));

        let mac = macos::build_ui_tree_script(None, 3, 150);
        assert!(mac.contains("AXIsProcessTrusted"));
        assert!(mac.contains("AXManualAccessibility"));
        assert!(mac.contains("AXEnhancedUserInterface"));
        assert!(mac.contains("'AXSecureTextField': true"));
        assert!(mac.contains("backingScaleFactor"));
        assert!(mac.contains("backing_scale_factor"));
        assert!(mac.contains(macos::MACOS_TCC_DENIED_MARKER));
        assert!(mac.contains("fileHandleWithStandardOutput"));
        assert!(!mac.contains("console.log"));

        let mac_focus = macos::build_focus_window_script(Some("Terminal"), None);
        assert!(mac_focus.contains("AXIsProcessTrusted"));
        assert!(mac_focus.contains(macos::MACOS_TCC_DENIED_MARKER));
        assert!(mac_focus.contains("fileHandleWithStandardOutput"));
        assert!(!mac_focus.contains("console.log"));
    }

    #[test]
    fn retina_scale_ui_tree_coords_doubles_logical_bounds_and_centers() {
        let payload = serde_json::json!({
            "windows": [{
                "title": "Login",
                "class_name": null,
                "process_name": "Safari",
                "x": 100, "y": 50, "width": 600, "height": 400,
                "center_x": 400, "center_y": 250,
                "active": true
            }],
            "elements": [{
                "name": "Password",
                "control_type": "AXSecureTextField",
                "automation_id": "pw-field",
                "value": null,
                "x": 200, "y": 150, "width": 160, "height": 30,
                "center_x": 280, "center_y": 165,
                "enabled": true,
                "children": [{
                    "name": "Sign In",
                    "control_type": "AXButton",
                    "x": 220, "y": 200, "width": 80, "height": 28,
                    "center_x": 260, "center_y": 214,
                    "enabled": true
                }]
            }],
            "truncated": false
        });
        let stdout = format!("{UITREE_JSON_PREFIX}{payload}\n");
        let mut resp = parse_ui_tree_output(&stdout, "", 0).unwrap();
        scale_ui_tree_coords(&mut resp, 2.0);

        let w = &resp.windows[0];
        assert_eq!(
            (w.x, w.y, w.width, w.height, w.center_x, w.center_y),
            (200, 100, 1200, 800, 800, 500)
        );

        let pw = &resp.elements[0];
        assert_eq!(pw.control_type, "AXSecureTextField");
        assert_eq!(pw.value, None);
        assert_eq!(
            (pw.x, pw.y, pw.width, pw.height, pw.center_x, pw.center_y),
            (400, 300, 320, 60, 560, 330)
        );

        let btn = &pw.children[0];
        assert_eq!(
            (
                btn.x,
                btn.y,
                btn.width,
                btn.height,
                btn.center_x,
                btn.center_y
            ),
            (440, 400, 160, 56, 520, 428)
        );
    }

    #[test]
    fn linux_desktop_setup_template_enables_a11y_and_retries_apt_update() {
        let script = include_str!("../../../images/templates/linux-desktop-setup.sh");
        assert!(script.contains("toolkit-accessibility=true"));
        assert!(
            script.contains("if apt update && apt install -y --download-only"),
            "apt update must be part of the `if` condition so `set -e` does not abort the retry loop"
        );
    }
}
