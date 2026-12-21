//! Virtual thermal sensor MCP tool handlers.

use lab_core::{PatchThermalRequest, SetThermalRequest, ThermalSensor, ThermalSensorPatch};
use serde::Deserialize;
use serde_json::Value;

use super::{ToolErr, ToolResult, parse_args, resolve_target_machine};
use crate::McpConfig;
use crate::protocol::CallToolResult;
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetThermalArgs {
    machine: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetThermalArgs {
    machine: String,
    enabled: Option<bool>,
    preset: Option<String>,
    sensors: Option<Vec<ThermalSensor>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateThermalSensorArgs {
    machine: String,
    sensor: Option<String>,
    preset: Option<String>,
    name: Option<String>,
    temperature_c: Option<f32>,
    warning_c: Option<f32>,
    clear_warning: Option<bool>,
    critical_c: Option<f32>,
    clear_critical: Option<bool>,
    fault: Option<bool>,
}

pub(super) fn parse_create_thermal_value(v: Value) -> Result<SetThermalRequest, ToolErr> {
    match v {
        Value::Bool(enabled) => Ok(SetThermalRequest {
            enabled: Some(enabled),
            preset: None,
            sensors: None,
        }),
        Value::String(preset) => Ok(SetThermalRequest {
            enabled: Some(true),
            preset: Some(preset),
            sensors: None,
        }),
        other @ Value::Object(_) => serde_json::from_value(other)
            .map_err(|e| ToolErr::msg(format!("Invalid thermal object: {e}"))),
        _ => Err(ToolErr::msg(
            "thermal must be a boolean, a preset string ('normal', 'warm', 'throttling', 'overheat', 'cold'), or a SetThermalRequest object.",
        )),
    }
}

pub(super) async fn get_thermal_sensors<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GetThermalArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(&client.get_thermal(m.id).await?))
}

pub(super) async fn set_thermal_sensors<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: SetThermalArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = SetThermalRequest {
        enabled: args.enabled,
        preset: args.preset,
        sensors: args.sensors,
    };
    Ok(CallToolResult::json(&client.set_thermal(m.id, &req).await?))
}

pub(super) async fn update_thermal_sensor<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: UpdateThermalSensorArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let has_field_override = args.name.is_some()
        || args.temperature_c.is_some()
        || args.warning_c.is_some()
        || args.clear_warning.is_some()
        || args.critical_c.is_some()
        || args.clear_critical.is_some()
        || args.fault.is_some();

    if has_field_override && args.sensor.is_none() {
        return Err(ToolErr::msg(
            "Specify 'sensor' (sensor id or name, e.g. 'cpu') when updating temperature_c, thresholds, name, or fault.",
        ));
    }
    if args.preset.is_none() && args.sensor.is_none() {
        return Err(ToolErr::msg(
            "Specify 'sensor' (with temperature_c, thresholds, or fault) and/or 'preset'.",
        ));
    }
    let sensors = match args.sensor {
        Some(id) => {
            if !has_field_override {
                return Err(ToolErr::msg(
                    "Specify at least one field to change on 'sensor': temperature_c, warning_c, clear_warning, critical_c, clear_critical, name, or fault.",
                ));
            }
            vec![ThermalSensorPatch {
                id,
                name: args.name,
                temperature_c: args.temperature_c,
                warning_c: args.warning_c,
                clear_warning: args.clear_warning,
                critical_c: args.critical_c,
                clear_critical: args.clear_critical,
                fault: args.fault,
            }]
        }
        None => Vec::new(),
    };
    let req = PatchThermalRequest {
        preset: args.preset,
        sensors,
    };
    Ok(CallToolResult::json(
        &client.patch_thermal(m.id, &req).await?,
    ))
}
