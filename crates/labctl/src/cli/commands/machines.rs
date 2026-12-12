//! Machine listing, creation, lifecycle, snapshot, archive, expiry, and credential commands.

use std::io::IsTerminal;

use lab_core::{JobState, SizePreset};
use serde_json::Value;

use super::network::parse_condition;
use super::packs::resolve_create_pack_spec;
use super::{BUILD_WAIT_TIMEOUT, Context, PendingJob};
use crate::client::{ClientError, resolve_image};
use crate::render;

/// Parsed arguments for `labctl create`.
pub(crate) struct CreateArgs {
    pub name: String,
    pub os: Option<String>,
    pub size: Option<String>,
    pub cpus: Option<u32>,
    pub memory_gib: Option<u64>,
    pub disk_gib: Option<u64>,
    pub image: Option<String>,
    pub packs: Vec<String>,
    pub no_clean_snapshot: bool,
    pub expires: Option<String>,
    pub net: String,
    pub node: Option<String>,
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
fn confirm_name(name: &str) -> Result<(), ClientError> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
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
) -> Result<(), ClientError> {
    let (ms, raw) = ctx.client.machines_filtered(all, node.as_deref()).await?;
    ctx.emit(&raw, render::machines(&ms));
    Ok(())
}

pub(crate) async fn show(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (m, raw) = ctx.client.machine(m.id).await?;
    let (snaps, raw_snaps) = ctx.client.snapshots(m.id).await?;
    let mut raw = raw;
    if let Value::Object(o) = &mut raw {
        o.insert("snapshots".into(), raw_snaps);
    }
    ctx.emit(&raw, render::machine(&m, &snaps));
    Ok(())
}

pub(crate) async fn recordings(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (recs, raw) = ctx.client.recordings(m.id).await?;
    ctx.emit(&raw, render::recordings(&recs));
    Ok(())
}

pub(crate) async fn create(ctx: &mut Context<'_>, args: CreateArgs) -> Result<(), ClientError> {
    let CreateArgs {
        name,
        os,
        size,
        cpus,
        memory_gib,
        disk_gib,
        image,
        packs,
        no_clean_snapshot,
        expires,
        net,
        node,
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
    let custom_resources = if let (Some(c), Some(m), Some(d)) = (cpus, memory_gib, disk_gib) {
        let memory_mib = m.checked_mul(1024).ok_or_else(|| {
            ClientError::local(
                format!("--memory-gib {m} is too large"),
                Some("Pass memory in GiB (e.g. --memory-gib 8)."),
            )
        })?;
        Some(serde_json::json!({ "vcpus": c, "memory_mib": memory_mib, "disk_gib": d }))
    } else {
        None
    };
    let (catalog, _) = ctx.client.catalog().await?;
    let base_image = match &image {
        Some(q) => {
            let (is, _) = ctx.client.images().await?;
            Some(resolve_image(&is, q)?.clone())
        }
        None => None,
    };
    let variant = match (&os, &base_image) {
        (Some(v), _) => v.clone(),
        (None, Some(i)) => i.catalog_id.clone(),
        (None, None) => {
            return Err(ClientError::local(
                "say which OS with --os",
                Some("See `labctl catalog` for the ids, e.g. --os ubuntu-24.04-server."),
            ));
        }
    };
    let entry = catalog.os.iter().find(|o| o.id == variant).ok_or_else(|| {
        ClientError::local(
            format!("there's no OS \"{variant}\" in the catalog"),
            Some("See `labctl catalog` for the ids."),
        )
    })?;
    let mut pack_specs = Vec::with_capacity(packs.len());
    if !packs.is_empty() {
        let (all_packs, _) = ctx.client.packs().await?;
        for raw_spec in &packs {
            let (pack_id, profile_id) =
                resolve_create_pack_spec(ctx.client, &all_packs, raw_spec).await?;
            pack_specs.push(serde_json::json!({
                "pack_id": pack_id,
                "profile_id": profile_id,
            }));
        }
    }
    let expires_in_days = match &expires {
        Some(e) => parse_days(e)?,
        None => None,
    };
    let condition = parse_condition(&net, None, None)?;
    let size_value = if cpus.is_some() {
        serde_json::json!(SizePreset::Custom)
    } else if let Some(s) = size {
        serde_json::json!(s)
    } else {
        serde_json::json!(default_size_for(&catalog, entry))
    };
    let mut body = serde_json::json!({
        "name": name,
        "os": entry.os,
        "os_variant": variant,
        "size": size_value,
        "take_clean_snapshot": !no_clean_snapshot,
    });
    if let Some(resources) = custom_resources {
        body["resources"] = resources;
    }
    if let Some(i) = &base_image {
        body["base_image_id"] = serde_json::json!(i.id);
    }
    if !pack_specs.is_empty() {
        body["packs"] = serde_json::json!(pack_specs);
    }
    if let Some(d) = expires_in_days {
        body["expires_in_days"] = serde_json::json!(d);
    }
    if !condition.is_normal() {
        body["network_condition"] = serde_json::to_value(&condition).unwrap_or_default();
    }
    if let Some(node_id) = node.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["node_id"] = serde_json::json!(node_id);
    }
    let created: Vec<lab_core::CreateMachineResponse> = match count {
        None | Some(1) => {
            let (c, _): (lab_core::CreateMachineResponse, Value) =
                ctx.client.post("/api/machines", Some(body)).await?;
            vec![c]
        }
        Some(n) => {
            let (r, _): (lab_core::CreateMachinesResponse, Value) = ctx
                .client
                .post(
                    "/api/machines/batch",
                    Some(serde_json::json!({ "machine": body, "count": n })),
                )
                .await?;
            r.machines
        }
    };
    let names: Vec<&str> = created.iter().map(|c| c.machine.name.as_str()).collect();
    let raw = serde_json::to_value(&created).unwrap_or(Value::Null);
    if !wait {
        ctx.emit(
            &raw,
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
                .machine(c.machine.id)
                .await
                .map_or_else(|_| c.machine.clone(), |(m, _)| m)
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
        let final_raw = serde_json::to_value(&final_created).unwrap_or(Value::Null);
        ctx.emit(&final_raw, String::new());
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
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.start(m.id).await?;
    let what = format!("Start {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, true)).await
}

pub(crate) async fn stop(
    ctx: &mut Context<'_>,
    machine: &str,
    force: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.stop(m.id, force).await?;
    let what = if force {
        format!("Force stop {}", m.name)
    } else {
        format!("Stop {}", m.name)
    };
    ctx.finish_job(PendingJob::new(job, raw, &what, true)).await
}

pub(crate) async fn hibernate(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.hibernate(m.id).await?;
    let what = format!("Hibernate {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, true)).await
}

pub(crate) async fn reboot(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.reboot(m.id).await?;
    let what = format!("Reboot {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, true)).await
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

    let m = ctx.client.resolve(&machine).await?;
    let catalog = if preset.is_some() {
        Some(ctx.client.catalog().await?.0)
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
    let (job, raw) = ctx.client.resize_machine(m.id, &req).await?;
    let what = format!(
        "Resize {} ({} vCPUs, {} RAM, {} GiB disk)",
        m.name,
        target.vcpus,
        render::mib(target.memory_mib),
        target.disk_gib
    );
    ctx.finish_job(PendingJob::new(job, raw, &what, wait)).await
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
    let m = ctx.client.resolve(&source).await?;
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
    let (resp, raw) = ctx.client.clone_machine(m.id, &req).await?;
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
        ctx.emit(&raw, text);
        return Ok(());
    }
    let job = ctx
        .client
        .wait_job(resp.job.id, super::WAIT_TIMEOUT)
        .await?;
    let machine = ctx
        .client
        .machine(resp.machine.id)
        .await
        .map(|(m, _)| m)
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
        let (message, hint) = match &job.error {
            Some(e) => (e.message.clone(), e.hint.clone()),
            None => (
                format!("the job ended as {}", render::label(&job.state)),
                None,
            ),
        };
        Err(ClientError::Local {
            message: format!("{what} failed: {message}"),
            hint,
        })
    }
}

pub(crate) async fn snapshot(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    description: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.snapshot(m.id, name, description).await?;
    let what = format!("Snapshot '{name}' of {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, wait)).await
}

pub(crate) async fn make_image(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    description: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (resp, raw): (lab_core::MakeImageResponse, Value) = ctx
        .client
        .post(
            &format!("/api/machines/{}/make-image", m.id),
            Some(serde_json::json!({ "name": name, "description": description })),
        )
        .await?;
    let what = format!("Base image \"{name}\" from {}", m.name);
    if !wait {
        let text = format!(
            "{what}: queued as job {} (image {}). Follow it with `labctl jobs`, or pass --wait.\n",
            render::short_id(&resp.job.id),
            render::short_id(&resp.image.id),
        );
        ctx.emit(&raw, text);
        return Ok(());
    }
    let job = ctx
        .client
        .wait_job(resp.job.id, super::BUILD_WAIT_TIMEOUT)
        .await?;
    let image = ctx
        .client
        .images()
        .await
        .ok()
        .and_then(|(imgs, _)| imgs.into_iter().find(|i| i.id == resp.image.id))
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
        let (message, hint) = match &job.error {
            Some(e) => (e.message.clone(), e.hint.clone()),
            None => (
                format!("the job ended as {}", render::label(&job.state)),
                None,
            ),
        };
        Err(ClientError::Local {
            message: format!("{what} failed: {message}"),
            hint,
        })
    }
}

pub(crate) async fn archive(
    ctx: &mut Context<'_>,
    machine: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx
        .client
        .post(&format!("/api/machines/{}/archive", m.id), None)
        .await?;
    let what = format!("Archive of {}", m.name);
    ctx.finish_job(PendingJob::long(job, raw, &what, wait))
        .await
}

pub(crate) async fn restore(
    ctx: &mut Context<'_>,
    machine: &str,
    start: bool,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx
        .client
        .post(
            &format!("/api/machines/{}/restore", m.id),
            Some(serde_json::json!({ "start": start })),
        )
        .await?;
    let what = format!("Restore of {}", m.name);
    ctx.finish_job(PendingJob::long(job, raw, &what, wait))
        .await
}

pub(crate) async fn revert(
    ctx: &mut Context<'_>,
    machine: &str,
    name: &str,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.revert(m.id, name).await?;
    let what = format!("Revert of {} to '{name}'", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, wait)).await
}

pub(crate) async fn delete(
    ctx: &mut Context<'_>,
    machine: &str,
    yes: bool,
    wait: bool,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    if !yes {
        confirm_name(&m.name)?;
    }
    let raw = ctx
        .client
        .request(
            reqwest::Method::DELETE,
            &format!("/api/machines/{}", m.id),
            Some(serde_json::json!({ "confirm_name": m.name })),
        )
        .await?;
    let job: lab_core::Job = serde_json::from_value(raw.clone()).map_err(|e| {
        ClientError::local(
            format!("labd sent a response labctl doesn't understand: {e}"),
            Some("labctl and labd may be different versions."),
        )
    })?;
    let what = format!("Delete {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, wait)).await
}

pub(crate) async fn extend(
    ctx: &mut Context<'_>,
    machine: &str,
    when: &str,
) -> Result<(), ClientError> {
    let days = parse_days(when)?;
    let m = ctx.client.resolve(machine).await?;
    let (m, raw) = ctx
        .client
        .put(
            &format!("/api/machines/{}/expiry", m.id),
            serde_json::json!({ "expires_in_days": days }),
        )
        .await?;
    ctx.emit(&raw, render::expiry(&m));
    Ok(())
}

pub(crate) async fn keep_running(
    ctx: &mut Context<'_>,
    machine: &str,
    state: &str,
) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (m, raw) = ctx
        .client
        .put(
            &format!("/api/machines/{}/keep-running", m.id),
            serde_json::json!({ "keep_running": state == "on" }),
        )
        .await?;
    ctx.emit(&raw, render::keep_running(&m));
    Ok(())
}

pub(crate) async fn login(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (l, raw) = ctx.client.login(m.id).await?;
    ctx.emit(&raw, render::login(&m, &l));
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
        assert!(err.message().contains("--size"), "{err}");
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
                            user_id: Uuid::nil(),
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
                        user_id: Uuid::nil(),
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
}
