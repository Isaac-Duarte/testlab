//! Pure-Rust ACPI 2.0+ `SSDT` builder for virtual AC adapter (`\_SB.AC0`), Control Method Battery
//! (`\_SB.BAT0`), and live-update notification poller (`\_TZ.BTZN`).
//!
//! Emits a standards-compliant ACPI 2.0+ Secondary System Description Table (`SSDT`, OEM Table ID
//! `"BATTERY "`, revision 2, zero `ExternalOp` `0x15`) loaded via QEMU `-acpitable file=...`:
//!
//! - **`Scope (\_SB)`** (defined before `Scope (\_TZ)`):
//!   - `OperationRegion (BTIO, SystemIO, 0x02D0, 0x08)` + `Field (BTIO, ByteAcc, NoLock, Preserve)`
//!     with `DATA` (offset 0) and `LSR_` (offset 5) backed by QEMU `isa-serial`
//!     (`index=2,iobase=0x02d0,irq=0,chardev=tlbat0`).
//!   - `Mutex (BTLK, 0)` serializing all UART transactions across `AC0`, `BAT0`, and `BPOL`.
//!   - UART helpers (`BDRN`, `BRBY`, `BR32`, `BRST`) with 50 × 100 µs polling and an explicit
//!     success flag (`BSOK`) so legitimate `0x00000000` and `0xFFFFFFFF` values never collide with
//!     timeout sentinels.
//!   - `Device (AC0)`: `_HID = "ACPI0003"` (AML string `0x0D`), `_PCL = Package (1) { \_SB }`,
//!     `_STA -> 0x0F`, `_PSR -> 0 | 1` live over UART with baked fallback.
//!   - `Device (BAT0)`: `_HID = 0x0A0CD041` (`EisaId("PNP0C0A")`), `_UID = 0`, no-op `_BTP`,
//!     `_STA -> 0x1F` (present) or `0x0F` (removed), mutable 4-element `_BST`, **Revision 0**
//!     20-element `_BIX` (required by Windows `CmBatt.sys` for health and cycle count), and
//!     13-element `_BIF` legacy fallback, with all numeric and ASCII string fields live-updatable.
//!   - `Method (BPOL, 0, Serialized)`: acquires `BTLK`, reads `[ac_epoch, info_epoch, status_epoch]`
//!     and pack temperature in tenths of Kelvin, **releases `BTLK` before firing any `Notify`**,
//!     latches initial epochs via `BINI` to prevent a boot storm, and fires
//!     `Notify (\_SB.AC0, 0x80)`, `Notify (\_SB.BAT0, 0x81)`, and `Notify (\_SB.BAT0, 0x80)` on
//!     subsequent epoch changes.
//! - **`Scope (\_TZ)`**:
//!   - `ThermalZone (BTZN)` with `_TZP = 10` (1.0 s OS-driven poll), `_CRT = 3982` (125.0 °C), and
//!     `_TMP` calling `\_SB.BPOL ()`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use lab_core::battery::MAX_META_STR_LEN;
use lab_core::{BatteryConfig, BatteryState, LabError, LabResult};

/// Filename of the generated ACPI battery `SSDT` inside a domain's machine directory.
pub const BATTERY_SSDT_FILE: &str = "battery-ssdt.aml";

/// Base ISA I/O port for the virtual ACPI battery UART (`isa-serial,index=2,iobase=0x02d0,irq=0`).
///
/// Sits inside the 10-bit legacy ISA decode range (`<= 0x03FF`, avoiding Windows Q35 Code 12),
/// avoids `COM1`..`COM3`, avoids the thermal UART (`0x02E0`), and avoids `isa-ipmi-kcs` (`0x03E0`).
pub const BATTERY_ACPI_UART_IOBASE: u16 = 0x02D0;

/// Safe ACPI `_CRT` (critical emergency shutdown) trip point in tenths of Kelvin (`125.0 °C`).
pub(crate) const SAFE_BATTERY_CRT_DECIK: u16 = 3982;

/// Default benign battery pack temperature reported by `BTZN._TMP` (`30.0 °C` = `3032` dK).
pub(crate) const DEFAULT_PACK_TEMP_DECIK: u16 = 3032;

/// ACPI `_TZP` polling period in tenths of a second (`10` = 1.0 s).
const BATTERY_POLL_DECISEC: u8 = 10;

/// ACPI `SystemIO` `OperationRegion` address-space ID (`0x01`).
const ACPI_SPACE_SYSTEM_IO: u8 = 0x01;

/// `EisaId("PNP0C0A")` encoded as an ACPI `DWordConst` (`0x0A0CD041`).
const EISA_PNP0C0A: u32 = 0x0A0C_D041;

/// Mutex acquire timeout in milliseconds (`5000` ms) so AML methods can never deadlock the OS.
const MUTEX_TIMEOUT_MS: u16 = 5000;

/// UART request: poll `[ac_epoch, info_epoch, status_epoch, temp_hi, temp_lo]` (5-byte reply).
pub(crate) const UART_CMD_POLL: u8 = 0x01;
/// UART request: read AC adapter online status `0 | 1` (1-byte reply).
pub(crate) const UART_CMD_AC_PSR: u8 = 0x02;
/// UART request: read battery `_STA` `0x1F` (present) or `0x0F` (absent) (1-byte reply).
pub(crate) const UART_CMD_BAT_STA: u8 = 0x03;
/// UART request: read 4 × big-endian `u32` `_BST` values (16-byte reply).
pub(crate) const UART_CMD_BAT_BST: u8 = 0x04;
/// UART request: read 6 × big-endian `u32` live `_BIX` numeric values (24-byte reply).
pub(crate) const UART_CMD_BAT_BIX_NUMS: u8 = 0x05;
/// UART request prefix for live `_BIX` ASCII strings (`0x10 | idx`, `idx` in `0..=3`).
/// Reply is `1`-byte length `L` (`0..=32`) followed by `L` ASCII bytes.
pub(crate) const UART_CMD_BAT_STR_PREFIX: u8 = 0x10;

/// Return the canonical `battery-ssdt.aml` path inside `machine_dir`.
#[must_use]
pub fn ssdt_path(machine_dir: &Path) -> PathBuf {
    machine_dir.join(BATTERY_SSDT_FILE)
}

/// Compute the 4 ACPI `_BST` integer fields `[state, rate_mw, remaining_mwh, voltage_mv]`.
#[must_use]
pub fn bst_values(config: &BatteryConfig) -> [u32; 4] {
    if !config.present {
        return [0, u32::MAX, u32::MAX, u32::MAX];
    }
    let state = config.state.acpi_bst_state(config.ac_online);
    let rate_mw = match config.state {
        BatteryState::Full | BatteryState::NotCharging => 0,
        BatteryState::Charging | BatteryState::Discharging | BatteryState::Critical => {
            config.rate_mw
        }
    };
    [
        state,
        rate_mw,
        config.remaining_capacity_mwh(),
        config.voltage_mv,
    ]
}

/// Compute the 6 live numeric ACPI `_BIX` fields:
/// `[design_capacity_mwh, full_charge_capacity_mwh, design_voltage_mv, warning_capacity_mwh,
///   low_capacity_mwh, cycle_count]`.
#[must_use]
pub fn bix_numeric_values(config: &BatteryConfig) -> [u32; 6] {
    [
        config.design_capacity_mwh,
        config.full_charge_capacity_mwh,
        config.design_voltage_mv,
        config.warning_capacity_mwh(),
        config.low_capacity_mwh(),
        config.cycle_count,
    ]
}

/// Sanitize a `_BIX` ASCII metadata string to printable ASCII (`0x20..=0x7E`), capped at 32 bytes.
#[must_use]
pub(crate) fn sanitize_ascii(s: &str) -> Vec<u8> {
    s.bytes()
        .filter(|b| (0x20..=0x7E).contains(b))
        .take(MAX_META_STR_LEN)
        .collect()
}

struct UnlinkOnDrop(Option<PathBuf>);

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Atomically write `<machine_dir>/battery-ssdt.aml` (`0644` so QEMU under libvirt can read it).
pub fn write_ssdt_file(machine_dir: &Path, config: &BatteryConfig) -> LabResult<PathBuf> {
    let dest = ssdt_path(machine_dir);
    let bytes = build_battery_ssdt(config);
    let tmp = machine_dir.join(format!(".{BATTERY_SSDT_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = UnlinkOnDrop(Some(tmp.clone()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| {
            LabError::backend(
                format!("failed to stage ACPI battery table {}: {e}", tmp.display()),
                None,
            )
        })?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            LabError::backend(
                format!("failed to write ACPI battery table {}: {e}", tmp.display()),
                None,
            )
        })?;
    // Libvirt does not auto-relabel `<qemu:arg value='file=...'/>` paths, so the read-only ACPI
    // table must be world-readable (`0644`) for the unprivileged `qemu` process.
    file.set_permissions(fs::Permissions::from_mode(0o644))
        .map_err(|e| {
            LabError::backend(
                format!("failed to chmod ACPI battery table {}: {e}", tmp.display()),
                None,
            )
        })?;
    drop(file);

    fs::rename(&tmp, &dest).map_err(|e| {
        LabError::backend(
            format!(
                "failed to install ACPI battery table {}: {e}",
                dest.display()
            ),
            None,
        )
    })?;
    guard.0 = None;
    Ok(dest)
}

/// Remove `<machine_dir>/battery-ssdt.aml` if present.
pub fn remove_ssdt_file(machine_dir: &Path) {
    let _ = fs::remove_file(ssdt_path(machine_dir));
}

/// Build an ACPI 2.0+ `SSDT` binary exposing `\_SB.AC0`, `\_SB.BAT0`, and `\_TZ.BTZN`.
///
/// Emits zero `ExternalOp` (`0x15`) opcodes, defines `Scope (\_SB)` before `Scope (\_TZ)`, seeds
/// fallback/initial values from `config`, and wires live UART polling with `BTLK` released before
/// every `Notify`.
#[must_use]
pub fn build_battery_ssdt(config: &BatteryConfig) -> Vec<u8> {
    let mut aml = Vec::with_capacity(2048);

    // 1. Scope (\_SB) MUST precede Scope (\_TZ).
    let sb_body = build_sb_scope_body(config);
    push_op_pkg(&mut aml, &[0x10], &sb_body);

    // 2. Scope (\_TZ) { ThermalZone (BTZN) } driving 1.0 s poll of \_SB.BPOL().
    let tz_body = build_tz_scope_body();
    push_op_pkg(&mut aml, &[0x10], &tz_body);

    wrap_sdt_header("SSDT", &aml)
}

fn build_sb_scope_body(config: &BatteryConfig) -> Vec<u8> {
    let mut sb = Vec::with_capacity(1536);
    push_abs_path(&mut sb, &["_SB_"]);

    // OperationRegion (BTIO, SystemIO, 0x02D0, 0x08)
    sb.extend_from_slice(&[0x5B, 0x80]); // OpRegionOp
    push_seg(&mut sb, "BTIO");
    sb.push(ACPI_SPACE_SYSTEM_IO);
    push_int(&mut sb, u32::from(BATTERY_ACPI_UART_IOBASE));
    push_int(&mut sb, 0x08);

    // Field (BTIO, ByteAcc, NoLock, Preserve) { DATA, 8, Offset (5), LSR_, 8 }
    let mut field_body = Vec::new();
    push_seg(&mut field_body, "BTIO");
    field_body.push(0x01); // ByteAcc (1) | NoLock (0) | Preserve (0)
    push_seg(&mut field_body, "DATA");
    push_bit_count(&mut field_body, 8);
    field_body.push(0x00); // ReservedField: skip bytes 1..=4 (32 bits)
    push_bit_count(&mut field_body, 32);
    push_seg(&mut field_body, "LSR_");
    push_bit_count(&mut field_body, 8);
    push_op_pkg(&mut sb, &[0x5B, 0x81], &field_body); // FieldOp

    // Mutex (BTLK, 0)
    sb.extend_from_slice(&[0x5B, 0x01]); // MutexOp
    push_seg(&mut sb, "BTLK");
    sb.push(0x00); // SyncLevel 0

    // Persistent poll/state names inside \_SB.
    for name in ["BINI", "BACE", "BINE", "BSTE", "BSOK"] {
        push_name_int(&mut sb, name, 0);
    }

    // Shared UART helpers inside \_SB (no forward refs).
    push_method(&mut sb, "BDRN", 0, false, &build_bdrn_body());
    push_method(&mut sb, "BRBY", 0, false, &build_brby_body());
    push_method(&mut sb, "BR32", 0, false, &build_br32_body());
    push_method(&mut sb, "BRST", 1, false, &build_brst_body());

    // Devices AC0 and BAT0 defined before BPOL so Notify targets already exist in namespace.
    let ac0_body = build_ac0_device_body(config);
    push_op_pkg(&mut sb, &[0x5B, 0x82], &ac0_body); // DeviceOp

    let bat0_body = build_bat0_device_body(config);
    push_op_pkg(&mut sb, &[0x5B, 0x82], &bat0_body); // DeviceOp

    // Poll & Notify dispatcher called by \_TZ.BTZN._TMP.
    push_method(&mut sb, "BPOL", 0, true, &build_bpol_body());

    sb
}

fn build_tz_scope_body() -> Vec<u8> {
    let mut tz = Vec::with_capacity(96);
    push_abs_path(&mut tz, &["_TZ_"]);

    let mut btzn = Vec::with_capacity(64);
    push_seg(&mut btzn, "BTZN");

    // Method (_TMP, 0, Serialized) { Return (\_SB.BPOL ()) }
    let mut tmp_body = Vec::new();
    tmp_body.push(0xA4); // ReturnOp
    push_abs_path(&mut tmp_body, &["_SB_", "BPOL"]);
    push_method(&mut btzn, "_TMP", 0, true, &tmp_body);

    // Method (_CRT, 0, NotSerialized) { Return (3982) }
    let mut crt_body = Vec::new();
    crt_body.push(0xA4); // ReturnOp
    push_int(&mut crt_body, u32::from(SAFE_BATTERY_CRT_DECIK));
    push_method(&mut btzn, "_CRT", 0, false, &crt_body);

    // Name (_TZP, 10)  (1.0 s OS-driven poll)
    push_name_int(&mut btzn, "_TZP", u32::from(BATTERY_POLL_DECISEC));

    push_op_pkg(&mut tz, &[0x5B, 0x85], &btzn); // ThermalZoneOp
    tz
}

/// `Method (BDRN, 0, NotSerialized)` — drain up to 16 stale bytes from the UART.
fn build_bdrn_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(48);
    // Store (Zero, Local0)
    b.extend_from_slice(&[0x70, 0x00, 0x60]);

    // While (LAnd (LLess (Local0, 16), And (LSR_, One, Zero))) {
    //   Store (DATA, Local1)
    //   Increment (Local0)
    // }
    let mut w = Vec::with_capacity(32);
    w.extend_from_slice(&[0x90, 0x95, 0x60]); // LAnd(LLess(Local0, 16), ...)
    push_int(&mut w, 16);
    w.push(0x7B); // And(LSR_, One, NullName)
    push_seg(&mut w, "LSR_");
    w.extend_from_slice(&[0x01, 0x00]);
    w.push(0x70); // Store(DATA, Local1)
    push_seg(&mut w, "DATA");
    w.push(0x61);
    w.extend_from_slice(&[0x75, 0x60]); // Increment(Local0)
    push_op_pkg(&mut b, &[0xA2], &w); // WhileOp
    b
}

/// `Method (BRBY, 0, NotSerialized)` — poll `LSR_ & 1` up to 50 × 100 µs (5 ms); returns `0..=255`
/// or `0xFFFF` on timeout.
fn build_brby_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(48);
    b.extend_from_slice(&[0x70, 0x00, 0x60]); // Store (Zero, Local0)

    let mut w = Vec::with_capacity(32);
    w.extend_from_slice(&[0x95, 0x60]); // LLess (Local0, 50)
    push_int(&mut w, 50);

    let mut if_ready = Vec::new();
    if_ready.push(0x7B); // And(LSR_, One, NullName)
    push_seg(&mut if_ready, "LSR_");
    if_ready.extend_from_slice(&[0x01, 0x00]);
    if_ready.push(0xA4); // Return(DATA)
    push_seg(&mut if_ready, "DATA");
    push_op_pkg(&mut w, &[0xA0], &if_ready);

    w.extend_from_slice(&[0x5B, 0x21]); // Stall(100)
    push_int(&mut w, 100);
    w.extend_from_slice(&[0x75, 0x60]); // Increment(Local0)
    push_op_pkg(&mut b, &[0xA2], &w); // WhileOp

    b.push(0xA4); // Return(0xFFFF)
    push_int(&mut b, 0xFFFF);
    b
}

/// `Method (BR32, 0, NotSerialized)` — read a big-endian `u32` (sets `BSOK = 1` on success, `0`
/// on timeout). Caller must hold `BTLK`.
fn build_br32_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(144);

    // Store (Zero, BSOK)
    b.extend_from_slice(&[0x70, 0x00]);
    push_seg(&mut b, "BSOK");

    for local in 0x60u8..=0x63u8 {
        // Store (BRBY (), Local_i)
        b.push(0x70);
        push_seg(&mut b, "BRBY");
        b.push(local);
        // If (LEqual (Local_i, 0xFFFF)) { Return (Zero) }
        let mut t = vec![0x93, local];
        push_int(&mut t, 0xFFFF);
        t.extend_from_slice(&[0xA4, 0x00]);
        push_op_pkg(&mut b, &[0xA0], &t);
    }

    // Local4 = Or (ShiftLeft (Local0, 24, Zero), ShiftLeft (Local1, 16, Zero), Zero)
    b.extend_from_slice(&[0x70, 0x7D, 0x79, 0x60]);
    push_int(&mut b, 24);
    b.extend_from_slice(&[0x00, 0x79, 0x61]);
    push_int(&mut b, 16);
    b.extend_from_slice(&[0x00, 0x00, 0x64]);

    // Local4 = Or (Local4, ShiftLeft (Local2, 8, Zero), Zero)
    b.extend_from_slice(&[0x70, 0x7D, 0x64, 0x79, 0x62]);
    push_int(&mut b, 8);
    b.extend_from_slice(&[0x00, 0x00, 0x64]);

    // Local4 = Or (Local4, Local3, Zero)
    b.extend_from_slice(&[0x70, 0x7D, 0x64, 0x63, 0x00, 0x64]);

    // Store (One, BSOK)
    b.extend_from_slice(&[0x70, 0x01]);
    push_seg(&mut b, "BSOK");

    // Return (Local4)
    b.extend_from_slice(&[0xA4, 0x64]);
    b
}

/// `Method (BRST, 1, NotSerialized)` — request string `Arg0` (`0..=3`) over UART and decode into
/// an AML `String` via a 33-byte `Buffer` + `ToString` (`0x9C`). Sets `BSOK = 1` on success.
/// Caller must hold `BTLK`.
fn build_brst_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(192);

    // Store (Zero, BSOK)
    b.extend_from_slice(&[0x70, 0x00]);
    push_seg(&mut b, "BSOK");

    // BDRN ()
    push_seg(&mut b, "BDRN");

    // Store (Or (0x10, Arg0, Zero), DATA)
    b.extend_from_slice(&[0x70, 0x7D]);
    push_int(&mut b, u32::from(UART_CMD_BAT_STR_PREFIX));
    b.extend_from_slice(&[0x68, 0x00]); // Arg0, NullName
    push_seg(&mut b, "DATA");

    // Local0 = BRBY ()  (length byte 0..=32; 0xFFFF on timeout)
    b.push(0x70);
    push_seg(&mut b, "BRBY");
    b.push(0x60);

    // If (LGreater (Local0, 32)) { Return ("") }
    let mut bad_len = vec![0x94, 0x60];
    push_int(&mut bad_len, MAX_META_STR_LEN as u32);
    bad_len.push(0xA4);
    push_string(&mut bad_len, "");
    push_op_pkg(&mut b, &[0xA0], &bad_len);

    // Store (Buffer (33) { 0, ..., 0 }, Local1)
    let buf_size = MAX_META_STR_LEN + 1;
    let mut buf_body = Vec::with_capacity(buf_size + 2);
    push_int(&mut buf_body, buf_size as u32);
    buf_body.resize(buf_body.len() + buf_size, 0x00);
    b.push(0x70); // StoreOp
    push_op_pkg(&mut b, &[0x11], &buf_body); // BufferOp
    b.push(0x61); // Local1

    // Local2 = Zero
    b.extend_from_slice(&[0x70, 0x00, 0x62]);

    // While (LLess (Local2, Local0)) {
    //   Local3 = BRBY ()
    //   If (LEqual (Local3, 0xFFFF)) { Return ("") }
    //   Store (Local3, Index (Local1, Local2, Zero))
    //   Increment (Local2)
    // }
    let mut w = Vec::with_capacity(48);
    w.extend_from_slice(&[0x95, 0x62, 0x60]); // LLess(Local2, Local0)
    w.push(0x70);
    push_seg(&mut w, "BRBY");
    w.push(0x63); // Local3

    let mut t = vec![0x93, 0x63];
    push_int(&mut t, 0xFFFF);
    t.push(0xA4);
    push_string(&mut t, "");
    push_op_pkg(&mut w, &[0xA0], &t);

    // Store (Local3, Index (Local1, Local2, Zero))
    w.extend_from_slice(&[0x70, 0x63, 0x88, 0x61, 0x62, 0x00]);
    w.extend_from_slice(&[0x75, 0x62]); // Increment(Local2)
    push_op_pkg(&mut b, &[0xA2], &w);

    // Store (One, BSOK)
    b.extend_from_slice(&[0x70, 0x01]);
    push_seg(&mut b, "BSOK");

    // Return (ToString (Local1, Local0, Zero))
    b.extend_from_slice(&[0xA4, 0x9C, 0x61, 0x60, 0x00]);
    b
}

/// `Device (AC0)` inside `Scope (\_SB)`: ACPI AC adapter (`ACPI0003`).
fn build_ac0_device_body(config: &BatteryConfig) -> Vec<u8> {
    let mut ac = Vec::with_capacity(160);
    push_seg(&mut ac, "AC0");

    // Name (_HID, "ACPI0003")  (AML String 0x0D, NOT EisaId)
    ac.push(0x08);
    push_seg(&mut ac, "_HID");
    push_string(&mut ac, "ACPI0003");

    // Name (_PCL, Package (1) { \_SB })
    let mut pcl_pkg = Vec::with_capacity(8);
    pcl_pkg.push(0x01); // NumElements = 1
    push_abs_path(&mut pcl_pkg, &["_SB_"]);
    ac.push(0x08);
    push_seg(&mut ac, "_PCL");
    push_op_pkg(&mut ac, &[0x12], &pcl_pkg); // PackageOp

    // Method (_STA, 0, NotSerialized) { Return (0x0F) }
    let mut sta = vec![0xA4];
    push_int(&mut sta, 0x0F);
    push_method(&mut ac, "_STA", 0, false, &sta);

    // Name (BPSR, <0|1>) seeded from initial config.ac_online
    push_name_int(&mut ac, "BPSR", u32::from(config.ac_online));

    // Method (_PSR, 0, Serialized)
    let mut psr = Vec::with_capacity(64);
    let mut acq_body = Vec::with_capacity(48);
    // Predicate: LNot (Acquire (\_SB.BTLK, MUTEX_TIMEOUT_MS))
    acq_body.push(0x92); // LNotOp
    push_acquire_abs(&mut acq_body, &["_SB_", "BTLK"], MUTEX_TIMEOUT_MS);
    // \_SB.BDRN ()
    push_abs_path(&mut acq_body, &["_SB_", "BDRN"]);
    // Store (UART_CMD_AC_PSR, \_SB.DATA)
    acq_body.push(0x70);
    push_int(&mut acq_body, u32::from(UART_CMD_AC_PSR));
    push_abs_path(&mut acq_body, &["_SB_", "DATA"]);
    // Local0 = \_SB.BRBY ()
    acq_body.push(0x70);
    push_abs_path(&mut acq_body, &["_SB_", "BRBY"]);
    acq_body.push(0x60);
    // Release (\_SB.BTLK)
    push_release_abs(&mut acq_body, &["_SB_", "BTLK"]);
    // If (LLess (Local0, 2)) { Store (Local0, BPSR) }
    let mut ok = vec![0x95, 0x60];
    push_int(&mut ok, 2);
    ok.extend_from_slice(&[0x70, 0x60]);
    push_seg(&mut ok, "BPSR");
    push_op_pkg(&mut acq_body, &[0xA0], &ok);
    push_op_pkg(&mut psr, &[0xA0], &acq_body);

    // Return (BPSR)
    psr.push(0xA4);
    push_seg(&mut psr, "BPSR");
    push_method(&mut ac, "_PSR", 0, true, &psr);

    ac
}

/// `Device (BAT0)` inside `Scope (\_SB)`: ACPI Control Method Battery (`PNP0C0A`).
fn build_bat0_device_body(config: &BatteryConfig) -> Vec<u8> {
    let mut bat = Vec::with_capacity(896);
    push_seg(&mut bat, "BAT0");

    // Name (_HID, 0x0A0CD041)  (EisaId("PNP0C0A"))
    push_name_int(&mut bat, "_HID", EISA_PNP0C0A);
    // Name (_UID, Zero)
    push_name_int(&mut bat, "_UID", 0);
    // Method (_BTP, 1, NotSerialized) {}
    push_method(&mut bat, "_BTP", 1, false, &[]);

    // Name (BSTA, 0x1F or 0x0F)
    push_name_int(&mut bat, "BSTA", if config.present { 0x1F } else { 0x0F });
    push_method(&mut bat, "_STA", 0, true, &build_bat_sta_body());

    // Name (PBST, Package (4) { state, rate_mw, remaining_mwh, voltage_mv })
    let bst = bst_values(config);
    let mut pbst = Vec::with_capacity(24);
    pbst.push(4);
    for v in bst {
        push_int(&mut pbst, v);
    }
    bat.push(0x08);
    push_seg(&mut bat, "PBST");
    push_op_pkg(&mut bat, &[0x12], &pbst);
    push_method(&mut bat, "_BST", 0, true, &build_bat_bst_body());

    // Name (PBIX, Package (20) { ... }) — Revision 0 (mandatory for Windows CmBatt.sys)
    let bix_nums = bix_numeric_values(config);
    let pbix = build_pbix_package(config, bix_nums);
    bat.push(0x08);
    push_seg(&mut bat, "PBIX");
    push_op_pkg(&mut bat, &[0x12], &pbix);

    // Name (PBIF, Package (13) { ... }) — Legacy fallback
    let pbif = build_pbif_package(config, bix_nums);
    bat.push(0x08);
    push_seg(&mut bat, "PBIF");
    push_op_pkg(&mut bat, &[0x12], &pbif);

    // Shared refresh helper BREF () called by _BIX and _BIF
    push_method(&mut bat, "BREF", 0, true, &build_bat_bref_body());

    // Method (_BIX, 0, Serialized) { BREF (); Return (PBIX) }
    let mut bix_m = Vec::with_capacity(12);
    push_seg(&mut bix_m, "BREF");
    bix_m.push(0xA4);
    push_seg(&mut bix_m, "PBIX");
    push_method(&mut bat, "_BIX", 0, true, &bix_m);

    // Method (_BIF, 0, Serialized) { BREF (); Return (PBIF) }
    let mut bif_m = Vec::with_capacity(12);
    push_seg(&mut bif_m, "BREF");
    bif_m.push(0xA4);
    push_seg(&mut bif_m, "PBIF");
    push_method(&mut bat, "_BIF", 0, true, &bif_m);

    bat
}

fn build_pbix_package(config: &BatteryConfig, nums: [u32; 6]) -> Vec<u8> {
    let mut p = Vec::with_capacity(160);
    p.push(20); // NumElements = 20 (Revision 0)
    push_int(&mut p, 0); // 0: Revision = 0
    push_int(&mut p, 0); // 1: Power Unit = mWh / mW
    push_int(&mut p, nums[0]); // 2: Design Capacity
    push_int(&mut p, nums[1]); // 3: Last Full Charge Capacity
    push_int(&mut p, 1); // 4: Battery Technology = Secondary
    push_int(&mut p, nums[2]); // 5: Design Voltage
    push_int(&mut p, nums[3]); // 6: Design Capacity of Warning
    push_int(&mut p, nums[4]); // 7: Design Capacity of Low
    push_int(&mut p, nums[5]); // 8: Cycle Count
    push_int(&mut p, 95_000); // 9: Measurement Accuracy (95.000%)
    push_int(&mut p, 1000); // 10: Max Sampling Time (ms)
    push_int(&mut p, 1000); // 11: Min Sampling Time (ms)
    push_int(&mut p, 1000); // 12: Max Averaging Interval (ms)
    push_int(&mut p, 1000); // 13: Min Averaging Interval (ms)
    push_int(&mut p, 1); // 14: Battery Capacity Granularity 1
    push_int(&mut p, 1); // 15: Battery Capacity Granularity 2
    push_string(&mut p, &config.model); // 16: Model Number
    push_string(&mut p, &config.serial); // 17: Serial Number
    push_string(&mut p, &config.chemistry); // 18: Battery Type
    push_string(&mut p, &config.oem); // 19: OEM Information
    p
}

fn build_pbif_package(config: &BatteryConfig, nums: [u32; 6]) -> Vec<u8> {
    let mut p = Vec::with_capacity(128);
    p.push(13); // NumElements = 13 (legacy _BIF)
    push_int(&mut p, 0); // 0: Power Unit = mWh / mW
    push_int(&mut p, nums[0]); // 1: Design Capacity
    push_int(&mut p, nums[1]); // 2: Last Full Charge Capacity
    push_int(&mut p, 1); // 3: Battery Technology = Secondary
    push_int(&mut p, nums[2]); // 4: Design Voltage
    push_int(&mut p, nums[3]); // 5: Design Capacity of Warning
    push_int(&mut p, nums[4]); // 6: Design Capacity of Low
    push_int(&mut p, 1); // 7: Battery Capacity Granularity 1
    push_int(&mut p, 1); // 8: Battery Capacity Granularity 2
    push_string(&mut p, &config.model); // 9: Model Number
    push_string(&mut p, &config.serial); // 10: Serial Number
    push_string(&mut p, &config.chemistry); // 11: Battery Type
    push_string(&mut p, &config.oem); // 12: OEM Information
    p
}

fn build_bat_sta_body() -> Vec<u8> {
    let mut body = Vec::with_capacity(80);
    let mut acq = Vec::with_capacity(64);
    acq.push(0x92); // LNot
    push_acquire_abs(&mut acq, &["_SB_", "BTLK"], MUTEX_TIMEOUT_MS);
    push_abs_path(&mut acq, &["_SB_", "BDRN"]);
    acq.push(0x70);
    push_int(&mut acq, u32::from(UART_CMD_BAT_STA));
    push_abs_path(&mut acq, &["_SB_", "DATA"]);
    acq.push(0x70);
    push_abs_path(&mut acq, &["_SB_", "BRBY"]);
    acq.push(0x60);
    push_release_abs(&mut acq, &["_SB_", "BTLK"]);

    // If (LOr (LEqual (Local0, 0x1F), LEqual (Local0, 0x0F))) { Store (Local0, BSTA) }
    let mut ok = vec![0x91, 0x93, 0x60];
    push_int(&mut ok, 0x1F);
    ok.extend_from_slice(&[0x93, 0x60]);
    push_int(&mut ok, 0x0F);
    ok.extend_from_slice(&[0x70, 0x60]);
    push_seg(&mut ok, "BSTA");
    push_op_pkg(&mut acq, &[0xA0], &ok);

    push_op_pkg(&mut body, &[0xA0], &acq);
    body.push(0xA4);
    push_seg(&mut body, "BSTA");
    body
}

fn build_bat_bst_body() -> Vec<u8> {
    // Innermost commit: Store (Local_i, Index (PBST, i, Zero)) for i in 0..4
    let mut commit = Vec::with_capacity(48);
    for i in 0u32..4 {
        push_store_local_to_pkg_index(&mut commit, 0x60 + i as u8, "PBST", i);
    }

    // Wrap 4 chained `Local_i = \_SB.BR32 (); If (\_SB.BSOK) { ... }` guards from inside out.
    let mut chain = commit;
    for i in (0u8..4).rev() {
        let mut step = Vec::with_capacity(chain.len() + 24);
        step.push(0x70);
        push_abs_path(&mut step, &["_SB_", "BR32"]);
        step.push(0x60 + i);
        let mut if_ok = Vec::with_capacity(chain.len() + 12);
        push_abs_path(&mut if_ok, &["_SB_", "BSOK"]);
        if_ok.extend_from_slice(&chain);
        push_op_pkg(&mut step, &[0xA0], &if_ok);
        chain = step;
    }

    let mut acq = Vec::with_capacity(chain.len() + 48);
    acq.push(0x92); // LNot
    push_acquire_abs(&mut acq, &["_SB_", "BTLK"], MUTEX_TIMEOUT_MS);
    push_abs_path(&mut acq, &["_SB_", "BDRN"]);
    acq.push(0x70);
    push_int(&mut acq, u32::from(UART_CMD_BAT_BST));
    push_abs_path(&mut acq, &["_SB_", "DATA"]);
    acq.extend_from_slice(&chain);
    push_release_abs(&mut acq, &["_SB_", "BTLK"]);

    let mut body = Vec::with_capacity(acq.len() + 16);
    push_op_pkg(&mut body, &[0xA0], &acq);
    body.push(0xA4);
    push_seg(&mut body, "PBST");
    body
}

/// `Method (BREF, 0, Serialized)` inside `BAT0`: live-refresh all numeric and string slots in
/// `PBIX` and `PBIF` under `\_SB.BTLK`.
fn build_bat_bref_body() -> Vec<u8> {
    // Commit all 6 numeric u32s atomically into PBIX and PBIF.
    let mut commit = Vec::with_capacity(144);
    let bix_slots: [(u8, u32); 6] = [
        (0x60, 2), // design_capacity_mwh
        (0x61, 3), // full_charge_capacity_mwh
        (0x62, 5), // design_voltage_mv
        (0x63, 6), // warning_capacity_mwh
        (0x64, 7), // low_capacity_mwh
        (0x65, 8), // cycle_count
    ];
    for (local, idx) in bix_slots {
        push_store_local_to_pkg_index(&mut commit, local, "PBIX", idx);
    }
    let bif_slots: [(u8, u32); 5] = [
        (0x60, 1), // design_capacity_mwh
        (0x61, 2), // full_charge_capacity_mwh
        (0x62, 4), // design_voltage_mv
        (0x63, 5), // warning_capacity_mwh
        (0x64, 6), // low_capacity_mwh
    ];
    for (local, idx) in bif_slots {
        push_store_local_to_pkg_index(&mut commit, local, "PBIF", idx);
    }

    let mut chain = commit;
    for i in (0u8..6).rev() {
        let mut step = Vec::with_capacity(chain.len() + 24);
        step.push(0x70);
        push_abs_path(&mut step, &["_SB_", "BR32"]);
        step.push(0x60 + i);
        let mut if_ok = Vec::with_capacity(chain.len() + 12);
        push_abs_path(&mut if_ok, &["_SB_", "BSOK"]);
        if_ok.extend_from_slice(&chain);
        push_op_pkg(&mut step, &[0xA0], &if_ok);
        chain = step;
    }

    let mut acq = Vec::with_capacity(chain.len() + 192);
    acq.push(0x92); // LNot
    push_acquire_abs(&mut acq, &["_SB_", "BTLK"], MUTEX_TIMEOUT_MS);
    push_abs_path(&mut acq, &["_SB_", "BDRN"]);
    acq.push(0x70);
    push_int(&mut acq, u32::from(UART_CMD_BAT_BIX_NUMS));
    push_abs_path(&mut acq, &["_SB_", "DATA"]);
    acq.extend_from_slice(&chain);

    // Refresh the 4 ASCII strings (0=model, 1=serial, 2=chemistry, 3=oem).
    for k in 0u32..4 {
        // Store (\_SB.BRST (k), Local6)
        acq.push(0x70);
        push_abs_path(&mut acq, &["_SB_", "BRST"]);
        push_int(&mut acq, k);
        acq.push(0x66); // Local6

        // If (\_SB.BSOK) { Store (Local6, Index (PBIX, 16 + k)); Store (Local6, Index (PBIF, 9 + k)) }
        let mut if_ok = Vec::with_capacity(36);
        push_abs_path(&mut if_ok, &["_SB_", "BSOK"]);
        push_store_local_to_pkg_index(&mut if_ok, 0x66, "PBIX", 16 + k);
        push_store_local_to_pkg_index(&mut if_ok, 0x66, "PBIF", 9 + k);
        push_op_pkg(&mut acq, &[0xA0], &if_ok);
    }

    push_release_abs(&mut acq, &["_SB_", "BTLK"]);

    let mut body = Vec::with_capacity(acq.len() + 8);
    push_op_pkg(&mut body, &[0xA0], &acq);
    body
}

/// `Method (BPOL, 0, Serialized)` inside `Scope (\_SB)`:
///
/// Acquires `BTLK`, reads `[ac_epoch, info_epoch, status_epoch, temp_hi, temp_lo]`, **releases
/// `BTLK` unconditionally BEFORE calling `Notify`**, latches initial epochs via `BINI`, and emits
/// ACPI `Notify` events on subsequent epoch diffs. Returns pack temperature in tenths of Kelvin.
fn build_bpol_body() -> Vec<u8> {
    let mut b = Vec::with_capacity(320);

    // Local7 = 3032 (30.0 °C fallback), Local6 = 0 (notify mask), Local5 = 0 (poll_ok)
    b.push(0x70);
    push_int(&mut b, u32::from(DEFAULT_PACK_TEMP_DECIK));
    b.push(0x67);
    b.extend_from_slice(&[0x70, 0x00, 0x66]);
    b.extend_from_slice(&[0x70, 0x00, 0x65]);

    // Chained 5-byte UART read into Local0..Local4, setting Local5 = 1 only if all 5 succeed.
    let mut read_chain = vec![0x70, 0x01, 0x65]; // Store (One, Local5)
    for local in (0x60u8..=0x64u8).rev() {
        let mut step = Vec::with_capacity(read_chain.len() + 20);
        step.push(0x70);
        push_seg(&mut step, "BRBY");
        step.push(local);
        let mut if_byte = vec![0x95, local]; // LLess (Local_i, 0x100)
        push_int(&mut if_byte, 0x100);
        if_byte.extend_from_slice(&read_chain);
        push_op_pkg(&mut step, &[0xA0], &if_byte);
        read_chain = step;
    }

    // If (LNot (Acquire (BTLK, MUTEX_TIMEOUT_MS))) {
    //   BDRN (); Store (UART_CMD_POLL, DATA); <read_chain>; Release (BTLK)
    // }
    let mut acq = Vec::with_capacity(read_chain.len() + 36);
    acq.push(0x92); // LNot
    push_acquire_seg(&mut acq, "BTLK", MUTEX_TIMEOUT_MS);
    push_seg(&mut acq, "BDRN");
    acq.push(0x70);
    push_int(&mut acq, u32::from(UART_CMD_POLL));
    push_seg(&mut acq, "DATA");
    acq.extend_from_slice(&read_chain);
    push_release_seg(&mut acq, "BTLK"); // <--- BTLK RELEASED HERE, STRICTLY BEFORE NOTIFY!
    push_op_pkg(&mut b, &[0xA0], &acq);

    // If (Local5) { update Local7 + latch BINI or compute Local6 notify mask }
    let mut on_ok = Vec::with_capacity(192);
    on_ok.push(0x65); // Predicate: Local5

    // Local3 = Or (ShiftLeft (Local3, 8, Zero), Local4, Zero)
    on_ok.extend_from_slice(&[0x70, 0x7D, 0x79, 0x63]);
    push_int(&mut on_ok, 8);
    on_ok.extend_from_slice(&[0x00, 0x64, 0x00, 0x63]);

    // If (LAnd (LGreater (Local3, 2000), LLess (Local3, 3900))) { Store (Local3, Local7) }
    let mut valid_temp = vec![0x90, 0x94, 0x63];
    push_int(&mut valid_temp, 2000);
    valid_temp.extend_from_slice(&[0x95, 0x63]);
    push_int(&mut valid_temp, 3900);
    valid_temp.extend_from_slice(&[0x70, 0x63, 0x67]);
    push_op_pkg(&mut on_ok, &[0xA0], &valid_temp);

    // If (LEqual (BINI, Zero)) { latch BACE/BINE/BSTE, BINI = 1 }
    let mut init_if = vec![0x93];
    push_seg(&mut init_if, "BINI");
    init_if.push(0x00);
    for (local, name) in [(0x60u8, "BACE"), (0x61, "BINE"), (0x62, "BSTE")] {
        init_if.extend_from_slice(&[0x70, local]);
        push_seg(&mut init_if, name);
    }
    init_if.extend_from_slice(&[0x70, 0x01]);
    push_seg(&mut init_if, "BINI");
    push_op_pkg(&mut on_ok, &[0xA0], &init_if);

    // Else { check each epoch diff and set Local6 bitmask }
    let mut diff_else = Vec::with_capacity(96);
    for (local, name, bit) in [(0x60u8, "BACE", 1u32), (0x61, "BINE", 2), (0x62, "BSTE", 4)] {
        // If (LNot (LEqual (Local_i, name))) { Store (Local_i, name); Local6 |= bit }
        let mut cmp = vec![0x92, 0x93, local];
        push_seg(&mut cmp, name);
        cmp.extend_from_slice(&[0x70, local]);
        push_seg(&mut cmp, name);
        cmp.extend_from_slice(&[0x70, 0x7D, 0x66]);
        push_int(&mut cmp, bit);
        cmp.extend_from_slice(&[0x00, 0x66]);
        push_op_pkg(&mut diff_else, &[0xA0], &cmp);
    }
    push_op_pkg(&mut on_ok, &[0xA1], &diff_else); // ElseOp
    push_op_pkg(&mut b, &[0xA0], &on_ok);

    // Fire Notify events with BTLK NOT held (AC0 0x80, BAT0 0x81, BAT0 0x80).
    for (bit, target, code) in [(1u32, "AC0", 0x80u32), (2, "BAT0", 0x81), (4, "BAT0", 0x80)] {
        let mut n = vec![0x7B, 0x66]; // And (Local6, bit, NullName)
        push_int(&mut n, bit);
        n.push(0x00);
        n.push(0x86); // NotifyOp
        push_abs_path(&mut n, &["_SB_", target]);
        push_int(&mut n, code);
        push_op_pkg(&mut b, &[0xA0], &n);
    }

    // Return (Local7)
    b.extend_from_slice(&[0xA4, 0x67]);
    b
}

fn push_store_local_to_pkg_index(out: &mut Vec<u8>, local: u8, pkg: &str, idx: u32) {
    // Store (Local_i, Index (pkg, idx, Zero))
    out.extend_from_slice(&[0x70, local, 0x88]);
    push_seg(out, pkg);
    push_int(out, idx);
    out.push(0x00);
}

fn push_acquire_seg(out: &mut Vec<u8>, seg: &str, timeout_ms: u16) {
    out.extend_from_slice(&[0x5B, 0x23]); // AcquireOp
    push_seg(out, seg);
    out.extend_from_slice(&timeout_ms.to_le_bytes()); // raw WordData per ACPI 6.5 §20.2.5.4
}

fn push_acquire_abs(out: &mut Vec<u8>, segs: &[&str], timeout_ms: u16) {
    out.extend_from_slice(&[0x5B, 0x23]); // AcquireOp
    push_abs_path(out, segs);
    out.extend_from_slice(&timeout_ms.to_le_bytes()); // raw WordData per ACPI 6.5 §20.2.5.4
}

fn push_release_seg(out: &mut Vec<u8>, seg: &str) {
    out.extend_from_slice(&[0x5B, 0x27]); // ReleaseOp
    push_seg(out, seg);
}

fn push_release_abs(out: &mut Vec<u8>, segs: &[&str]) {
    out.extend_from_slice(&[0x5B, 0x27]); // ReleaseOp
    push_abs_path(out, segs);
}

fn push_name_int(out: &mut Vec<u8>, name: &str, val: u32) {
    out.push(0x08); // NameOp
    push_seg(out, name);
    push_int(out, val);
}

fn push_string(out: &mut Vec<u8>, s: &str) {
    out.push(0x0D); // StringPrefix
    out.extend_from_slice(&sanitize_ascii(s));
    out.push(0x00); // NullChar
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
    table.extend_from_slice(b"BATTERY "); // OEM Table ID (16..24)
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

    /// Decode an ACPI `PkgLength` starting at `buf[pos]`, returning `(total_pkg_len, next_pos)`.
    fn decode_pkg_len(buf: &[u8], pos: usize) -> (usize, usize) {
        let lead = buf[pos];
        let follow = usize::from(lead >> 6);
        if follow == 0 {
            (usize::from(lead & 0x3F), pos + 1)
        } else {
            assert_eq!(
                lead & 0x30,
                0,
                "reserved PkgLength bits 5..4 must be 0 at offset {pos}"
            );
            let mut len = usize::from(lead & 0x0F);
            for i in 0..follow {
                len |= usize::from(buf[pos + 1 + i]) << (4 + 8 * i);
            }
            (len, pos + 1 + follow)
        }
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn ssdt_header_checksum_scope_order_and_zero_external_op() {
        let cfg = BatteryConfig::default_enabled();
        let ssdt = build_battery_ssdt(&cfg);

        // ACPI 2.0+ SDT header checks.
        assert_eq!(&ssdt[0..4], b"SSDT");
        let declared_len = u32::from_le_bytes(ssdt[4..8].try_into().unwrap()) as usize;
        assert_eq!(declared_len, ssdt.len());
        assert_eq!(ssdt[8], 2, "ACPI revision must be 2");
        assert_eq!(&ssdt[10..16], b"TESTLB");
        assert_eq!(&ssdt[16..24], b"BATTERY ");
        let checksum: u8 = ssdt.iter().fold(0_u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(checksum, 0, "ACPI SDT byte sum must be 0");

        // Top-level AML stream must be exactly two ScopeOp (0x10) blocks: \_SB then \_TZ.
        let aml = &ssdt[36..];
        assert_eq!(aml[0], 0x10, "first top-level op must be ScopeOp");
        let (sb_pkg_len, sb_body_start) = decode_pkg_len(aml, 1);
        let sb_end = 1 + sb_pkg_len;
        assert_eq!(&aml[sb_body_start..sb_body_start + 5], b"\x5C_SB_");

        assert_eq!(aml[sb_end], 0x10, "second top-level op must be ScopeOp");
        let (tz_pkg_len, tz_body_start) = decode_pkg_len(aml, sb_end + 1);
        let tz_end = sb_end + 1 + tz_pkg_len;
        assert_eq!(&aml[tz_body_start..tz_body_start + 5], b"\x5C_TZ_");
        assert_eq!(
            tz_end,
            aml.len(),
            "AML stream must end cleanly at table EOF"
        );

        // Verify zero ExternalOp (0x15) at top level or after Scope headers.
        assert!(
            find_subslice(aml, b"\x15\x5C").is_none(),
            "must never emit ExternalOp (0x15)"
        );

        // Verify key objects inside \_SB.
        let sb_slice = &aml[sb_body_start..sb_end];
        for sym in [
            b"BTIO", b"DATA", b"LSR_", b"BTLK", b"BINI", b"BACE", b"BINE", b"BSTE", b"BSOK",
            b"BDRN", b"BRBY", b"BR32", b"BRST", b"AC0_", b"BAT0", b"PBST", b"PBIX", b"PBIF",
            b"BREF", b"BPOL",
        ] {
            assert!(
                find_subslice(sb_slice, sym).is_some(),
                "missing symbol {:?}",
                std::str::from_utf8(sym)
            );
        }

        // AC0 uses AML String "ACPI0003" (0x0D) and _PCL Package(1) { \_SB }.
        assert!(find_subslice(sb_slice, b"\x08_HID\x0DACPI0003\x00").is_some());
        assert!(find_subslice(sb_slice, b"\x08_PCL\x12\x07\x01\x5C_SB_").is_some());

        // BAT0 uses EisaId("PNP0C0A") = 0x0A0CD041 (DWordConst 0x0C) and Revision 0 PBIX (20 elems).
        let mut bat_hid = vec![0x08];
        bat_hid.extend_from_slice(b"_HID");
        bat_hid.push(0x0C);
        bat_hid.extend_from_slice(&0x0A0C_D041_u32.to_le_bytes());
        assert!(find_subslice(sb_slice, &bat_hid).is_some());

        let pbix_pos = find_subslice(sb_slice, b"\x08PBIX\x12").unwrap();
        let (_, pbix_elems_start) = decode_pkg_len(sb_slice, pbix_pos + 6);
        assert_eq!(sb_slice[pbix_elems_start], 20, "_BIX must have 20 elements");
        assert_eq!(
            sb_slice[pbix_elems_start + 1],
            0x00,
            "_BIX element 0 must be Revision 0 (ZeroOp)"
        );

        let pbif_pos = find_subslice(sb_slice, b"\x08PBIF\x12").unwrap();
        let (_, pbif_elems_start) = decode_pkg_len(sb_slice, pbif_pos + 6);
        assert_eq!(sb_slice[pbif_elems_start], 13, "_BIF must have 13 elements");

        let pbst_pos = find_subslice(sb_slice, b"\x08PBST\x12").unwrap();
        let (_, pbst_elems_start) = decode_pkg_len(sb_slice, pbst_pos + 6);
        assert_eq!(sb_slice[pbst_elems_start], 4, "_BST must have 4 elements");

        // BPOL must release BTLK strictly BEFORE all three Notify opcodes (0x86).
        let bpol_pos = find_subslice(sb_slice, b"BPOL").unwrap();
        let bpol_slice = &sb_slice[bpol_pos..];
        let release_pos = find_subslice(bpol_slice, b"\x5B\x27BTLK").expect("Release(BTLK)");
        let notify_ac0 =
            find_subslice(bpol_slice, b"\x86\x5C\x2E_SB_AC0_\x0A\x80").expect("Notify AC0 0x80");
        let notify_bat_info =
            find_subslice(bpol_slice, b"\x86\x5C\x2E_SB_BAT0\x0A\x81").expect("Notify BAT0 0x81");
        let notify_bat_stat =
            find_subslice(bpol_slice, b"\x86\x5C\x2E_SB_BAT0\x0A\x80").expect("Notify BAT0 0x80");
        assert!(
            release_pos < notify_ac0
                && release_pos < notify_bat_info
                && release_pos < notify_bat_stat,
            "BTLK must be released before any Notify call"
        );
        // Notification order: AC0 0x80, then BAT0 0x81 (_BIX/_STA), then BAT0 0x80 (_BST).
        assert!(notify_ac0 < notify_bat_info && notify_bat_info < notify_bat_stat);

        // BTZN inside \_TZ calls \_SB.BPOL and sets _TZP = 10 and _CRT = 3982.
        let tz_slice = &aml[tz_body_start..tz_end];
        assert!(find_subslice(tz_slice, b"BTZN").is_some());
        assert!(find_subslice(tz_slice, b"\x5C\x2E_SB_BPOL").is_some());
        assert!(find_subslice(tz_slice, b"\x08_TZP\x0A\x0A").is_some());
        let mut crt_word = vec![0xA4, 0x0B];
        crt_word.extend_from_slice(&SAFE_BATTERY_CRT_DECIK.to_le_bytes());
        assert!(find_subslice(tz_slice, &crt_word).is_some());
    }

    #[test]
    fn bst_and_bix_helpers_handle_present_absent_and_critical_states() {
        let mut cfg = BatteryConfig::default_enabled();
        assert_eq!(bst_values(&cfg), [0x00, 0, 60_000, 12_540]);

        cfg.ac_online = false;
        cfg.state = BatteryState::Critical;
        cfg.charge_percent = 3.0;
        cfg.rate_mw = 10_000;
        cfg.voltage_mv = 10_100;
        assert_eq!(bst_values(&cfg), [0x05, 10_000, 1800, 10_100]);

        cfg.ac_online = true;
        assert_eq!(bst_values(&cfg), [0x04, 10_000, 1800, 10_100]);

        cfg.present = false;
        assert_eq!(bst_values(&cfg), [0, u32::MAX, u32::MAX, u32::MAX]);

        // Seeded _STA fallback reflects missing battery (0x0F).
        let ssdt = build_battery_ssdt(&cfg);
        assert!(find_subslice(&ssdt, b"\x08BSTA\x0A\x0F").is_some());
        assert_eq!(ssdt.iter().fold(0_u8, |a, &b| a.wrapping_add(b)), 0);
    }

    #[test]
    fn write_and_remove_ssdt_file_sets_0644_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_ssdt_file(dir.path(), &BatteryConfig::default_enabled()).unwrap();
        assert!(path.is_file());
        assert_eq!(path.file_name().unwrap(), BATTERY_SSDT_FILE);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        remove_ssdt_file(dir.path());
        assert!(!path.exists());
    }

    /// Strict AML structural walker validating every opcode, `NameString`, `PkgLength`, and
    /// nested control-flow block across the entire generated `SSDT` (rejecting any `0x15`
    /// `ExternalOp` or misaligned byte boundary).
    struct AmlWalker<'a> {
        buf: &'a [u8],
        pos: usize,
        method_args: std::collections::HashMap<[u8; 4], u8>,
        notify_count: usize,
    }

    impl<'a> AmlWalker<'a> {
        fn new(buf: &'a [u8]) -> Self {
            Self {
                buf,
                pos: 0,
                method_args: std::collections::HashMap::new(),
                notify_count: 0,
            }
        }

        fn next_u8(&mut self) -> u8 {
            let b = self.buf[self.pos];
            self.pos += 1;
            b
        }

        fn pkg_end(&mut self) -> usize {
            let start = self.pos;
            let (len, body_start) = decode_pkg_len(self.buf, start);
            self.pos = body_start;
            start + len
        }

        fn read_name_string(&mut self) -> [u8; 4] {
            if self.buf[self.pos] == 0x5C {
                self.pos += 1;
            }
            match self.buf[self.pos] {
                0x2E => {
                    self.pos += 1;
                    self.pos += 4;
                    let seg: [u8; 4] = self.buf[self.pos..self.pos + 4].try_into().unwrap();
                    self.pos += 4;
                    seg
                }
                0x2F => {
                    self.pos += 1;
                    let n = usize::from(self.next_u8());
                    let mut last = [0u8; 4];
                    for _ in 0..n {
                        last = self.buf[self.pos..self.pos + 4].try_into().unwrap();
                        self.pos += 4;
                    }
                    last
                }
                _ => {
                    let seg: [u8; 4] = self.buf[self.pos..self.pos + 4].try_into().unwrap();
                    self.pos += 4;
                    seg
                }
            }
        }

        fn skip_target(&mut self) {
            match self.buf[self.pos] {
                0x00 | 0x60..=0x6E => self.pos += 1,
                0x88 => {
                    self.pos += 1;
                    self.parse_term_arg();
                    self.parse_term_arg();
                    self.skip_target();
                }
                _ => {
                    let _ = self.read_name_string();
                }
            }
        }

        fn parse_term_arg(&mut self) {
            let op = self.buf[self.pos];
            assert_ne!(
                op, 0x15,
                "ExternalOp (0x15) forbidden at offset {}",
                self.pos
            );
            match op {
                0x00 | 0x01 | 0x60..=0x6E | 0xFF => self.pos += 1,
                0x0A => self.pos += 2,
                0x0B => self.pos += 3,
                0x0C => self.pos += 5,
                0x0D => {
                    self.pos += 1;
                    while self.next_u8() != 0x00 {}
                }
                0x11 => {
                    self.pos += 1;
                    let end = self.pkg_end();
                    self.parse_term_arg();
                    assert!(self.pos <= end);
                    self.pos = end;
                }
                0x12 => {
                    self.pos += 1;
                    let end = self.pkg_end();
                    let _count = self.next_u8();
                    while self.pos < end {
                        self.parse_term_arg();
                    }
                    assert_eq!(self.pos, end);
                }
                0x5B => {
                    self.pos += 1;
                    match self.next_u8() {
                        0x23 => {
                            let _ = self.read_name_string();
                            self.pos += 2; // WordData timeout
                        }
                        other => panic!("unexpected ExtOp 0x5B 0x{other:02X} in TermArg"),
                    }
                }
                0x79 | 0x7B | 0x7D | 0x88 | 0x9C => {
                    self.pos += 1;
                    self.parse_term_arg();
                    self.parse_term_arg();
                    self.skip_target();
                }
                0x90 | 0x91 | 0x93 | 0x94 | 0x95 => {
                    self.pos += 1;
                    self.parse_term_arg();
                    self.parse_term_arg();
                }
                0x92 => {
                    self.pos += 1;
                    self.parse_term_arg();
                }
                _ => {
                    let seg = self.read_name_string();
                    if let Some(&argc) = self.method_args.get(&seg) {
                        for _ in 0..argc {
                            self.parse_term_arg();
                        }
                    }
                }
            }
        }

        fn parse_term_list(&mut self, end: usize) {
            while self.pos < end {
                let op = self.buf[self.pos];
                assert_ne!(
                    op, 0x15,
                    "ExternalOp (0x15) forbidden at offset {}",
                    self.pos
                );
                match op {
                    0x08 => {
                        self.pos += 1;
                        let _ = self.read_name_string();
                        self.parse_term_arg();
                    }
                    0x10 => {
                        self.pos += 1;
                        let scope_end = self.pkg_end();
                        let _ = self.read_name_string();
                        self.parse_term_list(scope_end);
                        assert_eq!(self.pos, scope_end);
                    }
                    0x14 => {
                        self.pos += 1;
                        let m_end = self.pkg_end();
                        let name = self.read_name_string();
                        let flags = self.next_u8();
                        self.method_args.insert(name, flags & 0x07);
                        self.parse_term_list(m_end);
                        assert_eq!(self.pos, m_end);
                    }
                    0x5B => {
                        self.pos += 1;
                        match self.next_u8() {
                            0x01 => {
                                let _ = self.read_name_string();
                                let _sync = self.next_u8();
                            }
                            0x21 => self.parse_term_arg(),
                            0x27 => {
                                let _ = self.read_name_string();
                            }
                            0x80 => {
                                let _ = self.read_name_string();
                                let _space = self.next_u8();
                                self.parse_term_arg();
                                self.parse_term_arg();
                            }
                            0x81 => {
                                let f_end = self.pkg_end();
                                let _ = self.read_name_string();
                                let _flags = self.next_u8();
                                assert!(self.pos <= f_end);
                                self.pos = f_end;
                            }
                            0x82 | 0x85 => {
                                let d_end = self.pkg_end();
                                let _ = self.read_name_string();
                                self.parse_term_list(d_end);
                                assert_eq!(self.pos, d_end);
                            }
                            other => panic!("unexpected ExtOp 0x5B 0x{other:02X}"),
                        }
                    }
                    0x70 => {
                        self.pos += 1;
                        self.parse_term_arg();
                        self.skip_target();
                    }
                    0x75 => {
                        self.pos += 1;
                        self.skip_target();
                    }
                    0x86 => {
                        self.pos += 1;
                        let _ = self.read_name_string();
                        self.parse_term_arg();
                        self.notify_count += 1;
                    }
                    0xA0 | 0xA2 => {
                        self.pos += 1;
                        let b_end = self.pkg_end();
                        self.parse_term_arg();
                        self.parse_term_list(b_end);
                        assert_eq!(self.pos, b_end);
                    }
                    0xA1 => {
                        self.pos += 1;
                        let e_end = self.pkg_end();
                        self.parse_term_list(e_end);
                        assert_eq!(self.pos, e_end);
                    }
                    0xA4 => {
                        self.pos += 1;
                        self.parse_term_arg();
                    }
                    _ => self.parse_term_arg(),
                }
            }
            assert_eq!(self.pos, end);
        }
    }

    #[test]
    fn full_aml_bytecode_parses_cleanly_to_eof() {
        for preset in lab_core::battery::battery_presets() {
            let ssdt = build_battery_ssdt(&preset.config);
            assert_eq!(ssdt.iter().fold(0_u8, |a, &b| a.wrapping_add(b)), 0);
            let aml = &ssdt[36..];
            let mut walker = AmlWalker::new(aml);
            walker.parse_term_list(aml.len());
            assert_eq!(walker.pos, aml.len());
            assert_eq!(
                walker.notify_count, 3,
                "preset {} must emit all 3 Notify ops",
                preset.id
            );
        }
    }
}
