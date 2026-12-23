//! Machine listing, creation, lifecycle, snapshot, archive, expiry, and credential commands.

use std::io::IsTerminal;

use lab_core::{
    AttachMediaRequest, EjectMediaRequest, ImageKind, JobState, MachineVisibility,
    MoveMachineRequest, OsFamily, Resources, SizePreset, validate_machine_tags,
    validate_node_labels,
};
use lab_mcp::helpers::{
    default_size_for_min, parse_disk_bus, parse_iso_os_family, parse_make_image_mode,
};
use serde_json::Value;
use uuid::Uuid;

use super::network::parse_condition;
use super::packs::resolve_create_pack_spec;
use super::{BUILD_WAIT_TIMEOUT, Context, PendingJob};
use crate::cli::args::{CloneArgs, CreateArgs, MediaCommand, MoveArgs, ResizeArgs};
use crate::client::{ClientError, resolve_image_by_kind};
use crate::render;

pub use lab_mcp::helpers::{
    ResizeSpec, default_size_for, parse_size_preset, resolve_resize_request,
};

/// Parse an expiry duration argument for `labctl extend` / `create --expires`:
/// `7d` or `7` → `Some(7)`, `never`/`none`/`off` → `None`.
pub fn parse_days(s: &str) -> Result<Option<u32>, ClientError> {
    let s = s.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "never" | "none" | "off") {
        return Ok(None);
    }
    s.strip_suffix('d')
        .unwrap_or(&s)
        .parse::<u32>()
        .ok()
        .filter(|d| (1..=365).contains(d))
        .map(Some)
        .ok_or_else(|| {
            ClientError::local(
                format!("\"{s}\" isn't between 1d and 365d"),
                Some("Use 1d to 365d (e.g. 7d), or never to clear the date."),
            )
        })
}

/// Prompt for the machine's exact name before deletion unless stdin is non-interactive.
///
/// Mirrors the portal's typed-name confirmation dialog so scripts cannot delete machines
/// accidentally without explicitly passing `--yes`.
fn confirm_name(name: &str, allow_tty: bool) -> Result<(), ClientError> {
    let stdin = std::io::stdin();
    if !allow_tty || !stdin.is_terminal() {
        return Err(ClientError::local(
            format!("Deleting {name} needs confirmation"),
            Some("Pass --yes to delete without a prompt (scripts), or run it in a terminal."),
        ));
    }
    #[expect(
        clippy::print_stderr,
        reason = "interactive CLI confirmation prompt writes to stderr"
    )]
    {
        eprint!("This deletes {name} with its disks and snapshots. Type its name to confirm: ");
    }
    let mut line = String::new();
    stdin
        .read_line(&mut line)
        .map_err(|e| ClientError::local(format!("couldn't read the confirmation: {e}"), None))?;
    check_confirmation(name, &line)
}

/// Verify that `typed` matches the target machine's `name` after trimming whitespace.
pub fn check_confirmation(name: &str, typed: &str) -> Result<(), ClientError> {
    if typed.trim() == name {
        Ok(())
    } else {
        Err(ClientError::local(
            format!("Not deleted: \"{}\" isn't {name}", typed.trim()),
            Some("Type the machine's name exactly, or pass --yes."),
        ))
    }
}

pub(crate) async fn list(
    ctx: &mut Context<'_>,
    all: bool,
    node: Option<String>,
    group: Option<Uuid>,
    tag: Option<String>,
) -> Result<(), ClientError> {
    let ms = ctx
        .client
        .api()
        .machines_query(all, node.as_deref(), group, tag.as_deref())
        .await?;
    ctx.emit(&ms, render::machines(&ms));
    Ok(())
}

pub(crate) async fn show(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let m = ctx.client.api().machine(m.id).await?;
    let snaps = ctx.client.api().snapshots(m.id).await?;
    let mut raw = serde_json::to_value(&m).unwrap_or(Value::Null);
    if let Value::Object(o) = &mut raw {
        o.insert(
            "snapshots".into(),
            serde_json::to_value(&snaps).unwrap_or(Value::Null),
        );
    }
    ctx.emit(&raw, render::machine(&m, &snaps));
    Ok(())
}

pub(crate) async fn recordings(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let recs = ctx.client.api().recordings(m.id).await?;
    ctx.emit(&recs, render::recordings(&recs));
    Ok(())
}

pub(crate) async fn metrics(
    ctx: &mut Context<'_>,
    machine: &str,
    limit: Option<u32>,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let (history, raw) = ctx.client.machine_metrics(m.id, limit).await?;
    ctx.emit(&raw, render::machine_metrics(&m.name, &history));
    Ok(())
}

pub(crate) async fn move_machine(ctx: &mut Context<'_>, args: MoveArgs) -> Result<(), ClientError> {
    let target = args.node.trim();
    if target.is_empty() {
        return Err(ClientError::local(
            "Target node id cannot be empty",
            Some("Pass --node <target-node-id> (see `labctl node list`)."),
        ));
    }
    let m = ctx.client.api().resolve(&args.machine).await?;
    let req = MoveMachineRequest {
        target_node_id: target.to_owned(),
        keep_running: args.keep_running.then_some(true),
        force_break_isolated: args.force_break_isolated.then_some(true),
    };
    let job = ctx.client.move_machine(m.id, &req).await?;
    let what = format!("Move {} to node {target}", m.name);
    ctx.finish_job(PendingJob {
        job,
        what: &what,
        wait: !args.no_wait,
        timeout: BUILD_WAIT_TIMEOUT,
    })
    .await
}

struct ResolvedCliCreateTarget {
    os: OsFamily,
    os_variant: String,
    base_image_id: Option<Uuid>,
    iso_image_id: Option<Uuid>,
    default_size: SizePreset,
}

const fn preset_rank(p: SizePreset) -> u8 {
    match p {
        SizePreset::Small => 0,
        SizePreset::Medium => 1,
        SizePreset::Large => 2,
        SizePreset::Custom => 3,
    }
}

const fn max_preset(a: SizePreset, b: SizePreset) -> SizePreset {
    if preset_rank(a) >= preset_rank(b) {
        a
    } else {
        b
    }
}

async fn resolve_cli_create_target(
    ctx: &Context<'_>,
    os: Option<&str>,
    explicit_os: Option<OsFamily>,
    image: Option<&str>,
    iso: Option<&str>,
) -> Result<ResolvedCliCreateTarget, ClientError> {
    if image.is_some() && iso.is_some() {
        return Err(ClientError::local(
            "pass either --image or --iso, not both",
            Some("Use --iso to boot a blank disk from an ISO, or --image to clone a base image."),
        ));
    }
    let clean_os = os
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(q) = iso {
        let images = ctx.client.api().images().await?;
        let iso_img = resolve_image_by_kind(&images, q, ImageKind::Iso)?;
        let resolved_os = if let Some(fam) = explicit_os {
            fam
        } else if let Some(ci) = &iso_img.custom_iso {
            ci.os
        } else {
            let catalog = ctx.client.api().catalog().await?;
            catalog
                .os
                .iter()
                .find(|o| o.id == iso_img.catalog_id)
                .map(|o| o.os)
                .ok_or_else(|| {
                    ClientError::local(
                        format!(
                            "can't tell whether ISO \"{}\" is Linux or Windows",
                            iso_img.name
                        ),
                        Some("Pass --os-family linux or --os-family windows."),
                    )
                })?
        };
        if resolved_os == OsFamily::MacOs {
            return Err(ClientError::local(
                "ISO boot is only supported for Linux and Windows",
                Some("Pass --os-family linux or --os-family windows."),
            ));
        }
        return Ok(ResolvedCliCreateTarget {
            os: resolved_os,
            os_variant: clean_os.unwrap_or_else(|| "custom-iso".to_owned()),
            base_image_id: None,
            iso_image_id: Some(iso_img.id),
            default_size: SizePreset::Small,
        });
    }

    let base_image = match image {
        Some(q) => {
            let is = ctx.client.api().images().await?;
            Some(resolve_image_by_kind(&is, q, ImageKind::Golden)?.clone())
        }
        None => None,
    };

    let variant = match (clean_os, &base_image) {
        (Some(v), _) => v,
        (None, Some(i)) => i.catalog_id.clone(),
        (None, None) => {
            return Err(ClientError::local(
                "say which OS with --os, or pass --image or --iso",
                Some(
                    "See `labctl catalog` for OS ids, or `labctl images` for base images and ISOs.",
                ),
            ));
        }
    };

    let catalog = ctx.client.api().catalog().await?;
    if let Some(entry) = catalog.os.iter().find(|o| o.id == variant) {
        let mut default_size = default_size_for(&catalog, entry);
        if let Some(custom) = base_image.as_ref().and_then(|img| img.custom.as_ref()) {
            let min_disk = Resources {
                vcpus: 1,
                memory_mib: 512,
                disk_gib: custom.disk_gib,
            };
            default_size = max_preset(
                default_size,
                default_size_for_min(&catalog, entry.os, &min_disk),
            );
        }
        return Ok(ResolvedCliCreateTarget {
            os: entry.os,
            os_variant: variant,
            base_image_id: base_image.map(|i| i.id),
            iso_image_id: None,
            default_size,
        });
    }

    if let Some(img) = &base_image
        && let Some(custom) = &img.custom
    {
        let os_fam = explicit_os.unwrap_or(custom.os);
        let min = Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: custom.disk_gib,
        };
        return Ok(ResolvedCliCreateTarget {
            os: os_fam,
            os_variant: variant,
            base_image_id: Some(img.id),
            iso_image_id: None,
            default_size: default_size_for_min(&catalog, os_fam, &min),
        });
    }

    Err(ClientError::local(
        format!("there's no OS \"{variant}\" in the catalog"),
        Some("See `labctl catalog` for the ids."),
    ))
}

pub(crate) async fn create(ctx: &mut Context<'_>, args: CreateArgs) -> Result<(), ClientError> {
    let CreateArgs {
        name,
        os,
        os_family,
        size,
        cpus,
        memory_gib,
        disk_gib,
        image,
        iso,
        disk_bus,
        secure_boot,
        tpm,
        attach_virtio_win,
        no_virtio_win,
        packs,
        no_clean_snapshot,
        expires,
        net,
        thermal,
        battery,
        battery_preset,
        wifi,
        node,
        node_labels,
        tags,
        group,
        visibility,
        count,
        wait,
    } = args;
    if let Some(n) = count
        && !(1..=10).contains(&n)
    {
        return Err(ClientError::local(
            format!("--count must be between 1 and 10 (got {n})"),
            Some("Omit --count for a single machine, or pass --count 2..=10 for a batch."),
        ));
    }
    if iso.is_some() && !packs.is_empty() {
        return Err(ClientError::local(
            "software packs can't be installed automatically when booting from an ISO",
            Some("Install the OS over the console first, or remove --pack."),
        ));
    }
    let explicit_os = os_family.as_deref().map(parse_iso_os_family).transpose()?;
    let parsed_disk_bus = disk_bus.as_deref().map(parse_disk_bus).transpose()?;
    let virtio_win_override = if attach_virtio_win {
        Some(true)
    } else if no_virtio_win {
        Some(false)
    } else {
        None
    };
    let custom_resources = if let (Some(c), Some(m), Some(d)) = (cpus, memory_gib, disk_gib) {
        let memory_mib = m.checked_mul(1024).ok_or_else(|| {
            ClientError::local(
                format!("--memory-gib {m} is too large"),
                Some("Pass memory in GiB (e.g. --memory-gib 8)."),
            )
        })?;
        Some(Resources {
            vcpus: c,
            memory_mib,
            disk_gib: d,
        })
    } else {
        None
    };
    let target = resolve_cli_create_target(
        ctx,
        os.as_deref(),
        explicit_os,
        image.as_deref(),
        iso.as_deref(),
    )
    .await?;
    let mut pack_specs = Vec::with_capacity(packs.len());
    if !packs.is_empty() {
        let all_packs = ctx.client.api().packs().await?;
        for raw_spec in &packs {
            let (pack_id, profile_id) =
                resolve_create_pack_spec(ctx.client, &all_packs, raw_spec).await?;
            pack_specs.push(lab_core::MachinePackInstallSpec {
                pack_id,
                profile_id,
                options: std::collections::BTreeMap::new(),
            });
        }
    }
    let expires_in_days = match &expires {
        Some(e) => parse_days(e)?,
        None => None,
    };
    let condition = parse_condition(&net, None, None)?;
    let size_preset = if cpus.is_some() {
        SizePreset::Custom
    } else if let Some(s) = size.as_deref() {
        parse_size_preset(s)?
    } else {
        target.default_size
    };
    let validated_labels = validate_node_labels(&node_labels)
        .map_err(|e| ClientError::local(e.to_string(), e.hint()))?;
    let validated_tags =
        validate_machine_tags(&tags).map_err(|e| ClientError::local(e.to_string(), e.hint()))?;
    let parsed_visibility = match visibility.as_deref() {
        None => None,
        Some("private") => Some(MachineVisibility::Private),
        Some("group") => Some(MachineVisibility::Group),
        Some("everyone") => Some(MachineVisibility::Everyone),
        Some(other) => {
            return Err(ClientError::local(
                format!("unknown visibility \"{other}\""),
                Some("Use private, group, or everyone."),
            ));
        }
    };
    let thermal_req = match thermal.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(v) if v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") => {
            Some(lab_core::SetThermalRequest {
                enabled: Some(true),
                preset: None,
                sensors: None,
            })
        }
        Some(v) if v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") => None,
        Some(preset) => Some(lab_core::SetThermalRequest {
            enabled: Some(true),
            preset: Some(preset.to_owned()),
            sensors: None,
        }),
    };
    let battery_req =
        super::battery::parse_create_battery_flags(battery.as_deref(), battery_preset.as_deref())?;
    let req = lab_core::CreateMachineRequest {
        name,
        os: target.os,
        os_variant: target.os_variant,
        size: size_preset,
        resources: custom_resources,
        packs: pack_specs,
        take_clean_snapshot: !no_clean_snapshot,
        network: None,
        expires_in_days,
        base_image_id: target.base_image_id,
        network_condition: (!condition.is_normal()).then_some(condition),
        thermal: thermal_req,
        battery: battery_req,
        wifi: wifi.then_some(true),
        node_id: node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        iso_image_id: target.iso_image_id,
        disk_bus: parsed_disk_bus,
        secure_boot,
        tpm,
        attach_virtio_win: virtio_win_override,
        node_labels: validated_labels,
        tags: validated_tags,
        group_id: group,
        visibility: parsed_visibility,
    };
    let created: Vec<lab_core::CreateMachineResponse> = match count {
        None | Some(1) => vec![ctx.client.api().create_machine(&req).await?],
        Some(n) => {
            ctx.client
                .api()
                .create_machines(&lab_core::CreateMachinesRequest {
                    machine: req,
                    count: n,
                })
                .await?
                .machines
        }
    };
    let names: Vec<&str> = created.iter().map(|c| c.machine.name.as_str()).collect();
    if !wait {
        ctx.emit(
            &created,
            format!(
                "Creating {}: queued. Follow it with `labctl jobs`, or pass --wait.\n",
                names.join(", ")
            ),
        );
        return Ok(());
    }
    let mut failed = Vec::new();
    let mut final_created = Vec::with_capacity(created.len());
    for c in &created {
        let job = ctx.client.wait_job(c.job.id, BUILD_WAIT_TIMEOUT).await?;
        let refreshed_machine = if job.state == JobState::Succeeded {
            ctx.client
                .api()
                .machine(c.machine.id)
                .await
                .unwrap_or_else(|_| c.machine.clone())
        } else {
            c.machine.clone()
        };
        if job.state == JobState::Succeeded {
            if !ctx.json {
                let _ = writeln!(ctx.out, "{}: ready.", refreshed_machine.name);
            }
        } else {
            let why = job
                .error
                .as_ref()
                .map_or_else(|| render::label(&job.state), |e| e.message.clone());
            if !ctx.json {
                let _ = writeln!(ctx.out, "{}: failed: {why}", refreshed_machine.name);
            }
            failed.push(refreshed_machine.name.clone());
        }
        final_created.push(lab_core::CreateMachineResponse {
            machine: refreshed_machine,
            job,
        });
    }
    if ctx.json {
        ctx.emit(&final_created, String::new());
    }
    if !failed.is_empty() {
        return Err(ClientError::local(
            format!(
                "{} of {} didn't get created: {}",
                failed.len(),
                created.len(),
                failed.join(", ")
            ),
            Some("See `labctl jobs` for what happened."),
        ));
    }
    Ok(())
}

pub(crate) async fn start(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().start(m.id).await?;
    let what = format!("Start {}", m.name);
    ctx.finish_job(PendingJob::new(job, &what, true)).await
}

pub(crate) async fn stop(
    ctx: &mut Context<'_>,
    machine: &str,
    force: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().stop(m.id, force).await?;
    let what = if force {
        format!("Force stop {}", m.name)
    } else {
        format!("Stop {}", m.name)
    };
    ctx.finish_job(PendingJob::new(job, &what, true)).await
}

pub(crate) async fn hibernate(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().hibernate(m.id).await?;
    let what = format!("Hibernate {}", m.name);
    ctx.finish_job(PendingJob::new(job, &what, true)).await
}

pub(crate) async fn reboot(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().reboot(m.id).await?;
    let what = format!("Reboot {}", m.name);
    ctx.finish_job(PendingJob::new(job, &what, true)).await
}

pub(crate) async fn resize(ctx: &mut Context<'_>, args: ResizeArgs) -> Result<(), ClientError> {
    let ResizeArgs {
        machine,
        size,
        cpus,
        memory_gib,
        disk_gib,
        restart,
        wait,
    } = args;
    let preset = size.as_deref().map(parse_size_preset).transpose()?;
    let memory_mib = match memory_gib {
        Some(g) => Some(g.checked_mul(1024).ok_or_else(|| {
            ClientError::local(
                format!("--memory-gib {g} is too large"),
                Some("Pass memory in GiB (e.g. --memory-gib 8)."),
            )
        })?),
        None => None,
    };
    if preset.is_none() && cpus.is_none() && memory_mib.is_none() && disk_gib.is_none() {
        return Err(ClientError::local(
            "say what to change: --size, --cpus, --memory-gib, or --disk-gib",
            Some("Example: `labctl resize <machine> --size medium --wait`."),
        ));
    }

    let m = ctx.client.api().resolve(&machine).await?;
    let catalog = if preset.is_some() {
        Some(ctx.client.api().catalog().await?)
    } else {
        None
    };
    let (req, target) = resolve_resize_request(
        &m,
        catalog.as_ref(),
        ResizeSpec {
            size: preset,
            vcpus: cpus,
            memory_mib,
            disk_gib,
            restart,
        },
    )?;
    let job = ctx.client.api().resize_machine(m.id, &req).await?;
    let what = format!(
        "Resize {} ({} vCPUs, {} RAM, {} GiB disk)",
        m.name,
        target.vcpus,
        render::mib(target.memory_mib),
        target.disk_gib
    );
    ctx.finish_job(PendingJob::new(job, &what, wait)).await
}

pub(crate) async fn clone(ctx: &mut Context<'_>, args: CloneArgs) -> Result<(), ClientError> {
    let CloneArgs {
        source,
        name,
        snapshot,
        from_snapshot,
        warm_checkpoint,
        start,
        notes,
        expires,
        wait,
    } = args;
    let expires_at = match expires.as_deref() {
        Some(s) => parse_days(s)?
            .map(|d| time::OffsetDateTime::now_utc() + time::Duration::days(i64::from(d))),
        None => None,
    };
    let m = ctx.client.api().resolve(&source).await?;
    let effective_snap = snapshot.as_ref().or(from_snapshot.as_ref());
    let req = lab_core::CloneMachineRequest {
        name: name.clone(),
        snapshot: snapshot.clone(),
        start: Some(start),
        notes,
        expires_at,
        warm_checkpoint,
        from_snapshot: from_snapshot.clone(),
    };
    let resp = ctx.client.api().clone_machine(m.id, &req).await?;
    let what = match effective_snap {
        Some(snap) => format!("Clone {} @ {snap} into {name}", m.name),
        None => format!("Clone {} into {name}", m.name),
    };
    if !wait {
        let text = format!(
            "{what}: queued as job {} (machine {}). Follow it with `labctl jobs`, or pass --wait.\n",
            render::short_id(&resp.job.id),
            render::short_id(&resp.machine.id),
        );
        ctx.emit(&resp, text);
        return Ok(());
    }
    let job = ctx
        .client
        .wait_job(resp.job.id, super::WAIT_TIMEOUT)
        .await?;
    let machine = ctx
        .client
        .api()
        .machine(resp.machine.id)
        .await
        .unwrap_or(resp.machine);
    let final_raw = serde_json::json!({ "machine": machine, "job": job });
    if job.state == JobState::Succeeded {
        ctx.emit(
            &final_raw,
            format!(
                "{what}: done (machine {}, {}).\n",
                render::short_id(&machine.id),
                render::label(&machine.state)
            ),
        );
        Ok(())
    } else {
        if ctx.json {
            ctx.emit(&final_raw, String::new());
        }
        Err(super::job_failure_err(&what, &job))
    }
}

pub(crate) async fn snapshot(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    description: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().snapshot(m.id, name, description).await?;
    let what = format!("Snapshot '{name}' of {}", m.name);
    ctx.finish_job(PendingJob::new(job, &what, wait)).await
}

pub(crate) async fn make_image(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    description: &str,
    mode: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let mode = parse_make_image_mode(mode)?;
    let m = ctx.client.api().resolve(machine).await?;
    let resp = ctx
        .client
        .api()
        .make_image(
            m.id,
            &lab_core::MakeImageRequest {
                name: name.to_owned(),
                description: description.to_owned(),
                mode,
                required_node_labels: Vec::new(),
            },
        )
        .await?;
    let what = format!("Base image \"{name}\" from {}", m.name);
    if !wait {
        let text = format!(
            "{what}: queued as job {} (image {}). Follow it with `labctl jobs`, or pass --wait.\n",
            render::short_id(&resp.job.id),
            render::short_id(&resp.image.id),
        );
        ctx.emit(&resp, text);
        return Ok(());
    }
    let job = ctx
        .client
        .wait_job(resp.job.id, super::BUILD_WAIT_TIMEOUT)
        .await?;
    let image = ctx
        .client
        .api()
        .images()
        .await
        .ok()
        .and_then(|imgs| imgs.into_iter().find(|i| i.id == resp.image.id))
        .unwrap_or(resp.image);
    let final_raw = serde_json::json!({ "image": image, "job": job });
    if job.state == JobState::Succeeded {
        ctx.emit(
            &final_raw,
            format!(
                "{what}: done (image {}, {}).\n",
                render::short_id(&image.id),
                render::label(&image.state)
            ),
        );
        Ok(())
    } else {
        if ctx.json {
            ctx.emit(&final_raw, String::new());
        }
        Err(super::job_failure_err(&what, &job))
    }
}

pub(crate) async fn media(ctx: &mut Context<'_>, command: MediaCommand) -> Result<(), ClientError> {
    match command {
        MediaCommand::List { machine } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let slots = ctx.client.list_media(m.id).await?;
            ctx.emit(&slots, render::media(&m, &slots));
            Ok(())
        }
        MediaCommand::Attach {
            machine,
            iso,
            dev,
            wait,
        } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let images = ctx.client.api().images().await?;
            let img = resolve_image_by_kind(&images, &iso, ImageKind::Iso)?;
            let target_dev = dev
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let job = ctx
                .client
                .attach_media(
                    m.id,
                    &AttachMediaRequest {
                        image_id: img.id,
                        target_dev,
                    },
                )
                .await?;
            let what = format!("Attach \"{}\" to {}", img.name, m.name);
            ctx.finish_job(PendingJob::new(job, &what, wait)).await
        }
        MediaCommand::Eject { machine, dev } => {
            let m = ctx.client.api().resolve(&machine).await?;
            let target_dev = dev
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let updated = ctx
                .client
                .eject_media(m.id, &EjectMediaRequest { target_dev })
                .await?;
            ctx.emit(&updated, format!("Ejected media from {}.\n", updated.name));
            Ok(())
        }
    }
}

pub(crate) async fn revert(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let job = ctx.client.api().revert(m.id, name).await?;
    let what = format!("Revert of {} to '{name}'", m.name);
    ctx.finish_job(PendingJob::new(job, &what, wait)).await
}

pub(crate) async fn delete(
    ctx: &mut Context<'_>,
    machine: &str,
    yes: bool,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    if !yes {
        confirm_name(&m.name, !ctx.non_interactive)?;
    }
    let job = ctx.client.api().delete_machine(m.id, &m.name).await?;
    let what = format!("Delete {}", m.name);
    ctx.finish_job(PendingJob::new(job, &what, wait)).await
}

pub(crate) async fn extend(
    ctx: &mut Context<'_>,
    machine: &str,
    when: &str,
) -> Result<(), ClientError> {
    let days = parse_days(when)?;
    let m = ctx.client.api().resolve(machine).await?;
    let m = ctx
        .client
        .api()
        .set_expiry(
            m.id,
            &lab_core::SetExpiryRequest {
                expires_in_days: days,
            },
        )
        .await?;
    ctx.emit(&m, render::expiry(&m));
    Ok(())
}

pub(crate) async fn keep_running(
    ctx: &mut Context<'_>,
    machine: &str,
    state: &str,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let m = ctx
        .client
        .api()
        .set_keep_running(
            m.id,
            &lab_core::KeepRunningRequest {
                keep_running: state == "on",
            },
        )
        .await?;
    ctx.emit(&m, render::keep_running(&m));
    Ok(())
}

pub(crate) async fn rename(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
) -> Result<(), ClientError> {
    let m = ctx.client.api().resolve(machine).await?;
    let old_name = m.name;
    let updated = ctx
        .client
        .api()
        .update_machine(
            m.id,
            &lab_core::UpdateMachineRequest {
                name: Some(name.to_owned()),
                ..Default::default()
            },
        )
        .await?;
    ctx.emit(&updated, render::renamed(&old_name, &updated));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, Query};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use lab_core::{
        AttachMediaRequest, AttachedMedia, CatalogOs, CatalogPreset, CatalogResponse,
        CreateMachineRequest, CreateMachineResponse, DiskBus, EjectMediaRequest, Estimate, Group,
        ImageSetup, JobKind, MachineMetricsHistory, MachineMetricsPoint, MakeImageMode,
        MakeImageRequest, MoveMachineRequest, NodeMetricsHistory, NodeMetricsPoint, OsFamily,
        ResizeMachineRequest, Resources,
    };
    use serde_json::json;
    use time::OffsetDateTime;

    use super::*;
    use crate::client::tests::{
        MockServer, job as sample_job, machine as sample_machine, run_cli, run_ok,
    };

    fn sample_catalog() -> CatalogResponse {
        let mut presets = Vec::new();
        for os in [OsFamily::Windows, OsFamily::Linux] {
            for id in [SizePreset::Small, SizePreset::Medium, SizePreset::Large] {
                let r = Resources::preset(&id, &os).unwrap();
                presets.push(CatalogPreset {
                    id,
                    os,
                    vcpus: r.vcpus,
                    memory_mib: r.memory_mib,
                    disk_gib: r.disk_gib,
                });
            }
        }
        CatalogResponse {
            os: vec![],
            presets,
            media: vec![],
        }
    }

    fn os_entry(id: &str, os: OsFamily, min: Option<Resources>) -> CatalogOs {
        CatalogOs {
            id: id.into(),
            os,
            name: id.into(),
            description: String::new(),
            available: true,
            reason: None,
            minutes: 1,
            variant: String::new(),
            setup: ImageSetup::Download,
            needs: vec![],
            downloadable: true,
            source_page: None,
            build_minutes: None,
            min,
            build_from: None,
            ready: Estimate::default(),
            build: None,
            snapshot: Estimate::default(),
            make_image: None,
        }
    }

    fn img_json(id: Uuid, name: &str, state: &str, job_id: Option<Uuid>) -> Value {
        json!({
            "id": id,
            "name": name,
            "catalog_id": "win11-24h2",
            "kind": "golden",
            "state": state,
            "path": "/var/lib/testlab/images/base.qcow2",
            "size_bytes": 1024,
            "sha256": null,
            "managed": true,
            "used_by": 0,
            "job_id": job_id,
            "error": null,
            "created_at": "2026-01-01T00:00:00Z"
        })
    }

    #[test]
    fn default_size_picks_smallest_fitting_preset() {
        let cat = sample_catalog();
        let res = |vcpus, memory_mib, disk_gib| Resources {
            vcpus,
            memory_mib,
            disk_gib,
        };
        let ubuntu_desktop = os_entry(
            "ubuntu-24.04-desktop",
            OsFamily::Linux,
            Some(res(2, 4096, 25)),
        );
        for (entry, want) in [
            (
                os_entry(
                    "ubuntu-24.04-server",
                    OsFamily::Linux,
                    Some(res(1, 1024, 8)),
                ),
                SizePreset::Small,
            ),
            (ubuntu_desktop.clone(), SizePreset::Medium),
            (
                os_entry("win11-24h2", OsFamily::Windows, Some(res(2, 4096, 64))),
                SizePreset::Small,
            ),
            (
                os_entry("macos-26", OsFamily::MacOs, Some(res(4, 8192, 64))),
                SizePreset::Large,
            ),
            (
                os_entry("custom-linux", OsFamily::Linux, None),
                SizePreset::Small,
            ),
        ] {
            assert_eq!(default_size_for(&cat, &entry), want);
        }
        let empty = CatalogResponse {
            os: vec![],
            presets: vec![],
            media: vec![],
        };
        assert_eq!(
            default_size_for(&empty, &ubuntu_desktop),
            SizePreset::Medium
        );
    }

    #[test]
    fn resolve_resize_presets_overrides_and_grown_disk() {
        let cat = sample_catalog();
        let linux = sample_machine("web-1", "3f2a0000-0000-4000-8000-000000000001");
        let (req, target) = resolve_resize_request(
            &linux,
            Some(&cat),
            ResizeSpec {
                size: Some(SizePreset::Medium),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            (req.vcpus, req.memory_mib, req.disk_gib, req.restart),
            (Some(4), Some(4096), Some(40), false)
        );
        assert_eq!(
            target,
            Resources {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 40
            }
        );

        let mut grown = sample_machine("web-grown", "3f2a0000-0000-4000-8000-000000000002");
        grown.resources = Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 60,
        };
        let (req, target) = resolve_resize_request(
            &grown,
            Some(&cat),
            ResizeSpec {
                size: Some(SizePreset::Small),
                restart: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            (
                req.vcpus,
                req.memory_mib,
                req.disk_gib,
                req.restart,
                target.disk_gib
            ),
            (Some(2), Some(2048), Some(60), true, 60)
        );

        let mut win = sample_machine("win11-1", "3f2a0000-0000-4000-8000-000000000003");
        win.os = OsFamily::Windows;
        win.resources = Resources {
            vcpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
        };
        let (req, target) = resolve_resize_request(
            &win,
            None,
            ResizeSpec {
                size: Some(SizePreset::Large),
                vcpus: Some(6),
                disk_gib: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            (req.vcpus, req.memory_mib, req.disk_gib),
            (Some(6), Some(16384), Some(200))
        );
        assert_eq!(
            target,
            Resources {
                vcpus: 6,
                memory_mib: 16384,
                disk_gib: 200
            }
        );

        let (req, target) = resolve_resize_request(
            &linux,
            None,
            ResizeSpec {
                vcpus: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            (req.vcpus, req.memory_mib, req.disk_gib),
            (Some(4), None, None)
        );
        assert_eq!(
            target,
            Resources {
                vcpus: 4,
                memory_mib: 2048,
                disk_gib: 24
            }
        );

        assert!(
            resolve_resize_request(&linux, None, ResizeSpec::default())
                .unwrap_err()
                .message()
                .contains("size")
        );
        assert!(
            resolve_resize_request(
                &linux,
                None,
                ResizeSpec {
                    size: Some(SizePreset::Custom),
                    ..Default::default()
                }
            )
            .unwrap_err()
            .message()
            .contains("small, medium, or large")
        );
    }

    #[tokio::test]
    async fn resize_cli_validates_locally_and_runs_against_mock_server() {
        let (code, stdout, stderr) = run_cli("http://127.0.0.1:9", &["resize", "web-1"]).await;
        assert_eq!(code, 1);
        assert!(stderr.contains("--size"), "{stderr}");
        assert!(stdout.is_empty());

        let mut m = sample_machine("web-1", "3f2a0000-0000-4000-8000-000000000001");
        m.resources.disk_gib = 60;
        let (machine_id, job_id) = (m.id, Uuid::new_v4());
        let captured: Arc<Mutex<Option<ResizeMachineRequest>>> = Arc::new(Mutex::new(None));
        let cap = Arc::clone(&captured);

        let srv = MockServer::start(
            Router::new()
                .route(
                    "/api/machines",
                    get(move || {
                        let list = vec![m.clone()];
                        async move { Json(list) }
                    }),
                )
                .route("/api/catalog", get(|| async { Json(sample_catalog()) }))
                .route(
                    "/api/machines/{id}/resize",
                    post(
                        move |Path(id): Path<Uuid>, Json(req): Json<ResizeMachineRequest>| {
                            let cap = Arc::clone(&cap);
                            async move {
                                assert_eq!(id, machine_id);
                                *cap.lock().unwrap() = Some(req);
                                (
                                    StatusCode::ACCEPTED,
                                    Json(sample_job(
                                        job_id,
                                        JobKind::ResizeMachine,
                                        JobState::Queued,
                                        Some(id),
                                        "Resizing",
                                    )),
                                )
                            }
                        },
                    ),
                )
                .route(
                    "/api/jobs/{id}",
                    get(move |Path(id): Path<Uuid>| async move {
                        assert_eq!(id, job_id);
                        Json(sample_job(
                            id,
                            JobKind::ResizeMachine,
                            JobState::Succeeded,
                            Some(machine_id),
                            "Resized",
                        ))
                    }),
                ),
        )
        .await;

        let out = run_ok(
            &srv.url,
            &[
                "resize",
                "web-1",
                "--size",
                "small",
                "--cpus",
                "3",
                "--restart",
            ],
        )
        .await;
        assert!(
            out.contains("Resize web-1 (3 vCPUs, 2 GiB RAM, 60 GiB disk): queued as job"),
            "{out}"
        );
        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(
            (req.vcpus, req.memory_mib, req.disk_gib, req.restart),
            (Some(3), Some(2048), Some(60), true)
        );

        let out = run_ok(
            &srv.url,
            &["--json", "resize", "web-1", "--memory-gib", "8", "--wait"],
        )
        .await;
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (&v["kind"], &v["state"]),
            (&json!("resize_machine"), &json!("succeeded"))
        );
        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(
            (req.vcpus, req.memory_mib, req.disk_gib, req.restart),
            (None, Some(8192), None, false)
        );
    }

    #[tokio::test]
    async fn make_image_json_emits_image_and_job_with_and_without_wait() {
        let (mid, img_id, jid) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut vm = sample_machine("win-1", &mid.to_string());
        vm.os = OsFamily::Windows;
        vm.os_variant = "win11-24h2".into();

        let srv = MockServer::start(
            Router::new()
                .route("/api/machines", get(move || { let list = vec![vm.clone()]; async move { Json(list) } }))
                .route(
                    "/api/machines/{id}/make-image",
                    post(move || async move {
                        Json(json!({
                            "image": img_json(img_id, "Base Win11", "pending", Some(jid)),
                            "job": sample_job(jid, JobKind::MakeImage, JobState::Queued, Some(mid), "Queued"),
                        }))
                    }),
                )
                .route(
                    "/api/jobs/{id}",
                    get(move || async move {
                        Json(sample_job(jid, JobKind::MakeImage, JobState::Succeeded, Some(mid), "Done"))
                    }),
                )
                .route(
                    "/api/images",
                    get(move || async move { Json(json!([img_json(img_id, "Base Win11", "ready", Some(jid))])) }),
                ),
        )
        .await;

        let v: Value = serde_json::from_str(
            &run_ok(&srv.url, &["--json", "make-image", "win-1", "Base Win11"]).await,
        )
        .unwrap();
        assert_eq!(
            (&v["image"]["id"], &v["job"]["id"]),
            (&json!(img_id.to_string()), &json!(jid.to_string()))
        );

        let v: Value = serde_json::from_str(
            &run_ok(
                &srv.url,
                &["--json", "make-image", "win-1", "Base Win11", "--wait"],
            )
            .await,
        )
        .unwrap();
        assert_eq!(
            (&v["image"]["id"], &v["image"]["state"], &v["job"]["state"]),
            (
                &json!(img_id.to_string()),
                &json!("ready"),
                &json!("succeeded")
            )
        );
    }

    #[tokio::test]
    async fn create_iso_make_image_mode_and_media_cli_commands() {
        let (mid, iso_id, raw_base_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (create_jid, media_jid, img_jid, new_img_id) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let cap_create: Arc<Mutex<Vec<CreateMachineRequest>>> = Arc::new(Mutex::new(vec![]));
        let cap_mk: Arc<Mutex<Option<MakeImageRequest>>> = Arc::new(Mutex::new(None));
        let cap_att: Arc<Mutex<Option<AttachMediaRequest>>> = Arc::new(Mutex::new(None));
        let cap_ej: Arc<Mutex<Option<EjectMediaRequest>>> = Arc::new(Mutex::new(None));
        let (c_cr, c_mk, c_at, c_ej) = (
            Arc::clone(&cap_create),
            Arc::clone(&cap_mk),
            Arc::clone(&cap_att),
            Arc::clone(&cap_ej),
        );

        let vm = sample_machine("iso-box", &mid.to_string());
        let (vm_list, vm_create, vm_eject) = (vm.clone(), vm.clone(), vm);
        let images_json = json!([
            {
                "id": iso_id, "catalog_id": "custom", "kind": "iso", "name": "Debian 13",
                "path": "/srv/images/debian-13.iso", "state": "ready", "size_bytes": 650_000_000,
                "sha256": "abc", "managed": true, "used_by": 0, "used_by_names": [], "job_id": null,
                "error": null, "created_at": "2026-01-01T00:00:00Z", "baked_packs": [],
                "custom_iso": { "description": "Debian installer", "os": "linux", "created_by": Uuid::nil(), "created_by_login": "alice@example.com" }
            },
            {
                "id": raw_base_id, "catalog_id": "custom", "kind": "golden", "name": "Debian 13",
                "path": "/srv/images/debian-13.qcow2", "state": "ready", "size_bytes": 4_000_000_000_u64,
                "sha256": "def", "managed": true, "used_by": 0, "used_by_names": [], "job_id": null,
                "error": null, "created_at": "2026-01-01T00:00:00Z", "baked_packs": [],
                "custom": { "description": "", "os": "linux", "created_by": Uuid::nil(), "created_by_login": "alice@example.com", "source_machine_id": mid, "source_machine_name": "iso-box", "disk_gib": 40, "boot_mode": "raw" }
            }
        ]);

        let srv = MockServer::start(
            Router::new()
                .route("/api/catalog", get(|| async { Json(sample_catalog()) }))
                .route("/api/images", get(move || { let v = images_json.clone(); async move { Json(v) } }))
                .route(
                    "/api/machines",
                    get(move || { let l = vec![vm_list.clone()]; async move { Json(l) } })
                        .post(move |Json(req): Json<CreateMachineRequest>| {
                            let (cap, m) = (Arc::clone(&c_cr), vm_create.clone());
                            async move {
                                cap.lock().unwrap().push(req);
                                (StatusCode::ACCEPTED, Json(CreateMachineResponse {
                                    machine: m,
                                    job: sample_job(create_jid, JobKind::CreateMachine, JobState::Queued, Some(mid), "Queued"),
                                }))
                            }
                        }),
                )
                .route(
                    "/api/machines/{id}/make-image",
                    post(move |Path(id): Path<Uuid>, Json(req): Json<MakeImageRequest>| {
                        let cap = Arc::clone(&c_mk);
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            (StatusCode::ACCEPTED, Json(json!({
                                "image": img_json(new_img_id, "Debian Snapshot", "pending", Some(img_jid)),
                                "job": sample_job(img_jid, JobKind::MakeImage, JobState::Queued, Some(mid), "Queued"),
                            })))
                        }
                    }),
                )
                .route(
                    "/api/machines/{id}/media",
                    get(move |Path(id): Path<Uuid>| async move {
                        assert_eq!(id, mid);
                        Json(vec![AttachedMedia {
                            target_dev: "sda".into(),
                            image_id: Some(iso_id),
                            image_name: Some("Debian 13".into()),
                            boot_order: Some(1),
                        }])
                    })
                    .post(move |Path(id): Path<Uuid>, Json(req): Json<AttachMediaRequest>| {
                        let cap = Arc::clone(&c_at);
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            (StatusCode::ACCEPTED, Json(sample_job(media_jid, JobKind::UpdateMedia, JobState::Queued, Some(id), "Attaching")))
                        }
                    }),
                )
                .route(
                    "/api/machines/{id}/media/eject",
                    post(move |Path(id): Path<Uuid>, Json(req): Json<EjectMediaRequest>| {
                        let (cap, m) = (Arc::clone(&c_ej), vm_eject.clone());
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            Json(m)
                        }
                    }),
                )
                .route(
                    "/api/jobs/{id}",
                    get(move |Path(id): Path<Uuid>| async move {
                        assert_eq!(id, media_jid);
                        Json(sample_job(id, JobKind::UpdateMedia, JobState::Succeeded, Some(mid), "Attached"))
                    }),
                ),
        )
        .await;

        run_ok(
            &srv.url,
            &[
                "create",
                "iso-box",
                "--iso",
                "Debian 13",
                "--disk-bus",
                "sata",
                "--secure-boot",
                "true",
                "--tpm",
                "true",
                "--no-virtio-win",
            ],
        )
        .await;
        run_ok(
            &srv.url,
            &["create", "iso-clone", "--base-image", "Debian 13"],
        )
        .await;
        {
            let creates = cap_create.lock().unwrap();
            assert_eq!(creates.len(), 2);
            assert_eq!(
                (
                    creates[0].iso_image_id,
                    creates[0].os,
                    creates[0].os_variant.as_str()
                ),
                (Some(iso_id), OsFamily::Linux, "custom-iso")
            );
            assert_eq!(
                (
                    creates[0].disk_bus,
                    creates[0].secure_boot,
                    creates[0].tpm,
                    creates[0].attach_virtio_win
                ),
                (Some(DiskBus::Sata), Some(true), Some(true), Some(false))
            );
            assert_eq!(
                (
                    creates[1].base_image_id,
                    creates[1].os,
                    creates[1].os_variant.as_str(),
                    creates[1].size
                ),
                (
                    Some(raw_base_id),
                    OsFamily::Linux,
                    "custom",
                    SizePreset::Medium
                )
            );
        }

        run_ok(
            &srv.url,
            &["make-image", "iso-box", "Debian Snapshot", "--mode", "raw"],
        )
        .await;
        assert_eq!(
            cap_mk.lock().unwrap().take().unwrap().mode,
            MakeImageMode::Raw
        );

        let out = run_ok(&srv.url, &["media", "list", "iso-box"]).await;
        for needle in ["DEVICE  MEDIA      IMAGE ID", "sda     Debian 13", "#1"] {
            assert!(out.contains(needle), "{out}");
        }

        let out = run_ok(
            &srv.url,
            &[
                "media",
                "attach",
                "iso-box",
                "Debian 13",
                "--dev",
                "sda",
                "--wait",
            ],
        )
        .await;
        assert!(
            out.contains("Attach \"Debian 13\" to iso-box: done."),
            "{out}"
        );
        let att = cap_att.lock().unwrap().take().unwrap();
        assert_eq!(
            (att.image_id, att.target_dev.as_deref()),
            (iso_id, Some("sda"))
        );

        assert_eq!(
            run_ok(&srv.url, &["media", "eject", "iso-box", "--dev", "sda"]).await,
            "Ejected media from iso-box.\n"
        );
        assert_eq!(
            cap_ej.lock().unwrap().take().unwrap().target_dev.as_deref(),
            Some("sda")
        );
    }

    #[tokio::test]
    async fn node_metrics_machine_metrics_and_move_cli_flows() {
        #[derive(serde::Deserialize)]
        struct LimitQ {
            limit: Option<u32>,
        }

        let mid: Uuid = "22222222-2222-2222-2222-222222222222".parse().unwrap();
        let jid: Uuid = "33333333-3333-3333-3333-333333333333".parse().unwrap();
        let m = sample_machine("box-1", &mid.to_string());
        let cap_move: Arc<Mutex<Vec<MoveMachineRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_lim = Arc::new(Mutex::new(Vec::<(String, Option<u32>)>::new()));
        let (lim_node, lim_vm, move_sink) = (
            Arc::clone(&cap_lim),
            Arc::clone(&cap_lim),
            Arc::clone(&cap_move),
        );
        let mut moved = sample_job(
            jid,
            JobKind::RestoreMachine,
            JobState::Succeeded,
            Some(mid),
            "Moved",
        );
        moved.machine_name = Some("box-1".into());
        let (job_post, job_get) = (moved.clone(), moved);

        let srv = MockServer::start(
            Router::new()
                .route(
                    "/api/machines",
                    get(move || {
                        let ms = vec![m.clone()];
                        async move { Json(ms) }
                    }),
                )
                .route(
                    "/api/nodes/kvm-01/metrics",
                    get(move |Query(q): Query<LimitQ>| {
                        let lim = Arc::clone(&lim_node);
                        async move {
                            lim.lock().unwrap().push(("node".into(), q.limit));
                            Json(NodeMetricsHistory {
                                node_id: "kvm-01".into(),
                                points: vec![NodeMetricsPoint {
                                    ts: OffsetDateTime::UNIX_EPOCH,
                                    cpu_usage_pct: Some(23.5),
                                    load_avg_1m: Some(1.42),
                                    memory_used_mib: 8192,
                                    memory_total_mib: 32768,
                                    disk_used_gib: 120,
                                    disk_total_gib: 500,
                                    disk_read_bytes_per_sec: Some(2 * 1024 * 1024),
                                    disk_write_bytes_per_sec: Some(512 * 1024),
                                    net_rx_bytes_per_sec: Some(1024 * 1024),
                                    net_tx_bytes_per_sec: Some(256 * 1024),
                                    running_vms: 3,
                                    ws_rtt_ms: Some(4),
                                }],
                            })
                        }
                    }),
                )
                .route(
                    &format!("/api/machines/{mid}/metrics"),
                    get(move |Query(q): Query<LimitQ>| {
                        let lim = Arc::clone(&lim_vm);
                        async move {
                            lim.lock().unwrap().push(("machine".into(), q.limit));
                            Json(MachineMetricsHistory {
                                machine_id: mid,
                                points: vec![MachineMetricsPoint {
                                    ts: OffsetDateTime::UNIX_EPOCH,
                                    cpu_pct: 12.5,
                                    memory_used_mib: Some(1024),
                                    memory_total_mib: 2048,
                                    disk_used_bytes: Some(4 * 1024 * 1024 * 1024),
                                }],
                            })
                        }
                    }),
                )
                .route(
                    &format!("/api/machines/{mid}/move"),
                    post(move |Json(req): Json<MoveMachineRequest>| {
                        let (sink, j) = (Arc::clone(&move_sink), job_post.clone());
                        async move {
                            sink.lock().unwrap().push(req);
                            (StatusCode::ACCEPTED, Json(j))
                        }
                    }),
                )
                .route(
                    &format!("/api/jobs/{jid}"),
                    get(move || {
                        let j = job_get.clone();
                        async move { Json(j) }
                    }),
                ),
        )
        .await;

        let out = run_ok(&srv.url, &["node", "metrics", "kvm-01", "--limit", "5"]).await;
        for needle in ["TIME", "23.5%", "1.42", "4 ms"] {
            assert!(out.contains(needle), "{out}");
        }

        let parsed: Value = serde_json::from_str(
            &run_ok(&srv.url, &["--json", "metrics", "box-1", "--limit", "10"]).await,
        )
        .unwrap();
        assert_eq!(
            (&parsed["machine_id"], &parsed["points"][0]["cpu_pct"]),
            (&json!(mid.to_string()), &json!(12.5))
        );

        let out = run_ok(
            &srv.url,
            &[
                "move",
                "box-1",
                "--node",
                "kvm-02",
                "--keep-running",
                "--no-wait",
            ],
        )
        .await;
        assert!(
            out.contains("Move box-1 to node kvm-02: queued as job"),
            "{out}"
        );

        assert_eq!(
            run_ok(&srv.url, &["move", "box-1", "--node", "kvm-02"]).await,
            "Move box-1 to node kvm-02: done.\n"
        );

        assert_eq!(
            cap_lim.lock().unwrap().as_slice(),
            &[("node".into(), Some(5)), ("machine".into(), Some(10))]
        );
        let moves = cap_move.lock().unwrap();
        assert_eq!(moves.len(), 2);
        assert_eq!(
            (moves[0].target_node_id.as_str(), moves[0].keep_running),
            ("kvm-02", Some(true))
        );
        assert_eq!(
            (
                moves[1].target_node_id.as_str(),
                moves[1].keep_running,
                moves[1].force_break_isolated
            ),
            ("kvm-02", None, None)
        );
    }

    #[tokio::test]
    async fn create_list_move_and_groups_cli_support_rbac_labels_tags_and_groups() {
        #[derive(serde::Deserialize)]
        struct MachineQ {
            node_id: Option<String>,
            group_id: Option<Uuid>,
            tag: Option<String>,
        }
        type CapturedQuery = Arc<Mutex<Option<(Option<String>, Option<Uuid>, Option<String>)>>>;

        let gid: Uuid = "44444444-4444-4444-4444-444444444444".parse().unwrap();
        let mid: Uuid = "55555555-5555-5555-5555-555555555555".parse().unwrap();
        let jid: Uuid = "66666666-6666-6666-6666-666666666666".parse().unwrap();
        let mut m = sample_machine("qa-vm", &mid.to_string());
        m.group_id = Some(gid);
        m.group_name = Some("QA".into());
        m.visibility = MachineVisibility::Group;
        m.tags = vec!["qa".into(), "gpu-test".into()];

        let cap_create: Arc<Mutex<Option<CreateMachineRequest>>> = Arc::new(Mutex::new(None));
        let cap_move: Arc<Mutex<Option<MoveMachineRequest>>> = Arc::new(Mutex::new(None));
        let cap_query: CapturedQuery = Arc::new(Mutex::new(None));
        let (c_cr, c_mv, c_q) = (
            Arc::clone(&cap_create),
            Arc::clone(&cap_move),
            Arc::clone(&cap_query),
        );
        let (m_create, m_list) = (m.clone(), vec![m]);
        let mut job = sample_job(
            jid,
            JobKind::CreateMachine,
            JobState::Queued,
            Some(mid),
            "Queued",
        );
        job.machine_name = Some("qa-vm".into());
        let (job_cr, job_mv) = (job.clone(), job);

        let srv = MockServer::start(
            Router::new()
                .route(
                    "/api/catalog",
                    get(|| async {
                        let mut cat = sample_catalog();
                        cat.os.push(os_entry(
                            "ubuntu-24.04-server",
                            OsFamily::Linux,
                            Some(Resources {
                                vcpus: 1,
                                memory_mib: 1024,
                                disk_gib: 16,
                            }),
                        ));
                        Json(cat)
                    }),
                )
                .route(
                    "/api/machines",
                    get(move |Query(q): Query<MachineQ>| {
                        let (sink, ms) = (Arc::clone(&c_q), m_list.clone());
                        async move {
                            *sink.lock().unwrap() = Some((q.node_id, q.group_id, q.tag));
                            Json(ms)
                        }
                    })
                    .post(move |Json(req): Json<CreateMachineRequest>| {
                        let (sink, machine, job) =
                            (Arc::clone(&c_cr), m_create.clone(), job_cr.clone());
                        async move {
                            *sink.lock().unwrap() = Some(req);
                            (
                                StatusCode::ACCEPTED,
                                Json(CreateMachineResponse { machine, job }),
                            )
                        }
                    }),
                )
                .route(
                    &format!("/api/machines/{mid}/move"),
                    post(move |Json(req): Json<MoveMachineRequest>| {
                        let (sink, job) = (Arc::clone(&c_mv), job_mv.clone());
                        async move {
                            *sink.lock().unwrap() = Some(req);
                            (StatusCode::ACCEPTED, Json(job))
                        }
                    }),
                )
                .route(
                    "/api/groups",
                    get(move || async move {
                        Json(vec![Group {
                            id: gid,
                            slug: "qa".into(),
                            name: "QA".into(),
                            description: "QA engineers".into(),
                            member_count: 3,
                            machine_count: 1,
                            quota: None,
                            created_at: OffsetDateTime::UNIX_EPOCH,
                            updated_at: OffsetDateTime::UNIX_EPOCH,
                        }])
                    }),
                ),
        )
        .await;

        let gid_s = gid.to_string();
        run_ok(
            &srv.url,
            &[
                "create",
                "qa-vm",
                "--os",
                "ubuntu-24.04-server",
                "--node-label",
                "gpu",
                "--node-label",
                "region=us-east",
                "--tag",
                "QA",
                "--tag",
                "gpu-test",
                "--group",
                &gid_s,
                "--visibility",
                "group",
            ],
        )
        .await;
        let req = cap_create.lock().unwrap().take().unwrap();
        assert_eq!(req.node_labels, vec!["gpu", "region=us-east"]);
        assert_eq!(req.tags, vec!["qa", "gpu-test"]);
        assert_eq!(
            (req.group_id, req.visibility),
            (Some(gid), Some(MachineVisibility::Group))
        );

        let out = run_ok(
            &srv.url,
            &[
                "machines", "--node", "kvm-01", "--group", &gid_s, "--tag", "qa",
            ],
        )
        .await;
        assert!(
            out.contains("group (QA)") && out.contains("qa,gpu-test"),
            "{out}"
        );
        assert_eq!(
            cap_query.lock().unwrap().take().unwrap(),
            (Some("kvm-01".into()), Some(gid), Some("qa".into()))
        );

        run_ok(
            &srv.url,
            &[
                "move",
                "qa-vm",
                "--node",
                "kvm-02",
                "--force-break-isolated",
                "--no-wait",
            ],
        )
        .await;
        assert_eq!(
            cap_move
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .force_break_isolated,
            Some(true)
        );

        let out = run_ok(&srv.url, &["groups"]).await;
        assert!(out.contains("QA") && out.contains(&gid_s), "{out}");
    }
}
