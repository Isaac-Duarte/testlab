//! Linux evdev (`VIR_KEYCODE_SET_LINUX`) to QEMU QMP `QKeyCode` mapping and split key-event
//! builders for QMP `input-send-event`.
//!
//! QEMU's QMP `KeyValue` union supports either `"number"` (AT Set 1 / XT scancode `qnum`, NOT
//! Linux evdev for extended keys) or `"qcode"` (QEMU's symbolic `QKeyCode` enum in `qapi/ui.json`).
//! Using `"qcode"` guarantees exact, architecture-independent mapping for all standard and
//! extended keys (arrows, navigation cluster, right modifiers, Meta/Win keys, F1–F12).

use lab_core::keymap::code;
use lab_core::{KeyChordStep, LabError, LabResult};
use serde_json::{Value, json};

/// Map a Linux evdev keycode (`input-event-codes.h` / `VIR_KEYCODE_SET_LINUX`) to its exact
/// QEMU QAPI `QKeyCode` string (`qapi/ui.json`).
pub const fn evdev_to_qcode(keycode: u32) -> Option<&'static str> {
    match keycode {
        code::ESC => Some("esc"),
        code::KEY_1 => Some("1"),
        code::KEY_2 => Some("2"),
        code::KEY_3 => Some("3"),
        code::KEY_4 => Some("4"),
        code::KEY_5 => Some("5"),
        code::KEY_6 => Some("6"),
        code::KEY_7 => Some("7"),
        code::KEY_8 => Some("8"),
        code::KEY_9 => Some("9"),
        code::KEY_0 => Some("0"),
        code::MINUS => Some("minus"),
        code::EQUAL => Some("equal"),
        code::BACKSPACE => Some("backspace"),
        code::TAB => Some("tab"),
        code::Q => Some("q"),
        code::W => Some("w"),
        code::E => Some("e"),
        code::R => Some("r"),
        code::T => Some("t"),
        code::Y => Some("y"),
        code::U => Some("u"),
        code::I => Some("i"),
        code::O => Some("o"),
        code::P => Some("p"),
        code::LEFTBRACE => Some("bracket_left"),
        code::RIGHTBRACE => Some("bracket_right"),
        code::ENTER => Some("ret"),
        code::LEFTCTRL => Some("ctrl"),
        code::A => Some("a"),
        code::S => Some("s"),
        code::D => Some("d"),
        code::F => Some("f"),
        code::G => Some("g"),
        code::H => Some("h"),
        code::J => Some("j"),
        code::K => Some("k"),
        code::L => Some("l"),
        code::SEMICOLON => Some("semicolon"),
        code::APOSTROPHE => Some("apostrophe"),
        code::GRAVE => Some("grave_accent"),
        code::LEFTSHIFT => Some("shift"),
        code::BACKSLASH => Some("backslash"),
        code::Z => Some("z"),
        code::X => Some("x"),
        code::C => Some("c"),
        code::V => Some("v"),
        code::B => Some("b"),
        code::N => Some("n"),
        code::M => Some("m"),
        code::COMMA => Some("comma"),
        code::DOT => Some("dot"),
        code::SLASH => Some("slash"),
        code::RIGHTSHIFT => Some("shift_r"),
        55 => Some("kp_multiply"),
        code::LEFTALT => Some("alt"),
        code::SPACE => Some("spc"),
        code::CAPSLOCK => Some("caps_lock"),
        code::F1 => Some("f1"),
        code::F2 => Some("f2"),
        code::F3 => Some("f3"),
        code::F4 => Some("f4"),
        code::F5 => Some("f5"),
        code::F6 => Some("f6"),
        code::F7 => Some("f7"),
        code::F8 => Some("f8"),
        code::F9 => Some("f9"),
        code::F10 => Some("f10"),
        69 => Some("num_lock"),
        70 => Some("scroll_lock"),
        71 => Some("kp_7"),
        72 => Some("kp_8"),
        73 => Some("kp_9"),
        74 => Some("kp_subtract"),
        75 => Some("kp_4"),
        76 => Some("kp_5"),
        77 => Some("kp_6"),
        78 => Some("kp_add"),
        79 => Some("kp_1"),
        80 => Some("kp_2"),
        81 => Some("kp_3"),
        82 => Some("kp_0"),
        83 => Some("kp_decimal"),
        86 => Some("less"),
        code::F11 => Some("f11"),
        code::F12 => Some("f12"),
        96 => Some("kp_enter"),
        code::RIGHTCTRL => Some("ctrl_r"),
        98 => Some("kp_divide"),
        99 => Some("sysrq"),
        code::RIGHTALT => Some("alt_r"),
        code::HOME => Some("home"),
        code::UP => Some("up"),
        code::PAGEUP => Some("pgup"),
        code::LEFT => Some("left"),
        code::RIGHT => Some("right"),
        code::END => Some("end"),
        code::DOWN => Some("down"),
        code::PAGEDOWN => Some("pgdn"),
        code::INSERT => Some("insert"),
        code::DELETE => Some("delete"),
        119 => Some("pause"),
        code::LEFTMETA => Some("meta_l"),
        code::RIGHTMETA => Some("meta_r"),
        127 => Some("menu"),
        _ => None,
    }
}

/// Encode a single Linux evdev key transition (`down = true` press, `down = false` release) as a
/// QMP `InputEvent` object (`{"type":"key","data":{"down":...,"key":{"type":"qcode","data":...}}}`).
pub fn encode_qmp_key_event(keycode: u32, down: bool) -> LabResult<Value> {
    let qcode = evdev_to_qcode(keycode).ok_or_else(|| {
        LabError::invalid(
            format!("Unsupported Linux evdev keycode {keycode} for QEMU QMP input-send-event"),
            Some("Use a standard Linux evdev keycode supported by Testlab's keymap."),
        )
    })?;
    Ok(json!({
        "type": "key",
        "data": {
            "down": down,
            "key": {
                "type": "qcode",
                "data": qcode
            }
        }
    }))
}

/// Encode a batch of explicit `(evdev_keycode, down)` transitions into one atomic QMP
/// `input-send-event` JSON command string.
pub fn qmp_key_events_raw(events: &[(u32, bool)]) -> LabResult<String> {
    let mut qmp_events = Vec::with_capacity(events.len());
    for &(keycode, down) in events {
        qmp_events.push(encode_qmp_key_event(keycode, down)?);
    }
    Ok(json!({
        "execute": "input-send-event",
        "arguments": { "events": qmp_events }
    })
    .to_string())
}

/// Encode a key chord transition into one atomic QMP `input-send-event` command.
///
/// Presses (`down = true`) emit keys in forward order (modifiers first, primary key last);
/// releases (`down = false`) emit keys in reverse LIFO order (primary key first, modifiers last).
pub fn qmp_key_chord_event(keycodes: &[u32], down: bool) -> LabResult<String> {
    let mut qmp_events = Vec::with_capacity(keycodes.len());
    if down {
        for &kc in keycodes {
            qmp_events.push(encode_qmp_key_event(kc, true)?);
        }
    } else {
        for &kc in keycodes.iter().rev() {
            qmp_events.push(encode_qmp_key_event(kc, false)?);
        }
    }
    Ok(json!({
        "execute": "input-send-event",
        "arguments": { "events": qmp_events }
    })
    .to_string())
}

/// Validate upfront that every Linux evdev keycode in `steps` has a valid QEMU `QKeyCode` mapping.
pub fn validate_key_steps(steps: &[KeyChordStep]) -> LabResult<()> {
    for step in steps {
        for &kc in &step.keycodes {
            if evdev_to_qcode(kc).is_none() {
                return Err(LabError::invalid(
                    format!("Unsupported Linux evdev keycode {kc} for QEMU QMP input-send-event"),
                    Some("Use a standard Linux evdev keycode supported by Testlab's keymap."),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lab_core::keymap::{parse_key_chord, text_to_keycodes};

    use super::*;

    #[test]
    fn maps_every_lab_core_keymap_code_to_valid_qcode() {
        let all_codes = [
            code::ESC,
            code::KEY_1,
            code::KEY_2,
            code::KEY_3,
            code::KEY_4,
            code::KEY_5,
            code::KEY_6,
            code::KEY_7,
            code::KEY_8,
            code::KEY_9,
            code::KEY_0,
            code::MINUS,
            code::EQUAL,
            code::BACKSPACE,
            code::TAB,
            code::Q,
            code::W,
            code::E,
            code::R,
            code::T,
            code::Y,
            code::U,
            code::I,
            code::O,
            code::P,
            code::LEFTBRACE,
            code::RIGHTBRACE,
            code::ENTER,
            code::LEFTCTRL,
            code::A,
            code::S,
            code::D,
            code::F,
            code::G,
            code::H,
            code::J,
            code::K,
            code::L,
            code::SEMICOLON,
            code::APOSTROPHE,
            code::GRAVE,
            code::LEFTSHIFT,
            code::BACKSLASH,
            code::Z,
            code::X,
            code::C,
            code::V,
            code::B,
            code::N,
            code::M,
            code::COMMA,
            code::DOT,
            code::SLASH,
            code::RIGHTSHIFT,
            code::LEFTALT,
            code::SPACE,
            code::CAPSLOCK,
            code::F1,
            code::F2,
            code::F3,
            code::F4,
            code::F5,
            code::F6,
            code::F7,
            code::F8,
            code::F9,
            code::F10,
            code::F11,
            code::F12,
            code::RIGHTCTRL,
            code::RIGHTALT,
            code::HOME,
            code::UP,
            code::PAGEUP,
            code::LEFT,
            code::RIGHT,
            code::END,
            code::DOWN,
            code::PAGEDOWN,
            code::INSERT,
            code::DELETE,
            code::LEFTMETA,
            code::RIGHTMETA,
        ];
        for kc in all_codes {
            let qcode = evdev_to_qcode(kc).unwrap_or_else(|| panic!("unmapped keycode {kc}"));
            assert!(!qcode.is_empty());
        }

        // Every printable ASCII character + newline + tab maps cleanly.
        let mut printable: String = (0x20u8..=0x7eu8).map(char::from).collect();
        printable.push_str("\n\t");
        for chord in text_to_keycodes(&printable).unwrap() {
            for kc in chord {
                assert!(evdev_to_qcode(kc).is_some(), "unmapped keycode {kc}");
            }
        }
    }

    #[test]
    fn extended_evdev_keys_map_to_exact_qemu_qcodes() {
        assert_eq!(evdev_to_qcode(code::LEFTMETA), Some("meta_l"));
        assert_eq!(evdev_to_qcode(code::RIGHTMETA), Some("meta_r"));
        assert_eq!(evdev_to_qcode(code::RIGHTCTRL), Some("ctrl_r"));
        assert_eq!(evdev_to_qcode(code::RIGHTALT), Some("alt_r"));
        assert_eq!(evdev_to_qcode(code::UP), Some("up"));
        assert_eq!(evdev_to_qcode(code::DOWN), Some("down"));
        assert_eq!(evdev_to_qcode(code::LEFT), Some("left"));
        assert_eq!(evdev_to_qcode(code::RIGHT), Some("right"));
        assert_eq!(evdev_to_qcode(code::HOME), Some("home"));
        assert_eq!(evdev_to_qcode(code::END), Some("end"));
        assert_eq!(evdev_to_qcode(code::PAGEUP), Some("pgup"));
        assert_eq!(evdev_to_qcode(code::PAGEDOWN), Some("pgdn"));
        assert_eq!(evdev_to_qcode(code::INSERT), Some("insert"));
        assert_eq!(evdev_to_qcode(code::DELETE), Some("delete"));
        assert_eq!(evdev_to_qcode(code::LEFTBRACE), Some("bracket_left"));
        assert_eq!(evdev_to_qcode(code::RIGHTBRACE), Some("bracket_right"));
        assert_eq!(evdev_to_qcode(code::GRAVE), Some("grave_accent"));
        assert_eq!(evdev_to_qcode(code::ENTER), Some("ret"));
        assert_eq!(evdev_to_qcode(code::SPACE), Some("spc"));
        assert_eq!(evdev_to_qcode(code::CAPSLOCK), Some("caps_lock"));
        assert_eq!(evdev_to_qcode(0), None);
        assert_eq!(evdev_to_qcode(9999), None);
    }

    #[test]
    fn qmp_key_chord_event_formats_forward_down_and_lifo_up() {
        let chord = parse_key_chord("Ctrl+Alt+Delete").unwrap();

        let down_json = qmp_key_chord_event(&chord, true).unwrap();
        let down: Value = serde_json::from_str(&down_json).unwrap();
        assert_eq!(down["execute"], "input-send-event");
        assert_eq!(
            down["arguments"]["events"],
            json!([
                { "type": "key", "data": { "down": true, "key": { "type": "qcode", "data": "ctrl" } } },
                { "type": "key", "data": { "down": true, "key": { "type": "qcode", "data": "alt" } } },
                { "type": "key", "data": { "down": true, "key": { "type": "qcode", "data": "delete" } } }
            ])
        );

        let up_json = qmp_key_chord_event(&chord, false).unwrap();
        let up: Value = serde_json::from_str(&up_json).unwrap();
        assert_eq!(
            up["arguments"]["events"],
            json!([
                { "type": "key", "data": { "down": false, "key": { "type": "qcode", "data": "delete" } } },
                { "type": "key", "data": { "down": false, "key": { "type": "qcode", "data": "alt" } } },
                { "type": "key", "data": { "down": false, "key": { "type": "qcode", "data": "ctrl" } } }
            ])
        );
    }

    #[test]
    fn unmapped_keycode_is_rejected_with_invalid_error() {
        let err = qmp_key_chord_event(&[code::LEFTCTRL, 9999], true).unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("9999"));

        let err2 = validate_key_steps(&[KeyChordStep::press(vec![0])]).unwrap_err();
        assert_eq!(err2.code(), "invalid");
    }
}
