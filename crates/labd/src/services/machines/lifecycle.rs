//! Machine lifecycle service operations (list, get, create, batch create, update, start,
//! stop, reboot, delete).

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest, CreateMachinesResponse,
    DeleteMachineRequest, Job, JobKind, LabError, LabResult, Machine, MachineShareInput,
    MachineState, MachineVisibility, StopRequest, TransferMachineRequest, UpdateMachineRequest,
    validate_machine_tags,
};
use uuid::Uuid;

use super::admission::{
    batch_names, check_can_run, check_create, check_disk_quota, check_group_disk_quota,
    check_group_running_quota_n, check_running_quota, is_active, validate_name,
};
use super::jobs::{run_delete_maybe_provider, run_hibernate, run_reboot, run_stop, submit_create};
use super::{
    AuditedJobSpec, audit, audited_job, decorate_for_user, emit_machine, load_infra_operable,
    load_manageable, load_usable, load_visible, machine_job, node_for_machine, not_while_transient,
    refresh_state, set_state,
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
    decorate_for_user(st, user, &mut m);
    Ok(m)
}

pub async fn create_machine(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
) -> LabResult<CreateMachineResponse> {
    let name = validate_name(&req.name)?;
    user.check_create_name(&name)?;
    let _placement = st.scheduler_lock.lock().await;
    let checked = check_create(st, user, req, std::slice::from_ref(&name)).await?;
    submit_create(
        st,
        user,
        req,
        &checked,
        &checked.placements[0],
        &name,
        None,
        None,
    )
    .await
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
    let _placement = st.scheduler_lock.lock().await;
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
            &checked.placements[i],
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
    let touches_sharing = req.shared.is_some()
        || req.visibility.is_some()
        || req.group_id.is_some()
        || req.clear_group == Some(true)
        || req.shares.is_some();
    let m = if touches_sharing {
        load_manageable(st, user, id, "change who can use this machine").await?
    } else {
        load_manageable(st, user, id, "rename this machine or edit its notes").await?
    };
    not_while_transient(&m)?;
    let name = match &req.name {
        Some(n) => {
            let valid = validate_name(n)?;
            user.check_create_name(&valid)?;
            if !valid.eq_ignore_ascii_case(&m.name)
                && db::machine_name_taken(&st.db, m.owner_id, &valid).await?
            {
                return Err(LabError::invalid(
                    format!("A machine called \"{valid}\" already exists"),
                    Some("Pick a different name."),
                )
                .on_field("name"));
            }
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

    // Resolve group assignment.
    let group_id = if req.clear_group == Some(true) {
        None
    } else if let Some(gid) = req.group_id {
        let group = db::get_group(&st.db, gid).await?.ok_or_else(|| {
            LabError::invalid(
                "Selected group does not exist",
                Some("Pick an existing group or leave group unset."),
            )
            .on_field("group_id")
        })?;
        if !user.is_admin() && !user.in_group(gid) {
            return Err(LabError::forbidden(
                format!(
                    "You must be a member of group '{}' to assign a machine to it",
                    group.name
                ),
                Some("Ask a group manager or admin to add you to the group."),
            ));
        }
        Some(gid)
    } else {
        m.group_id
    };

    // Resolve visibility (`visibility` wins over legacy `shared` bool).
    let visibility = match (req.visibility, req.shared) {
        (Some(v), _) => v,
        (None, Some(true)) => MachineVisibility::Everyone,
        (None, Some(false)) => MachineVisibility::Private,
        (None, None) => m.visibility,
    };
    if visibility == MachineVisibility::Group && group_id.is_none() {
        return Err(LabError::invalid(
            "Group visibility requires selecting a group",
            Some("Pick a group_id or switch visibility to private or everyone."),
        )
        .on_field("group_id"));
    }

    // Check group quota when moving a machine into a different group.
    if group_id != m.group_id
        && let Some(gid) = group_id
    {
        if m.state != MachineState::Archived {
            check_group_disk_quota(&st.db, gid, m.resources.disk_gib, Some(m.id)).await?;
        }
        if is_active(&m.state) {
            check_group_running_quota_n(&st.db, gid, Some(m.id), &m.resources, 1).await?;
        }
    }

    // Validate tags if supplied.
    let tags = match &req.tags {
        Some(raw) => validate_machine_tags(raw)?,
        None => m.tags.clone(),
    };

    // Validate direct collaborator shares if supplied.
    let validated_shares: Option<Vec<MachineShareInput>> = if let Some(entries) = &req.shares {
        let mut deduped: Vec<MachineShareInput> = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.user_id == m.owner_id {
                return Err(LabError::invalid(
                    "The machine's owner already has full access and cannot be added as a share",
                    Some("Remove the owner from the shares list."),
                )
                .on_field("shares"));
            }
            let target = db::get_user(&st.db, entry.user_id).await?.ok_or_else(|| {
                LabError::invalid(
                    "One of the shared users does not exist",
                    Some("Pick active users from the user directory."),
                )
                .on_field("shares")
            })?;
            if target.disabled {
                return Err(LabError::invalid(
                    format!(
                        "{} is disabled and cannot be added as a share",
                        target.login
                    ),
                    Some("Pick an active user."),
                )
                .on_field("shares"));
            }
            if let Some(existing) = deduped.iter_mut().find(|s| s.user_id == entry.user_id) {
                existing.access = entry.access;
            } else {
                deduped.push(entry.clone());
            }
        }
        Some(deduped)
    } else {
        None
    };

    db::update_machine_full(
        &st.db,
        id,
        &name,
        &notes,
        visibility,
        group_id,
        &tags,
        validated_shares.as_deref(),
    )
    .await?;
    let mut updated = emit_machine(st, id).await?;
    decorate_for_user(st, user, &mut updated);
    let mut detail = serde_json::to_value(req).unwrap_or_default();
    if name != m.name
        && let Some(obj) = detail.as_object_mut()
    {
        obj.insert("previous_name".into(), m.name.clone().into());
    }
    audit(st, user, "machine.update", &updated, detail).await?;
    Ok(updated)
}

/// Admin human-only: transfer ownership of a machine to another active non-viewer user.
pub async fn transfer_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &TransferMachineRequest,
) -> LabResult<Machine> {
    user.require_human_session()?;
    user.require_admin()?;
    let m = load_visible(st, user, id).await?;
    not_while_transient(&m)?;

    let target = db::get_user(&st.db, req.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("Target owner"))?;
    if target.disabled {
        return Err(LabError::invalid(
            format!("{} is disabled and cannot own machines", target.login),
            Some("Enable the account first or pick another user."),
        )
        .on_field("owner_id"));
    }
    if target.role.is_viewer() {
        return Err(LabError::invalid(
            format!(
                "{} has the Viewer role and cannot own machines",
                target.login
            ),
            Some("Upgrade the user to Member or higher, or pick another owner."),
        )
        .on_field("owner_id"));
    }

    let new_group_id = if req.clear_group == Some(true) {
        None
    } else if let Some(gid) = req.group_id {
        if db::get_group(&st.db, gid).await?.is_none() {
            return Err(LabError::invalid(
                "Selected group does not exist",
                Some("Pick an existing group or leave group unchanged."),
            )
            .on_field("group_id"));
        }
        Some(gid)
    } else {
        m.group_id
    };
    if m.visibility == MachineVisibility::Group && new_group_id.is_none() {
        return Err(LabError::invalid(
            "Cannot clear the group while visibility is set to group",
            Some("Change visibility first or assign a different group."),
        )
        .on_field("clear_group"));
    }

    let override_quota = req.override_quota == Some(true);
    if !override_quota && target.id != m.owner_id {
        let target_owned = db::list_owned_machines(&st.db, target.id).await?;
        let target_actor = CurrentUser::new(target.clone(), crate::auth::AuthMethod::Dev);
        if m.state != MachineState::Archived {
            check_disk_quota(&target, &target_actor, &target_owned, &m.resources)?;
        }
        if is_active(&m.state) {
            check_running_quota(&target, &target_actor, &target_owned, None, &m.resources)?;
        }
    }
    if !override_quota
        && new_group_id != m.group_id
        && let Some(gid) = new_group_id
    {
        if m.state != MachineState::Archived {
            check_group_disk_quota(&st.db, gid, m.resources.disk_gib, Some(m.id)).await?;
        }
        if is_active(&m.state) {
            check_group_running_quota_n(&st.db, gid, Some(m.id), &m.resources, 1).await?;
        }
    }

    db::transfer_machine_owner(&st.db, id, target.id, new_group_id).await?;
    let mut updated = emit_machine(st, id).await?;
    decorate_for_user(st, user, &mut updated);
    audit(
        st,
        user,
        "machine.transfer",
        &updated,
        serde_json::json!({
            "from_owner_id": m.owner_id,
            "from_owner_login": m.owner_login,
            "to_owner_id": target.id,
            "to_owner_login": target.login,
            "from_group_id": m.group_id,
            "to_group_id": new_group_id,
            "override_quota": override_quota,
        }),
    )
    .await?;
    Ok(updated)
}

pub async fn start_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    let m = load_usable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = node_for_machine(st, &m).await?.provider();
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
    // Serialize admission + state transition to `Starting` under `scheduler_lock` so concurrent
    // starts/creates/clones cannot overcommit node RAM or Tart VM slots.
    let (previous, resuming) = {
        let _placement = st.scheduler_lock.lock().await;
        let fresh = load_usable(st, user, id).await?;
        st.jobs.ensure_idle(id)?;
        not_while_transient(&fresh)?;
        if fresh.state == MachineState::Running {
            return machine_job(
                st,
                user,
                JobKind::StartMachine,
                &fresh,
                format!("Starting {}", fresh.name),
                |ctx| async move { ctx.update("Already running", Some(1.0)).await },
            )
            .await;
        }
        check_can_run(st, user, &fresh).await?;
        let previous = fresh.state;
        let resuming = previous == MachineState::Hibernated;
        // Mark starting before releasing scheduler_lock so concurrent admissions count its RAM.
        set_state(st, id, MachineState::Starting, None).await?;
        (previous, resuming)
    };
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
            if !resuming {
                // Sync persisted battery state before boot so `battery-ssdt.aml` carries it from byte 0.
                crate::battery::sync_machine(&st2, m2.id, Some(&ctx)).await;
                // Refresh physical USB Wi-Fi `<address bus/device>` before boot in case USB re-enumerated.
                // Fail fast before `provider.start()` if the leased dongle is missing or replaced.
                if let Err(e) = crate::wifi::sync_machine_strict(&st2, m2.id, Some(&ctx)).await {
                    let _ = refresh_state(&st2, &provider, &m2, previous).await;
                    return Err(e);
                }
            }
            if let Err(e) = provider.start(&m2.backend_ref).await {
                let _ = refresh_state(&st2, &provider, &m2, previous).await;
                return Err(e);
            }
            refresh_state(&st2, &provider, &m2, MachineState::Running).await?;
            // A fresh boot creates a new host-side TAP device; reapply network conditions.
            crate::netcond::after_boot(&st2, m2.id, Some(&ctx), false).await;
            crate::thermal::sync_machine(&st2, m2.id, Some(&ctx)).await;
            if resuming {
                crate::battery::sync_machine(&st2, m2.id, Some(&ctx)).await;
            }
            // Clear deferred_start on boot and run opt-in `on_boot` pack health checks.
            let _ = crate::packs::store::clear_deferred_start_for_machine(&st2.db, m2.id).await;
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
                if resuming {
                    sync_guest_clock(&ctx, &provider, &m2, "resume").await;
                }
                if db::get_disk_expand_pending(&st2.db, m2.id).await? {
                    ctx.update("Expanding disk", Some(0.85)).await?;
                    if crate::guest::expand_disk(&ctx, &provider, &m2).await? {
                        db::set_disk_expand_pending(&st2.db, m2.id, false).await?;
                    }
                }
                crate::packs::health::after_boot(&st2, &provider, m2.id).await;
            } else if resuming {
                sync_guest_clock(&ctx, &provider, &m2, "resume").await;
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

/// Best-effort guest clock sync after resuming from hibernation or reverting a live snapshot.
/// Never fails the enclosing job if the guest agent is unavailable or returns an error.
pub(crate) async fn sync_guest_clock(
    ctx: &crate::jobs::JobCtx,
    provider: &Arc<dyn lab_core::Provider>,
    m: &Machine,
    reason: &str,
) {
    let Some(guest) = provider.as_guest() else {
        return;
    };
    match guest.sync_time(&m.backend_ref).await {
        Ok(()) => {
            let _ = ctx.log("Synced guest clock").await;
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.name,
                backend_ref = %m.backend_ref,
                reason,
                error = %e,
                "failed to sync guest clock"
            );
            let _ = ctx
                .log(format!(
                    "Couldn't sync guest clock after {reason} ({e}); continuing"
                ))
                .await;
        }
    }
}

pub async fn stop_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: StopRequest,
) -> LabResult<Job> {
    let m = load_infra_operable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = node_for_machine(st, &m).await?.provider();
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
    let m = load_infra_operable(st, user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = node_for_machine(st, &m).await?.provider();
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
    if m.wifi.is_some() {
        return Err(LabError::conflict(
            format!("{} has a physical USB Wi-Fi adapter attached", m.name),
            Some("Detach the USB Wi-Fi adapter before hibernating this machine."),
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
    let provider = node_for_machine(st, &m).await?.provider();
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
    // For Archived machines the VM was already removed from its compute host, so allow deletion
    // even when the original node is offline or decommissioned (best-effort TPM cleanup when online).
    let provider = if m.state == MachineState::Archived {
        node_for_machine(st, &m).await.ok().map(|n| n.provider())
    } else {
        Some(node_for_machine(st, &m).await?.provider())
    };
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
        move |ctx| run_delete_maybe_provider(st2, ctx, m2, provider),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use lab_core::{
        DeleteMachineRequest, JobState, Machine, MachineArchive, MachineState, NetworkCondition,
        OsFamily, ProviderKind, Resources, StorageKind,
    };
    use uuid::Uuid;

    use super::delete_machine;
    use crate::auth::{AuthMethod, CurrentUser};
    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::{self, TestDb};
    use crate::fake::FakeProvider;
    use crate::images::FakeImages;
    use crate::providers::{NodeHandle, NodeRegistry};
    use crate::secrets::SecretBox;
    use crate::state::{AppState, Deps};
    use crate::test_support::{HeaderIdentity, roomy_host};

    async fn build_lifecycle_env() -> (
        AppState,
        CurrentUser,
        Arc<FakeProvider>,
        Arc<NodeHandle>,
        (tempfile::TempDir, TestDb),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..Config::default()
        };
        let db = test_db.pool.clone();
        db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
            .await
            .unwrap();
        let provider = Arc::new(FakeProvider::new());
        let node = Arc::new(NodeHandle::local(
            "local",
            "Local",
            provider.clone(),
            config.memory_reserve_mib,
        ));
        let nodes = Arc::new(NodeRegistry::new());
        nodes.register(node.clone());
        let st = AppState::try_new(Deps {
            config,
            db: db.clone(),
            nodes,
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();
        let (user, _) = db::upsert_user(&db, "alice@example.com", "Alice")
            .await
            .unwrap();
        (
            st,
            CurrentUser::new(user, AuthMethod::Dev),
            provider,
            node,
            (dir, test_db),
        )
    }

    async fn wait_job_ok(st: &AppState, job_id: Uuid) {
        for _ in 0..200 {
            let j = db::get_job(&st.db, job_id).await.unwrap().unwrap();
            match j.state {
                JobState::Succeeded => return,
                JobState::Failed | JobState::Cancelled => panic!("job failed: {j:?}"),
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        panic!("job {job_id} timed out");
    }

    #[tokio::test]
    async fn delete_archived_machine_succeeds_when_node_is_offline() {
        let (st, user, _provider, node, _guard) = build_lifecycle_env().await;

        let archive_root = st.storage.path(StorageKind::Archive);
        tokio::fs::create_dir_all(archive_root).await.unwrap();
        let arch_dir = archive_root.join("archived-offline-vm");
        tokio::fs::create_dir_all(&arch_dir).await.unwrap();
        tokio::fs::write(arch_dir.join("manifest.json"), b"{}")
            .await
            .unwrap();

        let id = Uuid::new_v4();
        let now = db::now();
        let archive = MachineArchive {
            path: arch_dir.to_string_lossy().into_owned(),
            size_bytes: 1024,
            archived_at: now,
            snapshots: Vec::new(),
        };
        let m = Machine {
            id,
            name: "archived-offline".into(),
            owner_id: user.0.id,
            owner_login: user.0.login.clone(),
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "Local".into(),
            backend_ref: "tl-alice-archived-offline".into(),
            state: MachineState::Archived,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 25,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: now,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: now,
            disk_used_gib: None,
            archive: Some(archive.clone()),
            network_condition: NetworkCondition::normal(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            thermal: None,
            battery: None,
            wifi: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        };
        db::insert_machine_on_node(&st.db, &m, "local")
            .await
            .unwrap();
        db::set_archive(&st.db, id, &archive).await.unwrap();

        // Take the original compute node offline before deleting the archived machine.
        node.set_local_online(false);
        assert!(!node.is_online());

        let job = delete_machine(
            &st,
            &user,
            id,
            &DeleteMachineRequest {
                confirm_name: "archived-offline".into(),
            },
        )
        .await
        .expect("deleting an archived machine must succeed when its node is offline");
        wait_job_ok(&st, job.id).await;

        assert!(db::get_machine(&st.db, id).await.unwrap().is_none());
        assert!(
            !arch_dir.exists(),
            "archive directory must be removed after offline delete"
        );
    }
}
