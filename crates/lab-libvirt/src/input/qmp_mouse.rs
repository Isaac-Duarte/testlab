//! Virtual pointer input encoding and sequence builders for QEMU QMP `input-send-event`.
//!
//! Every Testlab VM defines `<input type='tablet' bus='usb'/>` (`usb-tablet`), which accepts
//! absolute coordinates in `0..=32767` along both axes with zero mouse-acceleration drift, plus
//! standard buttons (`left`, `middle`, `right`) and vertical/horizontal scroll wheel ticks
//! (`wheel-up`, `wheel-down`, `wheel-left`, `wheel-right`).

use lab_core::mouse::scale_to_tablet;
use lab_core::{DisplayGeometry, LabError, LabResult, MouseButton, MouseInputEvent, MouseStep};
use serde_json::{Value, json};
use virt::connect::Connect;

use crate::connection::{Inner, is_active, lookup_for_with_facts, not_running};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

/// Default number of interpolated move steps for smooth mouse drags.
pub const DEFAULT_DRAG_INTERP_STEPS: u32 = 10;
/// Default dwell (ms) between pointer move and button transition.
pub const DEFAULT_MOVE_DWELL_MS: u32 = 20;
/// Default button hold duration (ms) during clicks.
pub const DEFAULT_CLICK_HOLD_MS: u32 = 25;
/// Default inter-click gap (ms) for double/triple clicks.
pub const DEFAULT_MULTI_CLICK_GAP_MS: u32 = 60;
/// Default per-step dwell (ms) during smooth drags.
pub const DEFAULT_DRAG_STEP_DWELL_MS: u32 = 15;
/// Maximum scroll ticks allowed per single axis in a scroll sequence.
const MAX_SCROLL_TICKS: u32 = 20;

/// Whether `button` is a latching button that can remain held down across steps (`Left`, `Middle`,
/// `Right`) rather than a momentary scroll-wheel tick (`WheelUp`/`WheelDown`/`WheelLeft`/`WheelRight`).
pub const fn is_latching_button(button: MouseButton) -> bool {
    matches!(
        button,
        MouseButton::Left | MouseButton::Middle | MouseButton::Right
    )
}

/// Encode a batch of [`MouseInputEvent`]s into one atomic QEMU QMP `input-send-event` command.
pub fn qmp_input_send_event(events: &[MouseInputEvent]) -> String {
    let mut qmp_events = Vec::with_capacity(events.len() * 2);
    for ev in events {
        match *ev {
            MouseInputEvent::AbsMove { x, y } => {
                qmp_events.push(json!({
                    "type": "abs",
                    "data": { "axis": "x", "value": x }
                }));
                qmp_events.push(json!({
                    "type": "abs",
                    "data": { "axis": "y", "value": y }
                }));
            }
            MouseInputEvent::Button { button, down } => {
                qmp_events.push(json!({
                    "type": "btn",
                    "data": { "down": down, "button": button.qmp_name() }
                }));
            }
        }
    }
    json!({
        "execute": "input-send-event",
        "arguments": { "events": qmp_events }
    })
    .to_string()
}

/// Encode a single QMP `input-send-event` command releasing all `buttons` in reverse LIFO order.
/// Returns `None` if `buttons` is empty.
pub fn qmp_release_buttons(buttons: &[MouseButton]) -> Option<String> {
    if buttons.is_empty() {
        return None;
    }
    let events: Vec<MouseInputEvent> = buttons
        .iter()
        .rev()
        .copied()
        .map(|button| MouseInputEvent::Button {
            button,
            down: false,
        })
        .collect();
    Some(qmp_input_send_event(&events))
}

/// Inspect a QMP JSON reply string and map any `"error"` object into [`LabError::Backend`].
pub fn check_qmp_reply(reply: &str) -> LabResult<()> {
    let parsed: Value = serde_json::from_str(reply)
        .map_err(|e| LabError::backend(format!("invalid QMP reply from QEMU: {e}"), None))?;
    if let Some(err) = parsed.get("error") {
        let desc = err
            .get("desc")
            .and_then(Value::as_str)
            .unwrap_or("unknown QMP error");
        let class = err
            .get("class")
            .and_then(Value::as_str)
            .unwrap_or("GenericError");
        return Err(LabError::backend(
            format!("QEMU rejected input event ({class}): {desc}"),
            None,
        ));
    }
    Ok(())
}

/// Build [`MouseStep`]s for single, double, or triple click at pixel coordinates `(x, y)`.
pub fn build_click_steps(
    x: u32,
    y: u32,
    geom: DisplayGeometry,
    button: MouseButton,
    clicks: u32,
) -> LabResult<Vec<MouseStep>> {
    if clicks == 0 {
        return Err(LabError::invalid("clicks must be at least 1", None));
    }
    let tx = scale_to_tablet(x, geom.width)?;
    let ty = scale_to_tablet(y, geom.height)?;
    let mut steps = Vec::with_capacity((clicks as usize) * 2 + 1);
    steps.push(MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
        Some(DEFAULT_MOVE_DWELL_MS),
    ));
    for i in 0..clicks {
        steps.push(MouseStep::new(
            vec![MouseInputEvent::Button { button, down: true }],
            Some(DEFAULT_CLICK_HOLD_MS),
        ));
        let post_dwell = if i + 1 < clicks {
            Some(DEFAULT_MULTI_CLICK_GAP_MS)
        } else {
            None
        };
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

/// Build [`MouseStep`]s for a triple-click (select line/paragraph) at `(x, y)`.
pub fn build_triple_click_steps(
    x: u32,
    y: u32,
    geom: DisplayGeometry,
    button: MouseButton,
) -> LabResult<Vec<MouseStep>> {
    build_click_steps(x, y, geom, button, 3)
}

/// Build [`MouseStep`]s for an explicit `MouseDown` (`down = true`) or `MouseUp` (`down = false`)
/// at pixel coordinates `(x, y)`.
pub fn build_mouse_button_steps(
    x: u32,
    y: u32,
    geom: DisplayGeometry,
    button: MouseButton,
    down: bool,
) -> LabResult<Vec<MouseStep>> {
    let tx = scale_to_tablet(x, geom.width)?;
    let ty = scale_to_tablet(y, geom.height)?;
    Ok(vec![
        MouseStep::new(
            vec![MouseInputEvent::AbsMove { x: tx, y: ty }],
            Some(DEFAULT_MOVE_DWELL_MS),
        ),
        MouseStep::new(vec![MouseInputEvent::Button { button, down }], None),
    ])
}

/// Build smooth multi-step interpolated drag [`MouseStep`]s with configurable interpolation steps
/// and per-step dwell (ms).
#[expect(
    clippy::too_many_arguments,
    reason = "drag geometry and timing parameters are explicit pixel/timing coordinates"
)]
pub fn build_drag_steps(
    from_x: u32,
    from_y: u32,
    to_x: u32,
    to_y: u32,
    geom: DisplayGeometry,
    button: MouseButton,
    interp_steps: u32,
    step_dwell_ms: u32,
) -> LabResult<Vec<MouseStep>> {
    let segs = interp_steps.max(1);
    let sx = scale_to_tablet(from_x, geom.width)?;
    let sy = scale_to_tablet(from_y, geom.height)?;
    let dx = scale_to_tablet(to_x, geom.width)?;
    let dy = scale_to_tablet(to_y, geom.height)?;

    let mut steps = Vec::with_capacity((segs as usize) + 3);
    steps.push(MouseStep::new(
        vec![MouseInputEvent::AbsMove { x: sx, y: sy }],
        Some(25),
    ));
    steps.push(MouseStep::new(
        vec![MouseInputEvent::Button { button, down: true }],
        Some(40),
    ));
    for i in 1..=segs {
        let cur_x =
            i64::from(sx) + (i64::from(dx) - i64::from(sx)) * i64::from(i) / i64::from(segs);
        let cur_y =
            i64::from(sy) + (i64::from(dy) - i64::from(sy)) * i64::from(i) / i64::from(segs);
        let dwell = if i == segs {
            step_dwell_ms.max(25)
        } else {
            step_dwell_ms
        };
        steps.push(MouseStep::new(
            vec![MouseInputEvent::AbsMove {
                x: u32::try_from(cur_x).unwrap_or(0),
                y: u32::try_from(cur_y).unwrap_or(0),
            }],
            Some(dwell),
        ));
    }
    steps.push(MouseStep::new(
        vec![MouseInputEvent::Button {
            button,
            down: false,
        }],
        None,
    ));
    Ok(steps)
}

/// Build [`MouseStep`]s for vertical (`delta_y`: positive = up, negative = down) and/or horizontal
/// (`delta_x`: positive = right, negative = left) scrolling at `(x, y)` using `WheelUp`,
/// `WheelDown`, `WheelLeft`, and `WheelRight`.
pub fn build_scroll_steps(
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
        Some(DEFAULT_MOVE_DWELL_MS),
    )];

    if delta_y != 0 {
        let button = if delta_y > 0 {
            MouseButton::WheelUp
        } else {
            MouseButton::WheelDown
        };
        let ticks = delta_y.unsigned_abs().min(MAX_SCROLL_TICKS);
        for i in 0..ticks {
            let dwell = if i + 1 < ticks || delta_x != 0 {
                Some(20)
            } else {
                None
            };
            steps.push(MouseStep::new(
                vec![
                    MouseInputEvent::Button { button, down: true },
                    MouseInputEvent::Button {
                        button,
                        down: false,
                    },
                ],
                dwell,
            ));
        }
    }

    if delta_x != 0 {
        let button = if delta_x > 0 {
            MouseButton::WheelRight
        } else {
            MouseButton::WheelLeft
        };
        let ticks = delta_x.unsigned_abs().min(MAX_SCROLL_TICKS);
        for i in 0..ticks {
            let dwell = if i + 1 < ticks { Some(20) } else { None };
            steps.push(MouseStep::new(
                vec![
                    MouseInputEvent::Button { button, down: true },
                    MouseInputEvent::Button {
                        button,
                        down: false,
                    },
                ],
                dwell,
            ));
        }
    }

    Ok(steps)
}

/// Verify that `name` is a running domain owned by this Testlab instance (`DomainClass::Ours`,
/// `Access::Destroy`).
pub(crate) fn verify_running_ours_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<virt::domain::Domain> {
    let (dom, class, _) = lookup_for_with_facts(inner, conn, name, Access::Destroy, 0)?;
    if class != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so input can't be sent to it"),
            None,
        ));
    }
    if !is_active(&dom, name)? {
        return Err(not_running(name));
    }
    Ok(dom)
}

/// Verify ownership (`DomainClass::Ours`, `Access::Destroy`) and running state once, returning
/// the domain's UUID string so subsequent QMP commands in the same batch can target the exact
/// verified domain instance without re-dumping or re-parsing libvirt domain XML.
pub(crate) fn verify_running_ours_uuid_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
) -> LabResult<String> {
    let dom = verify_running_ours_blocking(inner, conn, name)?;
    dom.uuid_string()
        .map_err(|e| from_virt(&e, &format!("read UUID for '{name}'")))
}

/// Send one raw QMP JSON command string to an already-verified domain UUID without dumping or
/// parsing libvirt domain XML on every keystroke/mouse step.
pub(crate) fn send_qmp_cmd_by_uuid_blocking(
    conn: &Connect,
    name: &str,
    uuid: &str,
    cmd: &str,
) -> LabResult<()> {
    let dom = conn
        .lookup_domain_by_uuid_string(uuid)
        .map_err(|e| from_virt(&e, &format!("lookup verified domain '{name}'")))?;
    let reply = dom
        .qemu_monitor_command(cmd, 0)
        .map_err(|e| from_virt(&e, &format!("send input event to '{name}'")))?;
    check_qmp_reply(&reply)
}

/// Send one raw QMP JSON command string to a running, Testlab-owned domain (`DomainClass::Ours`).
pub(crate) fn send_qmp_cmd_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    cmd: &str,
) -> LabResult<()> {
    let dom = verify_running_ours_blocking(inner, conn, name)?;
    let reply = dom
        .qemu_monitor_command(cmd, 0)
        .map_err(|e| from_virt(&e, &format!("send input event to '{name}'")))?;
    check_qmp_reply(&reply)
}

/// Deliver one atomic batch of pointer events to a running, Testlab-owned domain via QMP.
pub(crate) fn send_mouse_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    events: &[MouseInputEvent],
) -> LabResult<()> {
    if events.is_empty() {
        let _ = verify_running_ours_blocking(inner, conn, name)?;
        return Ok(());
    }
    let cmd = qmp_input_send_event(events);
    send_qmp_cmd_blocking(inner, conn, name, &cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qmp_input_send_event_serializes_abs_buttons_and_horizontal_wheels() {
        let cmd = qmp_input_send_event(&[
            MouseInputEvent::AbsMove {
                x: 16_384,
                y: 8_192,
            },
            MouseInputEvent::Button {
                button: MouseButton::Left,
                down: true,
            },
            MouseInputEvent::Button {
                button: MouseButton::WheelDown,
                down: false,
            },
            MouseInputEvent::Button {
                button: MouseButton::WheelLeft,
                down: true,
            },
            MouseInputEvent::Button {
                button: MouseButton::WheelRight,
                down: false,
            },
        ]);
        let v: Value = serde_json::from_str(&cmd).unwrap();
        assert_eq!(v["execute"], "input-send-event");
        let events = v["arguments"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(
            events[0],
            json!({ "type": "abs", "data": { "axis": "x", "value": 16_384 } })
        );
        assert_eq!(
            events[1],
            json!({ "type": "abs", "data": { "axis": "y", "value": 8_192 } })
        );
        assert_eq!(
            events[2],
            json!({ "type": "btn", "data": { "down": true, "button": "left" } })
        );
        assert_eq!(
            events[3],
            json!({ "type": "btn", "data": { "down": false, "button": "wheel-down" } })
        );
        assert_eq!(
            events[4],
            json!({ "type": "btn", "data": { "down": true, "button": "wheel-left" } })
        );
        assert_eq!(
            events[5],
            json!({ "type": "btn", "data": { "down": false, "button": "wheel-right" } })
        );
    }

    #[test]
    fn check_qmp_reply_accepts_return_and_rejects_errors() {
        check_qmp_reply(r#"{"return": {}}"#).unwrap();
        let err =
            check_qmp_reply(r#"{"error": {"class": "DeviceNotFound", "desc": "No input device"}}"#)
                .unwrap_err();
        assert_eq!(err.code(), "backend");
        assert!(err.to_string().contains("No input device"));
        assert!(check_qmp_reply("not json").is_err());
    }

    #[test]
    fn triple_click_mouse_down_up_drag_and_horizontal_scroll_builders() {
        let geom = DisplayGeometry::from_physical(1280, 800);

        let triple = build_triple_click_steps(640, 400, geom, MouseButton::Left).unwrap();
        assert_eq!(triple.len(), 7); // 1 move + 3 * (down + up)
        assert_eq!(triple[1].dwell_ms, Some(DEFAULT_CLICK_HOLD_MS));
        assert_eq!(triple[2].dwell_ms, Some(DEFAULT_MULTI_CLICK_GAP_MS));
        assert_eq!(triple[4].dwell_ms, Some(DEFAULT_MULTI_CLICK_GAP_MS));
        assert_eq!(triple[6].dwell_ms, None);

        let down = build_mouse_button_steps(100, 200, geom, MouseButton::Right, true).unwrap();
        assert_eq!(down.len(), 2);
        assert_eq!(
            down[1].events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Right,
                down: true,
            }]
        );

        let up = build_mouse_button_steps(100, 200, geom, MouseButton::Right, false).unwrap();
        assert_eq!(
            up[1].events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Right,
                down: false,
            }]
        );

        let drag = build_drag_steps(
            100,
            100,
            500,
            300,
            geom,
            MouseButton::Left,
            5,
            DEFAULT_DRAG_STEP_DWELL_MS,
        )
        .unwrap();
        assert_eq!(drag.len(), 8); // move + down + 5 interp moves + up
        assert_eq!(
            drag[1].events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: true,
            }]
        );
        assert_eq!(
            drag[7].events,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false,
            }]
        );
        // Intermediate step dwells are populated.
        assert_eq!(drag[2].dwell_ms, Some(DEFAULT_DRAG_STEP_DWELL_MS));
        assert!(drag[6].dwell_ms.unwrap() >= 25);

        let scroll = build_scroll_steps(640, 400, geom, -2, 3).unwrap();
        assert_eq!(scroll.len(), 6); // 1 move + 2 wheel-down + 3 wheel-right
        assert_eq!(
            scroll[1].events[0],
            MouseInputEvent::Button {
                button: MouseButton::WheelDown,
                down: true,
            }
        );
        assert_eq!(
            scroll[3].events[0],
            MouseInputEvent::Button {
                button: MouseButton::WheelRight,
                down: true,
            }
        );

        let hscroll_left = build_scroll_steps(640, 400, geom, 0, -1).unwrap();
        assert_eq!(
            hscroll_left[1].events[0],
            MouseInputEvent::Button {
                button: MouseButton::WheelLeft,
                down: true,
            }
        );

        assert_eq!(
            build_scroll_steps(640, 400, geom, 0, 0).unwrap_err().code(),
            "invalid"
        );
    }
}
