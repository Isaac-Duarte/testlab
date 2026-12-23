//! Virtual machine ACPI battery and AC adapter contracts, presets, and validation.
//!
//! Testlab exposes a virtual ACPI Control Method Battery (`PNP0C0A`) and AC Adapter
//! (`ACPI0003`) to KVM guests (Linux and Windows) via a custom ACPI SSDT implementing `_BIX`
//! (extended battery information & health), `_BST` (live charge/rate/voltage), `_PSR` (AC online
//! status), and `_STA` (present/absent status):
//!
//! * **Linux guests:** the inbox `acpi` battery & AC drivers expose `/sys/class/power_supply/BAT0`
//!   and `/sys/class/power_supply/AC0`, feeding UPower, desktop power indicators, and power-profile
//!   daemons automatically.
//! * **Windows guests:** Windows' inbox `CmBatt.sys` and `acpi.sys` bind automatically (including
//!   with UEFI Secure Boot enabled), exposing the battery to the taskbar icon, Win32
//!   `GetSystemPowerStatus`, `powercfg /batteryreport`, and WMI (`Win32_Battery`).
//!
//! Once the virtual battery hardware is attached to a machine, charge level, AC adapter state,
//! charging/discharging rate, voltage, wear/health (`full_charge_capacity_mwh`), cycle count, and
//! battery presence update live without rebooting the guest and work even when the VM network is
//! offline or isolated.

use std::fmt;

use uuid::Uuid;

use crate::{LabError, LabResult};

/// Minimum state-of-charge percentage (`0.0%`).
pub const MIN_CHARGE_PERCENT: f32 = 0.0;

/// Maximum state-of-charge percentage (`100.0%`).
pub const MAX_CHARGE_PERCENT: f32 = 100.0;

/// Minimum battery health percentage accepted by the `health_percent` helper (`1.0%`).
pub const MIN_HEALTH_PERCENT: f32 = 1.0;

/// Maximum battery health percentage accepted by the `health_percent` helper (`150.0%`).
pub const MAX_HEALTH_PERCENT: f32 = 150.0;

/// Maximum charge/discharge power rate in milliwatts (`500 W`).
pub const MAX_RATE_MW: u32 = 500_000;

/// Minimum design or full-charge battery capacity in milliwatt-hours (`100 mWh`).
pub const MIN_CAPACITY_MWH: u32 = 100;

/// Maximum design or full-charge battery capacity in milliwatt-hours (`1,000 Wh`).
pub const MAX_CAPACITY_MWH: u32 = 1_000_000;

/// Maximum battery charge cycle count.
pub const MAX_CYCLE_COUNT: u32 = 100_000;

/// Minimum battery voltage in millivolts when present (`1.0 V`).
pub const MIN_VOLTAGE_MV: u32 = 1_000;

/// Maximum battery voltage in millivolts (`60.0 V`).
pub const MAX_VOLTAGE_MV: u32 = 60_000;

/// Maximum printable ASCII length for ACPI `_BIX` metadata strings (`model`, `serial`,
/// `chemistry`, `oem`).
pub const MAX_META_STR_LEN: usize = 32;

/// Default nominal battery design capacity (`60 Wh`).
pub const DEFAULT_DESIGN_CAPACITY_MWH: u32 = 60_000;

/// Default nominal battery design voltage (`11.4 V`, typical 3-cell Li-ion pack).
pub const DEFAULT_DESIGN_VOLTAGE_MV: u32 = 11_400;

/// Default full-charge terminal voltage (`12.54 V`).
pub const DEFAULT_FULL_VOLTAGE_MV: u32 = 12_540;

api_type! {
    /// Operational battery state reported via ACPI `_BST`.
    #[derive(Copy, Eq, Hash, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum BatteryState {
        /// Battery is at full charge on AC power.
        #[default]
        Full,
        /// Battery is actively charging from AC power.
        Charging,
        /// Battery is actively discharging under system load.
        Discharging,
        /// Connected to AC power without charging or discharging (or battery removed).
        NotCharging,
        /// Battery is critically low (sets ACPI `_BST` critical energy bit).
        Critical,
    }

    /// Persistent virtual ACPI battery and AC adapter configuration for a machine.
    #[serde(default)]
    pub struct BatteryConfig {
        /// Whether virtual ACPI battery and AC adapter hardware is attached to this machine.
        pub enabled: bool,
        /// Whether the virtual AC adapter (`ACPI0003` `_PSR`) is plugged in.
        pub ac_online: bool,
        /// Whether a battery pack is physically inserted (`PNP0C0A` `_STA` battery present bit).
        pub present: bool,
        /// Current state of charge as a percentage (`0.0..=100.0`).
        pub charge_percent: f32,
        /// Operational battery state reported via ACPI `_BST`.
        pub state: BatteryState,
        /// Instantaneous charge or discharge power rate in milliwatts (`0..=500_000`).
        pub rate_mw: u32,
        /// Original factory design capacity in milliwatt-hours (`100..=1_000_000`).
        pub design_capacity_mwh: u32,
        /// Current full-charge capacity in milliwatt-hours (`100..=1_000_000`), controlling battery
        /// health/wear (`health_percent = full_charge_capacity_mwh / design_capacity_mwh * 100`).
        pub full_charge_capacity_mwh: u32,
        /// Cumulative charge/discharge cycle count reported in ACPI `_BIX` (`0..=100_000`).
        pub cycle_count: u32,
        /// Nominal design voltage in millivolts (`1_000..=60_000`).
        pub design_voltage_mv: u32,
        /// Current terminal voltage in millivolts (`1_000..=60_000` when present, or `0` when absent).
        pub voltage_mv: u32,
        /// Low-battery warning threshold percentage (`0..=100`, `>= low_percent`).
        pub warning_percent: u8,
        /// Critical low-battery threshold percentage (`0..=100`, `<= warning_percent`).
        pub low_percent: u8,
        /// Battery model identifier exported in ACPI `_BIX` (1-32 printable ASCII chars).
        pub model: String,
        /// Battery serial number exported in ACPI `_BIX` (1-32 printable ASCII chars).
        pub serial: String,
        /// Battery chemistry type exported in ACPI `_BIX` (e.g. `"LION"`, 1-32 printable ASCII chars).
        pub chemistry: String,
        /// OEM / manufacturer name exported in ACPI `_BIX` (1-32 printable ASCII chars).
        pub oem: String,
    }

    /// Ready-made virtual battery test profile (e.g. `healthy_ac`, `discharging`, `degraded`).
    pub struct BatteryPreset {
        /// Stable slug identifier, e.g. `"degraded"`.
        pub id: String,
        /// Short display label, e.g. `"Degraded health"`.
        pub label: String,
        /// Compact summary of key battery values, e.g. `"65% discharging, 58% health, 920 cycles"`.
        pub summary: String,
        /// Full battery configuration applied by this preset.
        pub config: BatteryConfig,
    }

    /// Bounds enforced on virtual battery configurations.
    pub struct BatteryLimits {
        pub min_charge_percent: f32,
        pub max_charge_percent: f32,
        pub min_health_percent: f32,
        pub max_health_percent: f32,
        pub max_rate_mw: u32,
        pub min_capacity_mwh: u32,
        pub max_capacity_mwh: u32,
        pub max_cycle_count: u32,
        pub min_voltage_mv: u32,
        pub max_voltage_mv: u32,
        pub max_string_len: u32,
    }

    /// `GET /api/battery-presets`: built-in presets, bounds, and cluster capability status.
    pub struct BatteryOptions {
        pub presets: Vec<BatteryPreset>,
        pub limits: BatteryLimits,
        /// Whether at least one online compute node supports virtual battery emulation.
        pub available: bool,
        /// Explanation when `available` is `false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub reason: Option<String>,
    }

    /// `PUT /api/machines/{id}/battery`: replace a machine's virtual battery configuration.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct SetBatteryRequest {
        /// Enable or disable virtual battery hardware. Defaults to `true` when `preset` or any
        /// battery field is provided, and inherits the current state otherwise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub enabled: Option<bool>,
        /// Built-in preset ID applied as the starting state before any explicit field overrides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preset: Option<String>,
        /// Override AC adapter online state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ac_online: Option<bool>,
        /// Override whether the battery pack is physically inserted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub present: Option<bool>,
        /// Override state-of-charge percentage (`0.0..=100.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub charge_percent: Option<f32>,
        /// Override operational charge/discharge state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub state: Option<BatteryState>,
        /// Override instantaneous power rate in milliwatts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub rate_mw: Option<u32>,
        /// Override factory design capacity in milliwatt-hours.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub design_capacity_mwh: Option<u32>,
        /// Override full-charge capacity in milliwatt-hours (mutually exclusive with `health_percent`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub full_charge_capacity_mwh: Option<u32>,
        /// Convenience helper (`1.0..=150.0`) that sets `full_charge_capacity_mwh` as a percentage
        /// of `design_capacity_mwh` (mutually exclusive with `full_charge_capacity_mwh`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub health_percent: Option<f32>,
        /// Override cumulative charge cycle count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub cycle_count: Option<u32>,
        /// Override nominal design voltage in millivolts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub design_voltage_mv: Option<u32>,
        /// Override current terminal voltage in millivolts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub voltage_mv: Option<u32>,
        /// Override warning threshold percentage (`0..=100`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub warning_percent: Option<u8>,
        /// Override low/critical threshold percentage (`0..=100`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub low_percent: Option<u8>,
        /// Override ACPI `_BIX` model identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub model: Option<String>,
        /// Override ACPI `_BIX` serial number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub serial: Option<String>,
        /// Override ACPI `_BIX` chemistry string (e.g. `"LION"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub chemistry: Option<String>,
        /// Override ACPI `_BIX` OEM string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub oem: Option<String>,
    }

    /// `PATCH /api/machines/{id}/battery`: live-update battery state, health, or switch preset.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct PatchBatteryRequest {
        /// Optional preset ID applied before any explicit field overrides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preset: Option<String>,
        /// Update AC adapter online state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub ac_online: Option<bool>,
        /// Update whether the battery pack is physically inserted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub present: Option<bool>,
        /// Update state-of-charge percentage (`0.0..=100.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub charge_percent: Option<f32>,
        /// Update operational charge/discharge state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub state: Option<BatteryState>,
        /// Update instantaneous power rate in milliwatts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub rate_mw: Option<u32>,
        /// Update factory design capacity in milliwatt-hours.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub design_capacity_mwh: Option<u32>,
        /// Update full-charge capacity in milliwatt-hours (mutually exclusive with `health_percent`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub full_charge_capacity_mwh: Option<u32>,
        /// Convenience helper (`1.0..=150.0`) that sets `full_charge_capacity_mwh` as a percentage
        /// of `design_capacity_mwh` (mutually exclusive with `full_charge_capacity_mwh`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub health_percent: Option<f32>,
        /// Update cumulative charge cycle count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub cycle_count: Option<u32>,
        /// Update nominal design voltage in millivolts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub design_voltage_mv: Option<u32>,
        /// Update current terminal voltage in millivolts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub voltage_mv: Option<u32>,
        /// Update warning threshold percentage (`0..=100`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub warning_percent: Option<u8>,
        /// Update low/critical threshold percentage (`0..=100`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub low_percent: Option<u8>,
        /// Update ACPI `_BIX` model identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub model: Option<String>,
        /// Update ACPI `_BIX` serial number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub serial: Option<String>,
        /// Update ACPI `_BIX` chemistry string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub chemistry: Option<String>,
        /// Update ACPI `_BIX` OEM string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub oem: Option<String>,
    }

    /// Response for `GET`/`PUT`/`PATCH /api/machines/{id}/battery`.
    pub struct BatteryStateResponse {
        pub machine_id: Uuid,
        pub config: BatteryConfig,
        /// `true` when the hypervisor currently has the virtual ACPI battery hardware attached.
        pub hardware_attached: bool,
        /// Computed battery health percentage (`full_charge_capacity_mwh / design_capacity_mwh * 100`).
        pub health_percent: f32,
        /// Computed remaining charge capacity in milliwatt-hours (mWh).
        pub remaining_capacity_mwh: u32,
    }
}

impl BatteryState {
    /// Stable lowercase `snake_case` identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Charging => "charging",
            Self::Discharging => "discharging",
            Self::NotCharging => "not_charging",
            Self::Critical => "critical",
        }
    }

    /// ACPI `_BST` field 0 (Battery State) bitmask:
    /// bit 0 (`0x01`) = discharging, bit 1 (`0x02`) = charging, bit 2 (`0x04`) = critical energy.
    #[must_use]
    pub const fn acpi_bst_state(self, ac_online: bool) -> u32 {
        match self {
            Self::Full | Self::NotCharging => 0x00,
            Self::Charging => 0x02,
            Self::Discharging => 0x01,
            Self::Critical => {
                if ac_online {
                    0x04
                } else {
                    0x05
                }
            }
        }
    }
}

impl fmt::Display for BatteryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Default for BatteryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ac_online: true,
            present: true,
            charge_percent: 100.0,
            state: BatteryState::Full,
            rate_mw: 0,
            design_capacity_mwh: DEFAULT_DESIGN_CAPACITY_MWH,
            full_charge_capacity_mwh: DEFAULT_DESIGN_CAPACITY_MWH,
            cycle_count: 12,
            design_voltage_mv: DEFAULT_DESIGN_VOLTAGE_MV,
            voltage_mv: DEFAULT_FULL_VOLTAGE_MV,
            warning_percent: 10,
            low_percent: 5,
            model: "TL-BAT01".into(),
            serial: "TL000001".into(),
            chemistry: "LION".into(),
            oem: "Testlab".into(),
        }
    }
}

impl BatteryConfig {
    /// Disabled virtual battery configuration.
    #[must_use]
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Enabled virtual battery configuration seeded with the default `"healthy_ac"` profile.
    #[must_use]
    pub fn default_enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Battery health percentage (`full_charge_capacity_mwh / design_capacity_mwh * 100`),
    /// rounded to 0.1%.
    #[must_use]
    pub fn health_percent(&self) -> f32 {
        if self.design_capacity_mwh == 0 {
            return 0.0;
        }
        let pct = (f64::from(self.full_charge_capacity_mwh) / f64::from(self.design_capacity_mwh))
            * 100.0;
        let rounded = ((pct * 10.0).round() / 10.0) as f32;
        if rounded == 0.0 { 0.0 } else { rounded }
    }

    /// Remaining energy capacity in milliwatt-hours (`0` when `present == false`).
    #[must_use]
    pub fn remaining_capacity_mwh(&self) -> u32 {
        if !self.present {
            return 0;
        }
        let pct = if self.charge_percent.is_finite() {
            f64::from(self.charge_percent.clamp(0.0, 100.0))
        } else {
            0.0
        };
        ((f64::from(self.full_charge_capacity_mwh) * pct) / 100.0).round() as u32
    }

    /// Warning energy threshold in milliwatt-hours for ACPI `_BIX` (computed against
    /// `full_charge_capacity_mwh` so OS low-battery warnings match the displayed charge percentage
    /// even on degraded packs).
    #[must_use]
    pub fn warning_capacity_mwh(&self) -> u32 {
        let pct = f64::from(self.warning_percent.min(100));
        ((f64::from(self.full_charge_capacity_mwh) * pct) / 100.0).round() as u32
    }

    /// Critical low-battery threshold in milliwatt-hours for ACPI `_BIX` (computed against
    /// `full_charge_capacity_mwh`).
    #[must_use]
    pub fn low_capacity_mwh(&self) -> u32 {
        let pct = f64::from(self.low_percent.min(100));
        ((f64::from(self.full_charge_capacity_mwh) * pct) / 100.0).round() as u32
    }

    /// Validate all fields against ACPI hardware bounds and invariants.
    pub fn validate(&self) -> LabResult<()> {
        let _ = validate_charge_percent(self.charge_percent)?;
        if self.rate_mw > MAX_RATE_MW {
            return Err(LabError::invalid(
                format!("rate_mw must be at most {MAX_RATE_MW} mW"),
                Some("Enter a power rate between 0 and 500000 mW."),
            )
            .on_field("rate_mw"));
        }
        if !(MIN_CAPACITY_MWH..=MAX_CAPACITY_MWH).contains(&self.design_capacity_mwh) {
            return Err(LabError::invalid(
                format!(
                    "design_capacity_mwh must be between {MIN_CAPACITY_MWH} and {MAX_CAPACITY_MWH} mWh"
                ),
                Some("Enter a design capacity between 100 and 1000000 mWh."),
            )
            .on_field("design_capacity_mwh"));
        }
        if !(MIN_CAPACITY_MWH..=MAX_CAPACITY_MWH).contains(&self.full_charge_capacity_mwh) {
            return Err(LabError::invalid(
                format!(
                    "full_charge_capacity_mwh must be between {MIN_CAPACITY_MWH} and {MAX_CAPACITY_MWH} mWh"
                ),
                Some("Enter a full-charge capacity between 100 and 1000000 mWh."),
            )
            .on_field("full_charge_capacity_mwh"));
        }
        let max_full = (u64::from(self.design_capacity_mwh) * 150) / 100;
        if u64::from(self.full_charge_capacity_mwh) > max_full {
            return Err(LabError::invalid(
                format!(
                    "full_charge_capacity_mwh ({}) exceeds 150% of design_capacity_mwh ({})",
                    self.full_charge_capacity_mwh, self.design_capacity_mwh
                ),
                Some("Keep battery health at or below 150% of design capacity."),
            )
            .on_field("full_charge_capacity_mwh"));
        }
        if self.cycle_count > MAX_CYCLE_COUNT {
            return Err(LabError::invalid(
                format!("cycle_count must be at most {MAX_CYCLE_COUNT}"),
                Some("Enter a cycle count between 0 and 100000."),
            )
            .on_field("cycle_count"));
        }
        if !(MIN_VOLTAGE_MV..=MAX_VOLTAGE_MV).contains(&self.design_voltage_mv) {
            return Err(LabError::invalid(
                format!(
                    "design_voltage_mv must be between {MIN_VOLTAGE_MV} and {MAX_VOLTAGE_MV} mV"
                ),
                Some("Enter a design voltage between 1000 and 60000 mV."),
            )
            .on_field("design_voltage_mv"));
        }
        let valid_voltage = if self.present {
            (MIN_VOLTAGE_MV..=MAX_VOLTAGE_MV).contains(&self.voltage_mv)
        } else {
            self.voltage_mv == 0 || (MIN_VOLTAGE_MV..=MAX_VOLTAGE_MV).contains(&self.voltage_mv)
        };
        if !valid_voltage {
            return Err(LabError::invalid(
                format!("voltage_mv must be between {MIN_VOLTAGE_MV} and {MAX_VOLTAGE_MV} mV"),
                Some("Enter a terminal voltage between 1000 and 60000 mV (or 0 when battery is absent)."),
            )
            .on_field("voltage_mv"));
        }
        if self.warning_percent > 100 {
            return Err(LabError::invalid(
                "warning_percent must be between 0 and 100",
                Some("Enter a percentage between 0 and 100."),
            )
            .on_field("warning_percent"));
        }
        if self.low_percent > 100 {
            return Err(LabError::invalid(
                "low_percent must be between 0 and 100",
                Some("Enter a percentage between 0 and 100."),
            )
            .on_field("low_percent"));
        }
        if self.low_percent > self.warning_percent {
            return Err(LabError::invalid(
                format!(
                    "low_percent ({}%) must not exceed warning_percent ({}%)",
                    self.low_percent, self.warning_percent
                ),
                Some("Set low_percent less than or equal to warning_percent."),
            )
            .on_field("low_percent"));
        }
        let _ = validate_meta_str("model", &self.model)?;
        let _ = validate_meta_str("serial", &self.serial)?;
        let _ = validate_meta_str("chemistry", &self.chemistry)?;
        let _ = validate_meta_str("oem", &self.oem)?;
        Ok(())
    }

    /// Compact summary label for audit entries and lists.
    #[must_use]
    pub fn summary(&self) -> String {
        if !self.enabled {
            return "Disabled".into();
        }
        if !self.present {
            return if self.ac_online {
                "No battery (AC online)".into()
            } else {
                "No battery (AC offline)".into()
            };
        }
        let ac = if self.ac_online { ", AC" } else { "" };
        format!(
            "{:.0}% {}{}, {:.0}% health",
            self.charge_percent,
            self.state.as_str().replace('_', " "),
            ac,
            self.health_percent(),
        )
    }
}

impl BatteryStateResponse {
    /// Construct a [`BatteryStateResponse`] with derived `health_percent` and
    /// `remaining_capacity_mwh` computed from `config`.
    #[must_use]
    pub fn from_config(machine_id: Uuid, config: BatteryConfig, hardware_attached: bool) -> Self {
        let health_percent = config.health_percent();
        let remaining_capacity_mwh = config.remaining_capacity_mwh();
        Self {
            machine_id,
            config,
            hardware_attached,
            health_percent,
            remaining_capacity_mwh,
        }
    }
}

impl SetBatteryRequest {
    fn has_field_overrides(&self) -> bool {
        self.ac_online.is_some()
            || self.present.is_some()
            || self.charge_percent.is_some()
            || self.state.is_some()
            || self.rate_mw.is_some()
            || self.design_capacity_mwh.is_some()
            || self.full_charge_capacity_mwh.is_some()
            || self.health_percent.is_some()
            || self.cycle_count.is_some()
            || self.design_voltage_mv.is_some()
            || self.voltage_mv.is_some()
            || self.warning_percent.is_some()
            || self.low_percent.is_some()
            || self.model.is_some()
            || self.serial.is_some()
            || self.chemistry.is_some()
            || self.oem.is_some()
    }

    fn has_config_fields(&self) -> bool {
        self.preset.is_some() || self.has_field_overrides()
    }
}

impl PatchBatteryRequest {
    /// Returns `true` when neither `preset` nor any explicit battery field is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.ac_online.is_none()
            && self.present.is_none()
            && self.charge_percent.is_none()
            && self.state.is_none()
            && self.rate_mw.is_none()
            && self.design_capacity_mwh.is_none()
            && self.full_charge_capacity_mwh.is_none()
            && self.health_percent.is_none()
            && self.cycle_count.is_none()
            && self.design_voltage_mv.is_none()
            && self.voltage_mv.is_none()
            && self.warning_percent.is_none()
            && self.low_percent.is_none()
            && self.model.is_none()
            && self.serial.is_none()
            && self.chemistry.is_none()
            && self.oem.is_none()
    }
}

/// Validation bounds advertised by `GET /api/battery-presets`.
#[must_use]
pub const fn limits() -> BatteryLimits {
    BatteryLimits {
        min_charge_percent: MIN_CHARGE_PERCENT,
        max_charge_percent: MAX_CHARGE_PERCENT,
        min_health_percent: MIN_HEALTH_PERCENT,
        max_health_percent: MAX_HEALTH_PERCENT,
        max_rate_mw: MAX_RATE_MW,
        min_capacity_mwh: MIN_CAPACITY_MWH,
        max_capacity_mwh: MAX_CAPACITY_MWH,
        max_cycle_count: MAX_CYCLE_COUNT,
        min_voltage_mv: MIN_VOLTAGE_MV,
        max_voltage_mv: MAX_VOLTAGE_MV,
        max_string_len: MAX_META_STR_LEN as u32,
    }
}

/// Built-in virtual battery test presets.
#[must_use]
pub fn battery_presets() -> Vec<BatteryPreset> {
    let base = BatteryConfig::default_enabled();
    vec![
        BatteryPreset {
            id: "healthy_ac".into(),
            label: "Healthy on AC".into(),
            summary: "100% full, AC online, 100% health".into(),
            config: base.clone(),
        },
        BatteryPreset {
            id: "discharging".into(),
            label: "Discharging".into(),
            summary: "72% discharging, 15 W draw, 96% health".into(),
            config: BatteryConfig {
                ac_online: false,
                charge_percent: 72.0,
                state: BatteryState::Discharging,
                rate_mw: 15_000,
                full_charge_capacity_mwh: 57_600,
                cycle_count: 48,
                voltage_mv: 11_620,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "charging".into(),
            label: "Charging".into(),
            summary: "45% charging, 35 W input, 98% health".into(),
            config: BatteryConfig {
                ac_online: true,
                charge_percent: 45.0,
                state: BatteryState::Charging,
                rate_mw: 35_000,
                full_charge_capacity_mwh: 58_800,
                cycle_count: 30,
                voltage_mv: 12_200,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "low".into(),
            label: "Low battery".into(),
            summary: "9% discharging, 12 W draw".into(),
            config: BatteryConfig {
                ac_online: false,
                charge_percent: 9.0,
                state: BatteryState::Discharging,
                rate_mw: 12_000,
                full_charge_capacity_mwh: 56_400,
                cycle_count: 120,
                voltage_mv: 10_800,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "critical".into(),
            label: "Critical battery".into(),
            summary: "3% critical, 10 W draw".into(),
            config: BatteryConfig {
                ac_online: false,
                charge_percent: 3.0,
                state: BatteryState::Critical,
                rate_mw: 10_000,
                full_charge_capacity_mwh: 55_200,
                cycle_count: 180,
                voltage_mv: 10_100,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "degraded".into(),
            label: "Degraded health".into(),
            summary: "65% discharging, 58% health, 920 cycles".into(),
            config: BatteryConfig {
                ac_online: false,
                charge_percent: 65.0,
                state: BatteryState::Discharging,
                rate_mw: 14_000,
                full_charge_capacity_mwh: 34_800,
                cycle_count: 920,
                voltage_mv: 11_050,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "worn_out".into(),
            label: "Worn-out battery".into(),
            summary: "40% discharging, 38% health, 1,450 cycles".into(),
            config: BatteryConfig {
                ac_online: false,
                charge_percent: 40.0,
                state: BatteryState::Discharging,
                rate_mw: 16_000,
                full_charge_capacity_mwh: 22_800,
                cycle_count: 1_450,
                voltage_mv: 10_250,
                ..base.clone()
            },
        },
        BatteryPreset {
            id: "missing".into(),
            label: "No battery (AC only)".into(),
            summary: "AC online, battery removed".into(),
            config: BatteryConfig {
                ac_online: true,
                present: false,
                charge_percent: 0.0,
                state: BatteryState::NotCharging,
                rate_mw: 0,
                cycle_count: 0,
                voltage_mv: 0,
                ..base
            },
        },
    ]
}

/// Look up a built-in virtual battery preset by slug (case-insensitive).
#[must_use]
pub fn find_battery_preset(id: &str) -> Option<BatteryPreset> {
    let key = id.trim().to_ascii_lowercase();
    battery_presets().into_iter().find(|p| p.id == key)
}

/// Alias for [`battery_presets`] matching [`crate::thermal::presets`].
#[must_use]
pub fn presets() -> Vec<BatteryPreset> {
    battery_presets()
}

/// Alias for [`find_battery_preset`] matching [`crate::thermal::preset`].
#[must_use]
pub fn preset(id: &str) -> Option<BatteryPreset> {
    find_battery_preset(id)
}

fn validate_charge_percent(value: f32) -> LabResult<f32> {
    if !value.is_finite() || !(MIN_CHARGE_PERCENT..=MAX_CHARGE_PERCENT).contains(&value) {
        return Err(LabError::invalid(
            format!(
                "charge_percent must be between {MIN_CHARGE_PERCENT}% and {MAX_CHARGE_PERCENT}%"
            ),
            Some("Enter a state-of-charge percentage between 0 and 100."),
        )
        .on_field("charge_percent"));
    }
    let rounded = (value * 10.0).round() / 10.0;
    Ok(if rounded == 0.0 { 0.0 } else { rounded })
}

fn validate_health_percent(value: f32) -> LabResult<f32> {
    if !value.is_finite() || !(MIN_HEALTH_PERCENT..=MAX_HEALTH_PERCENT).contains(&value) {
        return Err(LabError::invalid(
            format!(
                "health_percent must be between {MIN_HEALTH_PERCENT}% and {MAX_HEALTH_PERCENT}%"
            ),
            Some("Enter a battery health percentage between 1 and 150."),
        )
        .on_field("health_percent"));
    }
    let rounded = (value * 10.0).round() / 10.0;
    Ok(if rounded == 0.0 { 0.0 } else { rounded })
}

fn validate_meta_str(field: &str, raw: &str) -> LabResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_META_STR_LEN {
        return Err(LabError::invalid(
            format!("{field} must be 1-{MAX_META_STR_LEN} ASCII characters"),
            Some("Enter 1 to 32 printable ASCII characters."),
        )
        .on_field(field));
    }
    if !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(LabError::invalid(
            format!("{field} '{trimmed}' must contain only printable ASCII characters"),
            Some("Use plain ASCII letters, digits, spaces, or punctuation."),
        )
        .on_field(field));
    }
    Ok(trimmed.to_owned())
}

/// Validate and normalize a [`BatteryConfig`].
///
/// When `enabled` is `false`, returns [`BatteryConfig::disabled()`]. When `enabled` is `true`,
/// trims metadata strings, rounds `charge_percent` to 0.1%, and validates all bounds.
pub fn normalize_config(cfg: &BatteryConfig) -> LabResult<BatteryConfig> {
    if !cfg.enabled {
        return Ok(BatteryConfig::disabled());
    }
    let charge_percent = validate_charge_percent(cfg.charge_percent)?;
    let model = validate_meta_str("model", &cfg.model)?;
    let serial = validate_meta_str("serial", &cfg.serial)?;
    let chemistry = validate_meta_str("chemistry", &cfg.chemistry)?;
    let oem = validate_meta_str("oem", &cfg.oem)?;
    let normalized = BatteryConfig {
        enabled: true,
        ac_online: cfg.ac_online,
        present: cfg.present,
        charge_percent,
        state: cfg.state,
        rate_mw: cfg.rate_mw,
        design_capacity_mwh: cfg.design_capacity_mwh,
        full_charge_capacity_mwh: cfg.full_charge_capacity_mwh,
        cycle_count: cfg.cycle_count,
        design_voltage_mv: cfg.design_voltage_mv,
        voltage_mv: cfg.voltage_mv,
        warning_percent: cfg.warning_percent,
        low_percent: cfg.low_percent,
        model,
        serial,
        chemistry,
        oem,
    };
    normalized.validate()?;
    Ok(normalized)
}

struct FieldOverrides<'a> {
    ac_online: Option<bool>,
    present: Option<bool>,
    charge_percent: Option<f32>,
    state: Option<BatteryState>,
    rate_mw: Option<u32>,
    design_capacity_mwh: Option<u32>,
    full_charge_capacity_mwh: Option<u32>,
    health_percent: Option<f32>,
    cycle_count: Option<u32>,
    design_voltage_mv: Option<u32>,
    voltage_mv: Option<u32>,
    warning_percent: Option<u8>,
    low_percent: Option<u8>,
    model: Option<&'a str>,
    serial: Option<&'a str>,
    chemistry: Option<&'a str>,
    oem: Option<&'a str>,
}

fn apply_overrides(cfg: &mut BatteryConfig, ov: &FieldOverrides<'_>) -> LabResult<()> {
    if ov.full_charge_capacity_mwh.is_some() && ov.health_percent.is_some() {
        return Err(LabError::invalid(
            "specify either 'full_charge_capacity_mwh' or 'health_percent', not both",
            Some("Provide either an absolute full-charge capacity in mWh or a health percentage."),
        )
        .on_field("health_percent"));
    }

    let was_present = cfg.present;
    if let Some(ac) = ov.ac_online {
        cfg.ac_online = ac;
    }
    if let Some(present) = ov.present {
        cfg.present = present;
        if !present {
            if ov.charge_percent.is_none() {
                cfg.charge_percent = 0.0;
            }
            if ov.rate_mw.is_none() {
                cfg.rate_mw = 0;
            }
            if ov.state.is_none() {
                cfg.state = BatteryState::NotCharging;
            }
            if ov.voltage_mv.is_none() {
                cfg.voltage_mv = 0;
            }
        } else if !was_present && cfg.voltage_mv == 0 && ov.voltage_mv.is_none() {
            cfg.voltage_mv = cfg.design_voltage_mv;
        }
    }
    if let Some(charge) = ov.charge_percent {
        cfg.charge_percent = charge;
    }
    if let Some(state) = ov.state {
        cfg.state = state;
    }
    if let Some(rate) = ov.rate_mw {
        cfg.rate_mw = rate;
    }
    if let Some(design_cap) = ov.design_capacity_mwh {
        cfg.design_capacity_mwh = design_cap;
    }
    if let Some(full_cap) = ov.full_charge_capacity_mwh {
        cfg.full_charge_capacity_mwh = full_cap;
    } else if let Some(health) = ov.health_percent {
        let valid_health = validate_health_percent(health)?;
        let max_full = ((u64::from(cfg.design_capacity_mwh) * 150) / 100) as u32;
        let computed = (((f64::from(cfg.design_capacity_mwh) * f64::from(valid_health)) / 100.0)
            .round() as u32)
            .min(max_full);
        if cfg.design_capacity_mwh >= MIN_CAPACITY_MWH && computed < MIN_CAPACITY_MWH {
            return Err(LabError::invalid(
                format!(
                    "health_percent ({valid_health}%) of design_capacity_mwh ({} mWh) produces {computed} mWh, below the {MIN_CAPACITY_MWH} mWh minimum",
                    cfg.design_capacity_mwh
                ),
                Some(
                    "Increase design_capacity_mwh or health_percent so full_charge_capacity_mwh is at least 100 mWh.",
                ),
            )
            .on_field("health_percent"));
        }
        cfg.full_charge_capacity_mwh = computed;
    }
    if let Some(cycles) = ov.cycle_count {
        cfg.cycle_count = cycles;
    }
    if let Some(design_v) = ov.design_voltage_mv {
        cfg.design_voltage_mv = design_v;
    }
    if let Some(v) = ov.voltage_mv {
        cfg.voltage_mv = v;
    } else if cfg.present && cfg.voltage_mv == 0 {
        cfg.voltage_mv = cfg.design_voltage_mv;
    }
    if let Some(warn) = ov.warning_percent {
        cfg.warning_percent = warn;
    }
    if let Some(low) = ov.low_percent {
        cfg.low_percent = low;
    }
    if let Some(model) = ov.model {
        model.clone_into(&mut cfg.model);
    }
    if let Some(serial) = ov.serial {
        serial.clone_into(&mut cfg.serial);
    }
    if let Some(chemistry) = ov.chemistry {
        chemistry.clone_into(&mut cfg.chemistry);
    }
    if let Some(oem) = ov.oem {
        oem.clone_into(&mut cfg.oem);
    }
    Ok(())
}

fn unknown_preset_err(preset_id: &str) -> LabError {
    let names: Vec<String> = battery_presets().into_iter().map(|p| p.id).collect();
    let hint = format!("Available presets: {}.", names.join(", "));
    LabError::invalid(format!("unknown battery preset '{preset_id}'"), Some(&hint))
        .on_field("preset")
}

/// Turn a [`SetBatteryRequest`] into a validated [`BatteryConfig`].
pub fn resolve_set_request(
    current: &BatteryConfig,
    req: &SetBatteryRequest,
) -> LabResult<BatteryConfig> {
    let enabled = req
        .enabled
        .unwrap_or_else(|| req.has_config_fields() || current.enabled);
    if !enabled {
        if req.has_config_fields() {
            return Err(LabError::invalid(
                "cannot pass 'preset' or battery fields while setting enabled=false",
                Some("Omit preset and battery fields when disabling virtual battery emulation."),
            ));
        }
        return Ok(BatteryConfig::disabled());
    }

    let mut next = if let Some(preset_id) = &req.preset {
        find_battery_preset(preset_id)
            .ok_or_else(|| unknown_preset_err(preset_id))?
            .config
    } else if current.enabled {
        current.clone()
    } else {
        BatteryConfig::default_enabled()
    };
    next.enabled = true;

    apply_overrides(
        &mut next,
        &FieldOverrides {
            ac_online: req.ac_online,
            present: req.present,
            charge_percent: req.charge_percent,
            state: req.state,
            rate_mw: req.rate_mw,
            design_capacity_mwh: req.design_capacity_mwh,
            full_charge_capacity_mwh: req.full_charge_capacity_mwh,
            health_percent: req.health_percent,
            cycle_count: req.cycle_count,
            design_voltage_mv: req.design_voltage_mv,
            voltage_mv: req.voltage_mv,
            warning_percent: req.warning_percent,
            low_percent: req.low_percent,
            model: req.model.as_deref(),
            serial: req.serial.as_deref(),
            chemistry: req.chemistry.as_deref(),
            oem: req.oem.as_deref(),
        },
    )?;

    normalize_config(&next)
}

/// Apply a [`PatchBatteryRequest`] onto an already-enabled [`BatteryConfig`].
pub fn apply_patch(current: &BatteryConfig, req: &PatchBatteryRequest) -> LabResult<BatteryConfig> {
    if !current.enabled {
        return Err(LabError::invalid(
            "virtual battery emulation is not enabled on this machine",
            Some(
                "Enable battery emulation first (PUT /api/machines/{id}/battery with enabled=true).",
            ),
        ));
    }
    if req.is_empty() {
        return Err(LabError::invalid(
            "specify a 'preset' or at least one battery field to update",
            None,
        ));
    }

    let mut next = if let Some(preset_id) = &req.preset {
        find_battery_preset(preset_id)
            .ok_or_else(|| unknown_preset_err(preset_id))?
            .config
    } else {
        current.clone()
    };
    next.enabled = true;

    apply_overrides(
        &mut next,
        &FieldOverrides {
            ac_online: req.ac_online,
            present: req.present,
            charge_percent: req.charge_percent,
            state: req.state,
            rate_mw: req.rate_mw,
            design_capacity_mwh: req.design_capacity_mwh,
            full_charge_capacity_mwh: req.full_charge_capacity_mwh,
            health_percent: req.health_percent,
            cycle_count: req.cycle_count,
            design_voltage_mv: req.design_voltage_mv,
            voltage_mv: req.voltage_mv,
            warning_percent: req.warning_percent,
            low_percent: req.low_percent,
            model: req.model.as_deref(),
            serial: req.serial.as_deref(),
            chemistry: req.chemistry.as_deref(),
            oem: req.oem.as_deref(),
        },
    )?;

    normalize_config(&next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_presets_are_valid_and_findable() {
        let all = battery_presets();
        let expected = [
            "healthy_ac",
            "discharging",
            "charging",
            "low",
            "critical",
            "degraded",
            "worn_out",
            "missing",
        ];
        let ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, expected);

        for p in &all {
            assert!(p.config.enabled, "preset {} should be enabled", p.id);
            p.config
                .validate()
                .unwrap_or_else(|e| panic!("preset {} failed validation: {e}", p.id));
            assert_eq!(
                find_battery_preset(&p.id.to_ascii_uppercase())
                    .unwrap()
                    .config,
                p.config
            );
        }

        let degraded = find_battery_preset("degraded").unwrap().config;
        assert_eq!(degraded.health_percent(), 58.0);
        assert_eq!(degraded.cycle_count, 920);

        let worn = find_battery_preset("worn_out").unwrap().config;
        assert_eq!(worn.health_percent(), 38.0);
        assert_eq!(worn.cycle_count, 1_450);
        assert!(worn.voltage_mv < worn.design_voltage_mv);

        let missing = find_battery_preset("missing").unwrap().config;
        assert!(missing.ac_online);
        assert!(!missing.present);
        assert_eq!(missing.remaining_capacity_mwh(), 0);
    }

    #[test]
    fn capacity_and_health_helpers_compute_expected_values() {
        let cfg = BatteryConfig {
            enabled: true,
            charge_percent: 50.0,
            design_capacity_mwh: 60_000,
            full_charge_capacity_mwh: 34_800,
            warning_percent: 10,
            low_percent: 5,
            ..BatteryConfig::default()
        };
        assert_eq!(cfg.health_percent(), 58.0);
        assert_eq!(cfg.remaining_capacity_mwh(), 17_400);
        assert_eq!(cfg.warning_capacity_mwh(), 3_480);
        assert_eq!(cfg.low_capacity_mwh(), 1_740);

        let resp = BatteryStateResponse::from_config(Uuid::nil(), cfg, true);
        assert_eq!(resp.health_percent, 58.0);
        assert_eq!(resp.remaining_capacity_mwh, 17_400);
        assert!(resp.hardware_attached);
    }

    #[test]
    fn serde_defaults_deserialize_cleanly() {
        let empty: BatteryConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, BatteryConfig::disabled());

        let enabled: BatteryConfig = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(enabled, BatteryConfig::default_enabled());
    }

    #[test]
    fn validation_rejects_invalid_bounds_and_strings() {
        let mut cfg = BatteryConfig::default_enabled();
        cfg.charge_percent = 101.0;
        assert!(cfg.validate().is_err());

        cfg.charge_percent = f32::NAN;
        assert!(cfg.validate().is_err());

        cfg = BatteryConfig::default_enabled();
        cfg.warning_percent = 5;
        cfg.low_percent = 10;
        assert!(cfg.validate().is_err());

        cfg = BatteryConfig::default_enabled();
        cfg.full_charge_capacity_mwh = 95_000; // > 150% of 60_000
        assert!(cfg.validate().is_err());

        cfg = BatteryConfig::default_enabled();
        cfg.voltage_mv = 0; // present == true requires voltage >= 1000
        assert!(cfg.validate().is_err());

        cfg = BatteryConfig::default_enabled();
        cfg.model = "A".repeat(MAX_META_STR_LEN + 1);
        assert!(cfg.validate().is_err());

        cfg = BatteryConfig::default_enabled();
        cfg.oem = "Bad\u{00e9}OEM".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn resolve_set_request_handles_presets_overrides_and_disable() {
        let disabled = BatteryConfig::disabled();

        // Enable with preset + health override
        let next = resolve_set_request(
            &disabled,
            &SetBatteryRequest {
                preset: Some("discharging".into()),
                charge_percent: Some(33.34),
                health_percent: Some(75.0),
                cycle_count: Some(500),
                ..SetBatteryRequest::default()
            },
        )
        .unwrap();
        assert!(next.enabled);
        assert!(!next.ac_online);
        assert_eq!(next.state, BatteryState::Discharging);
        assert_eq!(next.charge_percent, 33.3);
        assert_eq!(next.full_charge_capacity_mwh, 45_000);
        assert_eq!(next.health_percent(), 75.0);
        assert_eq!(next.cycle_count, 500);

        // Reject both full_charge_capacity_mwh and health_percent
        assert!(
            resolve_set_request(
                &disabled,
                &SetBatteryRequest {
                    full_charge_capacity_mwh: Some(40_000),
                    health_percent: Some(70.0),
                    ..SetBatteryRequest::default()
                },
            )
            .is_err()
        );

        // Reject preset with enabled=false
        assert!(
            resolve_set_request(
                &next,
                &SetBatteryRequest {
                    enabled: Some(false),
                    preset: Some("low".into()),
                    ..SetBatteryRequest::default()
                },
            )
            .is_err()
        );

        // Clean disable
        let off = resolve_set_request(
            &next,
            &SetBatteryRequest {
                enabled: Some(false),
                ..SetBatteryRequest::default()
            },
        )
        .unwrap();
        assert!(!off.enabled);
    }

    #[test]
    fn apply_patch_updates_live_fields_and_presence_transitions() {
        // Fails when disabled
        assert!(
            apply_patch(
                &BatteryConfig::disabled(),
                &PatchBatteryRequest {
                    charge_percent: Some(50.0),
                    ..PatchBatteryRequest::default()
                },
            )
            .is_err()
        );

        // Fails on empty patch
        assert!(
            apply_patch(
                &BatteryConfig::default_enabled(),
                &PatchBatteryRequest::default()
            )
            .is_err()
        );

        // Apply preset + explicit overrides
        let degraded = apply_patch(
            &BatteryConfig::default_enabled(),
            &PatchBatteryRequest {
                preset: Some("degraded".into()),
                charge_percent: Some(18.0),
                health_percent: Some(50.0),
                ..PatchBatteryRequest::default()
            },
        )
        .unwrap();
        assert_eq!(degraded.charge_percent, 18.0);
        assert_eq!(degraded.full_charge_capacity_mwh, 30_000);
        assert_eq!(degraded.health_percent(), 50.0);
        assert_eq!(degraded.cycle_count, 920);

        // Remove battery, then re-insert battery (voltage restores automatically)
        let removed = apply_patch(
            &degraded,
            &PatchBatteryRequest {
                present: Some(false),
                ac_online: Some(true),
                ..PatchBatteryRequest::default()
            },
        )
        .unwrap();
        assert!(!removed.present);
        assert_eq!(removed.charge_percent, 0.0);
        assert_eq!(removed.voltage_mv, 0);
        assert_eq!(removed.state, BatteryState::NotCharging);

        let reinserted = apply_patch(
            &removed,
            &PatchBatteryRequest {
                present: Some(true),
                charge_percent: Some(80.0),
                ..PatchBatteryRequest::default()
            },
        )
        .unwrap();
        assert!(reinserted.present);
        assert_eq!(reinserted.charge_percent, 80.0);
        assert_eq!(reinserted.voltage_mv, reinserted.design_voltage_mv);
    }

    #[test]
    fn health_percent_handles_odd_design_capacity_and_low_bounds() {
        // Odd design_capacity_mwh at 150.0% health must not fail validate() due to .5 rounding.
        let odd_max = resolve_set_request(
            &BatteryConfig::disabled(),
            &SetBatteryRequest {
                design_capacity_mwh: Some(60_001),
                health_percent: Some(150.0),
                ..SetBatteryRequest::default()
            },
        )
        .unwrap();
        assert_eq!(odd_max.design_capacity_mwh, 60_001);
        assert_eq!(odd_max.full_charge_capacity_mwh, 90_001);
        assert_eq!(odd_max.health_percent(), 150.0);

        // Same odd-capacity case through live PATCH.
        let patched = apply_patch(
            &BatteryConfig::default_enabled(),
            &PatchBatteryRequest {
                design_capacity_mwh: Some(101),
                health_percent: Some(150.0),
                ..PatchBatteryRequest::default()
            },
        )
        .unwrap();
        assert_eq!(patched.full_charge_capacity_mwh, 151);

        // Tiny design_capacity_mwh * health_percent < MIN_CAPACITY_MWH must error instead of
        // silently snapping 1% of 100 mWh up to 100 mWh (100% health).
        let err = resolve_set_request(
            &BatteryConfig::disabled(),
            &SetBatteryRequest {
                design_capacity_mwh: Some(MIN_CAPACITY_MWH),
                health_percent: Some(1.0),
                ..SetBatteryRequest::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid");

        // Exact MIN_CAPACITY_MWH boundary succeeds cleanly.
        let min_ok = resolve_set_request(
            &BatteryConfig::disabled(),
            &SetBatteryRequest {
                design_capacity_mwh: Some(10_000),
                health_percent: Some(1.0),
                ..SetBatteryRequest::default()
            },
        )
        .unwrap();
        assert_eq!(min_ok.full_charge_capacity_mwh, MIN_CAPACITY_MWH);
        assert_eq!(min_ok.health_percent(), 1.0);
    }
}
