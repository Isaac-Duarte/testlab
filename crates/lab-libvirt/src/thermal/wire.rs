//! QEMU `ipmi-bmc-extern` serial/socket framing codec.
//!
//! Matches QEMU's `hw/ipmi/ipmi_bmc_extern.c` wire protocol verbatim:
//! * `0xA0` (`VM_MSG_CHAR`) terminates an IPMI message frame: `[msg_id, netfn_lun, cmd, data..., csum]`.
//! * `0xA1` (`VM_CMD_CHAR`) terminates a hardware-control command frame: `[cmd, arg?]`.
//! * `0xAA` (`VM_ESCAPE_CHAR`) escapes `0xA0`, `0xA1`, and `0xAA` by setting bit 4 (`byte | 0x10`)
//!   on transmit and clearing bit 4 (`byte & !0x10`) on receive.
//! * Checksum is the standard IPMB 8-bit two's-complement sum (`sum(bytes) == 0 mod 256`).

/// End-of-IPMI-message delimiter (`VM_MSG_CHAR`).
pub(crate) const VM_MSG_CHAR: u8 = 0xA0;
/// End-of-control-command delimiter (`VM_CMD_CHAR`).
pub(crate) const VM_CMD_CHAR: u8 = 0xA1;
/// Byte-stuffing escape prefix (`VM_ESCAPE_CHAR`).
pub(crate) const VM_ESCAPE_CHAR: u8 = 0xAA;

/// Supported external BMC wire protocol version (`VM_PROTOCOL_VERSION`).
pub(crate) const VM_PROTOCOL_VERSION: u8 = 0x01;
/// Control command: protocol version announcement (`VM_CMD_VERSION`).
pub(crate) const VM_CMD_VERSION: u8 = 0xFF;

/// Maximum unescaped frame length accepted from QEMU (`MAX_IPMI_MSG_SIZE` + framing overhead).
const MAX_FRAME_LEN: usize = 300;

/// One decoded frame received from QEMU's `ipmi-bmc-extern` backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternFrame {
    /// Complete, checksum-verified IPMI request from the guest.
    Message {
        msg_id: u8,
        netfn_lun: u8,
        cmd: u8,
        data: Vec<u8>,
    },
    /// Out-of-band hardware control command (`VM_CMD_*`).
    Command(Vec<u8>),
}

/// Incremental byte-stream decoder for QEMU `ipmi-bmc-extern`.
#[derive(Debug, Default)]
pub(crate) struct ExternDecoder {
    buf: Vec<u8>,
    in_escape: bool,
    overflowed: bool,
}

impl ExternDecoder {
    /// Feed `bytes` from the socket and return any complete decoded frames.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<ExternFrame> {
        let mut out = Vec::new();
        for &raw in bytes {
            match raw {
                VM_MSG_CHAR => {
                    if !self.in_escape && !self.overflowed && self.buf.len() >= 4 {
                        let sum = self.buf.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
                        if sum == 0 {
                            let msg_id = self.buf[0];
                            let netfn_lun = self.buf[1];
                            let cmd = self.buf[2];
                            let data = self.buf[3..self.buf.len() - 1].to_vec();
                            out.push(ExternFrame::Message {
                                msg_id,
                                netfn_lun,
                                cmd,
                                data,
                            });
                        }
                    }
                    self.reset();
                }
                VM_CMD_CHAR => {
                    if !self.in_escape && !self.overflowed && !self.buf.is_empty() {
                        out.push(ExternFrame::Command(std::mem::take(&mut self.buf)));
                    }
                    self.reset();
                }
                VM_ESCAPE_CHAR => {
                    self.in_escape = true;
                }
                other => {
                    let b = if self.in_escape {
                        self.in_escape = false;
                        other & !0x10
                    } else {
                        other
                    };
                    if !self.overflowed {
                        if self.buf.len() < MAX_FRAME_LEN {
                            self.buf.push(b);
                        } else {
                            self.overflowed = true;
                        }
                    }
                }
            }
        }
        out
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.in_escape = false;
        self.overflowed = false;
    }
}

fn push_escaped(out: &mut Vec<u8>, byte: u8) {
    if matches!(byte, VM_MSG_CHAR | VM_CMD_CHAR | VM_ESCAPE_CHAR) {
        out.push(VM_ESCAPE_CHAR);
        out.push(byte | 0x10);
    } else {
        out.push(byte);
    }
}

/// Encode an out-of-band control command (e.g. `[VM_CMD_VERSION, VM_PROTOCOL_VERSION]`).
pub(crate) fn encode_command(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() * 2 + 1);
    for &b in payload {
        push_escaped(&mut out, b);
    }
    out.push(VM_CMD_CHAR);
    out
}

/// Encode an IPMI response frame for `ipmi-bmc-extern`.
pub(crate) fn encode_response(
    msg_id: u8,
    req_netfn_lun: u8,
    cmd: u8,
    completion_code: u8,
    data: &[u8],
) -> Vec<u8> {
    let rsp_netfn_lun = req_netfn_lun | 0x04;
    let mut sum = msg_id
        .wrapping_add(rsp_netfn_lun)
        .wrapping_add(cmd)
        .wrapping_add(completion_code);
    for &b in data {
        sum = sum.wrapping_add(b);
    }
    let checksum = 0u8.wrapping_sub(sum);

    let mut out = Vec::with_capacity((data.len() + 5) * 2 + 1);
    push_escaped(&mut out, msg_id);
    push_escaped(&mut out, rsp_netfn_lun);
    push_escaped(&mut out, cmd);
    push_escaped(&mut out, completion_code);
    for &b in data {
        push_escaped(&mut out, b);
    }
    push_escaped(&mut out, checksum);
    out.push(VM_MSG_CHAR);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_escaped_message_and_checksum() {
        // Craft a QEMU request containing special bytes 0xA0, 0xA1, 0xAA in payload.
        let msg_id: u8 = 0xAA;
        let netfn_lun: u8 = 0x18; // NetFn 0x06, LUN 0
        let cmd: u8 = 0xA0;
        let data = [0xA1, 0xAA, 0x42];
        let mut sum = msg_id.wrapping_add(netfn_lun).wrapping_add(cmd);
        for &b in &data {
            sum = sum.wrapping_add(b);
        }
        let csum = 0u8.wrapping_sub(sum);

        let mut wire = Vec::new();
        for &b in &[msg_id, netfn_lun, cmd, data[0], data[1], data[2], csum] {
            push_escaped(&mut wire, b);
        }
        wire.push(VM_MSG_CHAR);

        let mut dec = ExternDecoder::default();
        // Feed one byte at a time to exercise chunk boundary handling.
        let mut frames = Vec::new();
        for b in wire {
            frames.extend(dec.push(&[b]));
        }
        assert_eq!(
            frames,
            vec![ExternFrame::Message {
                msg_id,
                netfn_lun,
                cmd,
                data: data.to_vec(),
            }]
        );
    }

    #[test]
    fn rejects_bad_checksum_and_recovers_for_next_frame() {
        let bad = vec![0x01, 0x18, 0x01, 0x99, VM_MSG_CHAR];
        let cmd = encode_command(&[VM_CMD_VERSION, VM_PROTOCOL_VERSION]);
        let mut combined = bad;
        combined.extend(cmd);

        let mut dec = ExternDecoder::default();
        let frames = dec.push(&combined);
        assert_eq!(
            frames,
            vec![ExternFrame::Command(vec![
                VM_CMD_VERSION,
                VM_PROTOCOL_VERSION
            ])]
        );
    }

    #[test]
    fn encode_response_sets_response_netfn_bit_and_valid_checksum() {
        let encoded = encode_response(0x03, 0x10, 0x2D, 0x00, &[0x2A, 0x40, 0x00, 0x00]);
        let mut dec = ExternDecoder::default();
        let frames = dec.push(&encoded);
        assert_eq!(
            frames,
            vec![ExternFrame::Message {
                msg_id: 0x03,
                netfn_lun: 0x14, // 0x10 | 0x04
                cmd: 0x2D,
                data: vec![0x00, 0x2A, 0x40, 0x00, 0x00],
            }]
        );
    }
}
