//! Virtual ACPI battery and AC adapter commands for `labctl battery`.

use lab_core::{PatchBatteryRequest, SetBatteryRequest};

use super::Context;
use crate::cli::args::{BatteryCommand, BatteryFieldArgs};
use crate::client::ClientError;
use crate::render;

fn fields_empty(f: &BatteryFieldArgs) -> bool {
    f.preset.is_none()
        && f.charge.is_none()
        && f.health.is_none()
        && f.cycles.is_none()
        && f.ac.is_none()
        && f.present.is_none()
        && f.state.is_none()
        && f.rate_mw.is_none()
        && f.design_mwh.is_none()
        && f.full_mwh.is_none()
        && f.voltage_mv.is_none()
        && f.design_voltage_mv.is_none()
        && f.warning.is_none()
        && f.low.is_none()
        && f.model.is_none()
        && f.serial.is_none()
        && f.chemistry.is_none()
        && f.oem.is_none()
}

/// Parse `--battery` and `--battery-preset` flags on `labctl create`.
pub(crate) fn parse_create_battery_flags(
    battery: Option<&str>,
    battery_preset: Option<&str>,
) -> Result<Option<SetBatteryRequest>, ClientError> {
    let battery_val = battery.map(str::trim).filter(|s| !s.is_empty());
    let preset_val = battery_preset.map(str::trim).filter(|s| !s.is_empty());

    let (enabled_flag, battery_inline_preset) = match battery_val {
        None => (None, None),
        Some(v) if v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") => {
            (Some(true), None)
        }
        Some(v) if v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") => {
            (Some(false), None)
        }
        Some(preset) => (Some(true), Some(preset.to_owned())),
    };

    if enabled_flag == Some(false) {
        if preset_val.is_some() {
            return Err(ClientError::local(
                "cannot combine --battery off with --battery-preset",
                Some("Remove --battery off or omit --battery-preset."),
            ));
        }
        return Ok(None);
    }

    let preset = match (battery_inline_preset, preset_val) {
        (Some(_), Some(_)) => {
            return Err(ClientError::local(
                "pass either --battery <preset> or --battery-preset <preset>, not both",
                Some(
                    "Example: `labctl create my-vm --os ubuntu-24.04-server --battery-preset degraded`",
                ),
            ));
        }
        (Some(p), None) => Some(p),
        (None, Some(p)) => Some(p.to_owned()),
        (None, None) => None,
    };

    if enabled_flag.is_none() && preset.is_none() {
        return Ok(None);
    }

    Ok(Some(SetBatteryRequest {
        enabled: Some(true),
        preset,
        ..SetBatteryRequest::default()
    }))
}

pub(crate) async fn run(ctx: &mut Context<'_>, cmd: BatteryCommand) -> Result<(), ClientError> {
    match cmd {
        BatteryCommand::Presets => {
            let opts = ctx.client.api().battery_presets().await?;
            ctx.emit(&opts, render::battery_options(&opts));
        }
        BatteryCommand::Get { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let state = ctx.client.api().get_battery(m.id).await?;
            ctx.emit(&state, render::battery_state(&m.name, &state));
        }
        BatteryCommand::Set {
            machine,
            enable,
            disable,
            fields,
        } => {
            let empty = fields_empty(&fields);
            if disable && !empty {
                return Err(ClientError::local(
                    "cannot combine --disable with --preset or battery field flags",
                    Some(
                        "Run `labctl battery set <machine> --disable` to detach virtual battery hardware.",
                    ),
                ));
            }
            if !enable && !disable && empty {
                return Err(ClientError::local(
                    "pass --enable, --disable, --preset, or at least one battery field flag",
                    Some(
                        "Example: `labctl battery set my-vm --preset degraded` or `labctl battery set my-vm --enable --charge 80 --health 75`",
                    ),
                ));
            }
            let m = ctx.client.api().resolve(&machine).await?;
            let req = SetBatteryRequest {
                enabled: if disable {
                    Some(false)
                } else if enable {
                    Some(true)
                } else {
                    None
                },
                preset: fields.preset,
                ac_online: fields.ac,
                present: fields.present,
                charge_percent: fields.charge,
                state: fields.state.map(Into::into),
                rate_mw: fields.rate_mw,
                design_capacity_mwh: fields.design_mwh,
                full_charge_capacity_mwh: fields.full_mwh,
                health_percent: fields.health,
                cycle_count: fields.cycles,
                design_voltage_mv: fields.design_voltage_mv,
                voltage_mv: fields.voltage_mv,
                warning_percent: fields.warning,
                low_percent: fields.low,
                model: fields.model,
                serial: fields.serial,
                chemistry: fields.chemistry,
                oem: fields.oem,
            };
            let state = ctx.client.api().set_battery(m.id, &req).await?;
            ctx.emit(&state, render::battery_state(&m.name, &state));
        }
        BatteryCommand::Update { machine, fields } => {
            if fields_empty(&fields) {
                return Err(ClientError::local(
                    "pass --preset or at least one battery field flag to update",
                    Some(
                        "Example: `labctl battery update my-vm --charge 20 --ac false --state discharging --health 58 --cycles 920`",
                    ),
                ));
            }
            let m = ctx.client.api().resolve(&machine).await?;
            let req = PatchBatteryRequest {
                preset: fields.preset,
                ac_online: fields.ac,
                present: fields.present,
                charge_percent: fields.charge,
                state: fields.state.map(Into::into),
                rate_mw: fields.rate_mw,
                design_capacity_mwh: fields.design_mwh,
                full_charge_capacity_mwh: fields.full_mwh,
                health_percent: fields.health,
                cycle_count: fields.cycles,
                design_voltage_mv: fields.design_voltage_mv,
                voltage_mv: fields.voltage_mv,
                warning_percent: fields.warning,
                low_percent: fields.low,
                model: fields.model,
                serial: fields.serial,
                chemistry: fields.chemistry,
                oem: fields.oem,
            };
            let state = ctx.client.api().patch_battery(m.id, &req).await?;
            ctx.emit(&state, render::battery_state(&m.name, &state));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::routing::get;
    use axum::{Json, Router};
    use clap::Parser;
    use lab_core::{BatteryOptions, BatteryState, BatteryStateResponse};
    use uuid::Uuid;

    use super::*;
    use crate::cli::args::{Cli, CliBatteryState, Command};
    use crate::client::tests::{MockServer, machine as sample_machine, run_cli, run_ok};

    #[test]
    fn parse_create_battery_flag_combinations() {
        assert_eq!(parse_create_battery_flags(None, None).unwrap(), None);
        assert_eq!(parse_create_battery_flags(Some("off"), None).unwrap(), None);
        assert_eq!(
            parse_create_battery_flags(Some("on"), None).unwrap(),
            Some(SetBatteryRequest {
                enabled: Some(true),
                ..SetBatteryRequest::default()
            })
        );
        assert_eq!(
            parse_create_battery_flags(Some("degraded"), None).unwrap(),
            Some(SetBatteryRequest {
                enabled: Some(true),
                preset: Some("degraded".into()),
                ..SetBatteryRequest::default()
            })
        );
        assert_eq!(
            parse_create_battery_flags(None, Some("worn_out")).unwrap(),
            Some(SetBatteryRequest {
                enabled: Some(true),
                preset: Some("worn_out".into()),
                ..SetBatteryRequest::default()
            })
        );
        assert_eq!(
            parse_create_battery_flags(Some("on"), Some("charging")).unwrap(),
            Some(SetBatteryRequest {
                enabled: Some(true),
                preset: Some("charging".into()),
                ..SetBatteryRequest::default()
            })
        );
        assert!(parse_create_battery_flags(Some("off"), Some("degraded")).is_err());
        assert!(parse_create_battery_flags(Some("low"), Some("degraded")).is_err());
    }

    #[test]
    fn clap_parses_battery_subcommands_and_create_flags() {
        let cli = Cli::try_parse_from([
            "labctl",
            "battery",
            "set",
            "my-vm",
            "--preset",
            "degraded",
            "--charge",
            "55.5",
            "--health",
            "62",
            "--cycles",
            "850",
            "--ac",
            "false",
            "--present",
            "true",
            "--state",
            "discharging",
            "--rate-mw",
            "15000",
            "--design-mwh",
            "60000",
            "--voltage-mv",
            "11200",
            "--design-voltage-mv",
            "11400",
        ])
        .unwrap();
        match cli.command {
            Command::Battery {
                command:
                    BatteryCommand::Set {
                        machine,
                        enable,
                        disable,
                        fields,
                    },
            } => {
                assert_eq!(machine, "my-vm");
                assert!(!enable);
                assert!(!disable);
                assert_eq!(fields.preset.as_deref(), Some("degraded"));
                assert_eq!(fields.charge, Some(55.5));
                assert_eq!(fields.health, Some(62.0));
                assert_eq!(fields.cycles, Some(850));
                assert_eq!(fields.ac, Some(false));
                assert_eq!(fields.present, Some(true));
                assert_eq!(fields.state, Some(CliBatteryState::Discharging));
                assert_eq!(
                    BatteryState::from(fields.state.unwrap()),
                    BatteryState::Discharging
                );
                assert_eq!(fields.rate_mw, Some(15_000));
                assert_eq!(fields.design_mwh, Some(60_000));
                assert_eq!(fields.voltage_mv, Some(11_200));
                assert_eq!(fields.design_voltage_mv, Some(11_400));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --health and --full-mwh conflict at parse time
        assert!(
            Cli::try_parse_from([
                "labctl",
                "battery",
                "update",
                "my-vm",
                "--health",
                "80",
                "--full-mwh",
                "48000",
            ])
            .is_err()
        );

        // --enable and --disable conflict at parse time
        assert!(
            Cli::try_parse_from(["labctl", "battery", "set", "my-vm", "--enable", "--disable"])
                .is_err()
        );

        // --state accepts snake_case not_charging
        let upd = Cli::try_parse_from([
            "labctl",
            "battery",
            "update",
            "my-vm",
            "--state",
            "not_charging",
        ])
        .unwrap();
        match upd.command {
            Command::Battery {
                command: BatteryCommand::Update { fields, .. },
            } => {
                assert_eq!(
                    BatteryState::from(fields.state.unwrap()),
                    BatteryState::NotCharging
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // create accepts bare --battery and --battery-preset
        let created = Cli::try_parse_from([
            "labctl",
            "create",
            "laptop-1",
            "--os",
            "ubuntu-24.04-desktop",
            "--battery",
            "--battery-preset",
            "degraded",
        ])
        .unwrap();
        match created.command {
            Command::Create(args) => {
                assert_eq!(args.name, "laptop-1");
                assert_eq!(args.battery.as_deref(), Some("on"));
                assert_eq!(args.battery_preset.as_deref(), Some("degraded"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --battery placed before positional <NAME> must not swallow <NAME>
        let before_name = Cli::try_parse_from([
            "labctl",
            "create",
            "--battery",
            "my-vm",
            "--os",
            "ubuntu-24.04-desktop",
        ])
        .unwrap();
        match before_name.command {
            Command::Create(args) => {
                assert_eq!(args.name, "my-vm");
                assert_eq!(args.battery.as_deref(), Some("on"));
                assert_eq!(args.battery_preset, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --battery=<PRESET> works both before and after positional <NAME>
        let with_equals = Cli::try_parse_from([
            "labctl",
            "create",
            "--battery=worn_out",
            "my-vm",
            "--os",
            "ubuntu-24.04-desktop",
        ])
        .unwrap();
        match with_equals.command {
            Command::Create(args) => {
                assert_eq!(args.name, "my-vm");
                assert_eq!(args.battery.as_deref(), Some("worn_out"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[tokio::test]
    async fn battery_cli_commands_hit_expected_endpoints_and_render_text_and_json() {
        let mid = Uuid::new_v4();
        let vm = sample_machine("laptop-1", &mid.to_string());
        let cap_put: Arc<Mutex<Option<SetBatteryRequest>>> = Arc::new(Mutex::new(None));
        let cap_patch: Arc<Mutex<Option<PatchBatteryRequest>>> = Arc::new(Mutex::new(None));
        let c_put = Arc::clone(&cap_put);
        let c_patch = Arc::clone(&cap_patch);

        let degraded = BatteryStateResponse::from_config(
            mid,
            lab_core::find_battery_preset("degraded").unwrap().config,
            true,
        );
        let (st_get, st_put, st_patch) = (degraded.clone(), degraded.clone(), degraded);

        let srv = MockServer::start(
            Router::new()
                .route(
                    "/api/battery-presets",
                    get(|| async {
                        Json(BatteryOptions {
                            presets: lab_core::battery_presets(),
                            limits: lab_core::battery::limits(),
                            available: true,
                            reason: None,
                        })
                    }),
                )
                .route(
                    "/api/machines",
                    get(move || {
                        let list = vec![vm.clone()];
                        async move { Json(list) }
                    }),
                )
                .route(
                    &format!("/api/machines/{mid}/battery"),
                    get(move || {
                        let s = st_get.clone();
                        async move { Json(s) }
                    })
                    .put(move |Json(req): Json<SetBatteryRequest>| {
                        let c = Arc::clone(&c_put);
                        let s = st_put.clone();
                        async move {
                            *c.lock().unwrap() = Some(req);
                            Json(s)
                        }
                    })
                    .patch(move |Json(req): Json<PatchBatteryRequest>| {
                        let c = Arc::clone(&c_patch);
                        let s = st_patch.clone();
                        async move {
                            *c.lock().unwrap() = Some(req);
                            Json(s)
                        }
                    }),
                ),
        )
        .await;

        let presets_out = run_ok(&srv.url, &["battery", "presets"]).await;
        assert!(presets_out.contains("healthy_ac"));
        assert!(presets_out.contains("degraded"));
        assert!(presets_out.contains("920"));

        let get_out = run_ok(&srv.url, &["battery", "get", "laptop-1"]).await;
        assert!(get_out.contains("laptop-1: virtual battery enabled (ACPI battery attached)"));
        assert!(get_out.contains("58.0% (34800 / 60000 mWh full/design)"));

        let get_json = run_ok(&srv.url, &["--json", "battery", "get", "laptop-1"]).await;
        let parsed: BatteryStateResponse = serde_json::from_str(&get_json).unwrap();
        assert_eq!(parsed.machine_id, mid);
        assert_eq!(parsed.health_percent, 58.0);

        let _ = run_ok(
            &srv.url,
            &[
                "battery", "set", "laptop-1", "--preset", "degraded", "--charge", "40", "--cycles",
                "1000",
            ],
        )
        .await;
        let put_req = cap_put.lock().unwrap().take().unwrap();
        assert_eq!(put_req.preset.as_deref(), Some("degraded"));
        assert_eq!(put_req.charge_percent, Some(40.0));
        assert_eq!(put_req.cycle_count, Some(1000));

        let _ = run_ok(
            &srv.url,
            &[
                "battery", "update", "laptop-1", "--charge", "15", "--ac", "false", "--health",
                "50",
            ],
        )
        .await;
        let patch_req = cap_patch.lock().unwrap().take().unwrap();
        assert_eq!(patch_req.charge_percent, Some(15.0));
        assert_eq!(patch_req.ac_online, Some(false));
        assert_eq!(patch_req.health_percent, Some(50.0));

        // Local validation errors never hit the server
        let (code, _, err) = run_cli(&srv.url, &["battery", "update", "laptop-1"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("pass --preset or at least one battery field flag"));

        let (code, _, err) = run_cli(
            &srv.url,
            &["battery", "set", "laptop-1", "--disable", "--charge", "50"],
        )
        .await;
        assert_eq!(code, 1);
        assert!(err.contains("cannot combine --disable"));
    }
}
