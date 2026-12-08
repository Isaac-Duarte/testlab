//! Machines: list/get/create/update/start/stop/reboot/delete.
//!
//! Ownership: members see their own machines plus shared ones, and act only on their own.
//! Admins can see (`?all=true`) and act on every machine. Every mutation writes an audit row.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    CreateSpec, Job, JobKind, LabError, LabResult, Machine, MachineState, OsFamily, Provider,
    ProviderKind, Resources, SizePreset, User,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::capacity::{admit_memory, gib};
use crate::db::{self, MachineRecord};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::events::Event;
use crate::images::NO_IMAGE_HINT;
use crate::jobs::JobCtx;
use crate::state::AppState;

// ---------- request/response types ----------

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateMachineRequest {
    /// Shown everywhere; letters, digits, `.`, `_`, `-`; unique among your machines.
    pub name: String,
    pub os: OsFamily,
    /// Catalog id, e.g. "win11-24h2", "ubuntu-24.04-desktop".
    pub os_variant: String,
    pub size: SizePreset,
    /// Required when `size` is `custom`; overrides the preset otherwise.
    pub resources: Option<Resources>,
    #[serde(default)]
    pub gpu: bool,
    pub agent_profile_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct CreateMachineResponse {
    pub machine: Machine,
    /// The `create_machine` job; follow it via `/api/events` or `/api/jobs/{id}`.
    pub job: Job,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema)]
pub struct StopRequest {
    /// Power off instead of asking the guest OS to shut down.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct DeleteMachineRequest {
    /// Must equal the machine's name exactly.
    pub confirm_name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema)]
pub struct UpdateMachineRequest {
    pub name: Option<String>,
    pub notes: Option<String>,
    /// Let every teammate see this machine (read-only).
    pub shared: Option<bool>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListQuery {
    /// Admins only: every machine, not just yours and shared ones.
    #[serde(default)]
    pub all: bool,
}

// ---------- access helpers ----------

pub fn can_view(user: &CurrentUser, rec: &MachineRecord) -> bool {
    user.is_admin() || rec.machine.owner_id == user.0.id || rec.shared
}

pub fn can_act(user: &CurrentUser, rec: &MachineRecord) -> bool {
    user.is_admin() || rec.machine.owner_id == user.0.id
}

/// The machine if the user may see it; NotFound otherwise (don't reveal it exists).
pub async fn load_visible(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<MachineRecord> {
    match db::get_machine(&st.db, id).await? {
        Some(rec) if can_view(user, &rec) => Ok(rec),
        _ => Err(LabError::not_found("That machine")),
    }
}

/// The machine if the user may change it.
pub async fn load_actionable(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
) -> LabResult<MachineRecord> {
    let rec = load_visible(st, user, id).await?;
    if !can_act(user, &rec) {
        return Err(LabError::Forbidden);
    }
    Ok(rec)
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
    let rec = db::get_machine(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That machine"))?;
    st.events.send(Event::Machine(rec.machine.clone()));
    Ok(rec.machine)
}

async fn set_state(
    st: &AppState,
    id: Uuid,
    state: MachineState,
    ip: Option<&str>,
) -> LabResult<Machine> {
    db::set_machine_state(&st.db, id, &state, ip).await?;
    emit_machine(st, id).await
}

async fn audit(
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
                "Use up to 48 letters, numbers, dots, dashes or underscores, starting with a letter or number, e.g. win11-test.",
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

/// Which backend runs a machine of this OS (containers for GPU desktops arrive with WP-13).
fn provider_kind_for(os: &OsFamily) -> ProviderKind {
    match os {
        OsFamily::MacOs => ProviderKind::Tart,
        _ => ProviderKind::Libvirt,
    }
}

/// States that hold (or are about to hold) host RAM and count against `max_running`.
fn is_active(s: &MachineState) -> bool {
    matches!(
        s,
        MachineState::Running
            | MachineState::Starting
            | MachineState::Paused
            | MachineState::Creating
    )
}

const QUOTA_HINT: &str = "Delete a machine you no longer need, pick a smaller size, or ask an admin to raise your quota.";

/// `owner`'s quota vs. the sum of their machines plus `new` (if creating).
pub fn check_quota(
    owner: &User,
    owned: &[MachineRecord],
    new: Option<&Resources>,
) -> LabResult<()> {
    let q = &owner.quota;
    let (mut cpu, mut mem, mut disk) = (0u64, 0u64, 0u64);
    for m in owned {
        cpu += m.machine.resources.vcpus as u64;
        mem += m.machine.resources.memory_mib;
        disk += m.machine.resources.disk_gib;
    }
    if let Some(r) = new {
        cpu += r.vcpus as u64;
        mem += r.memory_mib;
        disk += r.disk_gib;
    }
    let over = |what: String| LabError::Capacity {
        message: format!("this would go over your quota: {what}"),
        hint: Some(QUOTA_HINT.into()),
    };
    if cpu > q.max_vcpus as u64 {
        return Err(over(format!("{cpu} vCPUs of {} allowed", q.max_vcpus)));
    }
    if mem > q.max_memory_mib {
        return Err(over(format!(
            "{} of {} memory allowed",
            gib(mem),
            gib(q.max_memory_mib)
        )));
    }
    if disk > q.max_disk_gib {
        return Err(over(format!(
            "{disk} GiB of {} GiB disk allowed",
            q.max_disk_gib
        )));
    }
    Ok(())
}

/// `max_running`: may one more of `owner`'s machines run (excluding `except`)?
pub fn check_running_quota(
    owner: &User,
    owned: &[MachineRecord],
    except: Option<Uuid>,
) -> LabResult<()> {
    let running = owned
        .iter()
        .filter(|m| Some(m.machine.id) != except && is_active(&m.machine.state))
        .count();
    if running as u32 >= owner.quota.max_running {
        return Err(LabError::Capacity {
            message: format!(
                "you already have {running} running machine(s), your limit is {}",
                owner.quota.max_running
            ),
            hint: Some(
                "Stop one of your running machines first, or ask an admin to raise your limit."
                    .into(),
            ),
        });
    }
    Ok(())
}

/// RAM admission control at start time.
pub async fn admit(st: &AppState, need_mib: u64, except: Option<Uuid>) -> LabResult<()> {
    let cap = st.probe.capacity().await?;
    // Machines being created/started don't show in MemAvailable yet; count them as taken.
    let pending: u64 = db::list_machines(&st.db)
        .await?
        .iter()
        .filter(|m| Some(m.machine.id) != except)
        .filter(|m| {
            matches!(
                m.machine.state,
                MachineState::Creating | MachineState::Starting
            )
        })
        .map(|m| m.machine.resources.memory_mib)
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

// ---------- handlers ----------

/// Your machines plus shared ones (admins: `?all=true` for every machine).
#[utoipa::path(get, path = "/api/machines", tag = "machines", params(ListQuery),
    responses((status = 200, body = Vec<Machine>), (status = 401, body = lab_core::ApiError)))]
pub async fn list_machines(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> AppResult<ApiJson<Vec<Machine>>> {
    let recs = if q.all && user.is_admin() {
        db::list_machines(&st.db).await?
    } else {
        db::list_visible_machines(&st.db, user.0.id).await?
    };
    Ok(ApiJson(recs.into_iter().map(|r| r.machine).collect()))
}

#[utoipa::path(get, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Machine), (status = 404, body = lab_core::ApiError)))]
pub async fn get_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Machine>> {
    Ok(ApiJson(load_visible(&st, &user, id).await?.machine))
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
    // 1. validation
    let name = validate_name(&req.name)?;
    validate_variant(&req.os_variant)?;
    let resources = resolve_resources(&req)?;
    if req.gpu && req.os != OsFamily::Linux {
        return Err(LabError::invalid(
            "GPU acceleration is only available for Linux machines",
            Some("Turn off GPU, or pick a Linux OS."),
        )
        .into());
    }
    let kind = provider_kind_for(&req.os);
    let provider = provider_for(&st, &kind)?;
    if db::machine_name_taken(&st.db, user.0.id, &name).await? {
        return Err(LabError::invalid(
            format!("You already have a machine called \"{name}\""),
            Some("Pick a different name."),
        )
        .into());
    }
    // 2. quota (creating also starts it, so max_running applies too)
    let owned = db::list_owned_machines(&st.db, user.0.id).await?;
    check_quota(&user.0, &owned, Some(&resources))?;
    check_running_quota(&user.0, &owned, None)?;
    // 3. image (stub until the image library lands)
    let media = st
        .images
        .resolve(&req.os, &req.os_variant)?
        .ok_or_else(|| {
            LabError::invalid(
                format!(
                    "No installer or base image is available for \"{}\"",
                    req.os_variant
                ),
                Some(NO_IMAGE_HINT),
            )
        })?;
    // 4. RAM admission
    admit(&st, resources.memory_mib, None).await?;

    let id = Uuid::new_v4();
    let machine = Machine {
        id,
        name: name.clone(),
        owner_id: user.0.id,
        os: req.os.clone(),
        os_variant: req.os_variant.clone(),
        provider: kind,
        backend_ref: backend_name(&user.0.login, &name, id),
        state: MachineState::Creating,
        resources: resources.clone(),
        agent_profile_id: req.agent_profile_id,
        agent_installed: false,
        ip_address: None,
        notes: String::new(),
        created_at: db::now(),
        expires_at: None,
    };
    db::insert_machine(
        &st.db,
        &MachineRecord {
            machine: machine.clone(),
            gpu: req.gpu,
            shared: false,
            imported: false,
        },
    )
    .await?;
    let spec = CreateSpec {
        backend_name: machine.backend_ref.clone(),
        os: req.os.clone(),
        os_variant: req.os_variant.clone(),
        resources,
        base_image: media.base_image,
        install_media: media.install_media,
        network: st.config.network.clone(),
        gpu: req.gpu,
    };
    let st2 = st.clone();
    let job = st
        .jobs
        .submit(
            JobKind::CreateMachine,
            Some(id),
            user.0.id,
            format!("Waiting to create {name}"),
            move |ctx| run_create(st2, ctx, id, provider, spec),
        )
        .await;
    let job = match job {
        Ok(j) => j,
        Err(e) => {
            db::delete_machine(&st.db, id).await?;
            return Err(e.into());
        }
    };
    audit(
        &st,
        &user,
        "machine.create",
        &machine,
        serde_json::to_value(&req).unwrap_or_default(),
    )
    .await?;
    st.events.send(Event::Machine(machine.clone()));
    Ok((
        StatusCode::ACCEPTED,
        ApiJson(CreateMachineResponse { machine, job }),
    ))
}

async fn run_create(
    st: AppState,
    ctx: JobCtx,
    id: Uuid,
    provider: Arc<dyn Provider>,
    spec: CreateSpec,
) -> LabResult<()> {
    let result = async {
        ctx.update("Creating the machine", Some(0.1)).await?;
        let backend_ref = provider.create(&spec).await?;
        if backend_ref != spec.backend_name {
            db::set_machine_backend_ref(&st.db, id, &backend_ref).await?;
        }
        ctx.update("Starting the machine", Some(0.7)).await?;
        provider.start(&backend_ref).await?;
        let state = provider
            .state(&backend_ref)
            .await
            .unwrap_or(MachineState::Running);
        let ip = provider.ip_address(&backend_ref).await.ok().flatten();
        set_state(&st, id, state, ip.as_deref()).await?;
        ctx.update("Machine created and started", Some(1.0)).await
    }
    .await;
    if result.is_err() {
        let _ = set_state(&st, id, MachineState::Error, None).await;
    }
    result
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
    let rec = load_actionable(&st, &user, id).await?;
    let name = match &req.name {
        Some(n) => validate_name(n)?,
        None => rec.machine.name.clone(),
    };
    let notes = req
        .notes
        .clone()
        .unwrap_or_else(|| rec.machine.notes.clone());
    if notes.len() > 4000 {
        return Err(LabError::invalid("Notes are limited to 4000 characters", None).into());
    }
    let shared = req.shared.unwrap_or(rec.shared);
    db::update_machine_meta(&st.db, id, &name, &notes, shared).await?;
    audit(
        &st,
        &user,
        "machine.update",
        &rec.machine,
        serde_json::to_value(&req).unwrap_or_default(),
    )
    .await?;
    Ok(ApiJson(emit_machine(&st, id).await?))
}

/// Start a stopped machine (subject to your running-machine limit and free host RAM).
#[utoipa::path(post, path = "/api/machines/{id}/start", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Machine), (status = 409, body = lab_core::ApiError, description = "Not enough RAM / over quota")))]
pub async fn start_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Machine>> {
    let rec = load_actionable(&st, &user, id).await?;
    let m = &rec.machine;
    st.jobs.ensure_idle(id)?;
    match m.state {
        MachineState::Running => return Ok(ApiJson(m.clone())),
        MachineState::Creating | MachineState::Deleting => {
            return Err(LabError::invalid(
                "This machine is still being set up or removed",
                Some("Wait for that to finish first."),
            )
            .into());
        }
        _ => {}
    }
    let provider = provider_for(&st, &m.provider)?;
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned = db::list_owned_machines(&st.db, owner.id).await?;
    check_running_quota(&owner, &owned, Some(id))?;
    admit(&st, m.resources.memory_mib, Some(id)).await?;

    audit(&st, &user, "machine.start", m, serde_json::json!({})).await?;
    let previous = m.state.clone();
    set_state(&st, id, MachineState::Starting, None).await?;
    if let Err(e) = provider.start(&m.backend_ref).await {
        let back = provider.state(&m.backend_ref).await.unwrap_or(previous);
        set_state(&st, id, back, None).await?;
        return Err(e.into());
    }
    let state = provider
        .state(&m.backend_ref)
        .await
        .unwrap_or(MachineState::Running);
    let ip = provider.ip_address(&m.backend_ref).await.ok().flatten();
    Ok(ApiJson(set_state(&st, id, state, ip.as_deref()).await?))
}

/// Shut down (`force: true` = power off). Body is optional.
#[utoipa::path(post, path = "/api/machines/{id}/stop", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<StopRequest>, description = "Optional; defaults to a graceful shutdown"),
    responses((status = 200, body = Machine)))]
pub async fn stop_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<Machine>> {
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
    let rec = load_actionable(&st, &user, id).await?;
    let m = &rec.machine;
    st.jobs.ensure_idle(id)?;
    if m.state == MachineState::Stopped {
        return Ok(ApiJson(m.clone()));
    }
    let provider = provider_for(&st, &m.provider)?;
    audit(
        &st,
        &user,
        "machine.stop",
        m,
        serde_json::json!({ "force": req.force }),
    )
    .await?;
    provider.stop(&m.backend_ref, req.force).await?;
    let state = match (provider.state(&m.backend_ref).await, req.force) {
        (Ok(MachineState::Stopped), _) => MachineState::Stopped,
        // Graceful: the guest is shutting down; the reconciler flips it to stopped.
        (_, false) => MachineState::Stopping,
        (Ok(s), true) => s,
        (Err(_), true) => MachineState::Unknown,
    };
    let ip = if state == MachineState::Stopped {
        None
    } else {
        m.ip_address.as_deref()
    };
    Ok(ApiJson(set_state(&st, id, state, ip).await?))
}

#[utoipa::path(post, path = "/api/machines/{id}/reboot", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 200, body = Machine), (status = 400, body = lab_core::ApiError, description = "Not running")))]
pub async fn reboot_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Machine>> {
    let rec = load_actionable(&st, &user, id).await?;
    let m = &rec.machine;
    st.jobs.ensure_idle(id)?;
    if m.state != MachineState::Running {
        return Err(
            LabError::invalid("This machine isn't running", Some("Start it instead.")).into(),
        );
    }
    let provider = provider_for(&st, &m.provider)?;
    audit(&st, &user, "machine.reboot", m, serde_json::json!({})).await?;
    provider.reboot(&m.backend_ref).await?;
    Ok(ApiJson(m.clone()))
}

/// Delete a machine and its disks. `confirm_name` must equal the machine's name.
#[utoipa::path(delete, path = "/api/machines/{id}", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body = DeleteMachineRequest,
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError, description = "Name didn't match")))]
pub async fn delete_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<DeleteMachineRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let rec = load_actionable(&st, &user, id).await?;
    let m = rec.machine.clone();
    if req.confirm_name != m.name {
        return Err(LabError::invalid(
            "The name you typed doesn't match the machine's name",
            Some(&format!("Type \"{}\" exactly to confirm.", m.name)),
        )
        .into());
    }
    let provider = provider_for(&st, &m.provider)?;
    let st2 = st.clone();
    let m2 = m.clone();
    let job = st
        .jobs
        .submit(
            JobKind::DeleteMachine,
            Some(id),
            user.0.id,
            format!("Waiting to delete {}", m.name),
            move |ctx| run_delete(st2, ctx, m2, provider),
        )
        .await?;
    audit(
        &st,
        &user,
        "machine.delete",
        &m,
        serde_json::json!({ "imported": rec.imported }),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

async fn run_delete(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    provider: Arc<dyn Provider>,
) -> LabResult<()> {
    set_state(&st, m.id, MachineState::Deleting, None).await?;
    ctx.update(format!("Deleting {} and its disks", m.name), Some(0.2))
        .await?;
    match provider.delete(&m.backend_ref).await {
        Ok(()) | Err(LabError::NotFound { .. }) => {}
        Err(e) => {
            let back = provider
                .state(&m.backend_ref)
                .await
                .unwrap_or(MachineState::Error);
            let _ = set_state(&st, m.id, back, None).await;
            return Err(e);
        }
    }
    db::delete_machine(&st.db, m.id).await?;
    st.events.send(Event::MachineDeleted { id: m.id });
    ctx.update(format!("Deleted {}", m.name), Some(1.0)).await
}
