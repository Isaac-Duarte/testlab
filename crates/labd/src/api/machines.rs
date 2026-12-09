//! Machines: list/get/create/update/start/stop/reboot/delete.
//!
//! Access (ADR-0002 #2): everyone sees every machine. Using one (start, stop, restart,
//! console, taking snapshots) is for its owner, admins, and every member when it's shared
//! with the team. Managing one (delete, going back to or deleting a snapshot, renaming,
//! notes, sharing) stays with the owner and admins. Every mutation writes an audit row.
//! Everything that touches a backend runs as a job (202 + `Job`), so the UI shows uniform
//! progress; checks (ownership, quota, RAM) happen up front and fail the request directly.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    CreateMachineRequest, CreateMachineResponse, CreateMachinesRequest, CreateMachinesResponse,
    CreateSpec, DeleteMachineRequest, Job, JobKind, LabError, LabResult, ListMachinesQuery,
    Machine, MachineState, OsFamily, Provider, ProviderKind, Resources, Role, StopRequest,
    UpdateMachineRequest, User,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::capacity::{admit_memory, gib};
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::events::Event;
use crate::images::store as image_store;
use crate::images::{NewMachine, Prepared};
use crate::jobs::JobCtx;
use crate::state::AppState;

pub const FORCE_STOP_HINT: &str = "Use Force stop.";

// ---------- access helpers ----------

/// Open and use it: start, stop, restart, console, take snapshots.
pub fn can_use(user: &CurrentUser, m: &Machine) -> bool {
    user.is_admin() || m.owner_id == user.0.id || m.shared
}

/// Manage it: delete it, go back to or delete a snapshot, rename it, edit its notes,
/// change its sharing.
pub fn can_manage(user: &CurrentUser, m: &Machine) -> bool {
    user.is_admin() || m.owner_id == user.0.id
}

/// Any signed-in user may see any machine (ADR-0002 #2); NotFound if it doesn't exist.
pub async fn load_visible(st: &AppState, _user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))
}

/// Refuse an archived machine (its VM and disk are in the archive until restored).
pub fn not_archived(m: &Machine) -> LabResult<()> {
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is archived", m.name),
            Some("Restore it first (Archived filter on the Machines page, or `labctl restore`)."),
        ));
    }
    Ok(())
}

/// The machine if the user may use it (see [`can_use`]).
pub async fn load_usable(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Machine> {
    let m = load_visible(st, user, id).await?;
    not_archived(&m)?;
    if !can_use(user, &m) {
        return Err(LabError::forbidden(
            format!(
                "Only {} (the owner) or an admin can use {}; it isn't shared",
                m.owner_login, m.name
            ),
            Some(&format!(
                "Ask {} to share it, or create your own machine.",
                m.owner_login
            )),
        ));
    }
    Ok(m)
}

/// The machine if the user may manage it (see [`can_manage`]); `what` completes
/// "Only the owner or an admin can ...", e.g. "delete it".
pub async fn load_manageable(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    what: &str,
) -> LabResult<Machine> {
    let m = load_visible(st, user, id).await?;
    if !can_manage(user, &m) {
        let hint = if m.shared {
            format!(
                "{} is shared, so you can start, stop and open it and take snapshots. Deleting it, going back to a snapshot and changing its sharing stay with {} and admins.",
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

pub fn provider_for(st: &AppState, kind: &ProviderKind) -> LabResult<Arc<dyn Provider>> {
    st.providers.get(kind).cloned().ok_or_else(|| {
        LabError::backend(
            format!("No {} backend is set up on this host", db::enc(kind)),
            Some("Ask an admin to run `labctl doctor` on the host."),
        )
    })
}

/// Reload a machine and broadcast it.
pub async fn emit_machine(st: &AppState, id: Uuid) -> LabResult<Machine> {
    let m = db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    st.events.send(Event::Machine(m.clone()));
    Ok(m)
}

pub async fn set_state(
    st: &AppState,
    id: Uuid,
    state: MachineState,
    ip: Option<&str>,
) -> LabResult<Machine> {
    db::set_machine_state(&st.db, id, &state, ip).await?;
    emit_machine(st, id).await
}

/// Re-read state + IP from the backend (fallback state if the backend can't say).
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

pub async fn audit(
    st: &AppState,
    user: &CurrentUser,
    action: &str,
    m: &Machine,
    detail: serde_json::Value,
) -> LabResult<()> {
    let mut detail = detail;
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

/// Submit a job on `m`, then write its audit entry (WP-26). The entry is only written once
/// the job exists, so a request that fails (e.g. the database is locked) never leaves one.
/// Once the job is submitted the request succeeds: an audit write that fails then is logged
/// (journal) instead of turning into an error for a job that runs anyway. The job waits for
/// the entry, so the audit log reads in order (the action, then what the job records).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn audited_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    kind: JobKind,
    m: &Machine,
    message: String,
    steps: Vec<String>,
    action: &str,
    detail: serde_json::Value,
    work: F,
) -> LabResult<Job>
where
    F: FnOnce(JobCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_with_steps(kind, Some(m.id), user.0.id, message, steps, move |ctx| {
            async move {
                // Dropped sender (the request went away): go ahead anyway.
                let _ = audited_rx.await;
                work(ctx).await
            }
        })
        .await?;
    audit_submitted(st, user, action, m, detail, job.id).await;
    let _ = audited_tx.send(());
    Ok(job)
}

/// The audit entry of a job that is already submitted: a failure is logged, not returned.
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

fn not_while_transient(m: &Machine) -> LabResult<()> {
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::conflict(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        ));
    }
    Ok(())
}

// ---------- validation ----------

pub fn validate_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if name.is_empty()
        || name.len() > 48
        || !ok_chars
        || !name.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid machine name"),
            Some(
                "Use up to 48 letters, numbers, dots, dashes or underscores, starting with a letter or number, like win11-test.",
            ),
        ));
    }
    Ok(name.to_owned())
}

fn validate_variant(v: &str) -> LabResult<()> {
    if v.is_empty()
        || v.len() > 64
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(LabError::invalid(
            format!("\"{v}\" isn't a valid OS variant"),
            Some("Pick an operating system from the list."),
        ));
    }
    Ok(())
}

fn resolve_resources(req: &CreateMachineRequest) -> LabResult<Resources> {
    let r = match (&req.resources, Resources::preset(&req.size, &req.os)) {
        (Some(r), _) => r.clone(),
        (None, Some(p)) => p,
        (None, None) => {
            return Err(LabError::invalid(
                "A custom size needs CPU, memory and disk values",
                Some("Fill in the custom size fields, or pick Small, Medium or Large."),
            ));
        }
    };
    if !(1..=64).contains(&r.vcpus) {
        return Err(LabError::invalid("vCPUs must be between 1 and 64", None));
    }
    if !(512..=262_144).contains(&r.memory_mib) {
        return Err(LabError::invalid(
            "Memory must be between 512 MiB and 256 GiB",
            None,
        ));
    }
    if !(8..=4096).contains(&r.disk_gib) {
        return Err(LabError::invalid(
            "Disk must be between 8 GiB and 4 TiB",
            None,
        ));
    }
    Ok(r)
}

/// The catalog's minimum size for the OS (`min` in catalog.toml), presets included.
pub fn check_minimum(os_variant: &str, r: &Resources) -> LabResult<()> {
    let Some(entry) = crate::catalog::Catalog::embedded().os_entry(os_variant) else {
        return Ok(());
    };
    let min = &entry.min;
    if r.vcpus >= min.vcpus && r.memory_mib >= min.memory_mib && r.disk_gib >= min.disk_gib {
        return Ok(());
    }
    let plural = |n: u32| if n == 1 { "" } else { "s" };
    Err(LabError::invalid(
        format!(
            "{} needs at least {} vCPU{}, {} of memory and {} GiB of disk (asked for {} vCPU{}, {} and {} GiB)",
            entry.name,
            min.vcpus,
            plural(min.vcpus),
            gib(min.memory_mib),
            min.disk_gib,
            r.vcpus,
            plural(r.vcpus),
            gib(r.memory_mib),
            r.disk_gib
        ),
        Some("Pick a bigger size, or raise the custom size to at least the minimum."),
    ))
}

/// Which backend runs a machine of this OS (containers for GPU desktops arrive with WP-13).
fn provider_kind_for(os: &OsFamily) -> ProviderKind {
    match os {
        OsFamily::MacOs => ProviderKind::Tart,
        _ => ProviderKind::Libvirt,
    }
}

/// States that hold (or are about to hold) host RAM and count against `max_running`.
pub fn is_active(s: &MachineState) -> bool {
    matches!(
        s,
        MachineState::Running
            | MachineState::Starting
            | MachineState::Paused
            | MachineState::Creating
    )
}

/// Quotas belong to a machine's owner. Admins are exempt (ADR-0002 #1): machines an admin
/// owns, and anything an admin does (an admin could raise the quota anyway). RAM
/// admission control still applies to everyone.
pub fn quota_applies(owner: &User, actor: &CurrentUser) -> bool {
    owner.role != Role::Admin && !actor.is_admin()
}

/// Whose quota a message talks about.
fn whose(owner: &User, actor: &CurrentUser) -> (String, String) {
    if owner.id == actor.0.id {
        ("your".into(), "your".into())
    } else {
        (format!("{}'s", owner.login), "their".into())
    }
}

/// Disk quota (ADR-0002 #1: counts every machine, running or not) for a new machine.
pub fn check_disk_quota(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    new: &Resources,
) -> LabResult<()> {
    if !quota_applies(owner, actor) {
        return Ok(());
    }
    // Archived machines live in the archive, not on the data disk: they don't count.
    let disk: u64 = owned
        .iter()
        .filter(|m| m.state != MachineState::Archived)
        .map(|m| m.resources.disk_gib)
        .sum::<u64>()
        + new.disk_gib;
    let max = owner.quota.max_disk_gib;
    if disk > max {
        let (who, _) = whose(owner, actor);
        return Err(LabError::Capacity {
            message: format!(
                "this would go over {who} quota: {disk} GiB of {max} GiB disk allowed (every machine counts, running or not)"
            ),
            hint: Some(
                "Delete a machine you no longer need, pick a smaller disk, or ask an admin to raise your quota.".into(),
            ),
        });
    }
    Ok(())
}

/// Running quotas (ADR-0002 #1: vCPUs, RAM and `max_running` count running machines only)
/// for running one more machine needing `need`; `except` is that machine, if it exists.
pub fn check_running_quota(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    except: Option<Uuid>,
    need: &Resources,
) -> LabResult<()> {
    check_running_quota_n(owner, actor, owned, except, need, 1)
}

/// [`check_running_quota`] for `n` new machines that each need `need` (bulk create).
pub fn check_running_quota_n(
    owner: &User,
    actor: &CurrentUser,
    owned: &[Machine],
    except: Option<Uuid>,
    need: &Resources,
    n: u32,
) -> LabResult<()> {
    if !quota_applies(owner, actor) {
        return Ok(());
    }
    let q = &owner.quota;
    let active: Vec<&Machine> = owned
        .iter()
        .filter(|m| Some(m.id) != except && is_active(&m.state))
        .collect();
    let (who, their) = whose(owner, actor);
    let stop_hint = if their == "your" {
        "Stop one of your running machines first, or ask an admin to raise your quota.".to_owned()
    } else {
        format!(
            "Ask {} to stop one of their running machines, or ask an admin to raise their quota.",
            owner.login
        )
    };
    let over = |what: String| LabError::Capacity {
        message: format!("this would go over {who} quota: {what}"),
        hint: Some(stop_hint.clone()),
    };
    if n > 1 && active.len() as u32 + n > q.max_running {
        return Err(over(format!(
            "{} running machines of {} allowed",
            active.len() as u32 + n,
            q.max_running
        )));
    }
    if active.len() as u32 >= q.max_running {
        return Err(LabError::Capacity {
            message: format!(
                "{} already {} {} running machine(s), the limit is {}",
                if their == "your" {
                    "you".to_owned()
                } else {
                    owner.login.clone()
                },
                if their == "your" { "have" } else { "has" },
                active.len(),
                q.max_running
            ),
            hint: Some(stop_hint.clone()),
        });
    }
    let n = n as u64;
    let cpu: u64 =
        active.iter().map(|m| m.resources.vcpus as u64).sum::<u64>() + need.vcpus as u64 * n;
    if cpu > q.max_vcpus as u64 {
        return Err(over(format!(
            "{cpu} vCPUs running of {} allowed",
            q.max_vcpus
        )));
    }
    let mem: u64 = active.iter().map(|m| m.resources.memory_mib).sum::<u64>() + need.memory_mib * n;
    if mem > q.max_memory_mib {
        return Err(over(format!(
            "{} of memory running of {} allowed",
            gib(mem),
            gib(q.max_memory_mib)
        )));
    }
    Ok(())
}

/// What Start checks before a stopped machine runs (also going back to a snapshot taken
/// while it was running, which starts it): the owner's running quotas and free host RAM.
pub async fn check_can_run(st: &AppState, user: &CurrentUser, m: &Machine) -> LabResult<()> {
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned = db::list_owned_machines(&st.db, owner.id).await?;
    check_running_quota(&owner, user, &owned, Some(m.id), &m.resources)?;
    admit(st, m.resources.memory_mib, Some(m.id)).await
}

/// RAM admission control at start time.
pub async fn admit(st: &AppState, need_mib: u64, except: Option<Uuid>) -> LabResult<()> {
    let cap = super::host::capacity_now(st).await?;
    // Machines being created/started don't show in MemAvailable yet; count them as taken.
    let pending: u64 = db::list_machines(&st.db)
        .await?
        .iter()
        .filter(|m| Some(m.id) != except)
        .filter(|m| matches!(m.state, MachineState::Creating | MachineState::Starting))
        .map(|m| m.resources.memory_mib)
        .sum();
    admit_memory(&cap, need_mib, pending)
}

fn backend_name(login: &str, name: &str, id: Uuid) -> String {
    let clean = |s: &str| -> String {
        s.to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_owned()
    };
    let user: String = clean(login.split('@').next().unwrap_or("user"))
        .chars()
        .take(16)
        .collect();
    let name: String = clean(name).chars().take(32).collect();
    let tag = &id.simple().to_string()[..4];
    format!("tl-{user}-{name}-{tag}")
}

/// Submit a job for `m`; 202 + the job.
async fn machine_job<F, Fut>(
    st: &AppState,
    user: &CurrentUser,
    kind: JobKind,
    m: &Machine,
    message: String,
    work: F,
) -> AppResult<(StatusCode, ApiJson<Job>)>
where
    F: FnOnce(JobCtx) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = LabResult<()>> + Send + 'static,
{
    let job = st
        .jobs
        .submit(kind, Some(m.id), user.0.id, message, work)
        .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

// ---------- handlers ----------

/// Every machine: everyone sees the whole team's machines (ADR-0002 #2).
#[utoipa::path(get, path = "/api/machines", tag = "machines", params(ListMachinesQuery),
    responses((status = 200, body = Vec<Machine>), (status = 401, body = lab_core::ApiError)))]
pub async fn list_machines(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiQuery(_q): ApiQuery<ListMachinesQuery>,
) -> AppResult<ApiJson<Vec<Machine>>> {
    let mut ms = db::list_machines(&st.db).await?;
    ms.iter_mut()
        .for_each(|m| crate::lifecycle::decorate(&st, m));
    Ok(ApiJson(ms))
}

#[utoipa::path(get, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Machine), (status = 404, body = lab_core::ApiError)))]
pub async fn get_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Machine>> {
    let mut m = load_visible(&st, &user, id).await?;
    crate::lifecycle::decorate(&st, &mut m);
    Ok(ApiJson(m))
}

/// Create a machine. Validates, checks quota and RAM, then returns 202 with a job.
#[utoipa::path(post, path = "/api/machines", tag = "machines",
    request_body = CreateMachineRequest,
    responses(
        (status = 202, body = CreateMachineResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid request or no image available"),
        (status = 409, body = lab_core::ApiError, description = "Quota or host capacity exceeded"),
    ))]
pub async fn create_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<CreateMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateMachineResponse>)> {
    let name = validate_name(&req.name)?;
    let checked = check_create(&st, &user, &req, std::slice::from_ref(&name)).await?;
    let created = submit_create(&st, &user, &req, &checked, &name, None, None).await?;
    Ok((StatusCode::ACCEPTED, ApiJson(created)))
}

/// Fewest and most machines one bulk create makes.
pub const BATCH_MIN: u32 = 2;
pub const BATCH_MAX: u32 = 10;

/// The names of a batch: `<base>-1` to `<base>-<count>`.
pub fn batch_names(base: &str, count: u32) -> LabResult<Vec<String>> {
    let base = validate_name(base).map_err(|e| e.on_field("machine.name"))?;
    (1..=count)
        .map(|i| {
            let n = format!("{base}-{i}");
            if n.len() > 48 {
                return Err(LabError::invalid(
                    format!("\"{n}\" is too long for a machine name"),
                    Some(&format!(
                        "Use a name of up to {} characters, so \"-{count}\" still fits in 48.",
                        48 - format!("-{count}").len()
                    )),
                )
                .on_field("machine.name"));
            }
            Ok(n)
        })
        .collect()
}

/// Create 2-10 machines with the same choices, named `<name>-1` to `<name>-<count>`.
/// Quota, host RAM and disk space are checked for all of them up front: if they don't all
/// fit, nothing is created and the error says how many would. The create jobs queue; at
/// most half the job workers run them at a time, so other jobs keep moving.
#[utoipa::path(post, path = "/api/machines/batch", tag = "machines",
    request_body = CreateMachinesRequest,
    responses(
        (status = 202, body = CreateMachinesResponse),
        (status = 400, body = lab_core::ApiError, description = "Invalid request, a name is taken, or no image available"),
        (status = 409, body = lab_core::ApiError, description = "Not all of them fit the quota or the host (the message says how many do)"),
    ))]
pub async fn create_machines(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(batch): ApiJson<CreateMachinesRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateMachinesResponse>)> {
    let count = batch.count;
    if !(BATCH_MIN..=BATCH_MAX).contains(&count) {
        return Err(LabError::invalid(
            format!("A batch is {BATCH_MIN} to {BATCH_MAX} machines (asked for {count})"),
            Some("Create one machine with POST /api/machines, or pick 2 to 10."),
        )
        .on_field("count")
        .into());
    }
    let req = &batch.machine;
    let names = batch_names(&req.name, count)?;
    let checked = check_create(&st, &user, req, &names).await?;
    // At most half the workers (at least one) run this batch's jobs; the rest wait queued.
    let gate = Arc::new(tokio::sync::Semaphore::new(
        (st.config.job_workers / 2).max(1),
    ));
    let mut machines = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        match submit_create(
            &st,
            &user,
            req,
            &checked,
            name,
            Some(gate.clone()),
            Some((i as u32 + 1, count)),
        )
        .await
        {
            Ok(c) => machines.push(c),
            // The ones already submitted go ahead; say how far it got.
            Err(e) if !machines.is_empty() => {
                return Err(LabError::backend(
                    format!("Created {} of {count} machines, then: {e}", machines.len()),
                    Some("Create the rest again with a different name."),
                )
                .into());
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        ApiJson(CreateMachinesResponse { machines }),
    ))
}

/// Everything checked before creating machines, shared by every machine of a batch.
pub struct CheckedCreate {
    resources: Resources,
    kind: ProviderKind,
    provider: Arc<dyn Provider>,
    network: String,
    expires_at: Option<time::OffsetDateTime>,
    custom: Option<crate::images::store::ImageRecord>,
    agent_profile: Option<crate::agent::ProfileRecord>,
    network_condition: lab_core::NetworkCondition,
}

/// `Capacity` error for a batch where only `fit` of `count` fit, from the reason the next
/// one doesn't.
fn batch_capacity_error(fit: u32, count: u32, reason: LabError) -> LabError {
    if fit == 0 {
        return reason;
    }
    let (message, hint) = match &reason {
        LabError::Capacity { message, hint } => (message.clone(), hint.clone()),
        other => (other.to_string(), other.hint().map(str::to_owned)),
    };
    LabError::Capacity {
        message: format!("only {fit} of {count} machines fit: {message}"),
        hint: Some(match hint {
            Some(h) => format!("Create {fit} instead. {h}"),
            None => format!("Create {fit} instead."),
        }),
    }
}

/// Validate a create request for the machines `names` (one, or a batch) and check quota,
/// host RAM and disk space for all of them.
async fn check_create(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
    names: &[String],
) -> LabResult<CheckedCreate> {
    let count = names.len() as u32;
    // 1. validation
    validate_variant(&req.os_variant)?;
    let resources = resolve_resources(req)?;
    check_minimum(&req.os_variant, &resources)?;
    if req.gpu && req.os != OsFamily::Linux {
        return Err(LabError::invalid(
            "GPU acceleration is only available for Linux machines",
            Some("Turn off GPU, or pick a Linux OS."),
        ));
    }
    let kind = provider_kind_for(&req.os);
    let provider = provider_for(st, &kind)?;
    let mut taken = Vec::new();
    for name in names {
        if db::machine_name_taken(&st.db, user.0.id, name).await? {
            taken.push(name.clone());
        }
    }
    match taken.as_slice() {
        [] => {}
        [one] => {
            return Err(LabError::invalid(
                format!("You already have a machine called \"{one}\""),
                Some("Pick a different name."),
            )
            .on_field(if count > 1 { "machine.name" } else { "name" }));
        }
        many => {
            return Err(LabError::invalid(
                format!("You already have machines called {}", many.join(", ")),
                Some("Pick a different name."),
            )
            .on_field("machine.name"));
        }
    }
    let network = match req.network.as_deref().map(str::trim) {
        None | Some("") | Some("lab") => st.config.network.clone(),
        Some(other) => {
            return Err(LabError::invalid(
                format!(
                    "There's no \"{other}\" network; machines can only use the \"lab\" network for now"
                ),
                Some(
                    "Use \"lab\" (the private lab network), or leave the network out. Other networks, like the office LAN, come in a later release.",
                ),
            ));
        }
    };
    let expires_at = match req.expires_in_days {
        None => None,
        Some(d @ 1..=365) => Some(db::now() + time::Duration::days(d.into())),
        Some(_) => {
            return Err(LabError::invalid(
                "Automatic deletion must be between 1 and 365 days away",
                Some(
                    "Pick a number of days from 1 to 365, or leave it off to keep the machine until you delete it.",
                ),
            ));
        }
    };
    // WP-15: the network condition it gets once it's set up.
    let network_condition = match &req.network_condition {
        None => lab_core::NetworkCondition::normal(),
        Some(c) => {
            let c = lab_core::network::normalize(c).map_err(|e| e.on_field("network_condition"))?;
            crate::netcond::check_available(st, &c)?;
            c
        }
    };
    // 2. image: a golden image must exist for this variant (the seed is written in the job),
    // or the custom base image asked for (WP-21), which sets the smallest disk.
    let custom = match req.base_image_id {
        Some(id) => Some(
            st.images
                .check_custom(&st.db, &req.os, &req.os_variant, id)
                .await?,
        ),
        None => {
            st.images.check(&st.db, &req.os, &req.os_variant).await?;
            None
        }
    };
    let mut resources = resources;
    if let Some(c) = custom.as_ref().and_then(|r| r.image.custom.as_ref())
        && resources.disk_gib < c.disk_gib
    {
        resources.disk_gib = c.disk_gib;
    }
    // 3. quota (creating also starts it, so the running quotas apply too) and RAM
    // admission, for all of them: if they don't all fit, find how many do.
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    let fits = async |n: u32| -> LabResult<()> {
        let disk = Resources {
            disk_gib: resources.disk_gib * n as u64,
            ..resources.clone()
        };
        check_disk_quota(&user.0, user, &owned, &disk)?;
        check_running_quota_n(&user.0, user, &owned, None, &resources, n)?;
        admit(st, resources.memory_mib * n as u64, None).await
    };
    if let Err(e) = fits(count).await {
        if count == 1 || !matches!(e, LabError::Capacity { .. }) {
            return Err(e);
        }
        let mut fit = 0;
        let mut reason = e;
        for n in (1..count).rev() {
            match fits(n).await {
                Ok(()) => {
                    fit = n;
                    break;
                }
                Err(e) => reason = e,
            }
        }
        // `reason`: why one more than `fit` doesn't fit.
        if fit + 1 < count {
            reason = fits(fit + 1).await.err().unwrap_or(reason);
        }
        return Err(batch_capacity_error(fit, count, reason));
    }
    // 4. agent choice (ADR-0002 #13): automatic installs run in the create job, after the
    // clean snapshot; guided ones show their checklist on the Agent tab.
    let agent_profile = match req.agent_profile_id {
        Some(pid) => Some(super::agent::check_create_choice(st, &req.os, pid).await?),
        None => None,
    };
    // 5. room on the data disk for the new linked clones
    let what = if count == 1 {
        format!("A new machine ({})", names[0])
    } else {
        format!("{count} new machines")
    };
    st.storage.require_space_as(
        lab_core::StorageKind::Data,
        crate::storage::CLONE_NEED_BYTES * count as u64,
        &what,
        user.is_admin(),
    )?;
    Ok(CheckedCreate {
        resources,
        kind,
        provider,
        network,
        expires_at,
        custom,
        agent_profile,
        network_condition,
    })
}

/// Insert machine `name` and submit its create job. `gate`: the batch's limit on jobs
/// running at once; `batch`: (index from 1, count), for the audit entry.
async fn submit_create(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
    checked: &CheckedCreate,
    name: &str,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    batch: Option<(u32, u32)>,
) -> LabResult<CreateMachineResponse> {
    let id = Uuid::new_v4();
    let resources = checked.resources.clone();
    let machine = Machine {
        id,
        name: name.to_owned(),
        owner_id: user.0.id,
        owner_login: user.0.login.clone(),
        os: req.os,
        os_variant: req.os_variant.clone(),
        provider: checked.kind,
        backend_ref: backend_name(&user.0.login, name, id),
        state: MachineState::Creating,
        resources: resources.clone(),
        agent_profile_id: req.agent_profile_id,
        agent_installed: false,
        agent_state: lab_core::AgentState::NotInstalled,
        agent_version: None,
        ip_address: None,
        notes: String::new(),
        shared: false,
        gpu: req.gpu,
        imported: false,
        created_at: db::now(),
        expires_at: checked.expires_at,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: db::now(),
        disk_used_gib: None,
        archive: None,
        network_condition: checked.network_condition.clone(),
        network_error: None,
    };
    db::insert_machine(&st.db, &machine).await?;
    // The ControlUp agent in a custom image comes with it: it registers on first boot.
    if let Some(r) = &checked.custom
        && let Some(c) = &r.image.custom
        && let Some(p) = c.agent_profile_id
    {
        db::set_agent_profile(&st.db, id, Some(p)).await?;
        db::set_agent_state(
            &st.db,
            id,
            lab_core::AgentState::Installed,
            Some(c.agent_version.as_deref()),
        )
        .await?;
        crate::agent::set_details(
            &st.db,
            id,
            Some(&if c.agent_first_boot == Some(false) {
                format!(
                    "Came with the base image \"{}\". The agent had already started on {} before the image was made, so it may not register as a new device.",
                    r.image.name, c.source_machine_name
                )
            } else {
                format!(
                    "Came with the base image \"{}\". It registers with ControlUp on the machine's first boot.",
                    r.image.name
                )
            }),
            None,
        )
        .await?;
    }
    let spec = CreateSpec {
        backend_name: machine.backend_ref.clone(),
        os: req.os,
        os_variant: req.os_variant.clone(),
        resources,
        base_image: None,
        install_media: vec![],
        network: checked.network.clone(),
        gpu: req.gpu,
    };
    let new = NewMachine {
        id,
        name: name.to_owned(),
        backend_ref: machine.backend_ref.clone(),
        os: req.os,
        os_variant: req.os_variant.clone(),
        base_image: req.base_image_id,
    };
    let clean = req.take_clean_snapshot.then(|| user.0.clone());
    let auto_agent = checked.agent_profile.clone().filter(|p| {
        crate::agent::method_for(&p.methods, &req.os).method == lab_core::AgentMethod::Automatic
    });
    let mut steps = create_steps_for(
        &req.os,
        clean.is_some() || auto_agent.is_some(),
        clean.is_some(),
    );
    if auto_agent.is_some() {
        steps.extend(crate::agent::jobs::install_steps(clean.is_none()));
    }
    let agent = auto_agent.map(|p| (p, user.0.clone()));
    let st2 = st.clone();
    let provider = checked.provider.clone();
    // The job starts once "machine.create" is in the audit log, so the log reads in order
    // (created, then the job's own entries such as the clean snapshot). If the signal never
    // comes (the request failed after submitting), the job goes ahead anyway.
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_gated(
            JobKind::CreateMachine,
            Some(id),
            user.0.id,
            format!("Waiting to create {name}"),
            steps,
            gate,
            move |ctx| async move {
                let _ = audited_rx.await;
                run_create(st2, ctx, new, provider, spec, clean, agent).await
            },
        )
        .await;
    let job = match job {
        Ok(j) => j,
        Err(e) => {
            db::delete_machine(&st.db, id).await?;
            return Err(e);
        }
    };
    let mut detail = serde_json::to_value(req).unwrap_or_default();
    if let (Some((index, count)), Some(o)) = (batch, detail.as_object_mut()) {
        o.insert("name".into(), name.into());
        o.insert(
            "batch".into(),
            serde_json::json!({ "index": index, "count": count, "base_name": req.name.trim() }),
        );
    }
    audit_submitted(st, user, "machine.create", &machine, detail, job.id).await;
    let _ = audited_tx.send(());
    st.events.send(Event::Machine(machine.clone()));
    Ok(CreateMachineResponse { machine, job })
}

/// Name and description of the snapshot a create job takes when asked to.
pub const CLEAN_SNAPSHOT: &str = "clean";
pub const CLEAN_DESCRIPTION: &str = "Right after setup, before the agent and your changes";
/// For a machine whose base image carries the ControlUp agent: clean has it too, so Reset to
/// clean keeps it.
pub const CLEAN_DESCRIPTION_WITH_AGENT: &str =
    "Right after setup, with the ControlUp agent from the base image, before your changes";

/// The steps of a create job, as shown to the user. `wait`: wait for the guest to be
/// ready (for the clean snapshot and/or the agent install).
pub fn create_steps(os: &OsFamily, wait: bool) -> Vec<String> {
    create_steps_for(os, wait, wait)
}

fn create_steps_for(os: &OsFamily, wait: bool, clean: bool) -> Vec<String> {
    let mut steps = vec![
        "Copying the image".to_owned(),
        "Starting the machine".to_owned(),
    ];
    if wait {
        steps.push(match os {
            OsFamily::Windows => "Waiting for Windows to finish setting up".to_owned(),
            _ => "Waiting for the first boot to finish".to_owned(),
        });
    }
    if clean {
        steps.push("Taking the clean snapshot".to_owned());
    }
    steps
}

/// How often to ask a new machine whether it's ready.
const READY_POLL: Duration = Duration::from_secs(2);

/// `clean`: take the "clean" snapshot once the machine is ready, on behalf of this user.
/// `agent`: then install the agent with this profile (so "clean" = before the agent).
async fn run_create(
    st: AppState,
    ctx: JobCtx,
    new: NewMachine,
    provider: Arc<dyn Provider>,
    mut spec: CreateSpec,
    clean: Option<User>,
    agent: Option<(crate::agent::ProfileRecord, User)>,
) -> LabResult<()> {
    let id = new.id;
    let mut prepared: Option<Prepared> = None;
    let result = async {
        // Copying the image: the linked clone and its first-boot settings disc.
        ctx.step(0, Some(0.05)).await?;
        let p = st.images.prepare(&st.db, &new).await?;
        spec.base_image = p.media.base_image.clone();
        spec.install_media = p.media.install_media.clone();
        if let Some(g) = &p.guest {
            image_store::insert_guest(&st.db, &st.secrets, g).await?;
        }
        prepared = Some(p);
        let backend_ref = provider.create(&spec).await?;
        if backend_ref != spec.backend_name {
            db::set_machine_backend_ref(&st.db, id, &backend_ref).await?;
        }
        ctx.step(1, None).await?;
        provider.start(&backend_ref).await?;
        let mut done = "Machine created and started".to_owned();
        if clean.is_some() || agent.is_some() {
            // It waits until the machine is ready: that's "Ready in" (WP-26 estimates).
            ctx.time_as(crate::estimates::CREATE, new.os_variant.clone());
            ctx.step(2, None).await?;
            let limit = Duration::from_secs(st.config.ready_timeout_secs);
            // Made from a golden image: ready once the guest reports its new name (Windows
            // shows an address while still in setup, and renames itself after it).
            let expect = prepared
                .as_ref()
                .and_then(|p| p.guest.as_ref())
                .map(|g| (g.hostname.clone(), spec.os));
            if !wait_ready(&ctx, &provider, &backend_ref, limit, expect).await? {
                ctx.log(format!(
                    "It didn't report a network address within {} minutes; taking the clean snapshot anyway.",
                    limit.as_secs().div_ceil(60)
                ))
                .await?;
            }
        }
        if let Some(by) = &clean {
            ctx.step(3, None).await?;
            // The agent is already in when it came with the base image (WP-21).
            let with_agent = db::get_machine(&st.db, id)
                .await?
                .is_some_and(|m| m.agent_state == lab_core::AgentState::Installed);
            let description = if with_agent {
                CLEAN_DESCRIPTION_WITH_AGENT
            } else {
                CLEAN_DESCRIPTION
            };
            done = match provider
                .snapshot(&backend_ref, CLEAN_SNAPSHOT, description)
                .await
            {
                Ok(()) => {
                    db::record_snapshot(&st.db, id, CLEAN_SNAPSHOT, &by.login).await?;
                    if let Some(m) = db::get_machine(&st.db, id).await? {
                        db::audit(
                            &st.db,
                            Some(by),
                            "snapshot.create",
                            "machine",
                            Some(id.to_string()),
                            serde_json::json!({
                                "name": m.name,
                                "snapshot": CLEAN_SNAPSHOT,
                                "automatic": true,
                            }),
                        )
                        .await?;
                    }
                    "Machine ready, clean snapshot taken".to_owned()
                }
                // The machine itself is fine: say so, and how to get the snapshot.
                Err(e) => {
                    let line = format!(
                        "The machine is ready, but the clean snapshot failed: {e}. Take one on its Snapshots tab."
                    );
                    ctx.log(line.clone()).await?;
                    line
                }
            };
        }
        let state = provider
            .state(&backend_ref)
            .await
            .unwrap_or(MachineState::Running);
        let ip = provider.ip_address(&backend_ref).await.ok().flatten();
        let m = set_state(&st, id, state, ip.as_deref()).await?;
        if let Some((profile, by)) = &agent {
            let base = if clean.is_some() { 4 } else { 3 };
            // The machine is fine either way: an agent failure is reported, not fatal.
            done = match crate::agent::jobs::install(
                &st,
                &ctx,
                &provider,
                &m,
                profile,
                by,
                base,
                crate::agent::jobs::InstallOpts {
                    snapshot: clean.is_none(),
                    start_on_first_boot: false,
                },
            )
            .await
            {
                Ok(msg) => format!("{done}; {msg}"),
                Err(e) => {
                    let line = format!(
                        "The machine is ready, but installing the agent failed: {e}. See the Agent tab."
                    );
                    ctx.log(line.clone()).await?;
                    line
                }
            };
        }
        // WP-15: its network condition, now that it's set up.
        crate::netcond::after_boot(&st, id, Some(&ctx), false).await;
        ctx.update(done, Some(1.0)).await
    }
    .await;
    if result.is_err() {
        let _ = set_state(&st, id, MachineState::Error, None).await;
        // Nothing was defined on the backend: the seed disc isn't needed any more.
        if let Some(p) = &prepared
            && provider.state(&spec.backend_name).await.is_err()
        {
            st.images.release(p.guest.as_ref()).await;
        }
    }
    result
}

/// Wait until the guest reports a network address (our sign that it finished booting and
/// setting up), up to `limit`. `Ok(false)` on timeout.
async fn wait_ready(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    limit: Duration,
    expect_hostname: Option<(String, OsFamily)>,
) -> LabResult<bool> {
    let started = tokio::time::Instant::now();
    let mut last_note = 0;
    loop {
        if let Ok(Some(ip)) = provider.ip_address(backend_ref).await {
            match &expect_hostname {
                None => {
                    ctx.log(format!("It's up: network address {ip}")).await?;
                    return Ok(true);
                }
                Some((want, os)) => {
                    if guest_hostname_is(provider, backend_ref, want, os).await {
                        ctx.log(format!("It's up as {want}: network address {ip}"))
                            .await?;
                        return Ok(true);
                    }
                }
            }
        }
        let waited = started.elapsed();
        if waited >= limit {
            return Ok(false);
        }
        let minutes = waited.as_secs() / 60;
        if minutes > last_note {
            last_note = minutes;
            ctx.log(format!("Still setting up ({minutes} min so far)"))
                .await?;
        }
        tokio::select! {
            _ = tokio::time::sleep(READY_POLL) => {}
            _ = ctx.cancellation().cancelled() => return Ok(false),
        }
    }
}

/// Does the guest agent report `want` as the guest's host name?
async fn guest_hostname_is(
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    want: &str,
    os: &OsFamily,
) -> bool {
    let prog = match os {
        OsFamily::Windows => r"C:\Windows\System32\hostname.exe",
        _ => "hostname",
    };
    match provider
        .exec(backend_ref, prog, &[], Some(Duration::from_secs(10)))
        .await
    {
        Ok(o) if o.exit_code == 0 => o.stdout.trim().eq_ignore_ascii_case(want),
        _ => false,
    }
}

/// Rename, edit notes, or share a machine.
#[utoipa::path(patch, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = UpdateMachineRequest,
    responses((status = 200, body = Machine), (status = 403, body = lab_core::ApiError)))]
pub async fn update_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<UpdateMachineRequest>,
) -> AppResult<ApiJson<Machine>> {
    let m = if req.shared.is_some() {
        load_manageable(&st, &user, id, "change who can use this machine").await?
    } else {
        load_manageable(&st, &user, id, "rename this machine or edit its notes").await?
    };
    let name = match &req.name {
        Some(n) => validate_name(n)?,
        None => m.name.clone(),
    };
    let notes = req.notes.clone().unwrap_or_else(|| m.notes.clone());
    if notes.len() > 4000 {
        return Err(LabError::invalid("Notes are limited to 4000 characters", None).into());
    }
    let shared = req.shared.unwrap_or(m.shared);
    db::update_machine_meta(&st.db, id, &name, &notes, shared).await?;
    audit(
        &st,
        &user,
        "machine.update",
        &m,
        serde_json::to_value(&req).unwrap_or_default(),
    )
    .await?;
    let mut m = emit_machine(&st, id).await?;
    crate::lifecycle::decorate(&st, &mut m);
    Ok(ApiJson(m))
}

/// Start a stopped machine (subject to your running-machine limit and free host RAM).
#[utoipa::path(post, path = "/api/machines/{id}/start", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Busy, not enough RAM, or over quota")))]
pub async fn start_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let m = load_usable(&st, &user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = provider_for(&st, &m.provider)?;
    if m.state == MachineState::Running {
        return machine_job(
            &st,
            &user,
            JobKind::StartMachine,
            &m,
            format!("Starting {}", m.name),
            |ctx| async move { ctx.update("Already running", Some(1.0)).await },
        )
        .await;
    }
    check_can_run(&st, &user, &m).await?;

    // Mark it starting before queueing, so concurrent admissions count its RAM.
    let previous = m.state;
    set_state(&st, id, MachineState::Starting, None).await?;
    let st2 = st.clone();
    let m2 = m.clone();
    let res = audited_job(
        &st,
        &user,
        JobKind::StartMachine,
        &m,
        format!("Waiting to start {}", m.name),
        vec![],
        "machine.start",
        serde_json::json!({}),
        move |ctx| async move {
            ctx.update(format!("Starting {}", m2.name), Some(0.3))
                .await?;
            if let Err(e) = provider.start(&m2.backend_ref).await {
                let _ = refresh_state(&st2, &provider, &m2, previous).await;
                return Err(e);
            }
            refresh_state(&st2, &provider, &m2, MachineState::Running).await?;
            // WP-15: a new boot has a new host-side device: set the condition again.
            crate::netcond::after_boot(&st2, m2.id, Some(&ctx), false).await;
            // A boot: an agent installed to start on the next boot has started now.
            crate::agent::set_start_on_boot(&st2.db, m2.id, false).await?;
            // WP-26: done once the guest agent answers (agent actions work right away).
            // Machines Testlab doesn't know to have one are done now.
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
            }
            ctx.update(format!("{} is running", m2.name), Some(1.0))
                .await
        },
    )
    .await;
    match res {
        Ok(job) => Ok((StatusCode::ACCEPTED, ApiJson(job))),
        Err(e) => {
            set_state(&st, id, previous, m.ip_address.as_deref()).await?;
            Err(e.into())
        }
    }
}

/// Shut down (`force: true` = power off). Body is optional. A graceful stop that takes
/// longer than `stop_timeout_secs` fails with the hint "Use Force stop."
#[utoipa::path(post, path = "/api/machines/{id}/stop", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<StopRequest>, description = "Optional; defaults to a graceful shutdown"),
    responses((status = 202, body = Job)))]
pub async fn stop_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let req: StopRequest = if body.iter().all(u8::is_ascii_whitespace) {
        StopRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {\"force\": true|false}."),
            )
        })?
    };
    let m = load_usable(&st, &user, id).await?;
    st.jobs.ensure_idle(id)?;
    not_while_transient(&m)?;
    let provider = provider_for(&st, &m.provider)?;
    if m.state == MachineState::Stopped {
        return machine_job(
            &st,
            &user,
            JobKind::StopMachine,
            &m,
            format!("Stopping {}", m.name),
            |ctx| async move { ctx.update("Already stopped", Some(1.0)).await },
        )
        .await;
    }
    let (st2, m2, force) = (st.clone(), m.clone(), req.force);
    let limit = Duration::from_secs(st.config.stop_timeout_secs);
    let job = audited_job(
        &st,
        &user,
        JobKind::StopMachine,
        &m,
        format!("Waiting to stop {}", m.name),
        vec![],
        "machine.stop",
        serde_json::json!({ "force": req.force }),
        move |ctx| async move { run_stop(st2, ctx, provider, m2, force, limit).await },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

pub(crate) async fn run_stop(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
    force: bool,
    limit: Duration,
) -> LabResult<()> {
    let verb = if force {
        "Powering off"
    } else {
        "Shutting down"
    };
    set_state(&st, m.id, MachineState::Stopping, m.ip_address.as_deref()).await?;
    ctx.update(format!("{verb} {}", m.name), Some(0.2)).await?;
    let result = if force {
        provider.stop(&m.backend_ref, true).await
    } else {
        match tokio::time::timeout(limit, provider.stop(&m.backend_ref, false)).await {
            Ok(r) => r,
            Err(_) => Err(LabError::conflict(
                format!("{} didn't shut down within {}s", m.name, limit.as_secs()),
                Some(FORCE_STOP_HINT),
            )),
        }
    };
    let now = refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
    match result {
        Ok(()) => {
            ctx.update(format!("{} is stopped", m.name), Some(1.0))
                .await
        }
        // A graceful stop that didn't get there: always point at Force stop.
        Err(e) if !force && now.state != MachineState::Stopped => Err(LabError::Conflict {
            message: e.to_string(),
            hint: Some(FORCE_STOP_HINT.into()),
        }),
        Err(e) => Err(e),
    }
}

#[utoipa::path(post, path = "/api/machines/{id}/reboot", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Not running / busy")))]
pub async fn reboot_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let m = load_usable(&st, &user, id).await?;
    st.jobs.ensure_idle(id)?;
    if m.state != MachineState::Running {
        return Err(
            LabError::conflict("This machine isn't running", Some("Start it instead.")).into(),
        );
    }
    let provider = provider_for(&st, &m.provider)?;
    let m2 = m.clone();
    let st2 = st.clone();
    let job = audited_job(
        &st,
        &user,
        JobKind::RebootMachine,
        &m,
        format!("Waiting to reboot {}", m.name),
        vec![],
        "machine.reboot",
        serde_json::json!({}),
        move |ctx| run_reboot(st2, ctx, provider, m2),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Restart, then (WP-26) wait until the guest agent answers from the new boot, so Check
/// status and the other agent actions work once the job is done. A guest whose agent
/// doesn't answer before the restart (none installed) is done right after it.
pub(crate) async fn run_reboot(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
) -> LabResult<()> {
    ctx.update(format!("Rebooting {}", m.name), Some(0.2))
        .await?;
    let has_agent = crate::guest::uptime(&provider, &m.backend_ref, m.os)
        .await
        .is_some();
    let asked = std::time::Instant::now();
    provider.reboot(&m.backend_ref).await?;
    crate::agent::set_start_on_boot(&st.db, m.id, false).await?;
    // WP-15: set the network condition again (same device after a guest reboot; this is
    // for backends where a restart gives the machine a new one).
    crate::netcond::after_boot(&st, m.id, Some(&ctx), false).await;
    let limit = Duration::from_secs(st.config.ready_timeout_secs);
    if !has_agent || limit.is_zero() {
        return ctx
            .update(format!("{} is rebooting", m.name), Some(1.0))
            .await;
    }
    let took = crate::guest::wait_up(&ctx, &provider, &m, limit, Some(asked), 0.5).await?;
    let _ = refresh_state(&st, &provider, &m, MachineState::Running).await;
    ctx.update(
        format!(
            "{} restarted ({} answered after {} s)",
            m.name,
            crate::guest::os_word(m.os),
            took.as_secs()
        ),
        Some(1.0),
    )
    .await
}

/// Delete a machine and its disks. `confirm_name` must equal the machine's name.
/// Imported machines (ones Testlab didn't create) can't be deleted here.
#[utoipa::path(delete, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = DeleteMachineRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError, description = "Name didn't match"),
        (status = 403, body = lab_core::ApiError, description = "Imported machine")))]
pub async fn delete_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<DeleteMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let m = load_manageable(&st, &user, id, "delete this machine").await?;
    if m.state == MachineState::Archived {
        // Its archive is removed too: the drive must be there (never guess on an empty mountpoint).
        st.storage.require(lab_core::StorageKind::Archive)?;
    }
    if req.confirm_name != m.name {
        return Err(LabError::invalid(
            "The name you typed doesn't match the machine's name",
            Some(&format!("Type \"{}\" exactly to confirm.", m.name)),
        )
        .into());
    }
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be deleted from Testlab",
            Some("Delete it on the host with virt-manager or virsh."),
        )
        .into());
    }
    let provider = provider_for(&st, &m.provider)?;
    let (st2, m2) = (st.clone(), m.clone());
    let job = audited_job(
        &st,
        &user,
        JobKind::DeleteMachine,
        &m,
        format!("Waiting to delete {}", m.name),
        vec![],
        "machine.delete",
        serde_json::json!({}),
        move |ctx| run_delete(st2, ctx, m2, provider),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

pub(crate) async fn run_delete(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    provider: Arc<dyn Provider>,
) -> LabResult<()> {
    set_state(&st, m.id, MachineState::Deleting, None).await?;
    ctx.update(format!("Deleting {} and its disks", m.name), Some(0.2))
        .await?;
    let r = if m.state == MachineState::Archived {
        super::archive::discard_archive(&st, &provider, &m).await
    } else {
        provider.delete(&m.backend_ref).await
    };
    match r {
        Ok(()) | Err(LabError::NotFound { .. }) => {}
        Err(e) => {
            let _ = refresh_state(&st, &provider, &m, MachineState::Error).await;
            return Err(e);
        }
    }
    let guest = image_store::get_guest(&st.db, &st.secrets, m.id)
        .await
        .ok()
        .flatten();
    db::delete_machine(&st.db, m.id).await?;
    // WP-15: its isolated group loses it.
    crate::netcond::forget(&st, &m).await;
    st.images.release(guest.as_ref()).await;
    st.events.send(Event::MachineDeleted { id: m.id });
    ctx.update(format!("Deleted {}", m.name), Some(1.0)).await
}
