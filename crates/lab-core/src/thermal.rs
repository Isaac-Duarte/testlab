//! Virtual machine thermal sensor contracts, presets, and validation.
//!
//! Testlab exposes virtual thermal sensors to KVM guests (Linux and Windows) via an embedded
//! IPMI 2.0 Baseboard Management Controller (`ipmi-bmc-extern` + `isa-ipmi-kcs`):
//!
//! * **Linux guests:** `ipmi_si` + `ipmi_hwmon` automatically expose every virtual sensor under
//!   `/sys/class/hwmon/` and `lm-sensors` (`sensors`), as well as `ipmitool sensor list`.
//! * **Windows guests:** Windows' inbox `ipmidrv.sys` binds automatically to the ACPI `IPI0001`
//!   KCS interface (including with UEFI Secure Boot enabled), exposing sensors to WMI
//!   (`root\wmi` `Microsoft_IPMI`) and `ipmitool`.
//!
//! Once the virtual BMC is attached to a machine, sensor temperatures, thresholds, and fault
//! states update live without rebooting the guest and work even when the VM network is offline
//! or isolated.

use std::collections::HashSet;

use uuid::Uuid;

use crate::{LabError, LabResult};

/// Minimum sensor temperature representable in signed 8-bit 2's-complement IPMI readings (°C).
pub const MIN_TEMP_C: f32 = -128.0;

/// Maximum sensor temperature representable in signed 8-bit 2's-complement IPMI readings (°C).
pub const MAX_TEMP_C: f32 = 127.0;

/// Maximum number of virtual thermal sensors per machine.
pub const MAX_SENSORS: usize = 16;

/// Maximum sensor display name length (IPMI Full Sensor Record Type 01h 16-byte ID string).
pub const MAX_SENSOR_NAME_LEN: usize = 16;

/// Maximum sensor slug identifier length.
pub const MAX_SENSOR_ID_LEN: usize = 32;

api_type! {
    /// A single virtual thermal sensor exposed by a machine's emulated BMC.
    pub struct ThermalSensor {
        /// Stable lowercase slug identifier (`a-z`, `0-9`, `_`, `-`, max 32 chars), e.g. `"cpu"`.
        pub id: String,
        /// Human-readable sensor label exported in the IPMI SDR record (1-16 printable ASCII chars),
        /// e.g. `"CPU Temp"`.
        pub name: String,
        /// Current reading in degrees Celsius (`-128.0..=127.0`).
        pub temperature_c: f32,
        /// Optional Upper Non-Critical (warning) threshold in degrees Celsius.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub warning_c: Option<f32>,
        /// Optional Upper Critical threshold in degrees Celsius (must exceed `warning_c` if both set).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub critical_c: Option<f32>,
        /// When `true`, the sensor reports an unavailable/fault reading to the guest OS.
        #[serde(default)]
        pub fault: bool,
    }

    /// Persistent virtual thermal sensor configuration for a machine.
    #[derive(Default)]
    pub struct ThermalConfig {
        /// Whether virtual thermal BMC hardware is attached to this machine.
        #[serde(default)]
        pub enabled: bool,
        /// Ordered list of virtual thermal sensors exposed to the guest (1-16 when enabled).
        #[serde(default)]
        pub sensors: Vec<ThermalSensor>,
    }

    /// Ready-made thermal test profile (e.g. `normal`, `warm`, `throttling`, `overheat`, `cold`).
    pub struct ThermalPreset {
        /// Stable slug identifier, e.g. `"throttling"`.
        pub id: String,
        /// Short display label, e.g. `"Throttling"`.
        pub label: String,
        /// Compact summary of key temperatures, e.g. `"CPU 92°C, Ambient 44°C"`.
        pub summary: String,
        /// Sensors configured by this preset.
        pub sensors: Vec<ThermalSensor>,
    }

    /// Bounds enforced on virtual thermal sensor configurations.
    pub struct ThermalLimits {
        pub min_temp_c: f32,
        pub max_temp_c: f32,
        pub max_sensors: u32,
        pub max_name_len: u32,
        pub max_id_len: u32,
    }

    /// `GET /api/thermal-presets`: built-in presets, bounds, and cluster capability status.
    pub struct ThermalOptions {
        pub presets: Vec<ThermalPreset>,
        pub limits: ThermalLimits,
        /// Whether at least one online compute node supports virtual thermal sensors.
        pub available: bool,
        /// Explanation when `available` is `false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub reason: Option<String>,
    }

    /// `PUT /api/machines/{id}/thermal`: replace a machine's virtual thermal configuration.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct SetThermalRequest {
        /// Enable or disable virtual thermal hardware. Defaults to `true` when `preset` or
        /// `sensors` is provided, and `false` if both are omitted and `enabled` is `false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub enabled: Option<bool>,
        /// Built-in preset ID (mutually exclusive with `sensors`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preset: Option<String>,
        /// Explicit sensor list (1-16 sensors; mutually exclusive with `preset`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub sensors: Option<Vec<ThermalSensor>>,
    }

    /// Partial live update for one virtual thermal sensor (`PATCH /api/machines/{id}/thermal`).
    #[serde(deny_unknown_fields)]
    pub struct ThermalSensorPatch {
        /// Target sensor `id` (or case-insensitive `name`).
        pub id: String,
        /// Optional replacement display name (1-16 printable ASCII chars).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub name: Option<String>,
        /// New reading in degrees Celsius (`-128.0..=127.0`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub temperature_c: Option<f32>,
        /// New Upper Non-Critical (warning) threshold in degrees Celsius.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub warning_c: Option<f32>,
        /// When `true`, remove the warning threshold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub clear_warning: Option<bool>,
        /// New Upper Critical threshold in degrees Celsius.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub critical_c: Option<f32>,
        /// When `true`, remove the critical threshold.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub clear_critical: Option<bool>,
        /// Toggle sensor fault/unavailable state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub fault: Option<bool>,
    }

    /// `PATCH /api/machines/{id}/thermal`: live-update sensor values or switch to a preset.
    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct PatchThermalRequest {
        /// Optional preset ID applied before any per-sensor `sensors` overrides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pub preset: Option<String>,
        /// Per-sensor mutations applied in order.
        #[serde(default)]
        pub sensors: Vec<ThermalSensorPatch>,
    }

    /// Response for `GET`/`PUT`/`PATCH /api/machines/{id}/thermal`.
    pub struct ThermalStateResponse {
        pub machine_id: Uuid,
        pub config: ThermalConfig,
        /// `true` when the hypervisor currently has the virtual thermal BMC attached.
        pub hardware_attached: bool,
    }
}

impl ThermalConfig {
    /// Disabled thermal configuration with no sensors.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            sensors: Vec::new(),
        }
    }

    /// Enabled configuration seeded with the default `"normal"` sensor set.
    #[must_use]
    pub fn default_enabled() -> Self {
        Self {
            enabled: true,
            sensors: default_sensors(),
        }
    }

    /// Compact summary label for audit entries and lists.
    #[must_use]
    pub fn summary(&self) -> String {
        if !self.enabled {
            return "Disabled".into();
        }
        if self.sensors.is_empty() {
            return "Enabled (0 sensors)".into();
        }
        let parts: Vec<String> = self
            .sensors
            .iter()
            .take(3)
            .map(|s| {
                if s.fault {
                    format!("{}: fault", s.name)
                } else {
                    format!("{}: {:.0}°C", s.name, s.temperature_c)
                }
            })
            .collect();
        if self.sensors.len() > 3 {
            format!("{} (+{} more)", parts.join(", "), self.sensors.len() - 3)
        } else {
            parts.join(", ")
        }
    }
}

/// Validation bounds advertised by `GET /api/thermal-presets`.
#[must_use]
pub const fn limits() -> ThermalLimits {
    ThermalLimits {
        min_temp_c: MIN_TEMP_C,
        max_temp_c: MAX_TEMP_C,
        max_sensors: MAX_SENSORS as u32,
        max_name_len: MAX_SENSOR_NAME_LEN as u32,
        max_id_len: MAX_SENSOR_ID_LEN as u32,
    }
}

fn make_sensor(
    id: &str,
    name: &str,
    temperature_c: f32,
    warning_c: f32,
    critical_c: f32,
) -> ThermalSensor {
    ThermalSensor {
        id: id.into(),
        name: name.into(),
        temperature_c,
        warning_c: Some(warning_c),
        critical_c: Some(critical_c),
        fault: false,
    }
}

fn preset_sensors(cpu: f32, ambient: f32, exhaust: f32) -> Vec<ThermalSensor> {
    vec![
        make_sensor("cpu", "CPU Temp", cpu, 80.0, 95.0),
        make_sensor("ambient", "System Ambient", ambient, 45.0, 60.0),
        make_sensor("exhaust", "Chassis Exhaust", exhaust, 60.0, 75.0),
    ]
}

/// Default sensor set used when thermal sensors are enabled without explicit sensors.
#[must_use]
pub fn default_sensors() -> Vec<ThermalSensor> {
    preset_sensors(42.0, 28.0, 34.0)
}

/// Built-in thermal test presets.
#[must_use]
pub fn presets() -> Vec<ThermalPreset> {
    vec![
        ThermalPreset {
            id: "normal".into(),
            label: "Normal".into(),
            summary: "CPU 42°C, Ambient 28°C, Exhaust 34°C".into(),
            sensors: preset_sensors(42.0, 28.0, 34.0),
        },
        ThermalPreset {
            id: "warm".into(),
            label: "Warm load".into(),
            summary: "CPU 72°C, Ambient 38°C, Exhaust 52°C".into(),
            sensors: preset_sensors(72.0, 38.0, 52.0),
        },
        ThermalPreset {
            id: "throttling".into(),
            label: "Throttling".into(),
            summary: "CPU 92°C, Ambient 44°C, Exhaust 65°C".into(),
            sensors: preset_sensors(92.0, 44.0, 65.0),
        },
        ThermalPreset {
            id: "overheat".into(),
            label: "Overheat".into(),
            summary: "CPU 105°C, Ambient 55°C, Exhaust 78°C".into(),
            sensors: preset_sensors(105.0, 55.0, 78.0),
        },
        ThermalPreset {
            id: "cold".into(),
            label: "Cold room".into(),
            summary: "CPU 5°C, Ambient -10°C, Exhaust 0°C".into(),
            sensors: preset_sensors(5.0, -10.0, 0.0),
        },
    ]
}

/// Look up a built-in thermal preset by slug (case-insensitive).
#[must_use]
pub fn preset(id: &str) -> Option<ThermalPreset> {
    let key = id.trim().to_ascii_lowercase();
    presets().into_iter().find(|p| p.id == key)
}

fn validate_temp(field: &str, value: f32) -> LabResult<f32> {
    if !value.is_finite() || !(MIN_TEMP_C..=MAX_TEMP_C).contains(&value) {
        return Err(LabError::invalid(
            format!("{field} must be between {MIN_TEMP_C}°C and {MAX_TEMP_C}°C"),
            Some("Enter a temperature in degrees Celsius within -128 to 127."),
        )
        .on_field(field));
    }
    // Round to 0.1°C so floating-point noise never leaks into persisted JSON.
    let rounded = (value * 10.0).round() / 10.0;
    Ok(if rounded == 0.0 { 0.0 } else { rounded })
}

fn validate_sensor_id(raw: &str) -> LabResult<String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > MAX_SENSOR_ID_LEN {
        return Err(LabError::invalid(
            format!("sensor id must be 1-{MAX_SENSOR_ID_LEN} characters"),
            Some("Use lowercase letters, digits, hyphens, or underscores (e.g. 'cpu')."),
        )
        .on_field("id"));
    }
    let valid = id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !valid {
        return Err(LabError::invalid(
            format!("invalid sensor id '{raw}'"),
            Some(
                "Start with a letter or digit and use only lowercase letters, digits, '_' or '-'.",
            ),
        )
        .on_field("id"));
    }
    Ok(id)
}

fn validate_sensor_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > MAX_SENSOR_NAME_LEN {
        return Err(LabError::invalid(
            format!("sensor name must be 1-{MAX_SENSOR_NAME_LEN} ASCII characters"),
            Some("IPMI Full Sensor Records support up to 16 printable ASCII characters."),
        )
        .on_field("name"));
    }
    if !name.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(LabError::invalid(
            format!("sensor name '{name}' must contain only printable ASCII characters"),
            Some("Use plain ASCII letters, digits, spaces, or punctuation."),
        )
        .on_field("name"));
    }
    Ok(name.to_owned())
}

/// Validate and normalize a single [`ThermalSensor`].
pub fn normalize_sensor(s: &ThermalSensor) -> LabResult<ThermalSensor> {
    let id = validate_sensor_id(&s.id)?;
    let name = validate_sensor_name(&s.name)?;
    let temperature_c = validate_temp("temperature_c", s.temperature_c)?;
    let warning_c = match s.warning_c {
        Some(v) => Some(validate_temp("warning_c", v)?),
        None => None,
    };
    let critical_c = match s.critical_c {
        Some(v) => Some(validate_temp("critical_c", v)?),
        None => None,
    };
    if let (Some(warn), Some(crit)) = (warning_c, critical_c)
        && warn >= crit
    {
        return Err(LabError::invalid(
            format!("sensor '{id}': warning_c ({warn}°C) must be lower than critical_c ({crit}°C)"),
            Some("Set the warning threshold below the critical threshold."),
        )
        .on_field("warning_c"));
    }
    Ok(ThermalSensor {
        id,
        name,
        temperature_c,
        warning_c,
        critical_c,
        fault: s.fault,
    })
}

/// Validate and normalize a [`ThermalConfig`].
///
/// When `enabled` is `false`, `sensors` is cleared. When `enabled` is `true` and `sensors` is
/// empty, the default sensor set (`normal` preset) is used.
pub fn normalize_config(cfg: &ThermalConfig) -> LabResult<ThermalConfig> {
    if !cfg.enabled {
        return Ok(ThermalConfig::disabled());
    }
    let raw_sensors = if cfg.sensors.is_empty() {
        default_sensors()
    } else {
        cfg.sensors.clone()
    };
    if raw_sensors.len() > MAX_SENSORS {
        return Err(LabError::invalid(
            format!("at most {MAX_SENSORS} thermal sensors are allowed per machine"),
            Some("Remove extra sensors to stay within the 16-sensor limit."),
        )
        .on_field("sensors"));
    }
    let mut seen = HashSet::with_capacity(raw_sensors.len());
    let mut sensors = Vec::with_capacity(raw_sensors.len());
    for sensor in &raw_sensors {
        let norm = normalize_sensor(sensor)?;
        if !seen.insert(norm.id.clone()) {
            return Err(LabError::invalid(
                format!("duplicate thermal sensor id '{}'", norm.id),
                Some("Give each sensor on a machine a unique id."),
            )
            .on_field("sensors"));
        }
        sensors.push(norm);
    }
    Ok(ThermalConfig {
        enabled: true,
        sensors,
    })
}

/// Turn a [`SetThermalRequest`] into a validated [`ThermalConfig`].
pub fn resolve_set_request(
    current: &ThermalConfig,
    req: &SetThermalRequest,
) -> LabResult<ThermalConfig> {
    if req.preset.is_some() && req.sensors.is_some() {
        return Err(LabError::invalid(
            "specify either 'preset' or 'sensors', not both",
            Some("Pick a built-in preset or provide a custom sensor list."),
        ));
    }
    let enabled = req
        .enabled
        .unwrap_or_else(|| req.preset.is_some() || req.sensors.is_some() || current.enabled);
    if !enabled {
        if req.preset.is_some() || req.sensors.is_some() {
            return Err(LabError::invalid(
                "cannot pass 'preset' or 'sensors' while setting enabled=false",
                Some("Omit preset/sensors when disabling virtual thermal sensors."),
            ));
        }
        return Ok(ThermalConfig::disabled());
    }
    let sensors = if let Some(preset_id) = &req.preset {
        let p = preset(preset_id).ok_or_else(|| {
            let names: Vec<String> = presets().into_iter().map(|p| p.id).collect();
            let hint = format!("Available presets: {}.", names.join(", "));
            LabError::invalid(format!("unknown thermal preset '{preset_id}'"), Some(&hint))
                .on_field("preset")
        })?;
        p.sensors
    } else if let Some(list) = &req.sensors {
        if list.is_empty() {
            return Err(LabError::invalid(
                "sensors must contain at least one thermal sensor when enabled",
                Some("Add at least one sensor, choose a preset, or set enabled=false."),
            )
            .on_field("sensors"));
        }
        list.clone()
    } else if !current.sensors.is_empty() {
        current.sensors.clone()
    } else {
        default_sensors()
    };
    normalize_config(&ThermalConfig {
        enabled: true,
        sensors,
    })
}

/// Apply a [`PatchThermalRequest`] onto an already-enabled [`ThermalConfig`].
pub fn apply_patch(current: &ThermalConfig, req: &PatchThermalRequest) -> LabResult<ThermalConfig> {
    if !current.enabled {
        return Err(LabError::invalid(
            "virtual thermal sensors are not enabled on this machine",
            Some(
                "Enable thermal sensors first (PUT /api/machines/{id}/thermal with enabled=true).",
            ),
        ));
    }
    if req.preset.is_none() && req.sensors.is_empty() {
        return Err(LabError::invalid(
            "specify a 'preset' or at least one sensor update in 'sensors'",
            None,
        ));
    }
    let mut sensors = if let Some(preset_id) = &req.preset {
        let p = preset(preset_id).ok_or_else(|| {
            let names: Vec<String> = presets().into_iter().map(|p| p.id).collect();
            let hint = format!("Available presets: {}.", names.join(", "));
            LabError::invalid(format!("unknown thermal preset '{preset_id}'"), Some(&hint))
                .on_field("preset")
        })?;
        // Preserve any custom sensors while updating matching preset sensors, or adopt preset sensors.
        let mut next = current.sensors.clone();
        for ps in p.sensors {
            if let Some(existing) = next.iter_mut().find(|s| s.id == ps.id) {
                existing.temperature_c = ps.temperature_c;
                existing.warning_c = ps.warning_c;
                existing.critical_c = ps.critical_c;
                existing.fault = false;
            } else if next.len() < MAX_SENSORS {
                next.push(ps);
            }
        }
        next
    } else {
        current.sensors.clone()
    };

    for patch in &req.sensors {
        let key = patch.id.trim().to_ascii_lowercase();
        let Some(target) = sensors
            .iter_mut()
            .find(|s| s.id == key || s.name.eq_ignore_ascii_case(patch.id.trim()))
        else {
            let available: Vec<&str> = sensors.iter().map(|s| s.id.as_str()).collect();
            let hint = format!("Available sensors: {}.", available.join(", "));
            return Err(LabError::invalid(
                format!("no thermal sensor '{}' on this machine", patch.id),
                Some(&hint),
            )
            .on_field("sensors"));
        };
        if let Some(name) = &patch.name {
            target.name.clone_from(name);
        }
        if let Some(temp) = patch.temperature_c {
            target.temperature_c = temp;
        }
        if patch.clear_warning == Some(true) {
            target.warning_c = None;
        } else if let Some(w) = patch.warning_c {
            target.warning_c = Some(w);
        }
        if patch.clear_critical == Some(true) {
            target.critical_c = None;
        } else if let Some(c) = patch.critical_c {
            target.critical_c = Some(c);
        }
        if let Some(fault) = patch.fault {
            target.fault = fault;
        }
    }

    normalize_config(&ThermalConfig {
        enabled: true,
        sensors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_enabled_normalizes_cleanly() {
        let cfg = normalize_config(&ThermalConfig::default_enabled()).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.sensors.len(), 3);
        assert_eq!(cfg.sensors[0].id, "cpu");
        assert_eq!(cfg.sensors[0].temperature_c, 42.0);
    }

    #[test]
    fn disabled_clears_sensors() {
        let cfg = normalize_config(&ThermalConfig {
            enabled: false,
            sensors: default_sensors(),
        })
        .unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.sensors.is_empty());
    }

    #[test]
    fn rejects_out_of_range_and_inverted_thresholds() {
        let mut s = default_sensors()[0].clone();
        s.temperature_c = 150.0;
        assert!(normalize_sensor(&s).is_err());

        s.temperature_c = 50.0;
        s.warning_c = Some(95.0);
        s.critical_c = Some(80.0);
        assert!(normalize_sensor(&s).is_err());

        s.warning_c = Some(80.0);
        s.critical_c = Some(95.0);
        s.name = "Name Longer Than Sixteen Bytes".into();
        assert!(normalize_sensor(&s).is_err());
    }

    #[test]
    fn patch_updates_single_sensor_by_id_or_name() {
        let base = ThermalConfig::default_enabled();
        let next = apply_patch(
            &base,
            &PatchThermalRequest {
                preset: None,
                sensors: vec![
                    ThermalSensorPatch {
                        id: "cpu".into(),
                        name: None,
                        temperature_c: Some(91.5),
                        warning_c: None,
                        clear_warning: None,
                        critical_c: None,
                        clear_critical: None,
                        fault: None,
                    },
                    ThermalSensorPatch {
                        id: "System Ambient".into(),
                        name: None,
                        temperature_c: Some(-5.0),
                        warning_c: None,
                        clear_warning: None,
                        critical_c: None,
                        clear_critical: None,
                        fault: Some(true),
                    },
                ],
            },
        )
        .unwrap();
        assert_eq!(next.sensors[0].temperature_c, 91.5);
        assert_eq!(next.sensors[1].temperature_c, -5.0);
        assert!(next.sensors[1].fault);
        assert_eq!(next.sensors[2].temperature_c, 34.0);
    }

    #[test]
    fn patch_with_preset_and_override() {
        let base = ThermalConfig::default_enabled();
        let next = apply_patch(
            &base,
            &PatchThermalRequest {
                preset: Some("overheat".into()),
                sensors: vec![ThermalSensorPatch {
                    id: "cpu".into(),
                    name: None,
                    temperature_c: Some(112.0),
                    warning_c: None,
                    clear_warning: None,
                    critical_c: None,
                    clear_critical: None,
                    fault: None,
                }],
            },
        )
        .unwrap();
        assert_eq!(next.sensors[0].temperature_c, 112.0);
        assert_eq!(next.sensors[1].temperature_c, 55.0);
        assert_eq!(next.sensors[2].temperature_c, 78.0);
    }
}
