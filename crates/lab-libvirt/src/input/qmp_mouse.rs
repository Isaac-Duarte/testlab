//! Virtual pointer input encoding and sequence builders for QEMU QMP `input-send-event`.
//!
//! Every Testlab VM defines `<input type='tablet' bus='usb'/>` (`usb-tablet`), which accepts
//! absolute coordinates in `0..=32767` along both axes with zero mouse-acceleration drift, plus
//! standard buttons (`left`, `middle`, `right`) and vertical/horizontal scroll wheel ticks
//! (`wheel-up`, `wheel-down`, `wheel-left`, `wheel-right`).

use lab_core::{LabError, LabResult, MouseButton, MouseInputEvent};
use serde_json::{Value, json};
use virt::connect::Connect;

use crate::connection::{Inner, is_active, lookup_for_with_facts, not_running};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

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
}
