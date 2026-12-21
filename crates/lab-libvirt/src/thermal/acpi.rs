//! Pure-Rust ACPI SSDT builder for virtual thermal zones (`\_TZ.TZ00` .. `\_TZ.TZ0F`).
//!
//! Emits a standards-compliant ACPI 2.0+ Secondary System Description Table (`SSDT`) loaded via
//! QEMU `-acpitable file=...` that exposes each configured thermal sensor as a native ACPI
//! `ThermalZone` (`_TMP`, `_CRT`, `_TZP`). Live temperature reads flow through a `SystemIO`
//! `OperationRegion` (`0x02E0`, backed by a QEMU `isa-serial` loopback TCP socket managed by
//! [`super::server::ThermalBmcManager`]):
//!
//! - **Windows** (`acpi.sys`): populates **both** Performance Counters
//!   (`\Thermal Zone Information(*)\Temperature`, read by PDH / `PerfMon` / endpoint monitoring
//!   agents) and WMI `MSAcpi_ThermalZoneTemperature` (`root\wmi`) with UEFI Secure Boot ON and
//!   zero custom guest drivers.
//! - **Linux** (`drivers/acpi/thermal.c`): populates `/sys/class/thermal/thermal_zone*/temp` and
//!   `hwmon` / `sensors` automatically at boot with zero `modprobe`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use lab_core::{LabError, LabResult, ThermalConfig};

/// Filename of the generated ACPI SSDT stored inside a domain's machine directory.
pub const THERMAL_SSDT_FILE: &str = "thermal-ssdt.aml";

/// Base ISA I/O port for the virtual ACPI thermal UART (`isa-serial,index=3,iobase=0x02e0,irq=0`).
///
/// Sits inside the 10-bit legacy ISA range (`<= 0x03FF`), avoids `COM1`..`COM3`, and avoids
/// `isa-ipmi-kcs` (`0x03E0`).
pub const THERMAL_ACPI_UART_IOBASE: u16 = 0x02E0;

/// Safe ACPI `_CRT` (critical emergency shutdown) trip point in tenths of Kelvin (`125.0 °C`).
///
/// Kept deliberately above the `overheat` preset (`105 °C`) so testing high-temperature alerts
/// inside Windows or Linux never triggers an involuntary OS emergency thermal power-off.
const SAFE_ACPI_CRT_DECIDK: u16 = 3982;

/// ACPI `_TZP` polling period in tenths of a second (`10` = 1.0 s) so Windows Performance Counters
/// and Linux thermal sysfs reflect live temperature changes promptly.
const THERMAL_ZONE_POLL_DECISEC: u8 = 10;

/// ACPI `SystemIO` `OperationRegion` address-space ID (`0x01`).
const ACPI_SPACE_SYSTEM_IO: u8 = 0x01;

/// Request byte prefix sent over the thermal UART (`0x80 | sensor_idx`).
pub(crate) const UART_REQ_TEMP_PREFIX: u8 = 0x80;

/// Return the canonical `thermal-ssdt.aml` path inside `machine_dir`.
#[must_use]
pub fn ssdt_path(machine_dir: &Path) -> PathBuf {
    machine_dir.join(THERMAL_SSDT_FILE)
}

/// Convert Celsius to ACPI tenths of Kelvin (`2732 + round(c * 10)`), clamped to `[1452, 4002]`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to [1452, 4002] which fits cleanly in u16"
)]
pub fn celsius_to_decikelvin(c: f32) -> u16 {
    let dk = (f64::from(c) * 10.0).round() as i32 + 2732;
    dk.clamp(1452, 4002) as u16
}

struct UnlinkOnDrop(Option<PathBuf>);

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Atomically write `<machine_dir>/thermal-ssdt.aml` (`0644` so QEMU under libvirt can read it).
pub fn write_ssdt_file(machine_dir: &Path, config: &ThermalConfig) -> LabResult<PathBuf> {
    let dest = ssdt_path(machine_dir);
    let bytes = build_thermal_ssdt(config);
    let tmp = machine_dir.join(format!(".{THERMAL_SSDT_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = UnlinkOnDrop(Some(tmp.clone()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| {
            LabError::backend(
                format!("failed to stage ACPI thermal table {}: {e}", tmp.display()),
                None,
            )
        })?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            LabError::backend(
                format!("failed to write ACPI thermal table {}: {e}", tmp.display()),
                None,
            )
        })?;
    // Libvirt does not auto-relabel `<qemu:arg value='file=...'/>` paths, so the read-only ACPI
    // table must be world-readable (`0644`) for the unprivileged `qemu` process.
    file.set_permissions(fs::Permissions::from_mode(0o644))
        .map_err(|e| {
            LabError::backend(
                format!("failed to chmod ACPI thermal table {}: {e}", tmp.display()),
                None,
            )
        })?;
    drop(file);

    fs::rename(&tmp, &dest).map_err(|e| {
        LabError::backend(
            format!(
                "failed to install ACPI thermal table {}: {e}",
                dest.display()
            ),
            None,
        )
    })?;
    guard.0 = None;
    Ok(dest)
}

/// Remove `<machine_dir>/thermal-ssdt.aml` if present.
pub fn remove_ssdt_file(machine_dir: &Path) {
    let _ = fs::remove_file(ssdt_path(machine_dir));
}

/// Build an ACPI 2.0+ `SSDT` binary exposing thermal zones `\_TZ.TZ00` .. `\_TZ.TZ0N`.
///
/// The table defines inside `Scope (\_TZ)`:
/// - `OperationRegion (THIO, SystemIO, 0x02E0, 0x08)` with `DATA` (offset 0) and `LSR_` (offset 5).
/// - `Method (RBYT, 0, NotSerialized)` polling `LSR_ & 1` (up to 50 × 100 µs = 5 ms) for one byte.
/// - `Method (RTMP, 2, Serialized)` draining stale bytes, writing `0x80 | sensor_idx`, reading a
///   big-endian `u16` tenths-of-Kelvin reply (falling back to `Arg1` if the host socket is not yet
///   connected; returning `0` when the host explicitly reports a faulted sensor).
/// - One `ThermalZone (TZxx)` per configured sensor (1–16) with `_TMP`, `_CRT` (`125 °C`), and
///   `_TZP` (`1.0 s`).
#[must_use]
pub fn build_thermal_ssdt(config: &ThermalConfig) -> Vec<u8> {
    let sensors = if config.sensors.is_empty() {
        ThermalConfig::default_enabled().sensors
    } else {
        config.sensors.clone()
    };

    let mut tz = Vec::with_capacity(sensors.len() * 64 + 192);
    push_abs_path(&mut tz, &["_TZ_"]);

    // OperationRegion (THIO, SystemIO, 0x02E0, 0x08)
    tz.extend_from_slice(&[0x5B, 0x80]); // OpRegionOp
    push_seg(&mut tz, "THIO");
    tz.push(ACPI_SPACE_SYSTEM_IO);
    push_int(&mut tz, u32::from(THERMAL_ACPI_UART_IOBASE));
    push_int(&mut tz, 0x08);

    // Field (THIO, ByteAcc, NoLock, Preserve) { DATA, 8, Offset (5), LSR_, 8 }
    let mut field_body = Vec::new();
    push_seg(&mut field_body, "THIO");
    field_body.push(0x01); // ByteAcc (1) | NoLock (0) | Preserve (0)
    push_seg(&mut field_body, "DATA");
    push_bit_count(&mut field_body, 8);
    field_body.push(0x00); // ReservedField: skip bytes 1..=4 (32 bits)
    push_bit_count(&mut field_body, 32);
    push_seg(&mut field_body, "LSR_");
    push_bit_count(&mut field_body, 8);
    push_op_pkg(&mut tz, &[0x5B, 0x81], &field_body); // FieldOp

    push_method(&mut tz, "RBYT", 0, false, &build_rbyt_body());
    push_method(&mut tz, "RTMP", 2, true, &build_rtmp_body());

    for (idx, sensor) in sensors.iter().take(16).enumerate() {
        let sensor_idx = u32::try_from(idx).unwrap_or(0);
        let fallback_dk = if sensor.fault {
            0
        } else {
            u32::from(celsius_to_decikelvin(sensor.temperature_c))
        };
        let tz_name = format!("TZ{idx:02X}");

        let mut tz_body = Vec::with_capacity(64);
        push_seg(&mut tz_body, &tz_name);

        // Method (_TMP, 0, Serialized) { Return (\_TZ.RTMP (sensor_idx, fallback_dk)) }
        let mut tmp_body = Vec::new();
        tmp_body.push(0xA4); // ReturnOp
        push_abs_path(&mut tmp_body, &["_TZ_", "RTMP"]);
        push_int(&mut tmp_body, sensor_idx);
        push_int(&mut tmp_body, fallback_dk);
        push_method(&mut tz_body, "_TMP", 0, true, &tmp_body);

        // Method (_CRT, 0, NotSerialized) { Return (3982) }
        let mut crt_body = Vec::new();
        crt_body.push(0xA4); // ReturnOp
        push_int(&mut crt_body, u32::from(SAFE_ACPI_CRT_DECIDK));
        push_method(&mut tz_body, "_CRT", 0, false, &crt_body);

        // Name (_TZP, 10)  (1.0 second poll interval)
        tz_body.push(0x08); // NameOp
        push_seg(&mut tz_body, "_TZP");
        push_int(&mut tz_body, u32::from(THERMAL_ZONE_POLL_DECISEC));

        push_op_pkg(&mut tz, &[0x5B, 0x85], &tz_body); // ThermalZoneOp
    }

    let mut aml = Vec::with_capacity(tz.len() + 8);
    push_op_pkg(&mut aml, &[0x10], &tz); // ScopeOp

    wrap_sdt_header("SSDT", &aml)
}

/// Emit AML body for `Method (RBYT, 0, NotSerialized)` -> byte `0..=255` or `0xFFFF` on timeout.
fn build_rbyt_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(48);
    // Store (Zero, Local0)
    b.extend_from_slice(&[0x70, 0x00, 0x60]);

    // While (LLess (Local0, 50)) {
    //   If (And (LSR_, One, Zero)) { Return (DATA) }
    //   Stall (100)
    //   Increment (Local0)
    // }
    let mut w = Vec::with_capacity(32);
    w.extend_from_slice(&[0x95, 0x60]); // LLess (Local0, 50)
    push_int(&mut w, 50);

    let mut if_ready = Vec::new();
    if_ready.push(0x7B); // AndOp
    push_seg(&mut if_ready, "LSR_");
    if_ready.extend_from_slice(&[0x01, 0x00]); // One, NullName
    if_ready.push(0xA4); // ReturnOp
    push_seg(&mut if_ready, "DATA");
    push_op_pkg(&mut w, &[0xA0], &if_ready);

    w.extend_from_slice(&[0x5B, 0x21]); // StallOp
    push_int(&mut w, 100);
    w.extend_from_slice(&[0x75, 0x60]); // Increment(Local0)
    push_op_pkg(&mut b, &[0xA2], &w); // WhileOp

    // Return (0xFFFF)
    b.push(0xA4);
    push_int(&mut b, 0xFFFF);
    b
}

/// Emit AML body for `Method (RTMP, 2, Serialized)` taking `(sensor_idx, fallback_decik)`.
fn build_rtmp_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(128);

    // Drain up to 16 stale bytes:
    // Local0 = 0
    // While (LAnd (LLess (Local0, 16), And (LSR_, One, Zero))) {
    //   Store (DATA, Local1)
    //   Increment (Local0)
    // }
    b.extend_from_slice(&[0x70, 0x00, 0x60]);
    let mut drain = Vec::new();
    drain.extend_from_slice(&[0x90, 0x95, 0x60]); // LAnd(LLess(Local0, 16), ...)
    push_int(&mut drain, 16);
    drain.push(0x7B); // And(LSR_, 1, NullName)
    push_seg(&mut drain, "LSR_");
    drain.extend_from_slice(&[0x01, 0x00]);
    drain.push(0x70); // Store(DATA, Local1)
    push_seg(&mut drain, "DATA");
    drain.push(0x61);
    drain.extend_from_slice(&[0x75, 0x60]); // Increment(Local0)
    push_op_pkg(&mut b, &[0xA2], &drain);

    // Send 1-byte request: Store (Or (0x80, Arg0, Zero), DATA)
    b.extend_from_slice(&[0x70, 0x7D]); // Store(Or(...), DATA)
    push_int(&mut b, u32::from(UART_REQ_TEMP_PREFIX));
    b.extend_from_slice(&[0x68, 0x00]); // Arg0, NullName
    push_seg(&mut b, "DATA");

    // Local2 = RBYT ()  (high byte)
    b.push(0x70);
    push_seg(&mut b, "RBYT");
    b.push(0x62);
    // If (LEqual (Local2, 0xFFFF)) { Return (Arg1) }
    let mut t1 = vec![0x93, 0x62];
    push_int(&mut t1, 0xFFFF);
    t1.extend_from_slice(&[0xA4, 0x69]);
    push_op_pkg(&mut b, &[0xA0], &t1);

    // Local3 = RBYT ()  (low byte)
    b.push(0x70);
    push_seg(&mut b, "RBYT");
    b.push(0x63);
    // If (LEqual (Local3, 0xFFFF)) { Return (Arg1) }
    let mut t2 = vec![0x93, 0x63];
    push_int(&mut t2, 0xFFFF);
    t2.extend_from_slice(&[0xA4, 0x69]);
    push_op_pkg(&mut b, &[0xA0], &t2);

    // Local4 = Or (ShiftLeft (Local2, 8, Zero), Local3, Zero)
    b.extend_from_slice(&[0x70, 0x7D, 0x79, 0x62]);
    push_int(&mut b, 8);
    b.extend_from_slice(&[0x00, 0x63, 0x00, 0x64]);

    // Return (Local4)  (host explicitly sends 0x0000 for faulted sensors, or 1452..=4002 decikelvin)
    b.extend_from_slice(&[0xA4, 0x64]);
    b
}

fn push_method(out: &mut Vec<u8>, name: &str, args: u8, serialized: bool, body: &[u8]) {
    let mut inner = Vec::with_capacity(body.len() + 6);
    push_seg(&mut inner, name);
    let flags = (args & 0x07) | if serialized { 0x08 } else { 0x00 };
    inner.push(flags);
    inner.extend_from_slice(body);
    push_op_pkg(out, &[0x14], &inner); // MethodOp
}

fn push_seg(out: &mut Vec<u8>, seg: &str) {
    let bytes = seg.as_bytes();
    for i in 0..4 {
        out.push(bytes.get(i).copied().unwrap_or(b'_'));
    }
}

fn push_abs_path(out: &mut Vec<u8>, segs: &[&str]) {
    out.push(0x5C); // RootChar '\'
    match segs.len() {
        0 => {}
        1 => push_seg(out, segs[0]),
        2 => {
            out.push(0x2E); // DualNamePrefix
            push_seg(out, segs[0]);
            push_seg(out, segs[1]);
        }
        n => {
            out.push(0x2F); // MultiNamePrefix
            out.push(u8::try_from(n).unwrap_or(u8::MAX));
            for seg in segs {
                push_seg(out, seg);
            }
        }
    }
}

fn push_int(out: &mut Vec<u8>, val: u32) {
    match val {
        0 => out.push(0x00),
        1 => out.push(0x01),
        2..=0xFF => {
            out.push(0x0A); // BytePrefix
            out.push(val as u8);
        }
        0x100..=0xFFFF => {
            out.push(0x0B); // WordPrefix
            out.extend_from_slice(&(val as u16).to_le_bytes());
        }
        _ => {
            out.push(0x0C); // DWordPrefix
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
}

/// Push an opcode followed by a `PkgLength`-prefixed body (ACPI 6.5 §20.2.4).
#[expect(
    clippy::cast_possible_truncation,
    reason = "AML PkgLength slices low/mid/high byte ranges explicitly"
)]
fn push_op_pkg(out: &mut Vec<u8>, op: &[u8], body: &[u8]) {
    out.extend_from_slice(op);
    let body_len = body.len();
    if body_len + 1 < 64 {
        out.push((body_len + 1) as u8);
    } else if body_len + 2 < 4096 {
        let total = body_len + 2;
        out.push(0x40 | ((total & 0x0F) as u8));
        out.push(((total >> 4) & 0xFF) as u8);
    } else {
        let total = body_len + 3;
        out.push(0x80 | ((total & 0x0F) as u8));
        out.push(((total >> 4) & 0xFF) as u8);
        out.push(((total >> 12) & 0xFF) as u8);
    }
    out.extend_from_slice(body);
}

/// Push a `FieldElement` bit count encoded as an AML `PkgLength` integer (value = `bits` directly).
#[expect(
    clippy::cast_possible_truncation,
    reason = "AML bit-count PkgLength slices byte ranges explicitly"
)]
fn push_bit_count(out: &mut Vec<u8>, bits: u32) {
    if bits < 64 {
        out.push(bits as u8);
    } else if bits < 4096 {
        out.push(0x40 | ((bits & 0x0F) as u8));
        out.push(((bits >> 4) & 0xFF) as u8);
    } else {
        out.push(0x80 | ((bits & 0x0F) as u8));
        out.push(((bits >> 4) & 0xFF) as u8);
        out.push(((bits >> 12) & 0xFF) as u8);
    }
}

fn wrap_sdt_header(sig: &str, aml: &[u8]) -> Vec<u8> {
    let total_len = 36 + aml.len();
    let mut table = Vec::with_capacity(total_len);
    table.extend_from_slice(&sig.as_bytes()[..4]); // Signature (0..4)
    table.extend_from_slice(&(u32::try_from(total_len).unwrap_or(u32::MAX)).to_le_bytes()); // Length (4..8)
    table.push(2); // Revision 2 (ACPI 2.0+)
    table.push(0); // Checksum placeholder (byte 9)
    table.extend_from_slice(b"TESTLB"); // OEM ID (10..16)
    table.extend_from_slice(b"THERMAL "); // OEM Table ID (16..24)
    table.extend_from_slice(&1_u32.to_le_bytes()); // OEM Revision (24..28)
    table.extend_from_slice(b"TLAB"); // Creator ID (28..32)
    table.extend_from_slice(&1_u32.to_le_bytes()); // Creator Revision (32..36)
    table.extend_from_slice(aml);

    let sum: u8 = table.iter().fold(0_u8, |acc, &b| acc.wrapping_add(b));
    table[9] = 0_u8.wrapping_sub(sum);
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssdt_has_valid_header_checksum_and_thermal_zones() {
        let cfg = ThermalConfig::default_enabled();
        let ssdt = build_thermal_ssdt(&cfg);

        assert_eq!(&ssdt[0..4], b"SSDT");
        let declared_len = u32::from_le_bytes(ssdt[4..8].try_into().unwrap()) as usize;
        assert_eq!(declared_len, ssdt.len());
        let checksum: u8 = ssdt.iter().fold(0_u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(checksum, 0, "ACPI SDT byte sum must be 0");

        // Contains SystemIO UART OperationRegion and all three default thermal zones.
        assert!(ssdt.windows(4).any(|w| w == b"THIO"));
        assert!(ssdt.windows(4).any(|w| w == b"RBYT"));
        assert!(ssdt.windows(4).any(|w| w == b"RTMP"));
        assert!(ssdt.windows(4).any(|w| w == b"TZ00"));
        assert!(ssdt.windows(4).any(|w| w == b"TZ01"));
        assert!(ssdt.windows(4).any(|w| w == b"TZ02"));
        assert!(!ssdt.windows(4).any(|w| w == b"TZ03"));
        // Must not emit ACPI 6.0 ExternalOp (0x15), which Windows acpi.sys rejects.
        assert!(!ssdt.windows(5).any(|w| w == b"\x15\x5C\x2F\x04_"));
    }

    #[test]
    fn celsius_to_decikelvin_handles_positive_zero_and_negative() {
        assert_eq!(celsius_to_decikelvin(0.0), 2732);
        assert_eq!(celsius_to_decikelvin(42.0), 3152);
        assert_eq!(celsius_to_decikelvin(96.0), 3692);
        assert_eq!(celsius_to_decikelvin(-10.0), 2632);
    }

    #[test]
    fn write_and_remove_ssdt_file_sets_0644_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_ssdt_file(dir.path(), &ThermalConfig::default_enabled()).unwrap();
        assert!(path.is_file());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        remove_ssdt_file(dir.path());
        assert!(!path.exists());
    }
}
