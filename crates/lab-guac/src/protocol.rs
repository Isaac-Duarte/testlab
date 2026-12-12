//! Guacamole instruction codec: `OPCODE,ARG,...;` where every element is `LENGTH.VALUE`.
//!
//! guacd counts `LENGTH` in Unicode code points. guacamole-common-js 1.5 counts it in UTF-16
//! code units (it uses `String.length` / `substring`), so the relay re-encodes each
//! instruction for the side it's going to ([`LengthUnit`]). The two agree for any text in the
//! Basic Multilingual Plane, i.e. everything except things like emoji pasted to the clipboard.

use std::fmt;

/// Default cap on one instruction's encoded size. guacd's own limit is 8192 code points per
/// instruction; browsers send clipboard and file data in chunks well below this.
pub const DEFAULT_MAX_INSTRUCTION: usize = 64 * 1024;

/// What an element's `LENGTH` counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LengthUnit {
    /// Unicode scalar values (what the protocol specifies, and what guacd uses).
    #[default]
    CodePoints,
    /// UTF-16 code units (what guacamole-common-js 1.5's `WebSocketTunnel` uses).
    Utf16,
}

impl LengthUnit {
    pub fn len(self, s: &str) -> usize {
        match self {
            Self::CodePoints => s.chars().count(),
            Self::Utf16 => s.encode_utf16().count(),
        }
    }
}

/// One instruction. The opcode is an element like any other; the internal tunnel opcode is
/// the empty string (`0.,...;`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    pub opcode: String,
    pub args: Vec<String>,
}

impl Instruction {
    pub fn new<I, S>(opcode: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            opcode: opcode.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// The tunnel-internal opcode used by `WebSocketTunnel` (UUID announcement, pings).
    pub fn is_internal(&self) -> bool {
        self.opcode.is_empty()
    }

    /// Append the encoding of `self` (lengths in `unit`) to `out`.
    pub fn encode_into(&self, out: &mut String, unit: LengthUnit) {
        use fmt::Write;
        for (i, e) in std::iter::once(&self.opcode).chain(&self.args).enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}.", unit.len(e));
            out.push_str(e);
        }
        out.push(';');
    }

    pub fn encode(&self, unit: LengthUnit) -> String {
        let mut s = String::new();
        self.encode_into(&mut s, unit);
        s
    }
}

/// Encoded with code-point lengths, as guacd expects.
impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode(LengthUnit::CodePoints))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("malformed instruction: {0}")]
    Malformed(&'static str),
    #[error("instruction is longer than {0} bytes")]
    TooLong(usize),
    #[error("instruction is not valid UTF-8")]
    BadUtf8,
}

/// Streaming parser: feed it bytes as they arrive (split anywhere, even inside a UTF-8
/// sequence), take complete instructions out.
#[derive(Debug)]
pub struct Parser {
    buf: Vec<u8>,
    unit: LengthUnit,
    max: usize,
}

impl Parser {
    pub fn new(unit: LengthUnit) -> Self {
        Self::with_limit(unit, DEFAULT_MAX_INSTRUCTION)
    }

    pub fn with_limit(unit: LengthUnit, max_instruction_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            unit,
            max: max_instruction_bytes,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes received but not yet part of a complete instruction.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// The next complete instruction, `Ok(None)` if more bytes are needed.
    pub fn next_instruction(&mut self) -> Result<Option<Instruction>, ParseError> {
        match scan(&self.buf, self.unit, self.max)? {
            Scan::Incomplete => {
                if self.buf.len() > self.max {
                    return Err(ParseError::TooLong(self.max));
                }
                Ok(None)
            }
            Scan::Complete { end, spans } => {
                if end > self.max {
                    return Err(ParseError::TooLong(self.max));
                }
                let mut elems = Vec::with_capacity(spans.len());
                for (a, b) in spans {
                    let s =
                        std::str::from_utf8(&self.buf[a..b]).map_err(|_| ParseError::BadUtf8)?;
                    elems.push(s.to_owned());
                }
                self.buf.drain(..end);
                let mut it = elems.into_iter();
                let opcode = it.next().unwrap_or_default();
                Ok(Some(Instruction {
                    opcode,
                    args: it.collect(),
                }))
            }
        }
    }
}

enum Scan {
    Incomplete,
    /// `end`: bytes consumed incl. `;`. `spans`: byte ranges of each element's value.
    Complete {
        end: usize,
        spans: Vec<(usize, usize)>,
    },
}

/// Find the first complete instruction in `buf` without copying.
fn scan(buf: &[u8], unit: LengthUnit, max: usize) -> Result<Scan, ParseError> {
    let mut pos = 0;
    let mut spans = Vec::new();
    loop {
        // LENGTH
        let digits_start = pos;
        let mut len: usize = 0;
        loop {
            let Some(&b) = buf.get(pos) else {
                return Ok(Scan::Incomplete);
            };
            match b {
                b'0'..=b'9' => {
                    len = len
                        .checked_mul(10)
                        .and_then(|l| l.checked_add((b - b'0') as usize))
                        .ok_or(ParseError::Malformed("length overflows"))?;
                    if pos - digits_start >= 10 {
                        return Err(ParseError::Malformed("length is too long"));
                    }
                    pos += 1;
                    if pos > max || len > max {
                        return Err(ParseError::TooLong(max));
                    }
                }
                b'.' if pos > digits_start => {
                    pos += 1;
                    break;
                }
                _ => return Err(ParseError::Malformed("expected a digit or '.'")),
            }
        }
        // Every code point / UTF-16 unit occupies at least 1 UTF-8 byte, plus 1 byte for ',' or ';'.
        if len > max
            || pos
                .checked_add(len)
                .and_then(|n| n.checked_add(1))
                .is_none_or(|min_end| min_end > max)
        {
            return Err(ParseError::TooLong(max));
        }
        // VALUE: `len` units of UTF-8 text.
        let value_start = pos;
        let mut units = 0;
        while units < len {
            let Some(&b) = buf.get(pos) else {
                return Ok(Scan::Incomplete);
            };
            let (width, u) = match b {
                0x00..=0x7f => (1, 1),
                0xc2..=0xdf => (2, 1),
                0xe0..=0xef => (3, 1),
                0xf0..=0xf4 => (4, if unit == LengthUnit::Utf16 { 2 } else { 1 }),
                _ => return Err(ParseError::BadUtf8),
            };
            if pos
                .checked_add(width)
                .and_then(|n| n.checked_add(1))
                .is_none_or(|min_end| min_end > max)
            {
                return Err(ParseError::TooLong(max));
            }
            let avail_end = buf.len().min(pos + width);
            for &cont in &buf[pos + 1..avail_end] {
                if !(0x80..=0xbf).contains(&cont) {
                    return Err(ParseError::BadUtf8);
                }
            }
            if buf.len() < pos + width {
                return Ok(Scan::Incomplete);
            }
            if width > 1 && std::str::from_utf8(&buf[pos..pos + width]).is_err() {
                return Err(ParseError::BadUtf8);
            }
            pos += width;
            units += u;
        }
        if units != len {
            return Err(ParseError::Malformed("length splits a character"));
        }
        spans.push((value_start, pos));
        // Terminator
        match buf.get(pos) {
            None => return Ok(Scan::Incomplete),
            Some(b',') => {
                pos += 1;
                if pos > max {
                    return Err(ParseError::TooLong(max));
                }
            }
            Some(b';') => {
                let end = pos + 1;
                if end > max {
                    return Err(ParseError::TooLong(max));
                }
                return Ok(Scan::Complete { end, spans });
            }
            Some(_) => return Err(ParseError::Malformed("expected ',' or ';'")),
        }
    }
}

/// Parse every instruction in `s` (which must hold only complete instructions).
pub fn parse_all(s: &str, unit: LengthUnit) -> Result<Vec<Instruction>, ParseError> {
    let mut p = Parser::with_limit(unit, usize::MAX);
    p.push(s.as_bytes());
    let mut out = Vec::new();
    while let Some(i) = p.next_instruction()? {
        out.push(i);
    }
    if p.buffered() > 0 {
        return Err(ParseError::Malformed("incomplete instruction"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_the_spec() {
        let i = Instruction::new("select", ["vnc"]);
        assert_eq!(i.to_string(), "6.select,3.vnc;");
        assert_eq!(
            Instruction::new("", ["ping", "123"]).to_string(),
            "0.,4.ping,3.123;"
        );
        assert_eq!(
            Instruction::new("nop", Vec::<String>::new()).to_string(),
            "3.nop;"
        );
        assert_eq!(
            Instruction::new("name", [""]).to_string(),
            "4.name,0.;",
            "empty values are allowed"
        );
    }

    #[test]
    fn lengths_count_code_points_not_bytes() {
        // "é" is 2 bytes, "€" 3 bytes, "😀" 4 bytes (2 UTF-16 units).
        let i = Instruction::new("clipboard", ["é€😀"]);
        assert_eq!(i.encode(LengthUnit::CodePoints), "9.clipboard,3.é€😀;");
        assert_eq!(i.encode(LengthUnit::Utf16), "9.clipboard,4.é€😀;");
        for unit in [LengthUnit::CodePoints, LengthUnit::Utf16] {
            assert_eq!(parse_all(&i.encode(unit), unit).unwrap(), vec![i.clone()]);
        }
        // Reading with the wrong unit fails loudly rather than mis-splitting.
        assert!(parse_all("9.clipboard,1.😀;", LengthUnit::Utf16).is_err());
        assert!(parse_all("9.clipboard,2.😀;", LengthUnit::CodePoints).is_err());
    }

    #[test]
    fn values_may_contain_delimiters() {
        let i = Instruction::new("key", ["a,b;c.5", "1"]);
        let s = i.to_string();
        assert_eq!(s, "3.key,7.a,b;c.5,1.1;");
        assert_eq!(parse_all(&s, LengthUnit::CodePoints).unwrap(), vec![i]);
    }

    #[test]
    fn split_across_reads_at_every_byte() {
        let stream = "4.args,13.VERSION_1_5_0,8.hostname,4.port;5.ready,4.$abc;\
                      9.clipboard,3.é€😀;0.,4.ping,3.123;";
        let want = parse_all(stream, LengthUnit::CodePoints).unwrap();
        assert_eq!(want.len(), 4);
        let bytes = stream.as_bytes();
        for chunk in 1..=bytes.len() {
            let mut p = Parser::new(LengthUnit::CodePoints);
            let mut got = vec![];
            for c in bytes.chunks(chunk) {
                p.push(c);
                while let Some(i) = p.next_instruction().unwrap() {
                    got.push(i);
                }
            }
            assert_eq!(got, want, "chunk size {chunk}");
            assert_eq!(p.buffered(), 0);
        }
    }

    #[test]
    fn split_inside_utf8_sequence() {
        let s = "1.x,1.😀;".as_bytes();
        let mut p = Parser::new(LengthUnit::CodePoints);
        p.push(&s[..6]); // "1.x,1." + first byte of the emoji
        assert_eq!(p.next_instruction().unwrap(), None);
        p.push(&s[6..8]);
        assert_eq!(p.next_instruction().unwrap(), None);
        p.push(&s[8..]);
        assert_eq!(
            p.next_instruction().unwrap(),
            Some(Instruction::new("x", ["😀"]))
        );
    }

    #[test]
    fn rejects_garbage() {
        for bad in ["x.abc;", "3.abc:", ".;", "3abc;", "99999999999.a;"] {
            let mut p = Parser::new(LengthUnit::CodePoints);
            p.push(bad.as_bytes());
            assert!(p.next_instruction().is_err(), "{bad:?} should be rejected");
        }
        let mut p = Parser::new(LengthUnit::CodePoints);
        p.push(&[b'2', b'.', 0xff, 0xff, b';']);
        assert_eq!(p.next_instruction(), Err(ParseError::BadUtf8));
    }

    #[test]
    fn enforces_size_limit() {
        // Reject oversized length prefix immediately without waiting for buffer to fill.
        let mut p = Parser::with_limit(LengthUnit::CodePoints, 16);
        p.push(b"100.");
        assert_eq!(p.next_instruction(), Err(ParseError::TooLong(16)));

        // Reject oversized length prefix even before the dot when len already exceeds max.
        let mut p = Parser::with_limit(LengthUnit::CodePoints, 16);
        p.push(b"99");
        assert_eq!(p.next_instruction(), Err(ParseError::TooLong(16)));

        // Reject valid-looking prefix whose total encoded length (pos + len + 1) exceeds max.
        let mut p = Parser::with_limit(LengthUnit::CodePoints, 16);
        p.push(b"15.");
        assert_eq!(p.next_instruction(), Err(ParseError::TooLong(16)));

        let mut p = Parser::with_limit(LengthUnit::CodePoints, 16);
        p.push(b"3.abc;");
        assert!(p.next_instruction().unwrap().is_some());
    }

    #[test]
    fn rejects_invalid_utf8_lead_and_continuation_bytes_immediately() {
        for bad in [
            // Invalid overlong lead bytes 0xc0 / 0xc1
            &[b'1', b'.', 0xc0, b';'][..],
            &[b'1', b'.', 0xc1, 0x80, b';'][..],
            // Invalid 4-byte lead > 0xf4
            &[b'1', b'.', 0xf5, 0x80, 0x80, 0x80, b';'][..],
            // Valid lead byte with invalid continuation byte ';'
            &[b'1', b'.', 0xc2, b';'][..],
            // Partial 3-byte sequence whose second byte is not a continuation byte
            &[b'1', b'.', 0xe2, b';'][..],
            // UTF-16 surrogate half (U+D800)
            &[b'1', b'.', 0xed, 0xa0, 0x80, b';'][..],
        ] {
            let mut p = Parser::new(LengthUnit::CodePoints);
            p.push(bad);
            assert_eq!(
                p.next_instruction(),
                Err(ParseError::BadUtf8),
                "expected BadUtf8 for {bad:x?}"
            );
        }
    }
}
