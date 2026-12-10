//! Machine lifecycle service operations (list, get, create, batch create, update, start,
//! stop, reboot, delete).

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    CloneMachineRequest, CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest,
    CreateMachinesResponse, DeleteMachineRequest, Job, JobKind, LabError, LabResult, Machine,
    MachineState, ResizeMachineRequest, Resources, StopRequest, UpdateMachineRequest,
};
use uuid::Uuid;

use super::admission::{
    admit, batch_names, check_can_run, check_create, check_disk_quota, check_minimum,
    check_running_quota, validate_name,
};
use super::jobs::{
    run_delete, run_hibernate, run_reboot, run_resize, run_stop, submit_clone, submit_create,
};
use super::{
    AuditedJobSpec, audit, audited_job, emit_machine, load_manageable, load_usable, load_visible,
    machine_job, not_archived, not_while_transient, provider_for, refresh_state, set_state,
};
use crate::auth::CurrentUser;
use crate::db;
use crate::state::AppState;

/// Minimum and maximum number of machines allowed in a single batch creation request.
pub const BATCH_MIN: u32 = 2;
pub const BATCH_MAX: u32 = 10;

pub async fn list_machines(st: &AppState) -> LabResult<Vec<Machine>> {
    let mut ms = db::list_machines(&st.db).await?;
    for m in &mut ms {
        crate::lifecycle::decorate(st, m);
    }
    Ok(ms)
}

pub async fn get_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    let mut m = load_visible(st, user, id).await?;
    user.check_machine_prefix(&m)?;
    crate::lifecycle::decorate(st, &mut m);
    Ok(m)
}

pub async fn create_machine(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
) -> LabResult<CreateMachineResponse> {
    let name = validate_name(&req.name)?;
    user.check_create_name(&name)?;
    let checked = check_create(st, user, req, std::slice::from_ref(&name)).await?;
    submit_create(st, user, req, &checked, &name, None, None).await
}

pub async fn create_machines(
    st: &AppState,
    user: &CurrentUser,
    batch: &CreateMachinesRequest,
) -> LabResult<CreateMachinesResponse> {
    let count = batch.count;
    if !(BATCH_MIN..=BATCH_MAX).contains(&count) {
        return Err(LabError::invalid(
            format!("A batch is {BATCH_MIN} to {BATCH_MAX} machines (asked for {count})"),
            Some("Create one machine with POST /api/machines, or pick 2 to 10."),
        )
        .on_field("count"));
    }
    let req = &batch.machine;
    let names = batch_names(&req.name, count)?;
    for name in &names {
        user.check_create_name(name)?;
    }
    let checked = check_create(st, user, req, &names).await?;
    // At most half the workers (at least one) run this batch's jobs so other jobs keep moving.
    let gate = Arc::new(tokio::sync::Semaphore::new(
        (st.config.job_workers / 2).max(1),
    ));
    let mut machines = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        match submit_create(
            st,
            user,
            req,
            &checked,
            name,
            Some(gate.clone()),
            Some((i as u32 + 1, count)),
        )
        .await
        {
            Ok(c) => machines.push(c),
            Err(e) if !machines.is_empty() => {
                return Err(LabError::backend(
                    format!("Created {} of {count} machines, then: {e}", machines.len()),
                    Some("Create the rest again with a different name."),
                ));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(CreateMachinesResponse { machines })
}

pub async fn update_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UpdateMachineRequest,
) -> LabResult<Machine> {
    let m = if req.shared.is_some() {
        load_manageable(st, user, id, "change who can use this machine").await?
    } else {
        load_manageable(st, user, id, "rename this machine or edit its notes").await?
    };
    let name = match &req.name {
        Some(n) => {
            let valid = validate_name(n)?;
            user.check_create_name(&valid)?;
            valid
        }
        None => m.name.clone(),
    };
    let notes = req.notes.clone().unwrap_or_else(|| m.notes.clone());
    if notes.len() > 4000 {
        return Err(LabError::invalid(
            "Notes are limited to 4000 characters",
            None,
        ));
    }
    let shared = req.shared.unwrap_or(m.shared);
    db::update_machine_meta(&st.db, id, &name, &notes, shared).await?;
    audit(
        st,
        user,
        "machine.update",
        &m,
        serde_json::to_value(req).unwrap_or_default(),
    )
    .await?;
    let mut m = emit_machine(st, id).await?;
    crate::lifecycle::decorate(st, &mut m);
    Ok(m)
}

pub async fn start_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = provider_for(st, &m.provider)?;
    if m.state == MachineState::Running {
        return machine_job(
            st,
            user,
            JobKind::StartMachine,
            &m,
            format!("Starting {}", m.name),
            |ctx| async move { ctx.update("Already running", Some(1.0)).await },
        )
        .await;
    }
    check_can_run(st, user, &m).await?;

    // Mark starting before queueing so concurrent admissions count its RAM.
    let previous = m.state;
    let resuming = previous == MachineState::Hibernated;
    set_state(st, id, MachineState::Starting, None).await?;
    let st2 = st.clone();
    let m2 = m.clone();
    let res = audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::StartMachine,
            machine: &m,
            message: if resuming {
                format!("Waiting to resume {}", m.name)
            } else {
                format!("Waiting to start {}", m.name)
            },
            steps: vec![],
            action: "machine.start",
            detail: if resuming {
                serde_json::json!({ "resumed": true })
            } else {
                serde_json::json!({})
            },
        },
        move |ctx| async move {
            ctx.update(
                if resuming {
                    format!("Resuming {}", m2.name)
                } else {
                    format!("Starting {}", m2.name)
                },
                Some(0.3),
            )
            .await?;
            if let Err(e) = provider.start(&m2.backend_ref).await {
                let _ = refresh_state(&st2, &provider, &m2, previous).await;
                return Err(e);
            }
            refresh_state(&st2, &provider, &m2, MachineState::Running).await?;
            // A fresh boot creates a new host-side TAP device; reapply network conditions.
            crate::netcond::after_boot(&st2, m2.id, Some(&ctx), false).await;
            crate::agent::set_start_on_boot(&st2.db, m2.id, false).await?;
            // Wait until the guest agent answers so subsequent agent actions work immediately.
            let limit = Duration::from_secs(st2.config.ready_timeout_secs);
            if !limit.is_zero() && crate::guest::expects_agent(&st2, &m2).await {
                let took = crate::guest::wait_up(&ctx, &provider, &m2, limit, None, 0.6).await?;
                let _ = refresh_state(&st2, &provider, &m2, MachineState::Running).await;
                ctx.log(format!(
                    "{} answered after {} s",
                    crate::guest::os_word(m2.os),
                    took.as_secs()
                ))
                .await?;
                if db::get_disk_expand_pending(&st2.db, m2.id).await? {
                    ctx.update("Expanding disk", Some(0.85)).await?;
                    if crate::guest::expand_disk(&ctx, &provider, &m2).await? {
                        db::set_disk_expand_pending(&st2.db, m2.id, false).await?;
                    }
                }
            }
            ctx.update(format!("{} is running", m2.name), Some(1.0))
                .await
        },
    )
    .await;
    match res {
        Ok(job) => Ok(job),
        Err(e) => {
            set_state(st, id, previous, m.ip_address.as_deref()).await?;
            Err(e)
        }
    }
}

pub async fn stop_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: StopRequest,
) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = provider_for(st, &m.provider)?;
    if m.state == MachineState::Stopped {
        return machine_job(
            st,
            user,
            JobKind::StopMachine,
            &m,
            format!("Stopping {}", m.name),
            |ctx| async move { ctx.update("Already stopped", Some(1.0)).await },
        )
        .await;
    }
    if m.state == MachineState::Hibernated && !req.force {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some("Start it to resume, or use Force stop to discard its saved state."),
        ));
    }
    let discarding = m.state == MachineState::Hibernated && req.force;
    let (st2, m2, force) = (st.clone(), m.clone(), req.force);
    let limit = Duration::from_secs(st.config.stop_timeout_secs);
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::StopMachine,
            machine: &m,
            message: if discarding {
                format!("Waiting to discard saved state for {}", m.name)
            } else {
                format!("Waiting to stop {}", m.name)
            },
            steps: vec![],
            action: "machine.stop",
            detail: if discarding {
                serde_json::json!({ "force": true, "discard_saved_state": true })
            } else {
                serde_json::json!({ "force": req.force })
            },
        },
        move |ctx| async move { run_stop(st2, ctx, provider, m2, force, limit).await },
    )
    .await
}

pub async fn hibernate_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = provider_for(st, &m.provider)?;
    if m.state == MachineState::Hibernated {
        return machine_job(
            st,
            user,
            JobKind::Hibernate,
            &m,
            format!("Hibernating {}", m.name),
            |ctx| async move { ctx.update("Already hibernated", Some(1.0)).await },
        )
        .await;
    }
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            "This machine isn't running",
            Some("Only running machines can be hibernated."),
        ));
    }
    let (st2, m2) = (st.clone(), m.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::Hibernate,
            machine: &m,
            message: format!("Waiting to hibernate {}", m.name),
            steps: vec![],
            action: "machine.hibernate",
            detail: serde_json::json!({}),
        },
        move |ctx| run_hibernate(st2, ctx, provider, m2),
    )
    .await
}

pub async fn reboot_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    if m.state != MachineState::Running {
        return Err(LabError::conflict(
            "This machine isn't running",
            Some("Start it instead."),
        ));
    }
    let provider = provider_for(st, &m.provider)?;
    let (st2, m2) = (st.clone(), m.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::RebootMachine,
            machine: &m,
            message: format!("Waiting to reboot {}", m.name),
            steps: vec![],
            action: "machine.reboot",
            detail: serde_json::json!({}),
        },
        move |ctx| run_reboot(st2, ctx, provider, m2),
    )
    .await
}

pub async fn delete_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &DeleteMachineRequest,
) -> LabResult<Job> {
    let m = load_manageable(st, user, id, "delete this machine").await?;
    if m.state == MachineState::Archived {
        // Its archive is removed too: ensure the archive drive is mounted.
        st.storage.require(lab_core::StorageKind::Archive)?;
    }
    if req.confirm_name != m.name {
        return Err(LabError::invalid(
            "The name you typed doesn't match the machine's name",
            Some(&format!("Type \"{}\" exactly to confirm.", m.name)),
        ));
    }
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be deleted from Testlab",
            Some("Delete it on the host with virt-manager or virsh."),
        ));
    }
    let provider = provider_for(st, &m.provider)?;
    let (st2, m2) = (st.clone(), m.clone());
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::DeleteMachine,
            machine: &m,
            message: format!("Waiting to delete {}", m.name),
            steps: vec![],
            action: "machine.delete",
            detail: serde_json::json!({}),
        },
        move |ctx| run_delete(st2, ctx, m2, provider),
    )
    .await
}

pub async fn resize_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &ResizeMachineRequest,
) -> LabResult<Job> {
    let m = load_manageable(st, user, id, "resize this machine").await?;
    not_archived(&m)?;
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be resized from Testlab",
            Some("Resize it on the host with virt-manager or virsh."),
        ));
    }
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;

    let target = Resources {
        vcpus: req.vcpus.unwrap_or(m.resources.vcpus),
        memory_mib: req.memory_mib.unwrap_or(m.resources.memory_mib),
        disk_gib: req.disk_gib.unwrap_or(m.resources.disk_gib),
    };
    if target == m.resources {
        return Err(LabError::invalid(
            "Nothing to change",
            Some("Pick a different CPU, memory, or disk size."),
        ));
    }
    if !(1..=64).contains(&target.vcpus) {
        return Err(LabError::invalid("vCPUs must be between 1 and 64", None).on_field("vcpus"));
    }
    if !(512..=262_144).contains(&target.memory_mib) {
        return Err(
            LabError::invalid("Memory must be between 512 MiB and 256 GiB", None)
                .on_field("memory_mib"),
        );
    }
    if !(8..=4096).contains(&target.disk_gib) {
        return Err(
            LabError::invalid("Disk must be between 8 GiB and 4 TiB", None).on_field("disk_gib"),
        );
    }
    if target.disk_gib < m.resources.disk_gib {
        return Err(LabError::invalid(
            format!(
                "Disk size can only grow (currently {} GiB, asked for {} GiB)",
                m.resources.disk_gib, target.disk_gib
            ),
            Some("Keep the disk at its current size or make it larger."),
        )
        .on_field("disk_gib"));
    }
    check_minimum(&m.os_variant, &target)?;

    let provider = provider_for(st, &m.provider)?;
    let disk_grew = target.disk_gib > m.resources.disk_gib;
    let restart = match m.state {
        MachineState::Stopped => false,
        MachineState::Running => {
            if !req.restart {
                return Err(LabError::conflict(
                    "This machine is running",
                    Some("Stop it first, or choose Stop, resize & start (restart: true)."),
                ));
            }
            true
        }
        MachineState::Hibernated => {
            return Err(LabError::conflict(
                format!("{} is hibernated", m.name),
                Some(
                    "Resume and stop it, or use Force stop to discard its saved state before resizing.",
                ),
            ));
        }
        _ => {
            return Err(LabError::conflict(
                format!("{} must be stopped before resizing", m.name),
                Some("Stop the machine first."),
            ));
        }
    };

    if disk_grew || restart {
        let owner = db::get_user(&st.db, m.owner_id)
            .await?
            .ok_or_else(|| LabError::not_found("The machine's owner"))?;
        let owned = db::list_owned_machines(&st.db, owner.id).await?;
        if disk_grew {
            let delta = Resources {
                disk_gib: target.disk_gib - m.resources.disk_gib,
                ..target.clone()
            };
            check_disk_quota(&owner, user, &owned, &delta)?;
        }
        if restart {
            check_running_quota(&owner, user, &owned, Some(m.id), &target)?;
            if target.memory_mib > m.resources.memory_mib {
                admit(st, target.memory_mib - m.resources.memory_mib, Some(m.id)).await?;
            }
        }
    }

    let prev_pending = db::get_disk_expand_pending(&st.db, id).await?;
    let needs_expand = disk_grew || prev_pending;
    let steps = if restart {
        let mut s = vec![
            "Stopping machine".to_owned(),
            "Resizing machine".to_owned(),
            "Starting machine".to_owned(),
        ];
        if needs_expand {
            s.push("Expanding disk".to_owned());
        }
        s
    } else {
        vec!["Resizing machine".to_owned()]
    };

    let detail = serde_json::json!({
        "from": {
            "vcpus": m.resources.vcpus,
            "memory_mib": m.resources.memory_mib,
            "disk_gib": m.resources.disk_gib,
        },
        "to": {
            "vcpus": target.vcpus,
            "memory_mib": target.memory_mib,
            "disk_gib": target.disk_gib,
        },
        "restart": req.restart,
    });

    let (st2, m2) = (st.clone(), m.clone());
    let stop_limit = Duration::from_secs(st.config.stop_timeout_secs);
    audited_job(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::ResizeMachine,
            machine: &m,
            message: format!("Waiting to resize {}", m.name),
            steps,
            action: "machine.resize",
            detail,
        },
        move |ctx| {
            run_resize(
                st2,
                ctx,
                provider,
                m2,
                target,
                restart,
                needs_expand,
                stop_limit,
            )
        },
    )
    .await
}

fn validate_clone_snapshot(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > 64
        || name.starts_with(['.', '-'])
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid snapshot name"),
            Some("Use up to 64 letters, numbers, dots, dashes or underscores."),
        )
        .on_field("snapshot"));
    }
    Ok(name.to_owned())
}

/// Fork/clone an existing machine (or one of its snapshots) into a new independent machine
/// owned by the caller.
pub async fn clone_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &CloneMachineRequest,
) -> LabResult<CreateMachineResponse> {
    let source = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(source.id)?;
    not_while_transient(&source)?;

    let name = validate_name(&req.name).map_err(|e| e.on_field("name"))?;
    user.check_create_name(&name)?;
    if db::machine_name_taken(&st.db, user.0.id, &name).await? {
        return Err(LabError::invalid(
            format!("You already have a machine called \"{name}\""),
            Some("Pick a different name."),
        )
        .on_field("name"));
    }

    let notes = req.notes.clone().unwrap_or_default();
    if notes.len() > 4000 {
        return Err(
            LabError::invalid("Notes are limited to 4000 characters", None).on_field("notes"),
        );
    }

    if let Some(at) = req.expires_at {
        let now = db::now();
        if at <= now {
            return Err(LabError::invalid(
                "Automatic deletion time must be in the future",
                Some("Pick a date after today, or leave expiry unset."),
            )
            .on_field("expires_at"));
        }
        if at > now + time::Duration::days(366) {
            return Err(LabError::invalid(
                "Automatic deletion must be at most 365 days away",
                Some("Pick a date within the next 365 days, or leave expiry unset."),
            )
            .on_field("expires_at"));
        }
    }

    let snapshot = req
        .snapshot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(validate_clone_snapshot)
        .transpose()?;

    let provider = provider_for(st, &source.provider)?;

    // Fail fast if a named snapshot does not exist on the source machine.
    if let Some(ref snap) = snapshot {
        let snaps = provider.snapshots(&source.backend_ref).await?;
        if !snaps.iter().any(|s| s.name == *snap) {
            return Err(LabError::not_found(format!(
                "Snapshot \"{snap}\" on {}",
                source.name
            )));
        }
    }

    let start = req.start.unwrap_or(false);

    // Enforce caller's quotas (disk always; CPU/RAM/max_running + host RAM admission if starting).
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    check_disk_quota(&user.0, user, &owned, &source.resources)?;
    if start {
        check_running_quota(&user.0, user, &owned, None, &source.resources)?;
        admit(st, source.resources.memory_mib, None).await?;
    }

    // Free-space preflight on the data disk (at least CLONE_NEED_BYTES or the source's used delta).
    let need_bytes = source
        .disk_used_gib
        .map_or(crate::storage::CLONE_NEED_BYTES, |g| {
            (g.ceil().max(0.0) as u64).saturating_mul(1 << 30)
        })
        .max(crate::storage::CLONE_NEED_BYTES);
    st.storage.require_space_as(
        lab_core::StorageKind::Data,
        need_bytes,
        &format!("Cloning {} into {name}", source.name),
        user.is_admin(),
    )?;

    submit_clone(
        st, user, &source, provider, &name, snapshot, start, notes, req,
    )
    .await
}
