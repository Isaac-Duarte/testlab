//! US QWERTY Linux evdev keycode mapping (`VIR_KEYCODE_SET_LINUX`) for virtual keyboard input.
//!
//! Used by `labd` to translate named key chords (e.g. `"Ctrl+Alt+Delete"`, `"Win+R"`) and
//! printable ASCII text into sequences of Linux `input-event-codes.h` keycodes for libvirt's
//! `virDomainSendKey`.

use crate::{LabError, LabResult};

/// Maximum simultaneous keys allowed in a single chord (libvirt caps at 16).
pub const MAX_CHORD_KEYS: usize = 8;

/// Linux evdev keycode constants (`input-event-codes.h` / `VIR_KEYCODE_SET_LINUX`).
pub mod code {
    pub const ESC: u32 = 1;
    pub const KEY_1: u32 = 2;
    pub const KEY_2: u32 = 3;
    pub const KEY_3: u32 = 4;
    pub const KEY_4: u32 = 5;
    pub const KEY_5: u32 = 6;
    pub const KEY_6: u32 = 7;
    pub const KEY_7: u32 = 8;
    pub const KEY_8: u32 = 9;
    pub const KEY_9: u32 = 10;
    pub const KEY_0: u32 = 11;
    pub const MINUS: u32 = 12;
    pub const EQUAL: u32 = 13;
    pub const BACKSPACE: u32 = 14;
    pub const TAB: u32 = 15;
    pub const Q: u32 = 16;
    pub const W: u32 = 17;
    pub const E: u32 = 18;
    pub const R: u32 = 19;
    pub const T: u32 = 20;
    pub const Y: u32 = 21;
    pub const U: u32 = 22;
    pub const I: u32 = 23;
    pub const O: u32 = 24;
    pub const P: u32 = 25;
    pub const LEFTBRACE: u32 = 26;
    pub const RIGHTBRACE: u32 = 27;
    pub const ENTER: u32 = 28;
    pub const LEFTCTRL: u32 = 29;
    pub const A: u32 = 30;
    pub const S: u32 = 31;
    pub const D: u32 = 32;
    pub const F: u32 = 33;
    pub const G: u32 = 34;
    pub const H: u32 = 35;
    pub const J: u32 = 36;
    pub const K: u32 = 37;
    pub const L: u32 = 38;
    pub const SEMICOLON: u32 = 39;
    pub const APOSTROPHE: u32 = 40;
    pub const GRAVE: u32 = 41;
    pub const LEFTSHIFT: u32 = 42;
    pub const BACKSLASH: u32 = 43;
    pub const Z: u32 = 44;
    pub const X: u32 = 45;
    pub const C: u32 = 46;
    pub const V: u32 = 47;
    pub const B: u32 = 48;
    pub const N: u32 = 49;
    pub const M: u32 = 50;
    pub const COMMA: u32 = 51;
    pub const DOT: u32 = 52;
    pub const SLASH: u32 = 53;
    pub const RIGHTSHIFT: u32 = 54;
    pub const LEFTALT: u32 = 56;
    pub const SPACE: u32 = 57;
    pub const CAPSLOCK: u32 = 58;
    pub const F1: u32 = 59;
    pub const F2: u32 = 60;
    pub const F3: u32 = 61;
    pub const F4: u32 = 62;
    pub const F5: u32 = 63;
    pub const F6: u32 = 64;
    pub const F7: u32 = 65;
    pub const F8: u32 = 66;
    pub const F9: u32 = 67;
    pub const F10: u32 = 68;
    pub const F11: u32 = 87;
    pub const F12: u32 = 88;
    pub const RIGHTCTRL: u32 = 97;
    pub const RIGHTALT: u32 = 100;
    pub const HOME: u32 = 102;
    pub const UP: u32 = 103;
    pub const PAGEUP: u32 = 104;
    pub const LEFT: u32 = 105;
    pub const RIGHT: u32 = 106;
    pub const END: u32 = 107;
    pub const DOWN: u32 = 108;
    pub const PAGEDOWN: u32 = 109;
    pub const INSERT: u32 = 110;
    pub const DELETE: u32 = 111;
    pub const LEFTMETA: u32 = 125;
    pub const RIGHTMETA: u32 = 126;
}

/// Map a single US QWERTY ASCII character to `(needs_shift, evdev_keycode)`.
///
/// Accepts printable ASCII (`0x20..=0x7e`), `\n` (Enter), and `\t` (Tab).
pub fn ascii_char_to_key(ch: char) -> Option<(bool, u32)> {
    use code::{
        A, APOSTROPHE, B, BACKSLASH, C, COMMA, D, DOT, E, ENTER, EQUAL, F, G, GRAVE, H, I, J, K,
        KEY_0, KEY_1, KEY_2, KEY_3, KEY_4, KEY_5, KEY_6, KEY_7, KEY_8, KEY_9, L, LEFTBRACE, M,
        MINUS, N, O, P, Q, R, RIGHTBRACE, S, SEMICOLON, SLASH, SPACE, T, TAB, U, V, W, X, Y, Z,
    };
    let pair = match ch {
        '\n' => (false, ENTER),
        '\t' => (false, TAB),
        ' ' => (false, SPACE),
        'a' => (false, A),
        'b' => (false, B),
        'c' => (false, C),
        'd' => (false, D),
        'e' => (false, E),
        'f' => (false, F),
        'g' => (false, G),
        'h' => (false, H),
        'i' => (false, I),
        'j' => (false, J),
        'k' => (false, K),
        'l' => (false, L),
        'm' => (false, M),
        'n' => (false, N),
        'o' => (false, O),
        'p' => (false, P),
        'q' => (false, Q),
        'r' => (false, R),
        's' => (false, S),
        't' => (false, T),
        'u' => (false, U),
        'v' => (false, V),
        'w' => (false, W),
        'x' => (false, X),
        'y' => (false, Y),
        'z' => (false, Z),
        'A' => (true, A),
        'B' => (true, B),
        'C' => (true, C),
        'D' => (true, D),
        'E' => (true, E),
        'F' => (true, F),
        'G' => (true, G),
        'H' => (true, H),
        'I' => (true, I),
        'J' => (true, J),
        'K' => (true, K),
        'L' => (true, L),
        'M' => (true, M),
        'N' => (true, N),
        'O' => (true, O),
        'P' => (true, P),
        'Q' => (true, Q),
        'R' => (true, R),
        'S' => (true, S),
        'T' => (true, T),
        'U' => (true, U),
        'V' => (true, V),
        'W' => (true, W),
        'X' => (true, X),
        'Y' => (true, Y),
        'Z' => (true, Z),
        '1' => (false, KEY_1),
        '2' => (false, KEY_2),
        '3' => (false, KEY_3),
        '4' => (false, KEY_4),
        '5' => (false, KEY_5),
        '6' => (false, KEY_6),
        '7' => (false, KEY_7),
        '8' => (false, KEY_8),
        '9' => (false, KEY_9),
        '0' => (false, KEY_0),
        '!' => (true, KEY_1),
        '@' => (true, KEY_2),
        '#' => (true, KEY_3),
        '$' => (true, KEY_4),
        '%' => (true, KEY_5),
        '^' => (true, KEY_6),
        '&' => (true, KEY_7),
        '*' => (true, KEY_8),
        '(' => (true, KEY_9),
        ')' => (true, KEY_0),
        '-' => (false, MINUS),
        '_' => (true, MINUS),
        '=' => (false, EQUAL),
        '+' => (true, EQUAL),
        '[' => (false, LEFTBRACE),
        '{' => (true, LEFTBRACE),
        ']' => (false, RIGHTBRACE),
        '}' => (true, RIGHTBRACE),
        '\\' => (false, BACKSLASH),
        '|' => (true, BACKSLASH),
        ';' => (false, SEMICOLON),
        ':' => (true, SEMICOLON),
        '\'' => (false, APOSTROPHE),
        '"' => (true, APOSTROPHE),
        '`' => (false, GRAVE),
        '~' => (true, GRAVE),
        ',' => (false, COMMA),
        '<' => (true, COMMA),
        '.' => (false, DOT),
        '>' => (true, DOT),
        '/' => (false, SLASH),
        '?' => (true, SLASH),
        _ => return None,
    };
    Some(pair)
}

/// Convert a printable ASCII text string (plus `\n` and `\t`) into a sequence of evdev key chords.
///
/// Uppercase letters and shifted symbols emit `[KEY_LEFTSHIFT, keycode]`. Rejects non-ASCII or
/// unsupported control characters with [`LabError::Invalid`].
pub fn text_to_keycodes(text: &str) -> LabResult<Vec<Vec<u32>>> {
    // Validate all characters before reserving `Vec::with_capacity(text.len())` so a large
    // invalid string cannot trigger a multi-megabyte up-front allocation before failing.
    for ch in text.chars() {
        if ascii_char_to_key(ch).is_none() {
            return Err(LabError::invalid(
                format!("Unsupported character U+{:04X} in text", ch as u32),
                Some("Only printable US-ASCII characters, tabs, and newlines are supported."),
            )
            .on_field("text"));
        }
    }
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if let Some((shift, kc)) = ascii_char_to_key(ch) {
            if shift {
                out.push(vec![code::LEFTSHIFT, kc]);
            } else {
                out.push(vec![kc]);
            }
        }
    }
    Ok(out)
}

/// Map a single named key token (case-insensitive) to its Linux evdev keycode.
///
/// Letters (`a`..`z` / `A`..`Z`) map to their unshifted base keycode so chords like `"Win+R"`
/// or `"Ctrl+A"` press the base key with only the explicitly listed modifiers.
fn named_key_to_code(token: &str) -> Option<u32> {
    use code::{
        APOSTROPHE, BACKSLASH, BACKSPACE, CAPSLOCK, COMMA, DELETE, DOT, DOWN, END, ENTER, EQUAL,
        ESC, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, GRAVE, HOME, INSERT, LEFT, LEFTALT,
        LEFTBRACE, LEFTCTRL, LEFTMETA, LEFTSHIFT, MINUS, PAGEDOWN, PAGEUP, RIGHT, RIGHTALT,
        RIGHTBRACE, RIGHTCTRL, RIGHTMETA, RIGHTSHIFT, SEMICOLON, SLASH, SPACE, TAB, UP,
    };
    let lower = token.trim().to_ascii_lowercase();
    let kc = match lower.as_str() {
        "esc" | "escape" => ESC,
        "enter" | "return" => ENTER,
        "tab" => TAB,
        "space" | "spacebar" => SPACE,
        "backspace" | "bksp" => BACKSPACE,
        "del" | "delete" => DELETE,
        "ins" | "insert" => INSERT,
        "up" | "arrowup" => UP,
        "down" | "arrowdown" => DOWN,
        "left" | "arrowleft" => LEFT,
        "right" | "arrowright" => RIGHT,
        "home" => HOME,
        "end" => END,
        "pageup" | "pgup" => PAGEUP,
        "pagedown" | "pgdn" => PAGEDOWN,
        "capslock" => CAPSLOCK,
        "f1" => F1,
        "f2" => F2,
        "f3" => F3,
        "f4" => F4,
        "f5" => F5,
        "f6" => F6,
        "f7" => F7,
        "f8" => F8,
        "f9" => F9,
        "f10" => F10,
        "f11" => F11,
        "f12" => F12,
        "ctrl" | "control" | "lctrl" | "leftctrl" => LEFTCTRL,
        "rctrl" | "rightctrl" => RIGHTCTRL,
        "alt" | "lalt" | "leftalt" => LEFTALT,
        "ralt" | "rightalt" => RIGHTALT,
        "shift" | "lshift" | "leftshift" => LEFTSHIFT,
        "rshift" | "rightshift" => RIGHTSHIFT,
        "meta" | "win" | "windows" | "super" | "cmd" | "lmeta" | "leftmeta" => LEFTMETA,
        "rmeta" | "rightmeta" | "rwin" => RIGHTMETA,
        "minus" | "-" => MINUS,
        "equal" | "equals" | "=" => EQUAL,
        "leftbrace" | "lbracket" | "[" => LEFTBRACE,
        "rightbrace" | "rbracket" | "]" => RIGHTBRACE,
        "backslash" | "\\" => BACKSLASH,
        "semicolon" | ";" => SEMICOLON,
        "apostrophe" | "quote" | "'" => APOSTROPHE,
        "grave" | "backtick" | "`" => GRAVE,
        "comma" | "," => COMMA,
        "dot" | "period" | "." => DOT,
        "slash" | "/" => SLASH,
        s if s.len() == 1 => {
            let ch = s.chars().next()?;
            let (shift, kc) = ascii_char_to_key(ch)?;
            if shift {
                return None;
            }
            kc
        }
        _ => return None,
    };
    Some(kc)
}

/// Parse a named key or `+`-joined chord (e.g. `"Enter"`, `"Ctrl+Alt+Delete"`, `"Win+R"`,
/// `"Alt+F4"`, `"Shift+Tab"`) into a list of simultaneous Linux evdev keycodes.
pub fn parse_key_chord(spec: &str) -> LabResult<Vec<u32>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(LabError::invalid(
            "Key specification must not be empty",
            Some("Provide a key or chord such as \"Enter\", \"Ctrl+Alt+Delete\", or \"Win+R\"."),
        )
        .on_field("keys"));
    }
    // Special case: literal "+" means Shift + '='.
    if trimmed == "+" {
        return Ok(vec![code::LEFTSHIFT, code::EQUAL]);
    }

    let mut codes = Vec::new();
    let mut push_code = |kc: u32| -> LabResult<()> {
        if !codes.contains(&kc) {
            codes.push(kc);
        }
        if codes.len() > MAX_CHORD_KEYS {
            return Err(LabError::invalid(
                format!("Key chord {spec:?} has more than {MAX_CHORD_KEYS} keys"),
                None,
            )
            .on_field("keys"));
        }
        Ok(())
    };
    for part in trimmed.split('+') {
        let p = part.trim();
        if p.is_empty() {
            return Err(LabError::invalid(
                format!("Malformed key chord {spec:?}"),
                Some("Join key names with '+', e.g. \"Ctrl+Alt+Delete\"."),
            )
            .on_field("keys"));
        }
        if p.eq_ignore_ascii_case("plus") {
            push_code(code::LEFTSHIFT)?;
            push_code(code::EQUAL)?;
            continue;
        }
        let Some(kc) = named_key_to_code(p) else {
            return Err(LabError::invalid(
                format!("Unknown key name {p:?} in {spec:?}"),
                Some(
                    "Use named keys (Enter, Escape, Tab, Space, Backspace, Delete, Up/Down/Left/Right, Home, End, PageUp, PageDown, F1-F12), modifiers (Ctrl, Alt, Shift, Win/Meta/Super), or single ASCII letters/digits.",
                ),
            )
            .on_field("keys"));
        };
        push_code(kc)?;
    }
    Ok(codes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_maps_alphanumeric_and_shifted_symbols() {
        let seq = text_to_keycodes("Ab3!@_\n\t").unwrap();
        assert_eq!(
            seq,
            vec![
                vec![code::LEFTSHIFT, code::A],
                vec![code::B],
                vec![code::KEY_3],
                vec![code::LEFTSHIFT, code::KEY_1],
                vec![code::LEFTSHIFT, code::KEY_2],
                vec![code::LEFTSHIFT, code::MINUS],
                vec![code::ENTER],
                vec![code::TAB],
            ]
        );
    }

    #[test]
    fn text_maps_every_printable_ascii_character() {
        let printable: String = (0x20u8..=0x7eu8).map(char::from).collect();
        let seq = text_to_keycodes(&printable).unwrap();
        assert_eq!(seq.len(), printable.len());
    }

    #[test]
    fn text_rejects_non_ascii_and_control_chars() {
        assert!(text_to_keycodes("hello\0world").is_err());
        assert!(text_to_keycodes("café").is_err());
        assert!(text_to_keycodes("bell\x07").is_err());
    }

    #[test]
    fn named_keys_and_chords_parse_cleanly() {
        assert_eq!(parse_key_chord("Enter").unwrap(), vec![code::ENTER]);
        assert_eq!(parse_key_chord("escape").unwrap(), vec![code::ESC]);
        assert_eq!(
            parse_key_chord("Ctrl+Alt+Delete").unwrap(),
            vec![code::LEFTCTRL, code::LEFTALT, code::DELETE]
        );
        assert_eq!(
            parse_key_chord("Win+R").unwrap(),
            vec![code::LEFTMETA, code::R]
        );
        assert_eq!(
            parse_key_chord("Super+L").unwrap(),
            vec![code::LEFTMETA, code::L]
        );
        assert_eq!(
            parse_key_chord("Alt+F4").unwrap(),
            vec![code::LEFTALT, code::F4]
        );
        assert_eq!(
            parse_key_chord("Ctrl+Shift+Esc").unwrap(),
            vec![code::LEFTCTRL, code::LEFTSHIFT, code::ESC]
        );
        assert_eq!(parse_key_chord("F12").unwrap(), vec![code::F12]);
        assert_eq!(
            parse_key_chord("+").unwrap(),
            vec![code::LEFTSHIFT, code::EQUAL]
        );
        assert_eq!(
            parse_key_chord("plus").unwrap(),
            vec![code::LEFTSHIFT, code::EQUAL]
        );
        assert_eq!(
            parse_key_chord("Ctrl+Plus").unwrap(),
            vec![code::LEFTCTRL, code::LEFTSHIFT, code::EQUAL]
        );
        assert_eq!(
            parse_key_chord("Cmd+Plus").unwrap(),
            vec![code::LEFTMETA, code::LEFTSHIFT, code::EQUAL]
        );
        assert_eq!(
            parse_key_chord("Ctrl+Shift+Plus").unwrap(),
            vec![code::LEFTCTRL, code::LEFTSHIFT, code::EQUAL]
        );
    }

    #[test]
    fn invalid_key_names_and_chords_are_rejected() {
        for bad in [
            "",
            "   ",
            "Ctrl+",
            "+Enter",
            "Ctrl++Alt",
            "BogusKey",
            "Win+Nope",
        ] {
            let err = parse_key_chord(bad).expect_err(&format!("{bad:?} should fail"));
            assert_eq!(err.code(), "invalid");
        }
    }
}
