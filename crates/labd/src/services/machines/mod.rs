//! Machine domain services: access control, validation/admission, lifecycle actions, and
//! background job execution.
//!
//! Access rules: every signed-in user can view every machine. Using a machine (start, stop,
//! restart, console, taking snapshots) is allowed for its owner, admins, and any member when
//! shared. Managing a machine (delete, revert/delete snapshot, rename, notes, sharing) stays
//! with its owner and admins.

pub mod admission;
pub mod clone;
pub mod jobs;
pub mod lifecycle;
pub mod media;
pub mod move_vm;
pub mod resize;
pub mod scheduler;

pub use admission::{
    CheckedCreate, admit, batch_names, check_can_run, check_create, check_disk_quota,
    check_minimum, check_running_quota, check_running_quota_n, is_active, quota_applies,
    validate_name,
};
pub use clone::clone_machine;
pub use jobs::{
    CLEAN_DESCRIPTION, CLEAN_DESCRIPTION_WITH_BAKED_PACKS, CLEAN_SNAPSHOT, create_steps,
};
pub(crate) use jobs::{run_delete, run_hibernate, run_stop};
pub(crate) use lifecycle::sync_guest_clock;
pub use lifecycle::{
    BATCH_MAX, BATCH_MIN, create_machine, create_machines, delete_machine, get_machine,
    hibernate_machine, list_machines, reboot_machine, start_machine, stop_machine,
    transfer_machine, update_machine,
};
pub use media::{attach_media, eject_media, list_media};
pub use resize::resize_machine;
pub use scheduler::{PlacedNode, PlacementRequest, admit_node, select_nodes};

use std::sync::Arc;

use lab_core::{
    Job, JobKind, LabError, LabResult, Machine, MachineShareAccess, MachineState,
    MachineVisibility, Provider, ProviderKind,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::events::Event;
use crate::jobs::JobCtx;
use crate::state::AppState;

/// Hint shown when a graceful shutdown times out or fails to power off the guest.
pub const FORCE_STOP_HINT: &str = "Use Force stop.";

// ---------- access helpers ----------

/// Whether `user` may see `m` in fleet listings, machine details, metrics, recordings, SSE, or a
/// read-only console.
///
/// * `Admin` and `Operator`: view all machines.
/// * `Member` / `Viewer`: view own machines, `Everyone` machines, `Group` machines when in
///   `m.group_id`, and machines directly shared with them (`View` or `Control`).
pub fn can_view_machine(user: &CurrentUser, m: &Machine) -> bool {
    if user.is_operator_or_admin() || m.owner_id == user.0.id {
        return true;
    }
    if m.visibility == MachineVisibility::Everyone {
        return true;
    }
    if m.visibility == MachineVisibility::Group && m.group_id.is_some_and(|gid| user.in_group(gid))
    {
        return true;
    }
    m.shares.iter().any(|s| s.user_id == user.0.id)
}

/// Whether `user` may interactively control `m` (start, stop, restart, interactive console input,
/// snapshots, guest actions, software installs).
///
/// * `Viewer`: NEVER allowed.
/// * `Admin`: always allowed.
/// * `Operator` / `Member`: own machines, `Everyone`, `Group` (when in group), or direct
///   `Control` share.
pub fn can_control_machine(user: &CurrentUser, m: &Machine) -> bool {
    if user.is_viewer() {
        return false;
    }
    if user.is_admin() || m.owner_id == user.0.id {
        return true;
    }
    if m.visibility == MachineVisibility::Everyone {
        return true;
    }
    if m.visibility == MachineVisibility::Group && m.group_id.is_some_and(|gid| user.in_group(gid))
    {
        return true;
    }
    m.shares
        .iter()
        .any(|s| s.user_id == user.0.id && s.access == MachineShareAccess::Control)
}

/// Whether `user` may perform fleet-infrastructure operations (stop, hibernate, cross-node move) on
/// `m`: any user with [`can_control_machine`], plus `Operator` and `Admin` for fleet maintenance.
pub fn can_infra_operate_machine(user: &CurrentUser, m: &Machine) -> bool {
    user.is_operator_or_admin() || can_control_machine(user, m)
}

/// Populate derived lifecycle fields and per-caller `can_control` on `m`.
pub fn decorate_for_user(st: &AppState, user: &CurrentUser, m: &mut Machine) {
    crate::lifecycle::decorate(st, m);
    m.can_control = can_control_machine(user, m);
}

/// Whether `user` may use `m` (start, stop, restart, interactive console, take snapshots).
pub fn can_use(user: &CurrentUser, m: &Machine) -> bool {
    can_control_machine(user, m)
}

/// Whether `user` may manage `m` (delete, revert/delete snapshot, rename, notes, sharing, move).
pub fn can_manage(user: &CurrentUser, m: &Machine) -> bool {
    if user.is_viewer() {
        return false;
    }
    user.is_admin() || m.owner_id == user.0.id
}

/// Load a machine visible to `user`; returns `NotFound` if absent or `Forbidden` if the caller
/// has no visibility permission (without leaking private metadata). Enforces server-side
/// `machine_prefix` and non-imported restrictions for API tokens.
pub async fn load_visible(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    let m = db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    user.check_machine_prefix(&m)?;
    if !can_view_machine(user, &m) {
        return Err(LabError::forbidden(
            "You don't have access to this machine",
            Some("Ask the owner or an admin to share it with you."),
        ));
    }
    Ok(m)
}

/// Refuse operations on an archived machine (its VM and disk live in the archive until restored).
pub fn not_archived(m: &Machine) -> LabResult<()> {
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is archived", m.name),
            Some("Restore it first from the Archived filter on the Machines page."),
        ));
    }
    Ok(())
}

/// Load a machine if `user` may interactively control it (see [`can_control_machine`]) and it is
/// not archived. Also enforces server-side `machine_prefix` and non-imported restrictions for API
/// tokens.
pub async fn load_usable(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    let m = load_visible(st, user, id).await?;
    user.require_not_viewer()?;
    not_archived(&m)?;
    if !can_control_machine(user, &m) {
        return Err(LabError::forbidden(
            format!(
                "You only have view access to {}; only {} (the owner), collaborators with control access, or an admin can control it",
                m.name, m.owner_login
            ),
            Some(&format!(
                "Ask {} to grant control access, or create your own machine.",
                m.owner_login
            )),
        ));
    }
    Ok(m)
}

/// Load a machine for fleet-infrastructure operations (`stop`, `hibernate`, `move`), allowing
/// `Operator` and `Admin` in addition to users with control access.
pub async fn load_infra_operable(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<Machine> {
    let m = load_visible(st, user, id).await?;
    user.require_not_viewer()?;
    not_archived(&m)?;
    if !can_infra_operate_machine(user, &m) {
        return Err(LabError::forbidden(
            format!("You don't have permission to control {}", m.name),
            Some(&format!(
                "Ask {}, an operator, or an admin for access.",
                m.owner_login
            )),
        ));
    }
    Ok(m)
}

/// Load a machine if `user` may manage it (see [`can_manage`]); `what` completes
/// `"Only <owner> (the owner) or an admin can ..."`, e.g. `"delete this machine"`.
pub async fn load_manageable(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    what: &str,
) -> LabResult<Machine> {
    let m = load_visible(st, user, id).await?;
    user.require_not_viewer()?;
    if !can_manage(user, &m) {
        let hint = if can_control_machine(user, &m) {
            format!(
                "{} is shared with you, so you can start, stop and open it and take snapshots. Deleting it, going back to a snapshot and changing its sharing stay with {} and admins.",
                m.name, m.owner_login
            )
        } else {
            format!("Ask {}, or create your own machine.", m.owner_login)
        };
        return Err(LabError::forbidden(
            format!("Only {} (the owner) or an admin can {what}", m.owner_login),
            Some(&hint),
        ));
    }
    Ok(m)
}

/// Resolve the [`crate::providers::NodeHandle`] for a specific `node_id` and require it to be online,
/// failing fast with a backend error if the node is unregistered or offline (§2.2, §5.2).
pub fn node_for(st: &AppState, node_id: &str) -> LabResult<Arc<crate::providers::NodeHandle>> {
    let handle = st.nodes.get(node_id).ok_or_else(|| {
        LabError::backend(
            format!("Compute node '{node_id}' is not registered"),
            Some("Check GET /api/nodes or enroll the compute node first."),
        )
    })?;
    if !handle.is_online() {
        return Err(LabError::backend(
            format!("Node '{}' is offline", handle.display_name()),
            Some("Wait for the worker node to reconnect and try again."),
        ));
    }
    Ok(handle)
}

/// Resolve the online [`crate::providers::NodeHandle`] owning `m` via its persisted `machines.node_id`.
pub async fn node_for_machine(
    st: &AppState,
    m: &Machine,
) -> LabResult<Arc<crate::providers::NodeHandle>> {
    let node_id = match db::machine_node_id(&st.db, m.id).await? {
        Some(id) => id,
        None => st
            .nodes
            .first_for_provider(m.provider)
            .map(|h| h.id.clone())
            .ok_or_else(|| {
                let kind_name = db::enc(&m.provider).unwrap_or_else(|_| "unknown".into());
                LabError::backend(
                    format!("No {kind_name} compute node is registered on this controller"),
                    Some(
                        "Ask an admin to check the Nodes page or run `lab-node doctor` on a compute host.",
                    ),
                )
            })?,
    };
    node_for(st, &node_id)
}

/// Resolve an online, schedulable, non-draining compute node for `kind` (for golden builds
/// and cross-node archive restores without an existing machine placement).
pub fn node_for_provider(
    st: &AppState,
    kind: ProviderKind,
) -> LabResult<Arc<crate::providers::NodeHandle>> {
    scheduler::select_schedulable_node_for_provider(st, kind)
}

/// Reload a machine from PostgreSQL, decorate it with live runtime state, and broadcast it on
/// the event bus.
pub async fn emit_machine(st: &AppState, id: Uuid) -> LabResult<Machine> {
    let mut m = db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    crate::lifecycle::decorate(st, &mut m);
    st.events.send(Event::Machine(m.clone()));
    Ok(m)
}

/// Persist a new power state and IP address, then broadcast the updated machine.
pub async fn set_state(
    st: &AppState,
    id: Uuid,
    state: MachineState,
    ip: Option<&str>,
) -> LabResult<Machine> {
    db::set_machine_state(&st.db, id, &state, ip).await?;
    emit_machine(st, id).await
}

/// Re-read state and IP from the backend (falling back to `fallback` if the backend fails).
pub async fn refresh_state(
    st: &AppState,
    provider: &Arc<dyn Provider>,
    m: &Machine,
    fallback: MachineState,
) -> LabResult<Machine> {
    let state = provider.state(&m.backend_ref).await.unwrap_or(fallback);
    let ip = if state == MachineState::Running {
        provider.ip_address(&m.backend_ref).await.ok().flatten()
    } else {
        None
    };
    set_state(st, m.id, state, ip.as_deref()).await
}

/// Append a machine-scoped audit log entry, automatically attaching the machine's name.
pub async fn audit(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    m: &Machine,
    detail: serde_json::Value,
) -> LabResult<()> {
    let mut detail = user.audit_detail(detail);
    if let Some(o) = detail.as_object_mut() {
        o.insert("name".into(), m.name.clone().into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        action,
        "machine",
        Some(m.id.to_string()),
        detail,
    )
    .await
}

/// Parameters for submitting an audited machine job via [`audited_job`].
pub(crate) struct AuditedJobSpec<'a> {
    pub kind: JobKind,
    pub machine: &'a Machine,
    pub message: String,
    pub steps: Vec<String>,
    pub action: &'a str,
    pub detail: serde_json::Value,
}

/// Submit a job on `spec.machine`, then write its audit entry.
///
/// The audit row is only written once the job exists so a rejected submission never leaves a
/// phantom entry. The job waits on a oneshot gate until the audit write completes so the audit
/// log reads in causal order (the action, then any entries written by the job).
pub(crate) async fn audited_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    spec: AuditedJobSpec<'_>,
    work: F,
) -> LabResult<Job>
where
    F: FnOnce(JobCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    Box::pin(audited_job_with_extra_nodes(
        st,
        user,
        spec,
        Vec::new(),
        work,
    ))
    .await
}

/// Like [`audited_job`], also associating `extra_node_ids` (e.g. a cross-node move destination)
/// with the active job so worker update quiesce/drain waits for it cleanly.
pub(crate) async fn audited_job_with_extra_nodes<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    spec: AuditedJobSpec<'_>,
    extra_node_ids: Vec<String>,
    work: F,
) -> LabResult<Job>
where
    F: FnOnce(JobCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let AuditedJobSpec {
        kind,
        machine: m,
        message,
        steps,
        action,
        detail,
    } = spec;
    let mut node_ids = Vec::with_capacity(1 + extra_node_ids.len());
    if !m.node_id.is_empty() {
        node_ids.push(m.node_id.clone());
    }
    for nid in extra_node_ids {
        if !nid.is_empty() && !node_ids.contains(&nid) {
            node_ids.push(nid);
        }
    }
    for nid in &node_ids {
        if let Some(handle) = st.nodes.get(nid)
            && handle.is_quiescing()
        {
            return Err(LabError::conflict(
                "Node is restarting for an update",
                Some("Wait for the worker node update to finish and try again."),
            ));
        }
    }
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_for_nodes_with_steps(
            kind,
            Some(m.id),
            node_ids,
            Some(user.0.id),
            message,
            steps,
            None,
            move |ctx| async move {
                // Dropped sender (the request went away): go ahead anyway.
                let _ = audited_rx.await;
                work(ctx).await
            },
        )
        .await?;
    audit_submitted(st, user, action, m, detail, job.id).await;
    let _ = audited_tx.send(());
    Ok(job)
}

/// Write the audit entry for an already-submitted job; logs failures rather than erroring out
/// a job that is already running.
pub(crate) async fn audit_submitted(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    m: &Machine,
    detail: serde_json::Value,
    job: Uuid,
) {
    if let Err(e) = audit(st, user, action, m, detail).await {
        tracing::error!(
            %job,
            action,
            machine = %m.id,
            user = %user.0.login,
            error = %e,
            "couldn't write the audit entry of a submitted job; the job runs anyway"
        );
    }
}

pub(crate) fn not_while_transient(m: &Machine) -> LabResult<()> {
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::conflict(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        ));
    }
    Ok(())
}

/// Submit a non-audited machine job (e.g. idempotent start when already running).
pub(crate) async fn machine_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    kind: JobKind,
    m: &Machine,
    message: String,
    work: F,
) -> LabResult<Job>
where
    F: FnOnce(JobCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let node_ids = if m.node_id.is_empty() {
        Vec::new()
    } else {
        vec![m.node_id.clone()]
    };
    st.jobs
        .submit_for_nodes_with_steps(
            kind,
            Some(m.id),
            node_ids,
            Some(user.0.id),
            message,
            Vec::new(),
            None,
            work,
        )
        .await
}
