//! RFC 6143 RFB security types and pure-Rust DES challenge-response authentication.
//!
//! Implements Security Type 1 (`None`) and Security Type 2 (`VNC Authentication`), which encrypts
//! a 16-byte server challenge in two 8-byte single-DES ECB blocks using an 8-byte password key
//! whose bits in every byte are reversed (`u8::reverse_bits`), matching AT&T VNC / RFC 6143 §7.2.2.
//!
//! Zero external cryptography dependencies and `#![forbid(unsafe_code)]`.

/// Supported RFB 3.8 security types (RFC 6143 §7.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityType {
    /// Security Type 1: No authentication required.
    None = 1,
    /// Security Type 2: VNC DES challenge-response authentication.
    VncAuth = 2,
}

impl SecurityType {
    /// Wire byte code for this security type.
    pub const fn wire_id(self) -> u8 {
        self as u8
    }

    /// Human-readable label for a raw RFB security type byte (used in error diagnostics).
    pub const fn describe_wire_id(id: u8) -> &'static str {
        match id {
            0 => "Invalid",
            1 => "None",
            2 => "VNC Auth",
            16 => "Tight",
            18 => "TLS",
            19 => "VeNCrypt",
            30 => "Apple Remote Desktop (DH)",
            35 => "Apple Screen Sharing",
            _ => "Unknown",
        }
    }
}

/// Select the best supported security type from the server's offered list.
///
/// When a non-empty password is supplied, prefers [`SecurityType::VncAuth`] and falls back to
/// [`SecurityType::None`]. When no password is supplied, prefers [`SecurityType::None`] and falls
/// back to [`SecurityType::VncAuth`] (with an empty key).
pub fn select_security_type(offered: &[u8], has_password: bool) -> Option<SecurityType> {
    let has_none = offered.contains(&SecurityType::None.wire_id());
    let has_vnc = offered.contains(&SecurityType::VncAuth.wire_id());
    if has_password {
        if has_vnc {
            Some(SecurityType::VncAuth)
        } else if has_none {
            Some(SecurityType::None)
        } else {
            None
        }
    } else if has_none {
        Some(SecurityType::None)
    } else if has_vnc {
        Some(SecurityType::VncAuth)
    } else {
        None
    }
}

/// Encrypt a 16-byte RFB VNC Authentication challenge with `password` (RFC 6143 §7.2.2).
///
/// The password is truncated to 8 bytes (or zero-padded to 8 bytes), each key byte has its bit
/// order reversed per the VNC specification, and the two 8-byte halves of `challenge` are
/// encrypted independently with FIPS 46-3 single-DES ECB.
pub fn vnc_des_encrypt_challenge(password: &[u8], challenge: &[u8; 16]) -> [u8; 16] {
    vnc_des_crypt_challenge(password, challenge, false)
}

/// Decrypt a 16-byte RFB VNC Authentication response with `password` (inverse of
/// [`vnc_des_encrypt_challenge`], useful for mock servers and self-tests).
pub fn vnc_des_decrypt_challenge(password: &[u8], response: &[u8; 16]) -> [u8; 16] {
    vnc_des_crypt_challenge(password, response, true)
}

fn vnc_des_crypt_challenge(password: &[u8], data: &[u8; 16], decrypt: bool) -> [u8; 16] {
    let mut key = build_vnc_des_key(password);
    let mut subkeys = des_key_schedule(key);
    let mut out = [0u8; 16];
    let (chunks, _) = data.as_chunks::<8>();
    out[0..8].copy_from_slice(&des_crypt_block(chunks[0], &subkeys, decrypt));
    out[8..16].copy_from_slice(&des_crypt_block(chunks[1], &subkeys, decrypt));
    clear_u8(&mut key);
    clear_u64(&mut subkeys);
    out
}

fn build_vnc_des_key(password: &[u8]) -> [u8; 8] {
    let mut key = [0u8; 8];
    for (slot, &b) in key.iter_mut().zip(password.iter().take(8)) {
        *slot = b.reverse_bits();
    }
    key
}

/// Best-effort safe-Rust scrubbing of key material (`#![forbid(unsafe_code)]`).
///
/// Passing the zeroed slice through [`std::hint::black_box`] creates an opaque optimization
/// barrier so LLVM dead-store elimination does not elide the zeroing stores before return.
fn clear_u8(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

/// Best-effort safe-Rust scrubbing of DES round subkeys (see [`clear_u8`]).
fn clear_u64(buf: &mut [u64]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

// ---- FIPS 46-3 single-DES implementation (pure safe Rust) ----

const IP: [u8; 64] = [
    58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6,
    64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61,
    53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
];

const FP: [u8; 64] = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30,
    37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
    34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
];

const E: [u8; 48] = [
    32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17, 18,
    19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
];

const P: [u8; 32] = [
    16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9, 19,
    13, 30, 6, 22, 11, 4, 25,
];

const PC1: [u8; 56] = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60,
    52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29,
    21, 13, 5, 28, 20, 12, 4,
];

const PC2: [u8; 48] = [
    14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41, 52,
    31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
];

const SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];

const SBOX: [[u8; 64]; 8] = [
    // S1
    [
        14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12,
        11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2, 4, 9,
        1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
    ],
    // S2
    [
        15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1,
        10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1, 3, 15,
        4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
    ],
    // S3
    [
        10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5,
        14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13, 0, 6,
        9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
    ],
    // S4
    [
        7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2,
        12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6, 10, 1,
        13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
    ],
    // S5
    [
        2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15,
        10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7, 1, 14,
        2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
    ],
    // S6
    [
        12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13,
        14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12, 9, 5,
        15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
    ],
    // S7
    [
        4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5,
        12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8, 1, 4,
        10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
    ],
    // S8
    [
        13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6,
        11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7, 4, 10,
        8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
    ],
];

fn permute(input: u64, in_bits: u32, table: &[u8]) -> u64 {
    let mut out = 0u64;
    for &pos in table {
        let shift = in_bits - u32::from(pos);
        out = (out << 1) | ((input >> shift) & 1);
    }
    out
}

fn rol28(val: u32, shift: u32) -> u32 {
    ((val << shift) | (val >> (28 - shift))) & 0x0fff_ffff
}

fn des_key_schedule(key: [u8; 8]) -> [u64; 16] {
    let key_bits = u64::from_be_bytes(key);
    let cd = permute(key_bits, 64, &PC1);
    let mut c = ((cd >> 28) & 0x0fff_ffff) as u32;
    let mut d = (cd & 0x0fff_ffff) as u32;

    let mut subkeys = [0u64; 16];
    for (slot, &shift) in subkeys.iter_mut().zip(SHIFTS.iter()) {
        c = rol28(c, shift);
        d = rol28(d, shift);
        let combined = (u64::from(c) << 28) | u64::from(d);
        *slot = permute(combined, 56, &PC2);
    }
    subkeys
}

fn feistel(r: u32, subkey: u64) -> u32 {
    let expanded = permute(u64::from(r), 32, &E) ^ subkey;
    let mut s_out = 0u32;
    for (box_idx, sbox) in SBOX.iter().enumerate() {
        let six = ((expanded >> (42 - box_idx * 6)) & 0x3f) as usize;
        let row = ((six & 0x20) >> 4) | (six & 0x01);
        let col = (six >> 1) & 0x0f;
        let nibble = u32::from(sbox[row * 16 + col]);
        s_out = (s_out << 4) | nibble;
    }
    permute(u64::from(s_out), 32, &P) as u32
}

fn des_crypt_block(block: [u8; 8], subkeys: &[u64; 16], decrypt: bool) -> [u8; 8] {
    let ip = permute(u64::from_be_bytes(block), 64, &IP);
    let mut l = (ip >> 32) as u32;
    let mut r = (ip & 0xffff_ffff) as u32;

    for round in 0..16 {
        let k = if decrypt {
            subkeys[15 - round]
        } else {
            subkeys[round]
        };
        let next_r = l ^ feistel(r, k);
        l = r;
        r = next_r;
    }

    let preoutput = (u64::from(r) << 32) | u64::from(l);
    permute(preoutput, 64, &FP).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fips_46_3_des_known_answer_vectors() {
        // Classic FIPS 46-3 / textbook DES vector:
        // Key = 0x133457799BBCDFF1, PT = 0x0123456789ABCDEF -> CT = 0x85E813540F0AB405.
        let key = 0x1334_5779_9BBC_DFF1u64.to_be_bytes();
        let pt = 0x0123_4567_89AB_CDEFu64.to_be_bytes();
        let subkeys = des_key_schedule(key);
        let ct = des_crypt_block(pt, &subkeys, false);
        assert_eq!(ct, 0x85E8_1354_0F0A_B405u64.to_be_bytes());
        assert_eq!(des_crypt_block(ct, &subkeys, true), pt);

        // NIST SP 800-17 variable plaintext KAT:
        // Key = 0x0101010101010101, PT = 0x95F8A5E5DD31D900 -> CT = 0x8000000000000000.
        let key2 = 0x0101_0101_0101_0101u64.to_be_bytes();
        let pt2 = 0x95F8_A5E5_DD31_D900u64.to_be_bytes();
        let subkeys2 = des_key_schedule(key2);
        let ct2 = des_crypt_block(pt2, &subkeys2, false);
        assert_eq!(ct2, 0x8000_0000_0000_0000u64.to_be_bytes());
        assert_eq!(des_crypt_block(ct2, &subkeys2, true), pt2);
    }

    #[test]
    fn vnc_des_reverses_key_bits_truncates_at_8_and_roundtrips() {
        let challenge: [u8; 16] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        // VNC truncates passwords at 8 bytes.
        let r1 = vnc_des_encrypt_challenge(b"secret12", &challenge);
        let r2 = vnc_des_encrypt_challenge(b"secret12-extra-ignored", &challenge);
        assert_eq!(r1, r2);
        assert_eq!(vnc_des_decrypt_challenge(b"secret12", &r1), challenge);

        // Verify bit-reversal matches direct FIPS DES with reversed key bytes.
        let reversed_key: [u8; 8] = [
            b'p'.reverse_bits(),
            b'a'.reverse_bits(),
            b's'.reverse_bits(),
            b's'.reverse_bits(),
            0,
            0,
            0,
            0,
        ];
        let subkeys = des_key_schedule(reversed_key);
        let expected_left = des_crypt_block(challenge[0..8].try_into().unwrap(), &subkeys, false);
        let expected_right = des_crypt_block(challenge[8..16].try_into().unwrap(), &subkeys, false);
        let got = vnc_des_encrypt_challenge(b"pass", &challenge);
        assert_eq!(&got[0..8], &expected_left);
        assert_eq!(&got[8..16], &expected_right);
    }

    #[test]
    fn selects_expected_security_type_for_password_presence() {
        assert_eq!(
            select_security_type(&[1, 2], true),
            Some(SecurityType::VncAuth)
        );
        assert_eq!(select_security_type(&[1], true), Some(SecurityType::None));
        assert_eq!(
            select_security_type(&[1, 2], false),
            Some(SecurityType::None)
        );
        assert_eq!(
            select_security_type(&[2], false),
            Some(SecurityType::VncAuth)
        );
        assert_eq!(select_security_type(&[30, 35], true), None);
    }
}
