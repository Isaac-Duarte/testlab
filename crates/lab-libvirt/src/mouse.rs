//! Virtual pointer input via QEMU QMP `input-send-event` (`virDomainQemuMonitorCommand`).
//!
//! Every Testlab VM defines `<input type='tablet' bus='usb'/>` (`usb-tablet`), which accepts
//! absolute coordinates in `0..=32767` along both axes with zero mouse-acceleration drift.

use lab_core::{LabError, LabResult, MouseInputEvent};
use serde_json::{Value, json};
use virt::connect::Connect;

use crate::connection::{Inner, class_of, is_active, lookup_for, not_running};
use crate::error::from_virt;
use crate::guard::{Access, DomainClass};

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
            format!("QEMU rejected mouse input ({class}): {desc}"),
            None,
        ));
    }
    Ok(())
}

/// Deliver one atomic batch of pointer events to a running, Testlab-owned domain via QMP.
pub(crate) fn send_blocking(
    inner: &Inner,
    conn: &Connect,
    name: &str,
    events: &[MouseInputEvent],
) -> LabResult<()> {
    if events.is_empty() {
        return Ok(());
    }
    let dom = lookup_for(inner, conn, name, Access::Destroy)?;
    if class_of(inner, &dom, name)? != DomainClass::Ours {
        return Err(LabError::forbidden(
            format!("'{name}' wasn't created by this Testlab, so mouse input can't be sent to it"),
            None,
        ));
    }
    if !is_active(&dom, name)? {
        return Err(not_running(name));
    }
    let cmd = qmp_input_send_event(events);
    let reply = dom
        .qemu_monitor_command(&cmd, 0)
        .map_err(|e| from_virt(&e, &format!("send mouse input to '{name}'")))?;
    check_qmp_reply(&reply)
}

#[cfg(test)]
mod tests {
    use lab_core::MouseButton;

    use super::*;

    #[test]
    fn qmp_input_send_event_serializes_abs_and_buttons() {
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
        ]);
        let v: Value = serde_json::from_str(&cmd).unwrap();
        assert_eq!(v["execute"], "input-send-event");
        let events = v["arguments"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 4);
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
