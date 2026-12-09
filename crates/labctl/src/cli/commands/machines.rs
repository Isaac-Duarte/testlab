//! Machine listing, creation, lifecycle, snapshot, archive, expiry, and credential commands.

use std::io::IsTerminal;

use lab_core::{CatalogOs, CatalogResponse, JobState, OsFamily, Resources, SizePreset};
use serde_json::Value;

use super::agent::resolve_profile;
use super::network::parse_condition;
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
    pub agent: Option<String>,
    pub no_clean_snapshot: bool,
    pub expires: Option<String>,
    pub net: String,
    pub count: Option<u32>,
    pub wait: bool,
}

/// Pick the smallest standard size preset (`Small`, `Medium`, `Large`) that satisfies `entry`'s
/// catalog minimums (`min`). Falls back to `Small` when `min` is unset, or `Large` if even
/// `Large` falls short.
pub fn default_size_for(catalog: &CatalogResponse, entry: &CatalogOs) -> SizePreset {
    let Some(min) = entry.min.as_ref() else {
        return SizePreset::Small;
    };
    let preset_os = match entry.os {
        OsFamily::Windows => OsFamily::Windows,
        _ => OsFamily::Linux,
    };
    for size in [SizePreset::Small, SizePreset::Medium, SizePreset::Large] {
        let resources = catalog
            .presets
            .iter()
            .find(|p| p.id == size && p.os == preset_os)
            .map(|p| Resources {
                vcpus: p.vcpus,
                memory_mib: p.memory_mib,
                disk_gib: p.disk_gib,
            })
            .or_else(|| Resources::preset(&size, &entry.os));
        if let Some(r) = resources
            && r.vcpus >= min.vcpus
            && r.memory_mib >= min.memory_mib
            && r.disk_gib >= min.disk_gib
        {
            return size;
        }
    }
    SizePreset::Large
}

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

pub(crate) async fn list(ctx: &mut Context<'_>, all: bool) -> Result<(), ClientError> {
    let (ms, raw) = ctx.client.machines(all).await?;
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

pub(crate) async fn create(ctx: &mut Context<'_>, args: CreateArgs) -> Result<(), ClientError> {
    let CreateArgs {
        name,
        os,
        size,
        cpus,
        memory_gib,
        disk_gib,
        image,
        agent,
        no_clean_snapshot,
        expires,
        net,
        count,
        wait,
    } = args;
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
    let profile_id = match &agent {
        Some(q) => {
            let (ps, _) = ctx.client.agent_profiles().await?;
            Some(resolve_profile(&ps, Some(q))?.id)
        }
        None => None,
    };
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
    if let (Some(c), Some(m), Some(d)) = (cpus, memory_gib, disk_gib) {
        body["resources"] =
            serde_json::json!({ "vcpus": c, "memory_mib": m * 1024, "disk_gib": d });
    }
    if let Some(i) = &base_image {
        body["base_image_id"] = serde_json::json!(i.id);
    }
    if let Some(p) = profile_id {
        body["agent_profile_id"] = serde_json::json!(p);
    }
    if let Some(d) = expires_in_days {
        body["expires_in_days"] = serde_json::json!(d);
    }
    if !condition.is_normal() {
        body["network_condition"] = serde_json::to_value(&condition).unwrap_or_default();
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
    for c in &created {
        let job = ctx.client.wait_job(c.job.id, BUILD_WAIT_TIMEOUT).await?;
        if job.state == JobState::Succeeded {
            if !ctx.json {
                let _ = writeln!(ctx.out, "{}: ready.", c.machine.name);
            }
        } else {
            let why = job
                .error
                .as_ref()
                .map_or_else(|| render::label(&job.state), |e| e.message.clone());
            if !ctx.json {
                let _ = writeln!(ctx.out, "{}: failed: {why}", c.machine.name);
            }
            failed.push(c.machine.name.clone());
        }
    }
    if ctx.json {
        ctx.emit(&raw, String::new());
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

pub(crate) async fn reboot(ctx: &mut Context<'_>, machine: &str) -> Result<(), ClientError> {
    let m = ctx.client.resolve(machine).await?;
    let (job, raw) = ctx.client.reboot(m.id).await?;
    let what = format!("Reboot {}", m.name);
    ctx.finish_job(PendingJob::new(job, raw, &what, true)).await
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
    let job_raw = raw.get("job").cloned().unwrap_or(Value::Null);
    let what = format!("Base image \"{name}\" from {}", m.name);
    ctx.finish_job(PendingJob::long(resp.job, job_raw, &what, wait))
        .await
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
    use lab_core::{CatalogPreset, Estimate, ImageSetup};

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
            "macos-15",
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
}
