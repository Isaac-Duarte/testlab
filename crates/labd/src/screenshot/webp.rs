//! Pure-Rust lossless WebP (`VP8L`, RFC 9649) encoder for RGB8 screenshots.
//!
//! Applies the VP8L Subtract-Green transform, single-pass LZ77 backward-reference matching,
//! and length-limited canonical Huffman coding across all five VP8L channels with zero
//! external dependencies.

use lab_core::{LabError, LabResult};

use super::MAX_DIMENSION;

/// Code-length-code permutation order from RFC 9649 §4.2.
const VP8L_CODE_LENGTH_ORDER: [usize; 19] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];

/// Maximum LZ77 match length representable by VP8L's 24 length prefix codes.
const VP8L_MAX_MATCH_LEN: usize = 4096;

/// Maximum 1D scanline distance kept in our LZ77 hash window (well inside 40 distance codes).
const VP8L_MAX_LZ77_DIST: usize = 65_536;

/// LSB-first bitstream writer for VP8L.
struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u32, nbits: u32) {
        if nbits == 0 {
            return;
        }
        let mask = if nbits == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << nbits) - 1
        };
        self.acc |= (u64::from(value) & mask) << self.bits;
        self.bits += nbits;
        while self.bits >= 8 {
            self.buf.push((self.acc & 0xff) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.acc & 0xff) as u8);
        }
        self.buf
    }
}

#[derive(Clone, Copy)]
enum Vp8lToken {
    Literal { r: u8, g: u8, b: u8 },
    BackRef { len: u16, dist: u32 },
}

/// Encode a VP8L length or distance value (`>= 1`) into `(prefix_code, extra_bits, extra_val)`.
#[inline]
fn vp8l_prefix_code(value: u32) -> (usize, u32, u32) {
    debug_assert!(value >= 1);
    if value <= 4 {
        return ((value - 1) as usize, 0, 0);
    }
    let v = value - 1;
    let highest_bit = v.ilog2();
    let extra_bits = highest_bit - 1;
    let second_bit = (v >> extra_bits) & 1;
    let prefix = (2 * highest_bit + second_bit) as usize;
    let extra_val = v & ((1u32 << extra_bits) - 1);
    (prefix, extra_bits, extra_val)
}

/// Reverse the lowest `bits` bits of `code` for LSB-first canonical Huffman emission.
#[inline]
fn reverse_bits(code: u32, bits: u8) -> u32 {
    if bits == 0 {
        return 0;
    }
    code.reverse_bits() >> (32 - u32::from(bits))
}

/// Build length-limited canonical Huffman code lengths (`<= max_bits`, Kraft sum == 1) for `freqs`.
fn build_huffman_lengths(freqs: &[u64], max_bits: u8) -> Vec<u8> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    #[derive(Clone, Copy)]
    enum Node {
        Leaf(usize),
        Internal(usize, usize),
    }

    let mut active: Vec<(usize, u64)> = freqs
        .iter()
        .enumerate()
        .filter_map(|(sym, &f)| (f > 0).then_some((sym, f)))
        .collect();
    let mut lengths = vec![0u8; freqs.len()];

    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0].0] = 1;
        return lengths;
    }
    if active.len() == 2 {
        lengths[active[0].0] = 1;
        lengths[active[1].0] = 1;
        return lengths;
    }

    // Build an initial Huffman tree using a simple binary min-heap (deterministic tie-breaking).
    let mut nodes: Vec<Node> = Vec::with_capacity(active.len() * 2);
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(active.len());
    for &(sym, freq) in &active {
        let idx = nodes.len();
        nodes.push(Node::Leaf(sym));
        heap.push(Reverse((freq, idx)));
    }
    while heap.len() > 1 {
        let Reverse((f1, i1)) = heap.pop().expect("heap has >= 2");
        let Reverse((f2, i2)) = heap.pop().expect("heap has >= 1");
        let idx = nodes.len();
        nodes.push(Node::Internal(i1, i2));
        heap.push(Reverse((f1.saturating_add(f2), idx)));
    }
    let root = heap.pop().expect("non-empty").0.1;

    // Walk tree to record raw depths.
    let mut stack = vec![(root, 0u8)];
    let mut overflow = false;
    while let Some((idx, depth)) = stack.pop() {
        match nodes[idx] {
            Node::Leaf(sym) => {
                if depth > max_bits {
                    overflow = true;
                }
                lengths[sym] = depth.min(max_bits).max(1);
            }
            Node::Internal(l, r) => {
                stack.push((l, depth.saturating_add(1)));
                stack.push((r, depth.saturating_add(1)));
            }
        }
    }

    if overflow {
        // Restore Kraft equality sum(2^(max_bits - len)) == 2^max_bits by lengthening the
        // least-frequent symbols (and shortening if ever undersubscribed).
        let target: u64 = 1u64 << u32::from(max_bits);
        let kraft = |lens: &[u8]| -> u64 {
            lens.iter()
                .filter(|&&l| l > 0)
                .map(|&l| 1u64 << u32::from(max_bits - l))
                .sum()
        };
        // Sort ascending by frequency so least-frequent symbols absorb extra bit length.
        active.sort_by_key(|&(sym, freq)| (freq, sym));
        let mut sum = kraft(&lengths);
        while sum > target {
            let mut changed = false;
            for &(sym, _) in &active {
                let l = lengths[sym];
                if l < max_bits {
                    let delta = 1u64 << u32::from(max_bits - l - 1);
                    lengths[sym] = l + 1;
                    sum -= delta;
                    changed = true;
                    if sum <= target {
                        break;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        // Sort descending by frequency so most-frequent symbols reclaim any spare Kraft budget.
        while sum < target {
            let mut changed = false;
            for &(sym, _) in active.iter().rev() {
                let l = lengths[sym];
                if l > 1 {
                    let delta = 1u64 << u32::from(max_bits - l);
                    if sum + delta <= target {
                        lengths[sym] = l - 1;
                        sum += delta;
                        changed = true;
                        if sum == target {
                            break;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    lengths
}

/// Convert canonical code lengths into bit-reversed codes ready for [`BitWriter::write_bits`].
fn canonical_codes(lengths: &[u8], max_bits: u8) -> Vec<u32> {
    let mut bl_count = vec![0u32; usize::from(max_bits) + 1];
    for &len in lengths {
        if len > 0 {
            bl_count[usize::from(len)] += 1;
        }
    }
    let mut next_code = vec![0u32; usize::from(max_bits) + 1];
    let mut code = 0u32;
    for bits in 1..=usize::from(max_bits) {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = vec![0u32; lengths.len()];
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let c = next_code[usize::from(len)];
            next_code[usize::from(len)] += 1;
            codes[sym] = reverse_bits(c, len);
        }
    }
    codes
}

/// Prefix-code table for one VP8L channel.
struct PrefixTable {
    lengths: Vec<u8>,
    codes: Vec<u32>,
}

impl PrefixTable {
    fn from_freqs(freqs: &[u64]) -> Self {
        let active: Vec<usize> = freqs
            .iter()
            .enumerate()
            .filter_map(|(s, &f)| (f > 0).then_some(s))
            .collect();

        if active.is_empty() {
            // Unused alphabet (e.g. distance when no back-refs): single dummy symbol 0 with 0 bits.
            return Self {
                lengths: vec![0; freqs.len()],
                codes: vec![0; freqs.len()],
            };
        }
        if active.len() == 1 && active[0] < 256 {
            // Simple 1-symbol tree: 0 bits per emitted symbol.
            return Self {
                lengths: vec![0; freqs.len()],
                codes: vec![0; freqs.len()],
            };
        }
        if active.len() == 2 && active[0] < 256 && active[1] < 256 {
            let mut lengths = vec![0u8; freqs.len()];
            let mut codes = vec![0u32; freqs.len()];
            lengths[active[0]] = 1;
            codes[active[0]] = 0;
            lengths[active[1]] = 1;
            codes[active[1]] = 1;
            return Self { lengths, codes };
        }

        let mut adjusted = freqs.to_vec();
        if active.len() == 1 {
            // Single symbol >= 256 cannot use Simple code; pair with symbol 0 so Normal code
            // has >= 2 symbols and exact Kraft sum 1.
            adjusted[0] = 1;
        }
        let lengths = build_huffman_lengths(&adjusted, 15);
        let codes = canonical_codes(&lengths, 15);
        Self { lengths, codes }
    }

    fn write_header(&self, bw: &mut BitWriter, freqs: &[u64]) {
        let active: Vec<usize> = freqs
            .iter()
            .enumerate()
            .filter_map(|(s, &f)| (f > 0).then_some(s))
            .collect();

        if active.is_empty() {
            // Simple 1-symbol tree for symbol 0.
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(0, 1); // num_symbols - 1 = 0
            bw.write_bits(0, 1); // is_first_8bits = 0
            bw.write_bits(0, 1); // sym0 = 0
            return;
        }
        if active.len() == 1 && active[0] < 256 {
            let s0 = active[0] as u32;
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(0, 1); // 1 symbol
            if s0 <= 1 {
                bw.write_bits(0, 1);
                bw.write_bits(s0, 1);
            } else {
                bw.write_bits(1, 1);
                bw.write_bits(s0, 8);
            }
            return;
        }
        if active.len() == 2 && active[0] < 256 && active[1] < 256 {
            let s0 = active[0] as u32;
            let s1 = active[1] as u32;
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(1, 1); // 2 symbols
            if s0 <= 1 {
                bw.write_bits(0, 1);
                bw.write_bits(s0, 1);
            } else {
                bw.write_bits(1, 1);
                bw.write_bits(s0, 8);
            }
            bw.write_bits(s1, 8);
            return;
        }

        // Normal code-length-code encoding.
        bw.write_bits(0, 1); // is_simple = 0

        // RLE-encode `self.lengths` using symbols 0..=18.
        let mut rle: Vec<(usize, u32, u32)> = Vec::with_capacity(self.lengths.len());
        let mut i = 0;
        let mut prev_nonzero = 8u8;
        while i < self.lengths.len() {
            let len = self.lengths[i];
            let mut run = 1usize;
            while i + run < self.lengths.len() && self.lengths[i + run] == len {
                run += 1;
            }
            if len == 0 {
                let mut rem = run;
                while rem >= 11 {
                    let take = rem.min(138);
                    rle.push((18, 7, (take - 11) as u32));
                    rem -= take;
                }
                if rem >= 3 {
                    rle.push((17, 3, (rem - 3) as u32));
                    rem = 0;
                }
                while rem > 0 {
                    rle.push((0, 0, 0));
                    rem -= 1;
                }
            } else {
                rle.push((usize::from(len), 0, 0));
                prev_nonzero = len;
                let mut rem = run - 1;
                while rem >= 3 {
                    let take = rem.min(6);
                    rle.push((16, 2, (take - 3) as u32));
                    rem -= take;
                }
                while rem > 0 {
                    rle.push((usize::from(len), 0, 0));
                    rem -= 1;
                }
            }
            let _ = prev_nonzero;
            i += run;
        }

        let mut cl_freqs = [0u64; 19];
        for &(sym, _, _) in &rle {
            cl_freqs[sym] += 1;
        }
        // Guarantee at least 2 symbols in the code-length-code tree so `build_huffman_lengths`
        // produces a non-degenerate tree with Kraft sum == 1.
        let nonzero_cl = cl_freqs.iter().filter(|&&f| f > 0).count();
        if nonzero_cl == 1 {
            let dummy = usize::from(cl_freqs[0] > 0);
            cl_freqs[dummy] = 1;
        }

        let cl_lengths = build_huffman_lengths(&cl_freqs, 7);
        let cl_codes = canonical_codes(&cl_lengths, 7);

        let mut num_code_lengths = 4usize;
        for (idx, &sym) in VP8L_CODE_LENGTH_ORDER.iter().enumerate() {
            if cl_lengths[sym] > 0 {
                num_code_lengths = (idx + 1).max(4);
            }
        }
        bw.write_bits((num_code_lengths - 4) as u32, 4);
        for &sym in &VP8L_CODE_LENGTH_ORDER[..num_code_lengths] {
            bw.write_bits(u32::from(cl_lengths[sym]), 3);
        }

        // use_max_symbol = 0 -> read full alphabet_size lengths.
        bw.write_bits(0, 1);

        for &(sym, extra_bits, extra_val) in &rle {
            bw.write_bits(cl_codes[sym], u32::from(cl_lengths[sym]));
            bw.write_bits(extra_val, extra_bits);
        }
    }

    #[inline]
    fn write_symbol(&self, bw: &mut BitWriter, sym: usize) {
        let len = self.lengths[sym];
        if len > 0 {
            bw.write_bits(self.codes[sym], u32::from(len));
        }
    }
}

/// Encode opaque RGB8 pixel data into a valid RFC 9649 lossless WebP (`RIFF`/`WEBP`/`VP8L`).
///
/// Applies the VP8L Subtract-Green transform, fast single-pass LZ77 backward-reference matching
/// (with a direct-mapped pixel-pair hash table for desktop flat regions), and canonical Huffman
/// coding across the 5 VP8L channels.
pub(super) fn encode_rgb8_webp_lossless(width: u32, height: u32, rgb: &[u8]) -> LabResult<Vec<u8>> {
    const HASH_BITS: usize = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;

    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(LabError::backend(
            format!("Unsupported WebP dimensions {width}x{height}"),
            None,
        ));
    }
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| LabError::backend("WebP pixel count overflow", None))?;
    if rgb.len() != pixel_count * 3 {
        return Err(LabError::backend(
            "WebP encoder received mismatched RGB8 buffer length",
            None,
        ));
    }

    // Apply VP8L Subtract-Green transform: (R - G, G, B - G) mod 256.
    let mut pixels: Vec<[u8; 3]> = Vec::with_capacity(pixel_count);
    for px in rgb.as_chunks::<3>().0 {
        let r = px[0].wrapping_sub(px[1]);
        let g = px[1];
        let b = px[2].wrapping_sub(px[1]);
        pixels.push([r, g, b]);
    }

    // Fast LZ77 tokenization over transformed pixels.
    let mut hash_table = vec![u32::MAX; HASH_SIZE];
    let hash_px = |p: [u8; 3]| -> usize {
        let v = u32::from(p[0]) | (u32::from(p[1]) << 8) | (u32::from(p[2]) << 16);
        ((v.wrapping_mul(0x1e35_a7bd)) >> (32 - HASH_BITS)) as usize
    };

    let mut tokens: Vec<Vp8lToken> = Vec::with_capacity(pixel_count / 2 + 16);
    let mut green_freqs = [0u64; 280];
    let mut red_freqs = [0u64; 256];
    let mut blue_freqs = [0u64; 256];
    let mut alpha_freqs = [0u64; 256];
    let mut dist_freqs = [0u64; 40];

    let mut pos = 0usize;
    while pos < pixel_count {
        let cur = pixels[pos];
        let h = hash_px(cur);
        let prev = hash_table[h];
        hash_table[h] = pos as u32;

        // Check immediate run (dist=1), row-above match (dist=width), and hash candidate.
        let mut best_len = 0usize;
        let mut best_dist = 0usize;

        let max_len = (pixel_count - pos).min(VP8L_MAX_MATCH_LEN);
        if max_len >= 2 {
            let candidates = [
                (pos >= 1).then(|| pos - 1),
                (pos >= width as usize).then(|| pos - width as usize),
                (prev != u32::MAX).then_some(prev as usize),
            ];
            for cand_opt in candidates {
                let Some(cand) = cand_opt else {
                    continue;
                };
                if cand >= pos {
                    continue;
                }
                let dist = pos - cand;
                if dist > VP8L_MAX_LZ77_DIST {
                    continue;
                }
                if pixels[cand] != cur {
                    continue;
                }
                let mut mlen = 1usize;
                while mlen < max_len && pixels[cand + mlen] == pixels[pos + mlen] {
                    mlen += 1;
                }
                if mlen > best_len {
                    best_len = mlen;
                    best_dist = dist;
                    if best_len == max_len {
                        break;
                    }
                }
            }
        }

        // Only emit a back-reference if it saves symbols (>= 2 pixels).
        if best_len >= 2 {
            let len_u16 = best_len as u16;
            let dist_u32 = best_dist as u32;
            let (len_prefix, _, _) = vp8l_prefix_code(u32::from(len_u16));
            let (dist_prefix, _, _) = vp8l_prefix_code(dist_u32 + 120);
            green_freqs[256 + len_prefix] += 1;
            dist_freqs[dist_prefix] += 1;
            tokens.push(Vp8lToken::BackRef {
                len: len_u16,
                dist: dist_u32,
            });
            // Update hash table for the tail of small matches to catch subsequent repeats.
            let step_end = pos + best_len;
            if best_len <= 16 {
                for p in (pos + 1)..step_end {
                    hash_table[hash_px(pixels[p])] = p as u32;
                }
            } else {
                hash_table[hash_px(pixels[step_end - 1])] = (step_end - 1) as u32;
            }
            pos = step_end;
        } else {
            red_freqs[usize::from(cur[0])] += 1;
            green_freqs[usize::from(cur[1])] += 1;
            blue_freqs[usize::from(cur[2])] += 1;
            alpha_freqs[255] += 1;
            tokens.push(Vp8lToken::Literal {
                r: cur[0],
                g: cur[1],
                b: cur[2],
            });
            pos += 1;
        }
    }

    let green_tbl = PrefixTable::from_freqs(&green_freqs);
    let red_tbl = PrefixTable::from_freqs(&red_freqs);
    let blue_tbl = PrefixTable::from_freqs(&blue_freqs);
    let alpha_tbl = PrefixTable::from_freqs(&alpha_freqs);
    let dist_tbl = PrefixTable::from_freqs(&dist_freqs);

    let mut bw = BitWriter::with_capacity(pixel_count / 2 + 64);

    // VP8L bitstream header (5 bytes = 40 bits).
    bw.write_bits(0x2f, 8); // signature
    bw.write_bits(width - 1, 14);
    bw.write_bits(height - 1, 14);
    bw.write_bits(0, 1); // alpha_is_used = 0
    bw.write_bits(0, 3); // version_number = 0

    // Transform: Subtract-Green (type 2 = 0b10), then 0 (no further transforms).
    bw.write_bits(1, 1);
    bw.write_bits(2, 2);
    bw.write_bits(0, 1);

    // No color cache, no meta prefix codes.
    bw.write_bits(0, 1);
    bw.write_bits(0, 1);

    // Five prefix code headers in RFC 9649 order: Green, Red, Blue, Alpha, Distance.
    green_tbl.write_header(&mut bw, &green_freqs);
    red_tbl.write_header(&mut bw, &red_freqs);
    blue_tbl.write_header(&mut bw, &blue_freqs);
    alpha_tbl.write_header(&mut bw, &alpha_freqs);
    dist_tbl.write_header(&mut bw, &dist_freqs);

    // Image pixel / back-reference stream.
    for tok in tokens {
        match tok {
            Vp8lToken::Literal { r, g, b } => {
                green_tbl.write_symbol(&mut bw, usize::from(g));
                red_tbl.write_symbol(&mut bw, usize::from(r));
                blue_tbl.write_symbol(&mut bw, usize::from(b));
                alpha_tbl.write_symbol(&mut bw, 255);
            }
            Vp8lToken::BackRef { len, dist } => {
                let (lp, leb, lev) = vp8l_prefix_code(u32::from(len));
                let (dp, deb, dev) = vp8l_prefix_code(dist + 120);
                green_tbl.write_symbol(&mut bw, 256 + lp);
                bw.write_bits(lev, leb);
                dist_tbl.write_symbol(&mut bw, dp);
                bw.write_bits(dev, deb);
            }
        }
    }

    let vp8l = bw.finish();
    let vp8l_len = u32::try_from(vp8l.len())
        .map_err(|_| LabError::backend("Encoded WebP exceeds RIFF size limit", None))?;
    let pad = usize::from(!vp8l.len().is_multiple_of(2));
    let riff_size = 4u32
        .checked_add(8)
        .and_then(|v| v.checked_add(vp8l_len))
        .and_then(|v| v.checked_add(pad as u32))
        .ok_or_else(|| LabError::backend("Encoded WebP RIFF size overflow", None))?;

    let mut out = Vec::with_capacity(20 + vp8l.len() + pad);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_len.to_le_bytes());
    out.extend_from_slice(&vp8l);
    if pad == 1 {
        out.push(0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use lab_core::ScreenshotFormat;

    use super::*;
    use crate::screenshot::{ScreenshotOptions, process_screenshot_with_options};

    /// Minimal pure-Rust VP8L lossless WebP decoder for round-trip verification in unit tests.
    fn decode_vp8l_test(webp: &[u8]) -> (u32, u32, Vec<u8>) {
        struct BitReader<'a> {
            data: &'a [u8],
            bit_pos: usize,
        }
        impl BitReader<'_> {
            fn read(&mut self, n: u32) -> u32 {
                let mut val = 0u32;
                for i in 0..n {
                    let byte = self.data[self.bit_pos / 8];
                    let bit = (byte >> (self.bit_pos % 8)) & 1;
                    val |= u32::from(bit) << i;
                    self.bit_pos += 1;
                }
                val
            }
        }

        enum Tree {
            Single(usize),
            Table {
                max_len: u8,
                // (len, symbol) indexed by reversed code
                entries: Vec<(u8, usize)>,
            },
        }
        impl Tree {
            fn from_lengths(lengths: &[u8]) -> Self {
                let active: Vec<usize> = lengths
                    .iter()
                    .enumerate()
                    .filter_map(|(s, &l)| (l > 0).then_some(s))
                    .collect();
                if active.is_empty() {
                    return Self::Single(0);
                }
                let max_len = *lengths.iter().max().unwrap();
                let codes = canonical_codes(lengths, max_len);
                let mut entries = vec![(0u8, 0usize); 1 << usize::from(max_len)];
                for (sym, &len) in lengths.iter().enumerate() {
                    if len == 0 {
                        continue;
                    }
                    let base = codes[sym] as usize;
                    let step = 1usize << usize::from(len);
                    let mut idx = base;
                    while idx < entries.len() {
                        entries[idx] = (len, sym);
                        idx += step;
                    }
                }
                Self::Table { max_len, entries }
            }

            fn read_sym(&self, br: &mut BitReader<'_>) -> usize {
                match self {
                    Self::Single(s) => *s,
                    Self::Table { max_len, entries } => {
                        let save = br.bit_pos;
                        let mut peek = 0usize;
                        for i in 0..usize::from(*max_len) {
                            let bp = save + i;
                            if bp / 8 < br.data.len() {
                                let bit = (br.data[bp / 8] >> (bp % 8)) & 1;
                                peek |= usize::from(bit) << i;
                            }
                        }
                        let (len, sym) = entries[peek];
                        assert!(len > 0, "invalid Huffman code");
                        br.bit_pos = save + usize::from(len);
                        sym
                    }
                }
            }
        }

        fn read_prefix_tree(br: &mut BitReader<'_>, alphabet: usize) -> Tree {
            let is_simple = br.read(1);
            if is_simple == 1 {
                let num_minus_1 = br.read(1);
                let first_8 = br.read(1);
                let s0 = br.read(if first_8 == 1 { 8 } else { 1 }) as usize;
                if num_minus_1 == 0 {
                    return Tree::Single(s0);
                }
                let s1 = br.read(8) as usize;
                let mut lengths = vec![0u8; alphabet];
                lengths[s0] = 1;
                lengths[s1] = 1;
                // Note: Simple 2-symbol codes assign s0 -> 0 and s1 -> 1 regardless of ordering.
                return Tree::Table {
                    max_len: 1,
                    entries: vec![(1, s0), (1, s1)],
                };
            }
            let num_cl = (br.read(4) + 4) as usize;
            let mut cl_lens = [0u8; 19];
            for &sym in &VP8L_CODE_LENGTH_ORDER[..num_cl] {
                cl_lens[sym] = br.read(3) as u8;
            }
            let cl_tree = Tree::from_lengths(&cl_lens);
            let use_max = br.read(1);
            assert_eq!(use_max, 0);
            let mut lens = vec![0u8; alphabet];
            let mut i = 0;
            let mut prev_nz = 8u8;
            while i < alphabet {
                let sym = cl_tree.read_sym(br);
                match sym {
                    0..=15 => {
                        lens[i] = sym as u8;
                        if sym > 0 {
                            prev_nz = sym as u8;
                        }
                        i += 1;
                    }
                    16 => {
                        let rep = (br.read(2) + 3) as usize;
                        for _ in 0..rep {
                            lens[i] = prev_nz;
                            i += 1;
                        }
                    }
                    17 => {
                        let rep = (br.read(3) + 3) as usize;
                        i += rep;
                    }
                    18 => {
                        let rep = (br.read(7) + 11) as usize;
                        i += rep;
                    }
                    _ => panic!("bad cl sym {sym}"),
                }
            }
            Tree::from_lengths(&lens)
        }

        fn decode_prefix_val(br: &mut BitReader<'_>, prefix: usize) -> u32 {
            if prefix < 4 {
                return (prefix + 1) as u32;
            }
            let extra_bits = ((prefix - 2) >> 1) as u32;
            let offset = (2 + (prefix & 1)) << extra_bits;
            (offset as u32) + br.read(extra_bits) + 1
        }

        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        assert_eq!(&webp[12..16], b"VP8L");
        let chunk_len = u32::from_le_bytes(webp[16..20].try_into().unwrap()) as usize;
        let payload = &webp[20..20 + chunk_len];

        let mut br = BitReader {
            data: payload,
            bit_pos: 0,
        };
        assert_eq!(br.read(8), 0x2f);
        let width = br.read(14) + 1;
        let height = br.read(14) + 1;
        let _alpha = br.read(1);
        assert_eq!(br.read(3), 0);

        let mut subtract_green = false;
        while br.read(1) == 1 {
            let kind = br.read(2);
            assert_eq!(kind, 2, "only subtract-green transform expected");
            subtract_green = true;
        }
        assert_eq!(br.read(1), 0); // no color cache
        assert_eq!(br.read(1), 0); // no meta prefix

        let g_tree = read_prefix_tree(&mut br, 280);
        let r_tree = read_prefix_tree(&mut br, 256);
        let b_tree = read_prefix_tree(&mut br, 256);
        let a_tree = read_prefix_tree(&mut br, 256);
        let d_tree = read_prefix_tree(&mut br, 40);

        let total = (width as usize) * (height as usize);
        let mut pixels: Vec<[u8; 3]> = Vec::with_capacity(total);
        while pixels.len() < total {
            let g = g_tree.read_sym(&mut br);
            if g < 256 {
                let r = r_tree.read_sym(&mut br) as u8;
                let b = b_tree.read_sym(&mut br) as u8;
                let a = a_tree.read_sym(&mut br) as u8;
                assert_eq!(a, 255);
                pixels.push([r, g as u8, b]);
            } else {
                let len = decode_prefix_val(&mut br, g - 256) as usize;
                let dp = d_tree.read_sym(&mut br);
                let dist_code = decode_prefix_val(&mut br, dp) as usize;
                assert!(dist_code > 120);
                let dist = dist_code - 120;
                for _ in 0..len {
                    let px = pixels[pixels.len() - dist];
                    pixels.push(px);
                }
            }
        }

        let mut rgb = Vec::with_capacity(total * 3);
        for [r, g, b] in pixels {
            if subtract_green {
                rgb.push(r.wrapping_add(g));
                rgb.push(g);
                rgb.push(b.wrapping_add(g));
            } else {
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        (width, height, rgb)
    }

    /// Simple deterministic xorshift64* PRNG for repeatable high-entropy test images.
    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn next_u8(&mut self) -> u8 {
            (self.next_u64() >> 56) as u8
        }
    }

    /// Detect once whether `python3` + Pillow (`libwebp`) is available on the test host.
    fn pillow_webp_available() -> bool {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            std::process::Command::new("python3")
                .args([
                    "-c",
                    "from PIL import Image, features; assert features.check('webp')",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    }

    /// Decode a WebP buffer via `libwebp`/Pillow and fail hard if Pillow rejects or mismatches it.
    fn verify_with_pillow(label: &str, w: u32, h: u32, webp: &[u8], expected_rgb: &[u8]) {
        use std::io::Write as _;

        if !pillow_webp_available() {
            return;
        }
        let mut child = std::process::Command::new("python3")
            .args([
                "-c",
                "import io, sys; from PIL import Image; \
                 img = Image.open(io.BytesIO(sys.stdin.buffer.read())); \
                 assert img.format == 'WEBP', f'unexpected format {img.format}'; \
                 assert img.size == (int(sys.argv[1]), int(sys.argv[2])), f'size mismatch {img.size}'; \
                 sys.stdout.buffer.write(img.convert('RGB').tobytes())",
                &w.to_string(),
                &h.to_string(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("python3 + Pillow was detected available");

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(webp)
                .expect("write WebP bytes to python3 stdin");
        }
        let out = child.wait_with_output().expect("wait for python3 + Pillow");
        assert!(
            out.status.success(),
            "libwebp/Pillow rejected WebP for {label} ({w}x{h}): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            out.stdout, expected_rgb,
            "libwebp/Pillow pixel mismatch on {label} ({w}x{h})"
        );
    }

    /// Encode `expected_rgb` as VP8L WebP and cross-verify RIFF framing, internal decoder, and
    /// `libwebp`/Pillow pixel-for-pixel.
    fn assert_vp8l_roundtrip(label: &str, w: u32, h: u32, expected_rgb: &[u8]) {
        let webp = encode_rgb8_webp_lossless(w, h, expected_rgb)
            .unwrap_or_else(|e| panic!("encode failed on {label} ({w}x{h}): {e}"));
        assert!(
            webp.len().is_multiple_of(2),
            "RIFF WebP output must be even-byte padded on {label} ({w}x{h})"
        );
        let riff_size = u32::from_le_bytes(webp[4..8].try_into().unwrap()) as usize;
        assert_eq!(
            riff_size + 8,
            webp.len(),
            "RIFF header size mismatch on {label} ({w}x{h})"
        );
        let (dw, dh, decoded_rgb) = decode_vp8l_test(&webp);
        assert_eq!((dw, dh), (w, h), "dimension mismatch on {label}");
        assert_eq!(
            decoded_rgb, expected_rgb,
            "internal VP8L pixel mismatch on {label} ({w}x{h})"
        );
        verify_with_pillow(label, w, h, &webp, expected_rgb);
    }

    #[test]
    fn build_huffman_lengths_enforces_max_bits_and_exact_kraft_sum() {
        let check = |label: &str, freqs: &[u64], max_bits: u8| {
            let lens = build_huffman_lengths(freqs, max_bits);
            assert_eq!(lens.len(), freqs.len(), "{label}");
            let mut active = 0usize;
            let mut kraft = 0u64;
            for (&f, &l) in freqs.iter().zip(&lens) {
                if f == 0 {
                    assert_eq!(l, 0, "{label}: inactive symbol got nonzero length");
                } else {
                    active += 1;
                    assert!(
                        (1..=max_bits).contains(&l),
                        "{label}: length {l} out of 1..={max_bits}"
                    );
                    kraft += 1u64 << u32::from(max_bits - l);
                }
            }
            if active >= 2 {
                assert_eq!(
                    kraft,
                    1u64 << u32::from(max_bits),
                    "{label}: Kraft sum mismatch (active={active}, max_bits={max_bits})"
                );
            }
            // Verify canonical codes are prefix-free (no overlapping table entries).
            let codes = canonical_codes(&lens, max_bits);
            let mut used = vec![false; 1usize << usize::from(max_bits)];
            for (sym, &len) in lens.iter().enumerate() {
                if len == 0 {
                    continue;
                }
                let base = codes[sym] as usize;
                let step = 1usize << usize::from(len);
                let mut idx = base;
                while idx < used.len() {
                    assert!(
                        !used[idx],
                        "{label}: prefix collision at slot {idx} for sym {sym}"
                    );
                    used[idx] = true;
                    idx += step;
                }
            }
        };

        // Fibonacci frequencies force raw Huffman depth = N - 1, exceeding max_bits=7 and 15.
        let mut fib19 = vec![0u64; 19];
        fib19[0] = 1;
        fib19[1] = 1;
        for i in 2..19 {
            fib19[i] = fib19[i - 1] + fib19[i - 2];
        }
        check("fib19_max7", &fib19, 7);

        let mut fib40 = vec![0u64; 40];
        fib40[0] = 1;
        fib40[1] = 1;
        for i in 2..40 {
            fib40[i] = fib40[i - 1] + fib40[i - 2];
        }
        check("fib40_max15", &fib40, 15);

        // Heavily skewed 280-symbol green alphabet forcing overflow > 15 bits.
        let mut skewed280 = vec![1u64; 280];
        skewed280[0] = 10_000_000;
        for (i, slot) in skewed280.iter_mut().enumerate().take(24).skip(1) {
            *slot = 1u64 << (24 - i);
        }
        check("skewed280_max15", &skewed280, 15);

        // Uniform 256-symbol alphabet (every symbol length 8).
        check("uniform256_max15", &vec![100u64; 256], 15);
    }

    #[test]
    fn lossless_webp_round_trip_matches_every_pixel() {
        // Full PNG -> process_screenshot_with_options -> WebP integration check across
        // solid color (1-symbol trees), 2-color checkerboard (2-symbol trees), and desktop UI.
        let cases: Vec<(&str, u32, u32, Vec<u8>)> = vec![
            ("solid_32x24", 32, 24, vec![42u8; 32 * 24 * 3]),
            (
                "checker_17x13",
                17,
                13,
                (0..17 * 13)
                    .flat_map(|i| {
                        if i % 2 == 0 {
                            [10, 20, 30]
                        } else {
                            [200, 210, 220]
                        }
                    })
                    .collect(),
            ),
            {
                let (w, h) = (160u32, 120u32);
                let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
                for y in 0..h {
                    for x in 0..w {
                        if y < 24 {
                            rgb.extend_from_slice(&[24, 24, 28]);
                        } else if (40..90).contains(&x) && (40..70).contains(&y) {
                            rgb.extend_from_slice(&[240, 242, 245]);
                        } else {
                            rgb.push(((x * 3 + y) % 256) as u8);
                            rgb.push(((y * 5 + x) % 256) as u8);
                            rgb.push(((x ^ y) % 256) as u8);
                        }
                    }
                }
                ("desktop_160x120", w, h, rgb)
            },
        ];

        for (label, w, h, expected_rgb) in cases {
            let png = lab_core::png::encode_rgb8_png(w, h, &expected_rgb).unwrap();
            let res = process_screenshot_with_options(
                &png,
                ScreenshotOptions {
                    format: ScreenshotFormat::Webp,
                    ..ScreenshotOptions::default()
                },
            )
            .unwrap();
            assert_eq!(res.format, ScreenshotFormat::Webp);
            assert_eq!((res.width, res.height), (w, h));
            let (dw, dh, decoded_rgb) = decode_vp8l_test(&res.bytes);
            assert_eq!((dw, dh), (w, h));
            assert_eq!(decoded_rgb, expected_rgb, "pixel mismatch on {label}");
            verify_with_pillow(label, w, h, &res.bytes, &expected_rgb);
        }
    }

    #[test]
    fn lossless_webp_odd_and_extreme_dimensions() {
        let dims = [
            (1u32, 1u32),
            (1, 17),
            (17, 1),
            (2, 2),
            (3, 5),
            (7, 11),
            (127, 63),
            (128, 1),
        ];
        let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);

        for (w, h) in dims {
            let n = (w as usize) * (h as usize);

            // 1. Flat single-color (including 0, 1, 255 to exercise 1-bit & 8-bit simple codes).
            for (cname, px) in [
                ("black", [0u8, 0, 0]),
                ("one", [1u8, 1, 1]),
                ("white", [255u8, 255, 255]),
                ("rgb", [17u8, 129, 243]),
            ] {
                let rgb: Vec<u8> = std::iter::repeat_n(px, n).flatten().collect();
                assert_vp8l_roundtrip(&format!("flat_{cname}_{w}x{h}"), w, h, &rgb);
            }

            // 2. 2-color alternating (both low symbols 0/1 and full 8-bit symbols).
            for (cname, c0, c1) in [
                ("01", [0u8, 0, 0], [1u8, 1, 1]),
                ("hi", [12u8, 34, 56], [231u8, 198, 255]),
            ] {
                let rgb: Vec<u8> = (0..n)
                    .flat_map(|i| if i % 2 == 0 { c0 } else { c1 })
                    .collect();
                assert_vp8l_roundtrip(&format!("2color_{cname}_{w}x{h}"), w, h, &rgb);
            }

            // 3. 3-color cycling (forces Normal code-length tree with 3 active symbols).
            let palette = [[0u8, 0, 0], [128, 64, 32], [255, 255, 255]];
            let rgb3: Vec<u8> = (0..n).flat_map(|i| palette[i % 3]).collect();
            assert_vp8l_roundtrip(&format!("3color_{w}x{h}"), w, h, &rgb3);

            // 4. Deterministic high-entropy PRNG noise.
            let mut noise = Vec::with_capacity(n * 3);
            for _ in 0..(n * 3) {
                noise.push(rng.next_u8());
            }
            assert_vp8l_roundtrip(&format!("noise_{w}x{h}"), w, h, &noise);
        }
    }

    #[test]
    fn lossless_webp_high_entropy_noise_and_15bit_huffman_overflow() {
        // 1. Full 256-symbol-per-channel high-entropy deterministic PRNG noise.
        let mut rng = XorShift64(0xd1b5_4a32_d192_ed03);
        let (w, h) = (256u32, 128u32);
        let mut noise = Vec::with_capacity((w as usize) * (h as usize) * 3);
        let mut seen_r = [false; 256];
        let mut seen_g = [false; 256];
        let mut seen_b = [false; 256];
        for _ in 0..(w as usize * h as usize) {
            let r = rng.next_u8();
            let g = rng.next_u8();
            let b = rng.next_u8();
            seen_r[usize::from(r)] = true;
            seen_g[usize::from(g)] = true;
            seen_b[usize::from(b)] = true;
            noise.extend_from_slice(&[r, g, b]);
        }
        assert!(seen_r.iter().all(|&v| v));
        assert!(seen_g.iter().all(|&v| v));
        assert!(seen_b.iter().all(|&v| v));
        assert_vp8l_roundtrip("prng_256sym_256x128", w, h, &noise);

        // 2. Fibonacci-weighted Green histogram across 128x64 = 8192 pixels with distinct (R, B)
        // per pixel so LZ77 cannot collapse literals, forcing raw Huffman depth > 15 and
        // exercising length-limiting + Kraft restoration end-to-end against libwebp/Pillow.
        let (fw, fh) = (128u32, 64u32);
        let total = (fw as usize) * (fh as usize);
        let fib_counts: [usize; 18] = [
            1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1597, 2584,
        ];
        let mut green_seq = Vec::with_capacity(total);
        for (sym, &cnt) in fib_counts.iter().enumerate() {
            green_seq.extend(std::iter::repeat_n((sym * 13) as u8, cnt));
        }
        while green_seq.len() < total {
            green_seq.push(250);
        }
        // Deterministically shuffle `green_seq` and assign unique (R, B) pairs so no 2-pixel
        // back-reference can collapse the skewed Green symbol counts.
        for i in (1..green_seq.len()).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            green_seq.swap(i, j);
        }
        let mut fib_rgb = Vec::with_capacity(total * 3);
        for (idx, g) in green_seq.into_iter().enumerate() {
            let r = (idx & 0xff) as u8;
            let b = ((idx >> 8) & 0xff) as u8;
            fib_rgb.extend_from_slice(&[r, g, b]);
        }
        assert_vp8l_roundtrip("fib_15bit_overflow_128x64", fw, fh, &fib_rgb);
    }

    #[test]
    fn lossless_webp_max_lz77_distance_long_runs_and_tiled_ui() {
        // 1. Image larger than VP8L_MAX_LZ77_DIST (65_536) with:
        //    - unique 128-pixel marker at pos 0
        //    - 5_000-pixel flat run (exceeding VP8L_MAX_MATCH_LEN = 4096)
        //    - PRNG noise padding to reach exact distances 65_535, 65_536, and 65_537
        //    - repeated marker copies right at and across the LZ77 max-distance boundary.
        let (w, h) = (256u32, 280u32);
        let total = (w as usize) * (h as usize);
        let mut rng = XorShift64(0xfeed_face_cafe_beef);
        let mut pixels: Vec<[u8; 3]> = Vec::with_capacity(total);

        let marker: Vec<[u8; 3]> = (0..128)
            .map(|i| {
                [
                    ((i * 7 + 11) % 256) as u8,
                    ((i * 13 + 3) % 256) as u8,
                    ((i * 19 + 29) % 256) as u8,
                ]
            })
            .collect();
        pixels.extend_from_slice(&marker);
        // Flat run > VP8L_MAX_MATCH_LEN (4096).
        pixels.extend(std::iter::repeat_n([33u8, 44, 55], 5_000));
        // Fill with PRNG noise until pos == VP8L_MAX_LZ77_DIST - 1 (65_535).
        while pixels.len() < VP8L_MAX_LZ77_DIST - 1 {
            pixels.push([rng.next_u8(), rng.next_u8(), rng.next_u8()]);
        }
        // Repeat marker at distance 65_535, then a single separator pixel, then marker at
        // distance 65_536 (exact max) and 65_537 (just beyond max).
        let base_at_1 = pixels[1];
        pixels.push(base_at_1);
        pixels.extend_from_slice(&marker);
        pixels.push([0, 255, 128]);
        pixels.extend_from_slice(&marker);
        while pixels.len() < total {
            pixels.push([rng.next_u8(), rng.next_u8(), rng.next_u8()]);
        }
        let rgb: Vec<u8> = pixels.into_iter().flatten().collect();
        assert_vp8l_roundtrip("max_lz77_dist_and_long_run_256x280", w, h, &rgb);

        // 1b. Hash-collision-free buffer guaranteeing a real BackRef at exact dist == 65_536
        //     (VP8L_MAX_LZ77_DIST) and a flat run > VP8L_MAX_MATCH_LEN (4096).
        let (ew, eh) = (256u32, 258u32);
        let etotal = (ew as usize) * (eh as usize);
        let mut exact_pixels: Vec<[u8; 3]> = Vec::with_capacity(etotal);
        exact_pixels.extend_from_slice(&marker);
        // Fill up to pos == VP8L_MAX_LZ77_DIST with a single filler color so `marker[0]` stays
        // resident in the hash table with zero collisions.
        let filler = [201u8, 102, 53];
        exact_pixels.extend(std::iter::repeat_n(
            filler,
            VP8L_MAX_LZ77_DIST - exact_pixels.len(),
        ));
        assert_eq!(exact_pixels.len(), VP8L_MAX_LZ77_DIST);
        exact_pixels.extend_from_slice(&marker);
        exact_pixels.extend(std::iter::repeat_n(
            [7u8, 8, 9],
            etotal - exact_pixels.len(),
        ));
        let exact_rgb: Vec<u8> = exact_pixels.into_iter().flatten().collect();
        assert_vp8l_roundtrip("exact_max_lz77_dist_65536_256x258", ew, eh, &exact_rgb);

        // 2. Tiled desktop UI pattern (windows, 1px borders, repeated icons, glyph stripes).
        let (uw, uh) = (320u32, 180u32);
        let mut ui = Vec::with_capacity((uw as usize) * (uh as usize) * 3);
        for y in 0..uh {
            for x in 0..uw {
                let px = if y < 22 {
                    // Dark monochrome top bar with 1px bottom border.
                    if y == 21 { [46, 46, 52] } else { [18, 18, 22] }
                } else if x < 56 {
                    // Left sidebar with repeating 16x16 icon tiles.
                    if (x % 16) < 2 || (y % 16) < 2 {
                        [24, 24, 28]
                    } else {
                        [52, 54, 60]
                    }
                } else if (x == 56) || (x == 188) || (y == 100) {
                    // 1px pane dividers.
                    [62, 62, 70]
                } else if (y % 14) == 6 && ((x / 3) % 5) != 0 {
                    // Simulated crisp text scanlines.
                    [236, 236, 240]
                } else {
                    // Repeating 32x32 subtle tile background.
                    let tx = (x % 32) as u8;
                    let ty = (y % 32) as u8;
                    [11 + (tx / 8), 11 + (ty / 8), 14]
                };
                ui.extend_from_slice(&px);
            }
        }
        assert_vp8l_roundtrip("tiled_desktop_ui_320x180", uw, uh, &ui);
    }
}
