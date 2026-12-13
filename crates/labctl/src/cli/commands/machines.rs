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
use crate::cli::args::MediaCommand;
use crate::client::{ClientError, resolve_image_by_kind};
use crate::render;

/// Parsed arguments for `labctl create`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct mirrors clap's parsed `labctl create` options"
)]
pub(crate) struct CreateArgs {
    pub name: String,
    pub os: Option<String>,
    pub os_family: Option<String>,
    pub size: Option<String>,
    pub cpus: Option<u32>,
    pub memory_gib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub image: Option<String>,
    pub iso: Option<String>,
    pub disk_bus: Option<String>,
    pub secure_boot: Option<bool>,
    pub tpm: Option<bool>,
    pub attach_virtio_win: bool,
    pub no_virtio_win: bool,
    pub packs: Vec<String>,
    pub no_clean_snapshot: bool,
    pub expires: Option<String>,
    pub net: String,
    pub node: Option<String>,
    pub node_labels: Vec<String>,
    pub tags: Vec<String>,
    pub group: Option<Uuid>,
    pub visibility: Option<String>,
    pub count: Option<u32>,
    pub wait: bool,
}

/// Parsed arguments for `labctl resize`.
pub(crate) struct ResizeArgs {
    pub machine: String,
    pub size: Option<String>,
    pub cpus: Option<u32>,
    pub memory_gib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub restart: bool,
    pub wait: bool,
}

/// Parsed arguments for `labctl clone`.
pub(crate) struct CloneArgs {
    pub source: String,
    pub name: String,
    pub snapshot: Option<String>,
    pub from_snapshot: Option<String>,
    pub warm_checkpoint: bool,
    pub start: bool,
    pub notes: Option<String>,
    pub expires: Option<String>,
    pub wait: bool,
}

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

pub(crate) async fn move_machine(
    ctx: &mut Context<'_>,
    machine: &str,
    target_node_id: &str,
    keep_running: bool,
    force_break_isolated: bool,
    no_wait: bool,
) -> Result<(), ClientError> {
    let target = target_node_id.trim();
    if target.is_empty() {
        return Err(ClientError::local(
            "Target node id cannot be empty",
            Some("Pass --node <target-node-id> (see `labctl node list`)."),
        ));
    }
    let m = ctx.client.api().resolve(machine).await?;
    let req = MoveMachineRequest {
        target_node_id: target.to_owned(),
        keep_running: keep_running.then_some(true),
        force_break_isolated: force_break_isolated.then_some(true),
    };
    let job = ctx.client.move_machine(m.id, &req).await?;
    let what = format!("Move {} to node {target}", m.name);
    ctx.finish_job(PendingJob {
        job,
        what: &what,
        wait: !no_wait,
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
    use lab_core::{
        CatalogOs, CatalogPreset, CatalogResponse, Estimate, ImageSetup, OsFamily,
        ResizeMachineRequest, Resources,
    };

    use super::*;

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

    #[test]
    fn default_size_picks_smallest_fitting_preset() {
        let cat = sample_catalog();

        let ubuntu_server = os_entry(
            "ubuntu-24.04-server",
            OsFamily::Linux,
            Some(Resources {
                vcpus: 1,
                memory_mib: 1024,
                disk_gib: 8,
            }),
        );
        assert_eq!(default_size_for(&cat, &ubuntu_server), SizePreset::Small);

        let ubuntu_desktop = os_entry(
            "ubuntu-24.04-desktop",
            OsFamily::Linux,
            Some(Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 25,
            }),
        );
        assert_eq!(default_size_for(&cat, &ubuntu_desktop), SizePreset::Medium);

        let win11 = os_entry(
            "win11-24h2",
            OsFamily::Windows,
            Some(Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
            }),
        );
        assert_eq!(default_size_for(&cat, &win11), SizePreset::Small);

        let macos = os_entry(
            "macos-26",
            OsFamily::MacOs,
            Some(Resources {
                vcpus: 4,
                memory_mib: 8192,
                disk_gib: 64,
            }),
        );
        assert_eq!(default_size_for(&cat, &macos), SizePreset::Large);

        let no_min = os_entry("custom-linux", OsFamily::Linux, None);
        assert_eq!(default_size_for(&cat, &no_min), SizePreset::Small);

        // Falls back to `Resources::preset` when catalog presets list is empty.
        let empty_cat = CatalogResponse {
            os: vec![],
            presets: vec![],
            media: vec![],
        };
        assert_eq!(
            default_size_for(&empty_cat, &ubuntu_desktop),
            SizePreset::Medium
        );
    }

    #[test]
    fn resolve_resize_presets_overrides_and_grown_disk() {
        use crate::client::tests::machine as sample_machine;

        let cat = sample_catalog();

        // 1. Linux preset upgrade (small -> medium) grows disk normally.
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
        assert_eq!(req.vcpus, Some(4));
        assert_eq!(req.memory_mib, Some(4096));
        assert_eq!(req.disk_gib, Some(40));
        assert!(!req.restart);
        assert_eq!(
            target,
            Resources {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 40,
            }
        );

        // 2. Grown disk is preserved when selecting a preset with a smaller disk.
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
        assert_eq!(req.vcpus, Some(2));
        assert_eq!(req.memory_mib, Some(2048));
        assert_eq!(req.disk_gib, Some(60));
        assert!(req.restart);
        assert_eq!(target.disk_gib, 60);

        // 3. Explicit field overrides win over the preset (including Windows presets).
        let mut win = sample_machine("win11-1", "3f2a0000-0000-4000-8000-000000000003");
        win.os = OsFamily::Windows;
        win.resources = Resources {
            vcpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
        };
        let (req, target) = resolve_resize_request(
            &win,
            None, // falls back to Resources::preset
            ResizeSpec {
                size: Some(SizePreset::Large),
                vcpus: Some(6),
                disk_gib: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(req.vcpus, Some(6));
        assert_eq!(req.memory_mib, Some(16384));
        assert_eq!(req.disk_gib, Some(200));
        assert_eq!(target.vcpus, 6);
        assert_eq!(target.memory_mib, 16384);
        assert_eq!(target.disk_gib, 200);

        // 4. Single-field override leaves other fields None in the request.
        let (req, target) = resolve_resize_request(
            &linux,
            None,
            ResizeSpec {
                vcpus: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(req.vcpus, Some(4));
        assert_eq!(req.memory_mib, None);
        assert_eq!(req.disk_gib, None);
        assert_eq!(target.vcpus, 4);
        assert_eq!(target.memory_mib, 2048);
        assert_eq!(target.disk_gib, 24);

        // 5. Empty spec and SizePreset::Custom are rejected locally.
        let err = resolve_resize_request(&linux, None, ResizeSpec::default()).unwrap_err();
        assert!(err.message().contains("size"), "{err}");
        let err = resolve_resize_request(
            &linux,
            None,
            ResizeSpec {
                size: Some(SizePreset::Custom),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.message().contains("small, medium, or large"), "{err}");
    }

    #[tokio::test]
    async fn resize_cli_validates_locally_and_runs_against_mock_server() {
        use std::sync::{Arc, Mutex};

        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use clap::Parser;
        use lab_core::{Job, JobKind};
        use uuid::Uuid;

        use crate::cli::{Cli, run};
        use crate::client::tests::machine as sample_machine;

        // Local validation fails without hitting the network (closed port 9).
        let cli = Cli::try_parse_from(["labctl", "--url", "http://127.0.0.1:9", "resize", "web-1"])
            .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(cli, &mut out, &mut err).await;
        assert_eq!(code, 1);
        let stderr = String::from_utf8(err).unwrap();
        assert!(stderr.contains("--size"), "{stderr}");
        assert!(out.is_empty());

        // Mock server handling machines list, catalog, POST /resize, and GET /jobs/{id}.
        let mut m = sample_machine("web-1", "3f2a0000-0000-4000-8000-000000000001");
        m.resources.disk_gib = 60;
        let machine_id = m.id;
        let job_id = Uuid::new_v4();
        let captured: Arc<Mutex<Option<ResizeMachineRequest>>> = Arc::new(Mutex::new(None));
        let cap_clone = Arc::clone(&captured);
        let m_for_list = m.clone();

        let router = Router::new()
            .route(
                "/api/machines",
                get(move || {
                    let list = vec![m_for_list.clone()];
                    async move { Json(list) }
                }),
            )
            .route("/api/catalog", get(|| async { Json(sample_catalog()) }))
            .route(
                "/api/machines/{id}/resize",
                post(
                    move |Path(id): Path<Uuid>,
                          State(cap): State<Arc<Mutex<Option<ResizeMachineRequest>>>>,
                          Json(req): Json<ResizeMachineRequest>| async move {
                        assert_eq!(id, machine_id);
                        *cap.lock().unwrap() = Some(req);
                        let job = Job {
                            id: job_id,
                            kind: JobKind::ResizeMachine,
                            state: JobState::Queued,
                            machine_id: Some(id),
                            machine_name: None,
                            machine_imported: None,
                            user_id: Some(Uuid::nil()),
                            message: "Resizing".into(),
                            progress: None,
                            eta_seconds: None,
                            step_index: None,
                            step_count: None,
                            step_label: None,
                            steps: vec![],
                            error: None,
                            created_at: time::OffsetDateTime::UNIX_EPOCH,
                            updated_at: time::OffsetDateTime::UNIX_EPOCH,
                        };
                        (StatusCode::ACCEPTED, Json(job))
                    },
                ),
            )
            .route(
                "/api/jobs/{id}",
                get(move |Path(id): Path<Uuid>| async move {
                    assert_eq!(id, job_id);
                    Json(Job {
                        id,
                        kind: JobKind::ResizeMachine,
                        state: JobState::Succeeded,
                        machine_id: Some(machine_id),
                        machine_name: None,
                        machine_imported: None,
                        user_id: Some(Uuid::nil()),
                        message: "Resized".into(),
                        progress: Some(1.0),
                        eta_seconds: None,
                        step_index: None,
                        step_count: None,
                        step_label: None,
                        steps: vec![],
                        error: None,
                        created_at: time::OffsetDateTime::UNIX_EPOCH,
                        updated_at: time::OffsetDateTime::UNIX_EPOCH,
                    })
                }),
            )
            .with_state(cap_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let url = format!("http://{addr}");

        // Queued without --wait, preset 'small' preserves grown 60 GiB disk, --cpus overrides preset.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "resize",
            "web-1",
            "--size",
            "small",
            "--cpus",
            "3",
            "--restart",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(cli, &mut out, &mut err).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("Resize web-1 (3 vCPUs, 2 GiB RAM, 60 GiB disk): queued as job"),
            "{stdout}"
        );
        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(req.vcpus, Some(3));
        assert_eq!(req.memory_mib, Some(2048));
        assert_eq!(req.disk_gib, Some(60));
        assert!(req.restart);

        // With --wait and --json: waits for Succeeded job and prints JSON.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "--json",
            "resize",
            "web-1",
            "--memory-gib",
            "8",
            "--wait",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(cli, &mut out, &mut err).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["kind"], "resize_machine");
        assert_eq!(v["state"], "succeeded");
        let req = captured.lock().unwrap().take().unwrap();
        assert_eq!(req.vcpus, None);
        assert_eq!(req.memory_mib, Some(8192));
        assert_eq!(req.disk_gib, None);
        assert!(!req.restart);
    }

    #[tokio::test]
    async fn make_image_json_emits_image_and_job_with_and_without_wait() {
        use axum::Router;
        use axum::routing::{get, post};
        use clap::Parser as _;
        use uuid::Uuid;

        use crate::cli::{Cli, run};

        let mid = Uuid::new_v4();
        let img_id = Uuid::new_v4();
        let jid = Uuid::new_v4();

        let make_img_json = move |state: &str| {
            serde_json::json!({
                "id": img_id,
                "name": "Base Win11",
                "catalog_id": "win11-24h2",
                "kind": "golden",
                "state": state,
                "path": "/var/lib/testlab/images/base.qcow2",
                "size_bytes": 1024,
                "sha256": null,
                "managed": true,
                "used_by": 0,
                "job_id": jid,
                "error": null,
                "created_at": "2026-01-01T00:00:00Z"
            })
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/api/machines",
                get(move || async move {
                    serde_json::json!([{
                        "id": mid,
                        "name": "win-1",
                        "owner_id": Uuid::nil(),
                        "owner_login": "alice@example.com",
                        "os": "windows",
                        "os_variant": "win11-24h2",
                        "provider": "libvirt",
                        "node_id": "local",
                        "node_name": "local",
                        "backend_ref": "tl-win-1",
                        "state": "stopped",
                        "resources": { "vcpus": 4, "memory_mib": 4096, "disk_gib": 60 },
                        "ip_address": null,
                        "notes": "",
                        "shared": false,
                        "imported": false,
                        "created_at": "2026-01-01T00:00:00Z",
                        "state_changed_at": "2026-01-01T00:00:00Z",
                        "expires_at": null
                    }])
                    .to_string()
                }),
            )
            .route(
                "/api/machines/{id}/make-image",
                post(move || async move {
                    serde_json::json!({
                        "image": make_img_json("pending"),
                        "job": {
                            "id": jid,
                            "kind": "make_image",
                            "state": "queued",
                            "machine_id": mid,
                            "user_id": Uuid::nil(),
                            "message": "Queued",
                            "created_at": "2026-01-01T00:00:00Z",
                            "updated_at": "2026-01-01T00:00:00Z"
                        }
                    })
                    .to_string()
                }),
            )
            .route(
                "/api/jobs/{id}",
                get(move || async move {
                    serde_json::json!({
                        "id": jid,
                        "kind": "make_image",
                        "state": "succeeded",
                        "machine_id": mid,
                        "user_id": Uuid::nil(),
                        "message": "Done",
                        "created_at": "2026-01-01T00:00:00Z",
                        "updated_at": "2026-01-01T00:00:00Z"
                    })
                    .to_string()
                }),
            )
            .route(
                "/api/images",
                get(move || async move { serde_json::json!([make_img_json("ready")]).to_string() }),
            );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        // 1. Without --wait: JSON preserves both image and job.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "--json",
            "make-image",
            "win-1",
            "Base Win11",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run(cli, &mut out, &mut err).await, 0);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["image"]["id"], img_id.to_string());
        assert_eq!(v["job"]["id"], jid.to_string());

        // 2. With --wait: JSON includes refreshed ready image and succeeded job.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "--json",
            "make-image",
            "win-1",
            "Base Win11",
            "--wait",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run(cli, &mut out, &mut err).await, 0);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["image"]["id"], img_id.to_string());
        assert_eq!(v["image"]["state"], "ready");
        assert_eq!(v["job"]["state"], "succeeded");

        srv.abort();
    }

    #[tokio::test]
    async fn create_iso_make_image_mode_and_media_cli_commands() {
        use std::sync::{Arc, Mutex};

        use axum::extract::Path;
        use axum::http::StatusCode;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use clap::Parser as _;
        use lab_core::{
            AttachMediaRequest, AttachedMedia, CreateMachineRequest, DiskBus, EjectMediaRequest,
            Job, JobKind, MakeImageMode, MakeImageRequest,
        };

        use crate::cli::{Cli, run};
        use crate::client::tests::machine as sample_machine;

        let mid = Uuid::new_v4();
        let iso_id = Uuid::new_v4();
        let raw_base_id = Uuid::new_v4();
        let create_job_id = Uuid::new_v4();
        let media_job_id = Uuid::new_v4();
        let img_job_id = Uuid::new_v4();
        let new_img_id = Uuid::new_v4();

        let captured_create: Arc<Mutex<Vec<CreateMachineRequest>>> = Arc::new(Mutex::new(vec![]));
        let captured_make_img: Arc<Mutex<Option<MakeImageRequest>>> = Arc::new(Mutex::new(None));
        let captured_attach: Arc<Mutex<Option<AttachMediaRequest>>> = Arc::new(Mutex::new(None));
        let captured_eject: Arc<Mutex<Option<EjectMediaRequest>>> = Arc::new(Mutex::new(None));

        let create_cap = Arc::clone(&captured_create);
        let make_img_cap = Arc::clone(&captured_make_img);
        let attach_cap = Arc::clone(&captured_attach);
        let eject_cap = Arc::clone(&captured_eject);

        let vm = sample_machine("iso-box", &mid.to_string());
        let vm_list = vm.clone();
        let vm_create = vm.clone();
        let vm_eject = vm.clone();

        let images_json = serde_json::json!([
            {
                "id": iso_id,
                "catalog_id": "custom",
                "kind": "iso",
                "name": "Debian 13",
                "path": "/srv/images/debian-13.iso",
                "state": "ready",
                "size_bytes": 650_000_000,
                "sha256": "abc",
                "managed": true,
                "used_by": 0,
                "used_by_names": [],
                "job_id": null,
                "error": null,
                "created_at": "2026-01-01T00:00:00Z",
                "custom_iso": {
                    "description": "Debian installer",
                    "os": "linux",
                    "created_by": Uuid::nil(),
                    "created_by_login": "alice@example.com"
                },
                "baked_packs": []
            },
            {
                "id": raw_base_id,
                "catalog_id": "custom",
                "kind": "golden",
                "name": "Debian 13",
                "path": "/srv/images/debian-13.qcow2",
                "state": "ready",
                "size_bytes": 4_000_000_000_u64,
                "sha256": "def",
                "managed": true,
                "used_by": 0,
                "used_by_names": [],
                "job_id": null,
                "error": null,
                "created_at": "2026-01-01T00:00:00Z",
                "custom": {
                    "description": "",
                    "os": "linux",
                    "created_by": Uuid::nil(),
                    "created_by_login": "alice@example.com",
                    "source_machine_id": mid,
                    "source_machine_name": "iso-box",
                    "disk_gib": 40,
                    "boot_mode": "raw"
                },
                "baked_packs": []
            }
        ]);

        let app = Router::new()
            .route("/api/catalog", get(|| async { Json(sample_catalog()) }))
            .route(
                "/api/images",
                get(move || {
                    let v = images_json.clone();
                    async move { Json(v) }
                }),
            )
            .route(
                "/api/machines",
                get(move || {
                    let list = vec![vm_list.clone()];
                    async move { Json(list) }
                })
                .post(move |Json(req): Json<CreateMachineRequest>| {
                    let cap = Arc::clone(&create_cap);
                    let m = vm_create.clone();
                    async move {
                        cap.lock().unwrap().push(req);
                        (
                            StatusCode::ACCEPTED,
                            Json(serde_json::json!({
                                "machine": m,
                                "job": Job {
                                    id: create_job_id,
                                    kind: JobKind::CreateMachine,
                                    state: JobState::Queued,
                                    machine_id: Some(mid),
                                    machine_name: None,
                                    machine_imported: None,
                                    user_id: Some(Uuid::nil()),
                                    message: "Queued".into(),
                                    progress: None,
                                    eta_seconds: None,
                                    step_index: None,
                                    step_count: None,
                                    step_label: None,
                                    steps: vec![],
                                    error: None,
                                    created_at: time::OffsetDateTime::UNIX_EPOCH,
                                    updated_at: time::OffsetDateTime::UNIX_EPOCH,
                                }
                            })),
                        )
                    }
                }),
            )
            .route(
                "/api/machines/{id}/make-image",
                post(
                    move |Path(id): Path<Uuid>, Json(req): Json<MakeImageRequest>| {
                        let cap = Arc::clone(&make_img_cap);
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            (
                                StatusCode::ACCEPTED,
                                Json(serde_json::json!({
                                    "image": {
                                        "id": new_img_id,
                                        "name": "Debian Snapshot",
                                        "catalog_id": "custom",
                                        "kind": "golden",
                                        "state": "pending",
                                        "path": "/srv/images/new.qcow2",
                                        "size_bytes": null,
                                        "sha256": null,
                                        "managed": true,
                                        "used_by": 0,
                                        "job_id": img_job_id,
                                        "error": null,
                                        "created_at": "2026-01-01T00:00:00Z"
                                    },
                                    "job": {
                                        "id": img_job_id,
                                        "kind": "make_image",
                                        "state": "queued",
                                        "machine_id": mid,
                                        "user_id": Uuid::nil(),
                                        "message": "Queued",
                                        "created_at": "2026-01-01T00:00:00Z",
                                        "updated_at": "2026-01-01T00:00:00Z"
                                    }
                                })),
                            )
                        }
                    },
                ),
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
                .post(
                    move |Path(id): Path<Uuid>, Json(req): Json<AttachMediaRequest>| {
                        let cap = Arc::clone(&attach_cap);
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            (
                                StatusCode::ACCEPTED,
                                Json(Job {
                                    id: media_job_id,
                                    kind: JobKind::UpdateMedia,
                                    state: JobState::Queued,
                                    machine_id: Some(id),
                                    machine_name: None,
                                    machine_imported: None,
                                    user_id: Some(Uuid::nil()),
                                    message: "Attaching".into(),
                                    progress: None,
                                    eta_seconds: None,
                                    step_index: None,
                                    step_count: None,
                                    step_label: None,
                                    steps: vec![],
                                    error: None,
                                    created_at: time::OffsetDateTime::UNIX_EPOCH,
                                    updated_at: time::OffsetDateTime::UNIX_EPOCH,
                                }),
                            )
                        }
                    },
                ),
            )
            .route(
                "/api/machines/{id}/media/eject",
                post(
                    move |Path(id): Path<Uuid>, Json(req): Json<EjectMediaRequest>| {
                        let cap = Arc::clone(&eject_cap);
                        let m = vm_eject.clone();
                        async move {
                            assert_eq!(id, mid);
                            *cap.lock().unwrap() = Some(req);
                            Json(m)
                        }
                    },
                ),
            )
            .route(
                "/api/jobs/{id}",
                get(move |Path(id): Path<Uuid>| async move {
                    assert_eq!(id, media_job_id);
                    Json(Job {
                        id,
                        kind: JobKind::UpdateMedia,
                        state: JobState::Succeeded,
                        machine_id: Some(mid),
                        machine_name: None,
                        machine_imported: None,
                        user_id: Some(Uuid::nil()),
                        message: "Attached".into(),
                        progress: Some(1.0),
                        eta_seconds: None,
                        step_index: None,
                        step_count: None,
                        step_label: None,
                        steps: vec![],
                        error: None,
                        created_at: time::OffsetDateTime::UNIX_EPOCH,
                        updated_at: time::OffsetDateTime::UNIX_EPOCH,
                    })
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        // 1. labctl create --iso with hardware flags (no --os required; picks ISO despite same-name base image).
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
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
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );

        // 2. labctl create --base-image for custom raw base image (catalog_id == "custom", no --os).
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "create",
            "iso-clone",
            "--base-image",
            "Debian 13",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );

        {
            let creates = captured_create.lock().unwrap();
            assert_eq!(creates.len(), 2);
            assert_eq!(creates[0].iso_image_id, Some(iso_id));
            assert_eq!(creates[0].os, OsFamily::Linux);
            assert_eq!(creates[0].os_variant, "custom-iso");
            assert_eq!(creates[0].disk_bus, Some(DiskBus::Sata));
            assert_eq!(creates[0].secure_boot, Some(true));
            assert_eq!(creates[0].tpm, Some(true));
            assert_eq!(creates[0].attach_virtio_win, Some(false));
            assert_eq!(creates[1].base_image_id, Some(raw_base_id));
            assert_eq!(creates[1].os, OsFamily::Linux);
            assert_eq!(creates[1].os_variant, "custom");
            assert_eq!(creates[1].size, SizePreset::Medium);
        }

        // 3. labctl make-image --mode raw.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "make-image",
            "iso-box",
            "Debian Snapshot",
            "--mode",
            "raw",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let mk = captured_make_img.lock().unwrap().take().unwrap();
        assert_eq!(mk.mode, MakeImageMode::Raw);

        // 4. labctl media list.
        let cli =
            Cli::try_parse_from(["labctl", "--url", &url, "media", "list", "iso-box"]).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("DEVICE  MEDIA      IMAGE ID"), "{stdout}");
        assert!(stdout.contains("sda     Debian 13"), "{stdout}");
        assert!(stdout.contains("#1"), "{stdout}");

        // 5. labctl media attach --dev sda --wait.
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "media",
            "attach",
            "iso-box",
            "Debian 13",
            "--dev",
            "sda",
            "--wait",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("Attach \"Debian 13\" to iso-box: done."),
            "{stdout}"
        );
        let att = captured_attach.lock().unwrap().take().unwrap();
        assert_eq!(att.image_id, iso_id);
        assert_eq!(att.target_dev.as_deref(), Some("sda"));

        // 6. labctl media eject --dev sda.
        let cli = Cli::try_parse_from([
            "labctl", "--url", &url, "media", "eject", "iso-box", "--dev", "sda",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert_eq!(stdout, "Ejected media from iso-box.\n");
        let ej = captured_eject.lock().unwrap().take().unwrap();
        assert_eq!(ej.target_dev.as_deref(), Some("sda"));

        srv.abort();
    }

    #[tokio::test]
    async fn node_metrics_machine_metrics_and_move_cli_flows() {
        use std::sync::{Arc, Mutex};

        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::{Json, Router, routing::get, routing::post};
        use clap::Parser as _;
        use lab_core::{
            Job, JobKind, JobState, MachineMetricsHistory, MachineMetricsPoint, MoveMachineRequest,
            NodeMetricsHistory, NodeMetricsPoint,
        };
        use time::OffsetDateTime;

        use crate::cli::{Cli, run};

        #[derive(serde::Deserialize)]
        struct LimitQ {
            limit: Option<u32>,
        }
        type CapturedLimits = Arc<Mutex<Vec<(String, Option<u32>)>>>;

        let mid: Uuid = "22222222-2222-2222-2222-222222222222".parse().unwrap();
        let jid: Uuid = "33333333-3333-3333-3333-333333333333".parse().unwrap();
        let m = crate::client::tests::machine("box-1", &mid.to_string());
        let captured_move: Arc<Mutex<Vec<MoveMachineRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_limits: CapturedLimits = Arc::new(Mutex::new(Vec::new()));

        let moved_job = Job {
            id: jid,
            kind: JobKind::RestoreMachine,
            state: JobState::Succeeded,
            machine_id: Some(mid),
            machine_name: Some("box-1".into()),
            machine_imported: None,
            user_id: Some(Uuid::nil()),
            message: "Moved".into(),
            progress: Some(1.0),
            eta_seconds: None,
            step_index: None,
            step_count: None,
            step_label: None,
            steps: vec![],
            error: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        };

        let lim_node = Arc::clone(&captured_limits);
        let lim_vm = Arc::clone(&captured_limits);
        let move_sink = Arc::clone(&captured_move);
        let m_list = vec![m];
        let job_post = moved_job.clone();
        let job_get = moved_job;

        let app = Router::new()
            .route(
                "/api/machines",
                get(move || {
                    let ms = m_list.clone();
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
                    let sink = Arc::clone(&move_sink);
                    let job = job_post.clone();
                    async move {
                        sink.lock().unwrap().push(req);
                        (StatusCode::ACCEPTED, Json(job))
                    }
                }),
            )
            .route(
                &format!("/api/jobs/{jid}"),
                get(move || {
                    let job = job_get.clone();
                    async move { Json(job) }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        // 1. labctl node metrics kvm-01 --limit 5
        let cli = Cli::try_parse_from([
            "labctl", "--url", &url, "node", "metrics", "kvm-01", "--limit", "5",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("TIME"), "{stdout}");
        assert!(stdout.contains("23.5%"), "{stdout}");
        assert!(stdout.contains("1.42"), "{stdout}");
        assert!(stdout.contains("4 ms"), "{stdout}");

        // 2. labctl metrics box-1 --limit 10 --json
        let cli = Cli::try_parse_from([
            "labctl", "--url", &url, "--json", "metrics", "box-1", "--limit", "10",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["machine_id"], mid.to_string());
        assert_eq!(parsed["points"][0]["cpu_pct"], 12.5);

        // 3. labctl move box-1 --node kvm-02 --keep-running --no-wait
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "move",
            "box-1",
            "--node",
            "kvm-02",
            "--keep-running",
            "--no-wait",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("Move box-1 to node kvm-02: queued as job"),
            "{stdout}"
        );

        // 4. labctl move box-1 --node kvm-02 (waits by default)
        let cli =
            Cli::try_parse_from(["labctl", "--url", &url, "move", "box-1", "--node", "kvm-02"])
                .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert_eq!(stdout, "Move box-1 to node kvm-02: done.\n");

        {
            let lims = captured_limits.lock().unwrap();
            assert_eq!(
                lims.as_slice(),
                &[("node".into(), Some(5)), ("machine".into(), Some(10))]
            );
            let moves = captured_move.lock().unwrap();
            assert_eq!(moves.len(), 2);
            assert_eq!(moves[0].target_node_id, "kvm-02");
            assert_eq!(moves[0].keep_running, Some(true));
            assert_eq!(moves[1].target_node_id, "kvm-02");
            assert_eq!(moves[1].keep_running, None);
            assert_eq!(moves[1].force_break_isolated, None);
        }

        srv.abort();
    }

    #[tokio::test]
    async fn create_list_move_and_groups_cli_support_rbac_labels_tags_and_groups() {
        use std::sync::{Arc, Mutex};

        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::{Json, Router, routing::get, routing::post};
        use clap::Parser as _;
        use lab_core::{
            CreateMachineRequest, CreateMachineResponse, Group, Job, JobKind, JobState,
            MachineVisibility, MoveMachineRequest,
        };
        use time::OffsetDateTime;

        use crate::cli::{Cli, run};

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
        let mut m = crate::client::tests::machine("qa-vm", &mid.to_string());
        m.group_id = Some(gid);
        m.group_name = Some("QA".into());
        m.visibility = MachineVisibility::Group;
        m.tags = vec!["qa".into(), "gpu-test".into()];

        let captured_create: Arc<Mutex<Option<CreateMachineRequest>>> = Arc::new(Mutex::new(None));
        let captured_move: Arc<Mutex<Option<MoveMachineRequest>>> = Arc::new(Mutex::new(None));
        let captured_query: CapturedQuery = Arc::new(Mutex::new(None));

        let job = Job {
            id: jid,
            kind: JobKind::CreateMachine,
            state: JobState::Queued,
            machine_id: Some(mid),
            machine_name: Some("qa-vm".into()),
            machine_imported: None,
            user_id: Some(Uuid::nil()),
            message: "Queued".into(),
            progress: None,
            eta_seconds: None,
            step_index: None,
            step_count: None,
            step_label: None,
            steps: vec![],
            error: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        };

        let c_create = Arc::clone(&captured_create);
        let c_move = Arc::clone(&captured_move);
        let c_query = Arc::clone(&captured_query);
        let m_create = m.clone();
        let m_list = vec![m];
        let job_create = job.clone();
        let job_move = job;

        let app = Router::new()
            .route(
                "/api/catalog",
                get(|| async {
                    Json(serde_json::json!({
                        "os": [{
                            "id": "ubuntu-24.04-server",
                            "os": "linux",
                            "name": "Ubuntu 24.04 Server",
                            "description": "",
                            "available": true,
                            "minutes": 2,
                            "min": { "vcpus": 1, "memory_mib": 1024, "disk_gib": 16 }
                        }],
                        "presets": [{
                            "id": "small",
                            "os": "linux",
                            "vcpus": 2,
                            "memory_mib": 2048,
                            "disk_gib": 20
                        }],
                        "media": []
                    }))
                }),
            )
            .route(
                "/api/machines",
                get(move |Query(q): Query<MachineQ>| {
                    let sink = Arc::clone(&c_query);
                    let ms = m_list.clone();
                    async move {
                        *sink.lock().unwrap() = (q.node_id, q.group_id, q.tag).into();
                        Json(ms)
                    }
                })
                .post(move |Json(req): Json<CreateMachineRequest>| {
                    let sink = Arc::clone(&c_create);
                    let machine = m_create.clone();
                    let job = job_create.clone();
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
                    let sink = Arc::clone(&c_move);
                    let job = job_move.clone();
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
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        // 1. labctl create with --node-label, --tag, --group, --visibility
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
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
            &gid.to_string(),
            "--visibility",
            "group",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let req = captured_create.lock().unwrap().take().unwrap();
        assert_eq!(req.node_labels, vec!["gpu", "region=us-east"]);
        assert_eq!(req.tags, vec!["qa", "gpu-test"]);
        assert_eq!(req.group_id, Some(gid));
        assert_eq!(req.visibility, Some(MachineVisibility::Group));

        // 2. labctl machines --node --group --tag
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "machines",
            "--node",
            "kvm-01",
            "--group",
            &gid.to_string(),
            "--tag",
            "qa",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("group (QA)"), "{stdout}");
        assert!(stdout.contains("qa,gpu-test"), "{stdout}");
        let q = captured_query.lock().unwrap().take().unwrap();
        assert_eq!(q, (Some("kvm-01".into()), Some(gid), Some("qa".into())));

        // 3. labctl move --force-break-isolated --no-wait
        let cli = Cli::try_parse_from([
            "labctl",
            "--url",
            &url,
            "move",
            "qa-vm",
            "--node",
            "kvm-02",
            "--force-break-isolated",
            "--no-wait",
        ])
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let mreq = captured_move.lock().unwrap().take().unwrap();
        assert_eq!(mreq.force_break_isolated, Some(true));

        // 4. labctl groups
        let cli = Cli::try_parse_from(["labctl", "--url", &url, "groups"]).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(cli, &mut out, &mut err).await,
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("QA"), "{stdout}");
        assert!(stdout.contains(&gid.to_string()), "{stdout}");

        srv.abort();
    }
}
