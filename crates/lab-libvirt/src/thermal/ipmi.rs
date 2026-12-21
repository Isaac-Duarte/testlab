//! Pure-Rust IPMI 2.0 BMC responder for virtual thermal sensors.
//!
//! Serves standard IPMI 2.0 App, Sensor/Event, Storage (SDR + SEL), and Chassis commands over
//! QEMU's `ipmi-bmc-extern` + `isa-ipmi-kcs` device so both Linux (`ipmi_si` + `ipmi_hwmon` /
//! `lm-sensors` / `ipmitool`) and Windows (inbox `ipmidrv.sys` / WMI `Microsoft_IPMI` /
//! `ipmitool`) discover and poll live temperature sensors without custom guest drivers.

use lab_core::{ThermalConfig, ThermalSensor};

// IPMI Network Functions (request codes, upper 6 bits of netfn_lun).
const NETFN_CHASSIS: u8 = 0x00;
const NETFN_SENSOR_EVENT: u8 = 0x04;
const NETFN_APP: u8 = 0x06;
const NETFN_STORAGE: u8 = 0x0A;

// IPMI Completion Codes.
const CC_OK: u8 = 0x00;
const CC_INVALID_CMD: u8 = 0xC1;
const CC_RESERVATION_CANCELLED: u8 = 0xC5;
const CC_REQ_DATA_LEN_INVALID: u8 = 0xC7;
const CC_PARAM_OUT_OF_RANGE: u8 = 0xC9;
const CC_NOT_PRESENT: u8 = 0xCB;

/// Mutable in-memory state of one VM's virtual IPMI BMC.
#[derive(Debug, Clone)]
pub(crate) struct VirtualBmc {
    config: ThermalConfig,
    uuid: [u8; 16],
    bmc_global_enables: u8,
    sdr_reservation_id: u16,
    sdr_last_add_ts: u32,
}

impl VirtualBmc {
    /// Construct a new virtual BMC backed by `config` and `uuid`.
    pub(crate) fn new(config: ThermalConfig, uuid: uuid::Uuid) -> Self {
        Self {
            config,
            uuid: *uuid.as_bytes(),
            bmc_global_enables: 0x00,
            sdr_reservation_id: 1,
            sdr_last_add_ts: 1,
        }
    }

    /// Return the current thermal configuration served by this BMC.
    pub(crate) fn config(&self) -> ThermalConfig {
        self.config.clone()
    }

    /// Update the live sensor configuration served to the guest.
    pub(crate) fn set_config(&mut self, config: ThermalConfig) {
        let structure_changed = self.config.sensors.len() != config.sensors.len()
            || self
                .config
                .sensors
                .iter()
                .zip(&config.sensors)
                .any(|(a, b)| {
                    a.id != b.id
                        || a.name != b.name
                        || a.warning_c != b.warning_c
                        || a.critical_c != b.critical_c
                });
        self.config = config;
        if structure_changed {
            self.sdr_last_add_ts = self.sdr_last_add_ts.wrapping_add(1).max(1);
            self.bump_reservation();
        }
    }

    /// Handle one guest IPMI request and return `(completion_code, response_data)`.
    pub(crate) fn handle(&mut self, netfn_lun: u8, cmd: u8, data: &[u8]) -> (u8, Vec<u8>) {
        let netfn = netfn_lun >> 2;
        match (netfn, cmd) {
            // --- Chassis (0x00) ---
            (NETFN_CHASSIS, 0x01) => (CC_OK, vec![0x01, 0x00, 0x00]), // Power on

            // --- App (0x06) ---
            (NETFN_APP, 0x01) => self.get_device_id(),
            (NETFN_APP, 0x04) => (CC_OK, vec![0x55, 0x00]), // Self test passed
            (NETFN_APP, 0x08 | 0x37) => (CC_OK, self.uuid.to_vec()),
            (NETFN_APP, 0x2E) => {
                let Some(&val) = data.first() else {
                    return (CC_REQ_DATA_LEN_INVALID, Vec::new());
                };
                self.bmc_global_enables = val;
                (CC_OK, Vec::new())
            }
            (NETFN_APP, 0x2F) => (CC_OK, vec![self.bmc_global_enables]),
            (NETFN_APP, 0x31) => (CC_OK, vec![0x00]), // Get Message Flags
            (NETFN_APP, 0x42) => Self::get_channel_info(data),

            // --- Sensor / Event (0x04) ---
            (NETFN_SENSOR_EVENT, 0x20) => self.get_device_sdr_info(data),
            (NETFN_SENSOR_EVENT, 0x21) | (NETFN_STORAGE, 0x23) => self.get_sdr(data),
            (NETFN_SENSOR_EVENT | NETFN_STORAGE, 0x22) => self.reserve_sdr(),
            (NETFN_SENSOR_EVENT, 0x27) => self.get_sensor_thresholds(data),
            (NETFN_SENSOR_EVENT, 0x2B) => self.get_sensor_event_status(data),
            (NETFN_SENSOR_EVENT, 0x2D) => self.get_sensor_reading(data),

            // --- Storage (0x0A) ---
            (NETFN_STORAGE, 0x20) => self.get_sdr_repo_info(),
            (NETFN_STORAGE, 0x40) => Self::get_sel_info(),

            _ => (CC_INVALID_CMD, Vec::new()),
        }
    }

    fn bump_reservation(&mut self) {
        self.sdr_reservation_id = self.sdr_reservation_id.wrapping_add(1);
        if self.sdr_reservation_id == 0 {
            self.sdr_reservation_id = 1;
        }
    }

    fn sensor_by_num(&self, sensor_num: u8) -> Option<&ThermalSensor> {
        if !self.config.enabled || sensor_num == 0 {
            return None;
        }
        self.config.sensors.get(usize::from(sensor_num - 1))
    }

    fn get_device_id(&self) -> (u8, Vec<u8>) {
        // IPMI 2.0 Table 20-2 Get Device ID response (15 bytes).
        let dev_rev = if self.config.enabled && !self.config.sensors.is_empty() {
            0x81 // bit 7: device provides Device SDRs; rev 1
        } else {
            0x01
        };
        (
            CC_OK,
            vec![
                0x20, // Device ID
                dev_rev, 0x01, // Firmware Rev 1 (normal operation, major 1)
                0x00, // Firmware Rev 2 (minor 00)
                0x02, // IPMI Version 2.0 (BCD nibbles swapped: 0x02 = 2.0)
                0x03, // Additional Device Support: Sensor Device (0x01) + SDR Repository (0x02)
                0x00, 0x00, 0x00, // Manufacturer ID (unspecified)
                0x54, 0x4C, // Product ID ("TL")
                0x00, 0x00, 0x00, 0x01, // Aux Firmware Revision
            ],
        )
    }

    fn get_channel_info(data: &[u8]) -> (u8, Vec<u8>) {
        let Some(&ch) = data.first() else {
            return (CC_REQ_DATA_LEN_INVALID, Vec::new());
        };
        let channel = if ch == 0x0E { 0x0F } else { ch & 0x0F };
        if channel != 0x0F {
            return (CC_NOT_PRESENT, Vec::new());
        }
        // System Interface channel (0x0F), Medium = System Interface (0x0C), Protocol = IPMB/KCS (0x01).
        (
            CC_OK,
            vec![0x0F, 0x0C, 0x01, 0x00, 0x00, 0x00, 0xF2, 0x1B, 0x00],
        )
    }

    fn get_device_sdr_info(&self, data: &[u8]) -> (u8, Vec<u8>) {
        let count = if self.config.enabled {
            u8::try_from(self.config.sensors.len()).unwrap_or(0)
        } else {
            0
        };
        let want_sdr_count = data.first().copied().unwrap_or(0) & 0x01 == 0x01;
        // Flags: static sensors (bit 7 = 0), LUN 0 has sensors (bit 0 = 1 if count > 0).
        let flags = u8::from(count > 0);
        let mut resp = vec![count, flags];
        if want_sdr_count {
            resp.extend_from_slice(&self.sdr_last_add_ts.to_le_bytes());
        }
        (CC_OK, resp)
    }

    fn get_sdr_repo_info(&self) -> (u8, Vec<u8>) {
        let count = if self.config.enabled {
            u16::try_from(self.config.sensors.len()).unwrap_or(0)
        } else {
            0
        };
        let mut resp = Vec::with_capacity(14);
        resp.push(0x51); // SDR Version 1.5
        resp.extend_from_slice(&count.to_le_bytes());
        resp.extend_from_slice(&0u16.to_le_bytes()); // Free space
        resp.extend_from_slice(&self.sdr_last_add_ts.to_le_bytes());
        resp.extend_from_slice(&0u32.to_le_bytes()); // Last erase ts
        resp.push(0x02); // Op support: Reserve SDR Repository supported
        (CC_OK, resp)
    }

    fn reserve_sdr(&mut self) -> (u8, Vec<u8>) {
        self.bump_reservation();
        (CC_OK, self.sdr_reservation_id.to_le_bytes().to_vec())
    }

    fn get_sdr(&self, data: &[u8]) -> (u8, Vec<u8>) {
        if data.len() < 6 {
            return (CC_REQ_DATA_LEN_INVALID, Vec::new());
        }
        let res_id = u16::from_le_bytes([data[0], data[1]]);
        let rec_id = u16::from_le_bytes([data[2], data[3]]);
        let offset = usize::from(data[4]);
        let bytes_to_read = data[5];

        if offset > 0 && res_id != self.sdr_reservation_id {
            return (CC_RESERVATION_CANCELLED, Vec::new());
        }
        if !self.config.enabled || self.config.sensors.is_empty() {
            return (CC_NOT_PRESENT, Vec::new());
        }

        let idx = usize::from(rec_id);
        let Some(sensor) = self.config.sensors.get(idx) else {
            return (CC_NOT_PRESENT, Vec::new());
        };
        let sensor_num = u8::try_from(idx + 1).unwrap_or(1);
        let record = build_full_sensor_sdr(rec_id, sensor_num, sensor);
        if offset >= record.len() {
            return (CC_PARAM_OUT_OF_RANGE, Vec::new());
        }

        let remaining = record.len() - offset;
        let count = if bytes_to_read == 0xFF {
            remaining
        } else {
            remaining.min(usize::from(bytes_to_read))
        };
        let next_id: u16 = if idx + 1 < self.config.sensors.len() {
            u16::try_from(idx + 1).unwrap_or(0xFFFF)
        } else {
            0xFFFF
        };

        let mut resp = Vec::with_capacity(2 + count);
        resp.extend_from_slice(&next_id.to_le_bytes());
        resp.extend_from_slice(&record[offset..offset + count]);
        (CC_OK, resp)
    }

    fn get_sensor_reading(&self, data: &[u8]) -> (u8, Vec<u8>) {
        let Some(&sensor_num) = data.first() else {
            return (CC_REQ_DATA_LEN_INVALID, Vec::new());
        };
        let Some(sensor) = self.sensor_by_num(sensor_num) else {
            return (CC_NOT_PRESENT, Vec::new());
        };
        if sensor.fault {
            // Bit 6: scanning enabled; bit 5: reading/state unavailable.
            return (CC_OK, vec![0x00, 0x60, 0x00, 0x00]);
        }
        let raw = encode_temp_i8(sensor.temperature_c);
        let thresholds = threshold_state_mask(sensor);
        // Bit 6: scanning enabled, bit 5: 0 (reading available).
        (CC_OK, vec![raw, 0x40, thresholds, 0x00])
    }

    fn get_sensor_thresholds(&self, data: &[u8]) -> (u8, Vec<u8>) {
        let Some(&sensor_num) = data.first() else {
            return (CC_REQ_DATA_LEN_INVALID, Vec::new());
        };
        let Some(sensor) = self.sensor_by_num(sensor_num) else {
            return (CC_NOT_PRESENT, Vec::new());
        };
        let mut readable_mask = 0u8;
        let unc = match sensor.warning_c {
            Some(v) => {
                readable_mask |= 0x08;
                encode_temp_i8(v)
            }
            None => 0x7F,
        };
        let ucr = match sensor.critical_c {
            Some(v) => {
                readable_mask |= 0x10;
                encode_temp_i8(v)
            }
            None => 0x7F,
        };
        // [readable_mask, lnc, lcr, lnr, unc, ucr, unr]
        (CC_OK, vec![readable_mask, 0x80, 0x80, 0x80, unc, ucr, 0x7F])
    }

    fn get_sensor_event_status(&self, data: &[u8]) -> (u8, Vec<u8>) {
        let Some(&sensor_num) = data.first() else {
            return (CC_REQ_DATA_LEN_INVALID, Vec::new());
        };
        let Some(sensor) = self.sensor_by_num(sensor_num) else {
            return (CC_NOT_PRESENT, Vec::new());
        };
        if sensor.fault {
            return (CC_OK, vec![0x60, 0x00, 0x00, 0x00, 0x00]);
        }
        let mut assert_lo = 0u8;
        let mut assert_hi = 0u8;
        if sensor.warning_c.is_some_and(|w| sensor.temperature_c >= w) {
            assert_lo |= 0x80; // Bit 7: UNC going high
        }
        if sensor.critical_c.is_some_and(|c| sensor.temperature_c >= c) {
            assert_hi |= 0x02; // Bit 9: UCR going high
        }
        // Bit 7: event msgs enabled, bit 6: scanning enabled.
        (CC_OK, vec![0xC0, assert_lo, assert_hi, 0x00, 0x00])
    }

    fn get_sel_info() -> (u8, Vec<u8>) {
        // Empty SEL v1.5 so `ipmitool` / `ipmidrv.sys` probes succeed cleanly.
        (
            CC_OK,
            vec![
                0x51, // SEL version 1.5
                0x00, 0x00, // 0 entries
                0x00, 0x00, // Free space
                0x00, 0x00, 0x00, 0x00, // Last addition ts
                0x00, 0x00, 0x00, 0x00, // Last erase ts
                0x00, // Op support
            ],
        )
    }
}

/// Encode Celsius (`-128..=127`) as signed 8-bit 2's-complement IPMI sensor raw byte.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "value is explicitly clamped to i8::MIN..=i8::MAX before casting to i8/u8"
)]
pub(crate) fn encode_temp_i8(temp_c: f32) -> u8 {
    let clamped = temp_c.round().clamp(-128.0, 127.0) as i8;
    clamped as u8
}

/// IPMI Table 35-14 `Get Sensor Reading` threshold comparison status byte.
fn threshold_state_mask(sensor: &ThermalSensor) -> u8 {
    let mut mask = 0u8;
    if sensor.warning_c.is_some_and(|w| sensor.temperature_c >= w) {
        mask |= 0x08; // Bit 3: at or above Upper Non-Critical (UNC)
    }
    if sensor.critical_c.is_some_and(|c| sensor.temperature_c >= c) {
        mask |= 0x10; // Bit 4: at or above Upper Critical (UCR)
    }
    mask
}

/// Choose a sensible IPMI Entity ID based on sensor id prefix.
fn entity_id_for_sensor(id: &str) -> u8 {
    if id.starts_with("cpu") || id.starts_with("core") || id.starts_with("pkg") {
        0x03 // Processor
    } else if id.starts_with("psu") || id.starts_with("power") {
        0x0A // Power Supply
    } else if id.starts_with("exhaust") || id.starts_with("intake") || id.starts_with("chassis") {
        0x17 // System Chassis
    } else if id.starts_with("gpu") {
        0x0B // Add-in Card
    } else if id.starts_with("nvme") || id.starts_with("disk") || id.starts_with("ssd") {
        0x04 // Disk or Disk Bay
    } else {
        0x07 // System Board
    }
}

/// Build an IPMI 2.0 Full Sensor Record (SDR Type `0x01`, Table 43-1).
pub(crate) fn build_full_sensor_sdr(
    record_id: u16,
    sensor_num: u8,
    sensor: &ThermalSensor,
) -> Vec<u8> {
    let name_bytes = sensor.name.as_bytes();
    let id_len = name_bytes.len().min(16);
    let record_len = u8::try_from(43 + id_len).unwrap_or(43);

    let mut readable_mask = 0u8;
    let mut upper_mask: u16 = 0;
    let mut assert_mask: u16 = 0;
    if sensor.warning_c.is_some() {
        readable_mask |= 0x08; // UNC readable
        upper_mask |= 0x1000; // Bit 12: UNC readable
        assert_mask |= 0x0080; // Bit 7: UNC going high
    }
    if sensor.critical_c.is_some() {
        readable_mask |= 0x10; // UCR readable
        upper_mask |= 0x2000; // Bit 13: UCR readable
        assert_mask |= 0x0200; // Bit 9: UCR going high
    }
    let deassert_and_upper = upper_mask | assert_mask;
    let unc = sensor.warning_c.map_or(0x7F, encode_temp_i8);
    let ucr = sensor.critical_c.map_or(0x7F, encode_temp_i8);

    let mut rec = Vec::with_capacity(48 + id_len);
    // Header (bytes 0..5)
    rec.extend_from_slice(&record_id.to_le_bytes()); // 0..2 Record ID
    rec.push(0x51); // 2: SDR Version 1.5
    rec.push(0x01); // 3: Full Sensor Record
    rec.push(record_len); // 4: Record Length (bytes after byte 4)
    // Key bytes (bytes 5..8)
    rec.push(0x20); // 5: Sensor Owner ID (BMC)
    rec.push(0x00); // 6: Sensor Owner LUN
    rec.push(sensor_num); // 7: Sensor Number
    // Body (bytes 8..48)
    rec.push(entity_id_for_sensor(&sensor.id)); // 8: Entity ID
    rec.push(sensor_num); // 9: Entity Instance
    rec.push(0x7F); // 10: Sensor Initialization
    rec.push(0x44); // 11: Capabilities: auto re-arm + thresholds readable
    rec.push(0x01); // 12: Sensor Type = Temperature
    rec.push(0x01); // 13: Event/Reading Type = Threshold
    rec.extend_from_slice(&assert_mask.to_le_bytes()); // 14..16 Assertion Event / Lower Thr Mask
    rec.extend_from_slice(&deassert_and_upper.to_le_bytes()); // 16..18 Deassertion / Upper Thr Mask
    rec.push(readable_mask); // 18: Readable Threshold Mask
    rec.push(0x00); // 19: Settable Threshold Mask (managed by host)
    rec.push(0x80); // 20: Units 1: 2's complement signed (0b10 << 6)
    rec.push(0x01); // 21: Units 2: degrees C
    rec.push(0x00); // 22: Units 3: none
    rec.push(0x00); // 23: Linearization = linear
    rec.push(0x01); // 24: M (LS 8 bits) = 1
    rec.push(0x00); // 25: M (MS 2 bits) | Tolerance
    rec.push(0x00); // 26: B (LS 8 bits) = 0
    rec.push(0x00); // 27: B (MS 2 bits) | Accuracy LS
    rec.push(0x00); // 28: Accuracy MS | exp | direction
    rec.push(0x00); // 29: R exp (0) | B exp (0)
    rec.push(0x01); // 30: Analog characteristics: nominal reading specified
    rec.push(encode_temp_i8(40.0)); // 31: Nominal Reading (+40°C)
    rec.push(encode_temp_i8(85.0)); // 32: Normal Max (+85°C)
    rec.push(encode_temp_i8(10.0)); // 33: Normal Min (+10°C)
    rec.push(0x7F); // 34: Sensor Max (+127°C)
    rec.push(0x80); // 35: Sensor Min (-128°C)
    rec.push(0x7F); // 36: Upper Non-Recoverable
    rec.push(ucr); // 37: Upper Critical
    rec.push(unc); // 38: Upper Non-Critical
    rec.push(0x80); // 39: Lower Non-Recoverable
    rec.push(0x80); // 40: Lower Critical
    rec.push(0x80); // 41: Lower Non-Critical
    rec.push(0x02); // 42: Positive-going Hysteresis (2°C)
    rec.push(0x02); // 43: Negative-going Hysteresis (2°C)
    rec.push(0x00); // 44: Reserved
    rec.push(0x00); // 45: Reserved
    rec.push(0x00); // 46: OEM
    rec.push(0xC0 | u8::try_from(id_len).unwrap_or(0)); // 47: ID String Type (8-bit ASCII) + len
    rec.extend_from_slice(&name_bytes[..id_len]); // 48..: ID String
    rec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_and_sdr_enumeration_follow_ipmi_v2() {
        let mut bmc = VirtualBmc::new(ThermalConfig::default_enabled(), uuid::Uuid::nil());

        let (cc, dev) = bmc.handle(NETFN_APP << 2, 0x01, &[]);
        assert_eq!(cc, CC_OK);
        assert_eq!(dev.len(), 15);
        assert_eq!(dev[4], 0x02); // IPMI 2.0

        let (cc, repo) = bmc.handle(NETFN_STORAGE << 2, 0x20, &[]);
        assert_eq!(cc, CC_OK);
        assert_eq!(repo[0], 0x51);
        assert_eq!(u16::from_le_bytes([repo[1], repo[2]]), 3);

        // Reserve & walk all 3 SDR records.
        let (cc, res) = bmc.handle(NETFN_STORAGE << 2, 0x22, &[]);
        assert_eq!(cc, CC_OK);
        let mut rec_id = 0u16;
        let mut names = Vec::new();
        while rec_id != 0xFFFF {
            let req = [
                res[0],
                res[1],
                rec_id.to_le_bytes()[0],
                rec_id.to_le_bytes()[1],
                0,
                0xFF,
            ];
            let (cc, data) = bmc.handle(NETFN_STORAGE << 2, 0x23, &req);
            assert_eq!(cc, CC_OK);
            rec_id = u16::from_le_bytes([data[0], data[1]]);
            let sdr = &data[2..];
            assert_eq!(sdr[3], 0x01); // Full Sensor Record
            assert_eq!(usize::from(sdr[4]) + 5, sdr.len());
            let id_len = usize::from(sdr[47] & 0x1F);
            let name = std::str::from_utf8(&sdr[48..48 + id_len]).unwrap();
            names.push(name.to_owned());
        }
        assert_eq!(names, vec!["CPU Temp", "System Ambient", "Chassis Exhaust"]);
    }

    #[test]
    fn live_temperature_thresholds_and_fault_readings() {
        let mut cfg = ThermalConfig::default_enabled();
        cfg.sensors[0].temperature_c = 97.0; // Exceeds both 80°C warn and 95°C crit
        cfg.sensors[1].temperature_c = -10.0; // Negative 2's complement
        cfg.sensors[2].fault = true;
        let mut bmc = VirtualBmc::new(cfg, uuid::Uuid::nil());

        let (cc, r1) = bmc.handle(NETFN_SENSOR_EVENT << 2, 0x2D, &[1]);
        assert_eq!(cc, CC_OK);
        assert_eq!(r1[0] as i8, 97);
        assert_eq!(r1[1], 0x40); // available
        assert_eq!(r1[2], 0x18); // UNC + UCR asserted

        let (cc, r2) = bmc.handle(NETFN_SENSOR_EVENT << 2, 0x2D, &[2]);
        assert_eq!(cc, CC_OK);
        assert_eq!(r2[0] as i8, -10);
        assert_eq!(r2[2], 0x00);

        let (cc, r3) = bmc.handle(NETFN_SENSOR_EVENT << 2, 0x2D, &[3]);
        assert_eq!(cc, CC_OK);
        assert_eq!(r3[1], 0x60); // unavailable / fault

        let (cc, thr) = bmc.handle(NETFN_SENSOR_EVENT << 2, 0x27, &[1]);
        assert_eq!(cc, CC_OK);
        assert_eq!(thr[0], 0x18); // UNC + UCR readable
        assert_eq!(thr[4] as i8, 80);
        assert_eq!(thr[5] as i8, 95);
    }
}
