//! Virtual thermal sensor commands for `labctl thermal`.

use lab_core::{PatchThermalRequest, SetThermalRequest, ThermalSensorPatch};

use super::Context;
use crate::cli::args::ThermalCommand;
use crate::client::ClientError;
use crate::render;

pub(crate) async fn run(ctx: &mut Context<'_>, cmd: ThermalCommand) -> Result<(), ClientError> {
    match cmd {
        ThermalCommand::Presets => {
            let opts = ctx.client.api().thermal_presets().await?;
            ctx.emit(&opts, render::thermal_options(&opts));
        }
        ThermalCommand::Get { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let state = ctx.client.api().get_thermal(m.id).await?;
            ctx.emit(&state, render::thermal_state(&m.name, &state));
        }
        ThermalCommand::Enable { machine, preset } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let req = SetThermalRequest {
                enabled: Some(true),
                preset,
                sensors: None,
            };
            let state = ctx.client.api().set_thermal(m.id, &req).await?;
            ctx.emit(&state, render::thermal_state(&m.name, &state));
        }
        ThermalCommand::Disable { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let req = SetThermalRequest {
                enabled: Some(false),
                preset: None,
                sensors: None,
            };
            let state = ctx.client.api().set_thermal(m.id, &req).await?;
            ctx.emit(&state, render::thermal_state(&m.name, &state));
        }
        ThermalCommand::Preset { machine, preset } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let req = PatchThermalRequest {
                preset: Some(preset),
                sensors: Vec::new(),
            };
            let state = ctx.client.api().patch_thermal(m.id, &req).await?;
            ctx.emit(&state, render::thermal_state(&m.name, &state));
        }
        ThermalCommand::Set {
            machine,
            sensor,
            temp,
            warning,
            clear_warning,
            critical,
            clear_critical,
            name,
            fault,
        } => {
            if temp.is_none()
                && warning.is_none()
                && !clear_warning
                && critical.is_none()
                && !clear_critical
                && name.is_none()
                && fault.is_none()
            {
                return Err(ClientError::local(
                    "pass at least one update flag (--temp, --warning, --critical, --name, or --fault)",
                    Some(
                        "Example: `labctl thermal set my-vm cpu --temp 92 --warning 80 --critical 95`",
                    ),
                ));
            }
            let m = ctx.client.api().resolve(&machine).await?;
            let req = PatchThermalRequest {
                preset: None,
                sensors: vec![ThermalSensorPatch {
                    id: sensor,
                    name,
                    temperature_c: temp,
                    warning_c: warning,
                    clear_warning: clear_warning.then_some(true),
                    critical_c: critical,
                    clear_critical: clear_critical.then_some(true),
                    fault,
                }],
            };
            let state = ctx.client.api().patch_thermal(m.id, &req).await?;
            ctx.emit(&state, render::thermal_state(&m.name, &state));
        }
    }
    Ok(())
}
