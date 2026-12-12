//! Linux evdev (`VIR_KEYCODE_SET_LINUX`) to X11 keysym mapping for RFB `KeyEvent` (RFC 6143 §7.5.4).

use lab_core::keymap::code;

use super::RfbError;

/// Standard X11 keysym constants used in RFB `KeyEvent` messages.
pub mod x11 {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const PAUSE: u32 = 0xff13;
    pub const SCROLL_LOCK: u32 = 0xff14;
    pub const ESCAPE: u32 = 0xff1b;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const PRINT: u32 = 0xff61;
    pub const INSERT: u32 = 0xff63;
    pub const MENU: u32 = 0xff67;
    pub const NUM_LOCK: u32 = 0xff7f;
    pub const KP_ENTER: u32 = 0xff8d;
    pub const KP_MULTIPLY: u32 = 0xffaa;
    pub const KP_ADD: u32 = 0xffab;
    pub const KP_SUBTRACT: u32 = 0xffad;
    pub const KP_DECIMAL: u32 = 0xffae;
    pub const KP_DIVIDE: u32 = 0xffaf;
    pub const KP_0: u32 = 0xffb0;
    pub const KP_1: u32 = 0xffb1;
    pub const KP_2: u32 = 0xffb2;
    pub const KP_3: u32 = 0xffb3;
    pub const KP_4: u32 = 0xffb4;
    pub const KP_5: u32 = 0xffb5;
    pub const KP_6: u32 = 0xffb6;
    pub const KP_7: u32 = 0xffb7;
    pub const KP_8: u32 = 0xffb8;
    pub const KP_9: u32 = 0xffb9;
    pub const F1: u32 = 0xffbe;
    pub const F2: u32 = 0xffbf;
    pub const F3: u32 = 0xffc0;
    pub const F4: u32 = 0xffc1;
    pub const F5: u32 = 0xffc2;
    pub const F6: u32 = 0xffc3;
    pub const F7: u32 = 0xffc4;
    pub const F8: u32 = 0xffc5;
    pub const F9: u32 = 0xffc6;
    pub const F10: u32 = 0xffc7;
    pub const F11: u32 = 0xffc8;
    pub const F12: u32 = 0xffc9;
    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;
    pub const DELETE: u32 = 0xffff;
}

/// Extra Linux evdev codes beyond [`lab_core::keymap::code`] mapped for completeness.
const EVDEV_KP_ASTERISK: u32 = 55;
const EVDEV_NUMLOCK: u32 = 69;
const EVDEV_SCROLLLOCK: u32 = 70;
const EVDEV_KP7: u32 = 71;
const EVDEV_KP8: u32 = 72;
const EVDEV_KP9: u32 = 73;
const EVDEV_KPMINUS: u32 = 74;
const EVDEV_KP4: u32 = 75;
const EVDEV_KP5: u32 = 76;
const EVDEV_KP6: u32 = 77;
const EVDEV_KPPLUS: u32 = 78;
const EVDEV_KP1: u32 = 79;
const EVDEV_KP2: u32 = 80;
const EVDEV_KP3: u32 = 81;
const EVDEV_KP0: u32 = 82;
const EVDEV_KPDOT: u32 = 83;
const EVDEV_KPENTER: u32 = 96;
const EVDEV_KPSLASH: u32 = 98;
const EVDEV_SYSRQ: u32 = 99;
const EVDEV_PAUSE: u32 = 119;
const EVDEV_COMPOSE: u32 = 127;
const EVDEV_MENU: u32 = 139;

/// Whether a Linux evdev keycode is a modifier key (Shift, Ctrl, Alt, or Meta/Super).
pub const fn is_modifier_evdev(evdev: u32) -> bool {
    matches!(
        evdev,
        code::LEFTCTRL
            | code::RIGHTCTRL
            | code::LEFTSHIFT
            | code::RIGHTSHIFT
            | code::LEFTALT
            | code::RIGHTALT
            | code::LEFTMETA
            | code::RIGHTMETA
    )
}

/// Whether a Linux evdev keycode is Left or Right Shift.
pub const fn is_shift_evdev(evdev: u32) -> bool {
    matches!(evdev, code::LEFTSHIFT | code::RIGHTSHIFT)
}

/// Map a Linux evdev keycode (`VIR_KEYCODE_SET_LINUX`) to its X11 keysym under US QWERTY.
///
/// When `shifted` is `true`, printable keys resolve to their shifted X11 keysym (e.g. `A` -> `'A'`,
/// `KEY_1` -> `'!'`) so both keysym-based VNC servers (Apple `Virtualization.framework` / Screen
/// Sharing) and keycode-translating servers (QEMU) emit the exact intended glyph.
pub const fn evdev_to_keysym(evdev: u32, shifted: bool) -> Option<u32> {
    let ks = match evdev {
        code::ESC => x11::ESCAPE,
        code::KEY_1 => (if shifted { b'!' } else { b'1' }) as u32,
        code::KEY_2 => (if shifted { b'@' } else { b'2' }) as u32,
        code::KEY_3 => (if shifted { b'#' } else { b'3' }) as u32,
        code::KEY_4 => (if shifted { b'$' } else { b'4' }) as u32,
        code::KEY_5 => (if shifted { b'%' } else { b'5' }) as u32,
        code::KEY_6 => (if shifted { b'^' } else { b'6' }) as u32,
        code::KEY_7 => (if shifted { b'&' } else { b'7' }) as u32,
        code::KEY_8 => (if shifted { b'*' } else { b'8' }) as u32,
        code::KEY_9 => (if shifted { b'(' } else { b'9' }) as u32,
        code::KEY_0 => (if shifted { b')' } else { b'0' }) as u32,
        code::MINUS => (if shifted { b'_' } else { b'-' }) as u32,
        code::EQUAL => (if shifted { b'+' } else { b'=' }) as u32,
        code::BACKSPACE => x11::BACKSPACE,
        code::TAB => x11::TAB,
        code::Q => (if shifted { b'Q' } else { b'q' }) as u32,
        code::W => (if shifted { b'W' } else { b'w' }) as u32,
        code::E => (if shifted { b'E' } else { b'e' }) as u32,
        code::R => (if shifted { b'R' } else { b'r' }) as u32,
        code::T => (if shifted { b'T' } else { b't' }) as u32,
        code::Y => (if shifted { b'Y' } else { b'y' }) as u32,
        code::U => (if shifted { b'U' } else { b'u' }) as u32,
        code::I => (if shifted { b'I' } else { b'i' }) as u32,
        code::O => (if shifted { b'O' } else { b'o' }) as u32,
        code::P => (if shifted { b'P' } else { b'p' }) as u32,
        code::LEFTBRACE => (if shifted { b'{' } else { b'[' }) as u32,
        code::RIGHTBRACE => (if shifted { b'}' } else { b']' }) as u32,
        code::ENTER => x11::RETURN,
        code::LEFTCTRL => x11::CONTROL_L,
        code::A => (if shifted { b'A' } else { b'a' }) as u32,
        code::S => (if shifted { b'S' } else { b's' }) as u32,
        code::D => (if shifted { b'D' } else { b'd' }) as u32,
        code::F => (if shifted { b'F' } else { b'f' }) as u32,
        code::G => (if shifted { b'G' } else { b'g' }) as u32,
        code::H => (if shifted { b'H' } else { b'h' }) as u32,
        code::J => (if shifted { b'J' } else { b'j' }) as u32,
        code::K => (if shifted { b'K' } else { b'k' }) as u32,
        code::L => (if shifted { b'L' } else { b'l' }) as u32,
        code::SEMICOLON => (if shifted { b':' } else { b';' }) as u32,
        code::APOSTROPHE => (if shifted { b'"' } else { b'\'' }) as u32,
        code::GRAVE => (if shifted { b'~' } else { b'`' }) as u32,
        code::LEFTSHIFT => x11::SHIFT_L,
        code::BACKSLASH => (if shifted { b'|' } else { b'\\' }) as u32,
        code::Z => (if shifted { b'Z' } else { b'z' }) as u32,
        code::X => (if shifted { b'X' } else { b'x' }) as u32,
        code::C => (if shifted { b'C' } else { b'c' }) as u32,
        code::V => (if shifted { b'V' } else { b'v' }) as u32,
        code::B => (if shifted { b'B' } else { b'b' }) as u32,
        code::N => (if shifted { b'N' } else { b'n' }) as u32,
        code::M => (if shifted { b'M' } else { b'm' }) as u32,
        code::COMMA => (if shifted { b'<' } else { b',' }) as u32,
        code::DOT => (if shifted { b'>' } else { b'.' }) as u32,
        code::SLASH => (if shifted { b'?' } else { b'/' }) as u32,
        code::RIGHTSHIFT => x11::SHIFT_R,
        EVDEV_KP_ASTERISK => x11::KP_MULTIPLY,
        code::LEFTALT => x11::ALT_L,
        code::SPACE => b' ' as u32,
        code::CAPSLOCK => x11::CAPS_LOCK,
        code::F1 => x11::F1,
        code::F2 => x11::F2,
        code::F3 => x11::F3,
        code::F4 => x11::F4,
        code::F5 => x11::F5,
        code::F6 => x11::F6,
        code::F7 => x11::F7,
        code::F8 => x11::F8,
        code::F9 => x11::F9,
        code::F10 => x11::F10,
        EVDEV_NUMLOCK => x11::NUM_LOCK,
        EVDEV_SCROLLLOCK => x11::SCROLL_LOCK,
        EVDEV_KP7 => x11::KP_7,
        EVDEV_KP8 => x11::KP_8,
        EVDEV_KP9 => x11::KP_9,
        EVDEV_KPMINUS => x11::KP_SUBTRACT,
        EVDEV_KP4 => x11::KP_4,
        EVDEV_KP5 => x11::KP_5,
        EVDEV_KP6 => x11::KP_6,
        EVDEV_KPPLUS => x11::KP_ADD,
        EVDEV_KP1 => x11::KP_1,
        EVDEV_KP2 => x11::KP_2,
        EVDEV_KP3 => x11::KP_3,
        EVDEV_KP0 => x11::KP_0,
        EVDEV_KPDOT => x11::KP_DECIMAL,
        code::F11 => x11::F11,
        code::F12 => x11::F12,
        EVDEV_KPENTER => x11::KP_ENTER,
        code::RIGHTCTRL => x11::CONTROL_R,
        EVDEV_KPSLASH => x11::KP_DIVIDE,
        EVDEV_SYSRQ => x11::PRINT,
        code::RIGHTALT => x11::ALT_R,
        code::HOME => x11::HOME,
        code::UP => x11::UP,
        code::PAGEUP => x11::PAGE_UP,
        code::LEFT => x11::LEFT,
        code::RIGHT => x11::RIGHT,
        code::END => x11::END,
        code::DOWN => x11::DOWN,
        code::PAGEDOWN => x11::PAGE_DOWN,
        code::INSERT => x11::INSERT,
        code::DELETE => x11::DELETE,
        EVDEV_PAUSE => x11::PAUSE,
        code::LEFTMETA => x11::SUPER_L,
        code::RIGHTMETA => x11::SUPER_R,
        EVDEV_COMPOSE | EVDEV_MENU => x11::MENU,
        _ => return None,
    };
    Some(ks)
}

/// Convert a simultaneous chord of Linux evdev keycodes into an ordered list of X11 keysyms.
///
/// Modifiers are placed first (preserving their input order) followed by non-modifier keys, with
/// duplicates removed. When Shift is present in the chord, printable keys resolve to their shifted
/// keysym. Release order is simply the reverse of the returned vector.
pub fn chord_to_keysyms(evdev_codes: &[u32]) -> Result<Vec<u32>, RfbError> {
    chord_to_keysyms_with_shift(evdev_codes, false)
}

/// Same as [`chord_to_keysyms`], also treating Shift as active when `shift_already_held` is `true`
/// (e.g. a prior `KeyAction::Down` step left Shift held on the RFB client).
pub(crate) fn chord_to_keysyms_with_shift(
    evdev_codes: &[u32],
    shift_already_held: bool,
) -> Result<Vec<u32>, RfbError> {
    let shift_held = shift_already_held || evdev_codes.iter().copied().any(is_shift_evdev);
    let mut modifiers = Vec::new();
    let mut keys = Vec::new();

    for &kc in evdev_codes {
        let Some(ks) = evdev_to_keysym(kc, shift_held) else {
            return Err(RfbError::InvalidInput(format!(
                "unsupported Linux evdev keycode {kc} for RFB key injection"
            )));
        };
        if is_modifier_evdev(kc) {
            if !modifiers.contains(&ks) {
                modifiers.push(ks);
            }
        } else if !keys.contains(&ks) {
            keys.push(ks);
        }
    }

    modifiers.extend(keys);
    Ok(modifiers)
}

/// Convert a Unicode scalar value to its standard X11 / RFB keysym (RFC 6143 §7.5.4).
pub const fn unicode_to_keysym(ch: char) -> Option<u32> {
    match ch {
        '\n' | '\r' => Some(x11::RETURN),
        '\t' => Some(x11::TAB),
        '\u{0008}' => Some(x11::BACKSPACE),
        '\u{001b}' => Some(x11::ESCAPE),
        ' '..='~' | '\u{00a0}'..='\u{00ff}' => Some(ch as u32),
        c if (c as u32) >= 0x0100 => Some(0x0100_0000 | (c as u32)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use lab_core::keymap::{parse_key_chord, text_to_keycodes};

    use super::*;

    #[test]
    fn maps_every_printable_ascii_character_from_lab_core_keymap() {
        let printable: String = (0x20u8..=0x7eu8).map(char::from).collect();
        let chords = text_to_keycodes(&printable).unwrap();
        for (ch, chord) in printable.chars().zip(chords.iter()) {
            let keysyms = chord_to_keysyms(chord).unwrap();
            assert_eq!(
                *keysyms.last().unwrap(),
                ch as u32,
                "char {ch:?} from chord {chord:?} mapped to {keysyms:x?}"
            );
        }
    }

    #[test]
    fn maps_chords_modifiers_first_and_handles_mac_cmd_shortcuts() {
        // Even if non-modifier arrives before modifier, modifiers come first.
        let syms = chord_to_keysyms(&[code::V, code::LEFTMETA]).unwrap();
        assert_eq!(syms, vec![x11::SUPER_L, u32::from(b'v')]);

        let cad = parse_key_chord("Ctrl+Alt+Delete").unwrap();
        assert_eq!(
            chord_to_keysyms(&cad).unwrap(),
            vec![x11::CONTROL_L, x11::ALT_L, x11::DELETE]
        );

        let shifted = parse_key_chord("Shift+Tab").unwrap();
        assert_eq!(
            chord_to_keysyms(&shifted).unwrap(),
            vec![x11::SHIFT_L, x11::TAB]
        );

        let f12 = parse_key_chord("F12").unwrap();
        assert_eq!(chord_to_keysyms(&f12).unwrap(), vec![x11::F12]);

        assert!(chord_to_keysyms(&[9999]).is_err());
    }

    #[test]
    fn maps_unicode_characters_to_x11_keysyms() {
        assert_eq!(unicode_to_keysym('a'), Some(0x0061));
        assert_eq!(unicode_to_keysym('é'), Some(0x00e9));
        assert_eq!(unicode_to_keysym('€'), Some(0x0100_20ac));
        assert_eq!(unicode_to_keysym('\n'), Some(x11::RETURN));
        assert_eq!(unicode_to_keysym('\0'), None);
    }
}
