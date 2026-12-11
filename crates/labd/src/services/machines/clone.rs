//! Machine & snapshot copy-on-write cloning service and durable job runner.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    CloneMachineRequest, CloneSpec, CreateMachineResponse, JobKind, LabError, LabResult, Machine,
    MachineState, Provider, ProviderKind,
};
use uuid::Uuid;

use super::admission::{check_disk_quota, check_running_quota, validate_name};
use super::jobs::backend_name;
use super::scheduler;
use super::{
    audit_submitted, load_usable, node_for_machine, not_while_transient, refresh_state, set_state,
};
use crate::auth::CurrentUser;
use crate::db;
use crate::events::Event;
use crate::images::store as image_store;
use crate::jobs::{JobCtx, JobSpec};
use crate::state::AppState;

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
    if source.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!(
                "{} is hibernated and can't be cloned right now",
                source.name
            ),
            Some("Resume it or use Force stop to discard its saved state before cloning."),
        ));
    }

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

    // Same-node clone pinning (§5.1): always clone on source.node_id for O(1) CoW/APFS clones.
    let _placement = st.scheduler_lock.lock().await;
    let node = node_for_machine(st, &source).await?;
    if node.is_draining() {
        return Err(LabError::conflict(
            format!(
                "Compute node '{}' is draining and not accepting new clones",
                node.display_name()
            ),
            Some("Undrain the node before cloning machines hosted on it."),
        ));
    }
    if !node.is_schedulable() {
        return Err(LabError::conflict(
            format!(
                "Compute node '{}' is marked unschedulable",
                node.display_name()
            ),
            Some("Enable scheduling on the node before cloning machines hosted on it."),
        ));
    }
    let source_node_id = node.id.clone();
    let source_node_name = node.display_name();
    let provider = node.provider();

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

    // Enforce caller's quotas (disk always; CPU/RAM/max_running + target node admission if starting).
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    check_disk_quota(&user.0, user, &owned, &source.resources)?;
    let need_bytes = source
        .disk_used_gib
        .map_or(crate::storage::CLONE_NEED_BYTES, |g| {
            (g.ceil().max(0.0) as u64).saturating_mul(1 << 30)
        })
        .max(crate::storage::CLONE_NEED_BYTES);
    let min_disk_gib = if node.capacity().is_some() {
        if source.provider == ProviderKind::Tart {
            scheduler::TART_MIN_DISK_FREE_GIB
        } else {
            need_bytes.div_ceil(1 << 30)
        }
    } else {
        0
    };
    if start {
        check_running_quota(&user.0, user, &owned, None, &source.resources)?;
        scheduler::admit_node(
            st,
            &node,
            source.resources.memory_mib,
            1,
            min_disk_gib,
            None,
        )
        .await?;
    } else if min_disk_gib > 0 {
        scheduler::admit_node(st, &node, 0, 0, min_disk_gib, None).await?;
    }

    if source.provider != ProviderKind::Tart && node.capacity().is_none() {
        // Local fake provider fallback: free-space preflight on controller data disk.
        st.storage.require_space_as(
            lab_core::StorageKind::Data,
            need_bytes,
            &format!("Cloning {} into {name}", source.name),
            user.is_admin(),
        )?;
    }

    submit_clone(
        st,
        user,
        &source,
        &source_node_id,
        &source_node_name,
        provider,
        &name,
        snapshot,
        start,
        notes,
        req,
    )
    .await
}

/// Insert the forked child machine row and enqueue its durable `JobKind::Clone` job.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating validated clone inputs cleanly"
)]
async fn submit_clone(
    st: &AppState,
    user: &CurrentUser,
    source: &Machine,
    source_node_id: &str,
    source_node_name: &str,
    provider: Arc<dyn Provider>,
    name: &str,
    snapshot: Option<String>,
    start: bool,
    notes: String,
    req: &CloneMachineRequest,
) -> LabResult<CreateMachineResponse> {
    if source.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!(
                "{} is hibernated and can't be cloned right now",
                source.name
            ),
            Some("Resume it or use Force stop to discard its saved state before cloning."),
        ));
    }
    let id = Uuid::new_v4();
    let now = db::now();
    // Forked machines default to `Normal` network condition so forks of offline/isolated VMs
    // do not silently inherit stale `nwfilter` peer lists or disconnected links.
    let child = Machine {
        id,
        name: name.to_owned(),
        owner_id: user.0.id,
        owner_login: user.0.login.clone(),
        os: source.os,
        os_variant: source.os_variant.clone(),
        provider: source.provider,
        node_id: source_node_id.to_owned(),
        node_name: source_node_name.to_owned(),
        backend_ref: backend_name(&user.0.login, name, id),
        state: MachineState::Creating,
        resources: source.resources.clone(),
        packs: Vec::new(),
        ip_address: None,
        notes,
        shared: false,
        imported: false,
        created_at: now,
        expires_at: req.expires_at,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: now,
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::normal(),
        network_error: None,
        stats: None,
        active_consoles: Vec::new(),
        forked_from_machine_id: Some(source.id),
        forked_from_machine_name: Some(source.name.clone()),
        forked_from_snapshot: snapshot.clone(),
    };
    db::insert_machine_on_node(&st.db, &child, source_node_id).await?;
    crate::packs::store::copy_packs_for_clone(&st.db, source.id, snapshot.as_deref(), id).await?;
    let mut child = child;
    child.packs = crate::packs::store::list_machine_pack_summaries(&st.db, id).await?;

    let spec = CloneSpec {
        source_backend_ref: source.backend_ref.clone(),
        target_backend_name: child.backend_ref.clone(),
        snapshot: snapshot.clone(),
        resources: None,
        network: None,
    };
    let mut steps = vec!["Cloning disk".to_owned()];
    if start {
        steps.push("Starting machine".to_owned());
    }

    let st2 = st.clone();
    let child_for_job = child.clone();
    let source_id = source.id;
    let source_name = source.name.clone();
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_gated(
            JobSpec {
                kind: JobKind::Clone,
                machine_id: Some(id),
                // Lock the source machine for the duration of the clone so concurrent stop/
                // delete/revert/resize/idle-stop/clone cannot mutate it mid-copy.
                extra_machines: vec![source.id],
                user_id: user.0.id,
                message: format!("Waiting to clone {source_name} into {name}"),
                steps,
                gate: None,
            },
            move |ctx| async move {
                let _ = audited_rx.await;
                run_clone(st2, ctx, source_id, child_for_job, provider, spec, start).await
            },
        )
        .await;
    let job = match job {
        Ok(j) => j,
        Err(e) => {
            let _ = db::delete_machine(&st.db, id).await;
            return Err(e);
        }
    };

    let detail = serde_json::json!({
        "source_machine_id": source.id,
        "source_machine_name": source.name,
        "snapshot": snapshot,
        "start": start,
        "expires_at": req.expires_at.map(db::fmt_ts),
    });
    audit_submitted(st, user, "machine.clone", &child, detail, job.id).await;
    let _ = audited_tx.send(());
    st.events.send(Event::Machine(child.clone()));
    Ok(CreateMachineResponse {
        machine: child,
        job,
    })
}

async fn run_clone(
    st: AppState,
    ctx: JobCtx,
    source_id: Uuid,
    mut child: Machine,
    provider: Arc<dyn Provider>,
    spec: CloneSpec,
    start: bool,
) -> LabResult<()> {
    let step_count = if start { 2 } else { 1 };
    ctx.step(0, Some(0.05)).await?;
    let (report, reporting) = crate::services::archive::reporter(&ctx, 0, step_count);
    let clone_res = provider.clone_machine(&spec, &report).await;
    reporting.finish().await;

    let backend_ref = match clone_res {
        Ok(r) => r,
        Err(e @ LabError::Backend { .. }) => {
            // §3.2 Clone disconnect recovery: distinguish a confirmed rollback while the node is
            // still online (child domain confirmed NotFound) from an uncertain disconnect / online
            // domain still present on the worker. Never delete the child DB row on uncertain
            // disconnect; keep it in Error + setup_incomplete under the original owner so
            // reconnect never re-adopts an orphaned domain under first_admin.
            let node_online = db::machine_node_id(&st.db, child.id)
                .await
                .ok()
                .flatten()
                .and_then(|nid| st.nodes.get(&nid))
                .is_some_and(|n| n.is_online());
            let confirmed_absent = node_online
                && matches!(
                    provider.state(&child.backend_ref).await,
                    Err(LabError::NotFound { .. })
                );
            if confirmed_absent {
                let _ = db::delete_machine(&st.db, child.id).await;
                st.events.send(Event::MachineDeleted { id: child.id });
            } else {
                let _ = db::set_machine_setup_incomplete(&st.db, child.id, true).await;
                let _ = set_state(&st, child.id, MachineState::Error, None).await;
            }
            return Err(e);
        }
        Err(e) => {
            // Deterministic non-disconnect error (backend rolled back partial disk files):
            // remove the placeholder DB row so no broken ghost machine remains.
            let _ = db::delete_machine(&st.db, child.id).await;
            st.events.send(Event::MachineDeleted { id: child.id });
            return Err(e);
        }
    };

    if backend_ref != child.backend_ref {
        db::set_machine_backend_ref(&st.db, child.id, &backend_ref).await?;
        child.backend_ref = backend_ref;
    }

    // Copy stored guest credentials from the source machine (clearing seed_path so deleting
    // the fork never touches the source's seed ISO).
    if let Ok(Some(mut guest)) = image_store::get_guest(&st.db, &st.secrets, source_id).await {
        guest.machine_id = child.id;
        guest.seed_path = None;
        if let Err(e) = image_store::insert_guest(&st.db, &st.secrets, &guest).await {
            tracing::warn!(machine = %child.id, error = %e, "failed to copy guest login to forked machine");
        }
    }

    if !start {
        set_state(&st, child.id, MachineState::Stopped, None).await?;
        return ctx
            .update(format!("Cloned {} (stopped)", child.name), Some(1.0))
            .await;
    }

    ctx.step(1, None).await?;
    set_state(&st, child.id, MachineState::Starting, None).await?;
    if let Err(e) = provider.start(&child.backend_ref).await {
        let _ = refresh_state(&st, &provider, &child, MachineState::Stopped).await;
        return Err(e);
    }
    refresh_state(&st, &provider, &child, MachineState::Running).await?;
    crate::netcond::after_boot(&st, child.id, Some(&ctx), false).await;
    let limit = Duration::from_secs(st.config.ready_timeout_secs);
    if !limit.is_zero() && crate::guest::expects_agent(&st, &child).await {
        let took = crate::guest::wait_up(&ctx, &provider, &child, limit, None, 0.85).await?;
        let _ = refresh_state(&st, &provider, &child, MachineState::Running).await;
        ctx.log(format!(
            "{} answered after {} s",
            crate::guest::os_word(child.os),
            took.as_secs()
        ))
        .await?;
    }
    ctx.update(format!("Cloned and started {}", child.name), Some(1.0))
        .await
}
