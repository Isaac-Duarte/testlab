//! Virtual ACPI battery and AC adapter MCP tool handlers.

use lab_core::{BatteryState, PatchBatteryRequest, SetBatteryRequest};
use serde::Deserialize;
use serde_json::Value;

use super::{ToolErr, ToolResult, parse_args, resolve_target_machine, trim_opt};
use crate::McpConfig;
use crate::protocol::CallToolResult;
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetBatteryArgs {
    machine: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBatteryArgs {
    machine: String,
    enabled: Option<bool>,
    preset: Option<String>,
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
    model: Option<String>,
    serial: Option<String>,
    chemistry: Option<String>,
    oem: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBatteryArgs {
    machine: String,
    preset: Option<String>,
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
    model: Option<String>,
    serial: Option<String>,
    chemistry: Option<String>,
    oem: Option<String>,
}

fn parse_create_battery_value(v: Value) -> Result<SetBatteryRequest, ToolErr> {
    match v {
        Value::Bool(enabled) => Ok(SetBatteryRequest {
            enabled: Some(enabled),
            ..SetBatteryRequest::default()
        }),
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ToolErr::msg(
                    "battery string cannot be empty; pass a preset id such as 'healthy_ac', 'discharging', or 'degraded'.",
                ));
            }
            if trimmed.eq_ignore_ascii_case("on") || trimmed.eq_ignore_ascii_case("true") {
                Ok(SetBatteryRequest {
                    enabled: Some(true),
                    ..SetBatteryRequest::default()
                })
            } else if trimmed.eq_ignore_ascii_case("off") || trimmed.eq_ignore_ascii_case("false") {
                Ok(SetBatteryRequest {
                    enabled: Some(false),
                    ..SetBatteryRequest::default()
                })
            } else {
                Ok(SetBatteryRequest {
                    enabled: Some(true),
                    preset: Some(trimmed.to_owned()),
                    ..SetBatteryRequest::default()
                })
            }
        }
        other @ Value::Object(_) => serde_json::from_value(other)
            .map_err(|e| ToolErr::msg(format!("Invalid battery object: {e}"))),
        _ => Err(ToolErr::msg(
            "battery must be a boolean, a preset string ('healthy_ac', 'discharging', 'charging', 'low', 'critical', 'degraded', 'worn_out', 'missing'), or a SetBatteryRequest object.",
        )),
    }
}

pub(super) fn parse_create_battery_args(
    battery: Option<Value>,
    battery_preset: Option<&str>,
) -> Result<Option<SetBatteryRequest>, ToolErr> {
    let preset = trim_opt(battery_preset);
    let base = battery.map(parse_create_battery_value).transpose()?;
    match (base, preset) {
        (None, None) => Ok(None),
        (None, Some(preset)) => Ok(Some(SetBatteryRequest {
            enabled: Some(true),
            preset: Some(preset),
            ..SetBatteryRequest::default()
        })),
        (Some(req), None) => Ok(Some(req)),
        (Some(mut req), Some(preset)) => {
            if req.enabled == Some(false) {
                return Err(ToolErr::msg(
                    "Cannot combine battery=false with battery_preset.",
                ));
            }
            if req.preset.is_some() {
                return Err(ToolErr::msg(
                    "Specify either a 'battery' preset or 'battery_preset', not both.",
                ));
            }
            req.preset = Some(preset);
            if req.enabled.is_none() {
                req.enabled = Some(true);
            }
            Ok(Some(req))
        }
    }
}

pub(super) async fn get_battery<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: GetBatteryArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(&client.get_battery(m.id).await?))
}

pub(super) async fn set_battery<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: SetBatteryArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = SetBatteryRequest {
        enabled: args.enabled,
        preset: args.preset,
        ac_online: args.ac_online,
        present: args.present,
        charge_percent: args.charge_percent,
        state: args.state,
        rate_mw: args.rate_mw,
        design_capacity_mwh: args.design_capacity_mwh,
        full_charge_capacity_mwh: args.full_charge_capacity_mwh,
        health_percent: args.health_percent,
        cycle_count: args.cycle_count,
        design_voltage_mv: args.design_voltage_mv,
        voltage_mv: args.voltage_mv,
        warning_percent: args.warning_percent,
        low_percent: args.low_percent,
        model: args.model,
        serial: args.serial,
        chemistry: args.chemistry,
        oem: args.oem,
    };
    Ok(CallToolResult::json(&client.set_battery(m.id, &req).await?))
}

pub(super) async fn update_battery<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: UpdateBatteryArgs = parse_args(args)?;
    let req = PatchBatteryRequest {
        preset: args.preset,
        ac_online: args.ac_online,
        present: args.present,
        charge_percent: args.charge_percent,
        state: args.state,
        rate_mw: args.rate_mw,
        design_capacity_mwh: args.design_capacity_mwh,
        full_charge_capacity_mwh: args.full_charge_capacity_mwh,
        health_percent: args.health_percent,
        cycle_count: args.cycle_count,
        design_voltage_mv: args.design_voltage_mv,
        voltage_mv: args.voltage_mv,
        warning_percent: args.warning_percent,
        low_percent: args.low_percent,
        model: args.model,
        serial: args.serial,
        chemistry: args.chemistry,
        oem: args.oem,
    };
    if req.is_empty() {
        return Err(ToolErr::msg(
            "Specify 'preset' or at least one battery field to update (e.g. charge_percent, ac_online, present, state, health_percent, cycle_count, rate_mw, voltage_mv).",
        ));
    }
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(
        &client.patch_battery(m.id, &req).await?,
    ))
}
