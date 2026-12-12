//! Pure XML 1.0 text and attribute escaping.

/// Escape a value for use in XML text *or* a quoted attribute (single or double quotes).
///
/// Drops control characters below `0x20` (other than `\t`, `\n`, `\r`), which XML 1.0 forbids
/// even when represented as character references.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 forbids most control characters and U+FFFE / U+FFFF even when escaped; drop them.
            c if ((c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r'))
                || matches!(c, '\u{FFFE}' | '\u{FFFF}') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_all_specials() {
        assert_eq!(esc(r#"a&b<c>d"e'f"#), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
        assert_eq!(esc("tab\tok\u{1}gone"), "tab\tokgone");
        assert_eq!(esc("plain-name_1.2"), "plain-name_1.2");
        assert_eq!(esc("ok\u{FFFE}mid\u{FFFF}end"), "okmidend");
        assert_eq!(esc("nl\n\r\t\0\x1f"), "nl\n\r\t");
    }
}
