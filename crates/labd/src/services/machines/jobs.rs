//! Asynchronous job bodies for machine creation, shutdown, reboot, and deletion.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    CloneMachineRequest, CloneSpec, CreateMachineRequest, CreateMachineResponse, CreateSpec,
    JobKind, LabError, LabResult, Machine, MachineState, OsFamily, Provider, Resources, User,
};
use uuid::Uuid;

use super::admission::CheckedCreate;
use super::{FORCE_STOP_HINT, audit_submitted, emit_machine, refresh_state, set_state};
use crate::auth::CurrentUser;
use crate::db;
use crate::events::Event;
use crate::images::store as image_store;
use crate::images::{NewMachine, Prepared};
use crate::jobs::{JobCtx, JobSpec};
use crate::state::AppState;

/// Name and descriptions of the automatic "clean" snapshot taken during machine creation.
pub const CLEAN_SNAPSHOT: &str = "clean";
pub const CLEAN_DESCRIPTION: &str = "Right after setup, before the agent and your changes";
/// Description used when the base image already carries the ControlUp agent so Reset to clean
/// preserves it.
pub const CLEAN_DESCRIPTION_WITH_AGENT: &str =
    "Right after setup, with the ControlUp agent from the base image, before your changes";

/// Polling interval while waiting for a newly created guest to report readiness.
const READY_POLL: Duration = Duration::from_secs(2);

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

/// Step labels for a create job. Always waits for first-boot readiness; adds the clean
/// snapshot step when `clean` is true.
pub fn create_steps(os: &OsFamily, clean: bool) -> Vec<String> {
    let mut steps = vec![
        "Copying the image".to_owned(),
        "Starting the machine".to_owned(),
        match os {
            OsFamily::Windows => "Waiting for Windows to finish setting up".to_owned(),
            _ => "Waiting for the first boot to finish".to_owned(),
        },
    ];
    if clean {
        steps.push("Taking the clean snapshot".to_owned());
    }
    steps
}

/// Insert machine `name` and submit its creation job.
///
/// `gate` limits concurrency for batch creations; `batch` records `(index_from_1, count)` in
/// the audit entry.
pub(crate) async fn submit_create(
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
        stats: None,
        active_consoles: Vec::new(),
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    };
    db::insert_machine(&st.db, &machine).await?;
    // A ControlUp agent baked into a custom image registers on first boot.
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
    let mut steps = create_steps(&req.os, clean.is_some());
    if auto_agent.is_some() {
        steps.extend(crate::agent::jobs::install_steps(clean.is_none()));
    }
    let agent = auto_agent.map(|p| (p, user.0.clone()));
    let st2 = st.clone();
    let provider = checked.provider.clone();
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_gated(
            JobSpec {
                kind: JobKind::CreateMachine,
                machine_id: Some(id),
                extra_machines: Vec::new(),
                user_id: user.0.id,
                message: format!("Waiting to create {name}"),
                steps,
                gate,
            },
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
        ctx.step(0, Some(0.05)).await?;
        let p = st.images.prepare(&st.db, &new).await?;
        spec.base_image.clone_from(&p.media.base_image);
        spec.install_media.clone_from(&p.media.install_media);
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
        ctx.time_as(crate::estimates::CREATE, new.os_variant.clone());
        ctx.step(2, None).await?;
        let limit = Duration::from_secs(st.config.ready_timeout_secs);
        // Made from a golden image: ready once the guest reports its new hostname
        // (Windows obtains an IP before sysprep specialize finishes renaming it).
        let expect = prepared
            .as_ref()
            .and_then(|p| p.guest.as_ref())
            .map(|g| (g.hostname.clone(), spec.os));
        let wait_desktop = crate::guest::is_linux_desktop(spec.os, &spec.os_variant);
        if !wait_ready(&ctx, &provider, &backend_ref, limit, expect, wait_desktop).await? {
            let suffix = if clean.is_some() {
                "taking the clean snapshot anyway."
            } else {
                "continuing without waiting further."
            };
            ctx.log(format!(
                "It didn't report a network address within {} minutes; {suffix}",
                limit.as_secs().div_ceil(60)
            ))
            .await?;
        }
        if let Some(by) = &clean {
            ctx.step(3, None).await?;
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
            done = match crate::agent::jobs::install(
                &st,
                &ctx,
                crate::agent::jobs::InstallRequest {
                    provider: &provider,
                    machine: &m,
                    profile,
                    by,
                    step_base: base,
                    opts: crate::agent::jobs::InstallOpts {
                        snapshot: clean.is_none(),
                        start_on_first_boot: false,
                    },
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
        crate::netcond::after_boot(&st, id, Some(&ctx), false).await;
        ctx.update(done, Some(1.0)).await
    }
    .await;
    if result.is_err() {
        let _ = set_state(&st, id, MachineState::Error, None).await;
        if let Some(p) = &prepared
            && provider.state(&spec.backend_name).await.is_err()
        {
            st.images.release(p.guest.as_ref()).await;
        }
    }
    result
}

async fn wait_ready(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    limit: Duration,
    expect_hostname: Option<(String, OsFamily)>,
    wait_desktop: bool,
) -> LabResult<bool> {
    let started = tokio::time::Instant::now();
    let mut last_note = 0;
    loop {
        if let Ok(Some(ip)) = provider.ip_address(backend_ref).await {
            let ready = match &expect_hostname {
                None => {
                    ctx.log(format!("It's up: network address {ip}")).await?;
                    true
                }
                Some((want, os)) => {
                    if guest_hostname_is(provider, backend_ref, want, os).await {
                        ctx.log(format!("It's up as {want}: network address {ip}"))
                            .await?;
                        true
                    } else {
                        false
                    }
                }
            };
            if ready {
                if wait_desktop {
                    let remaining = limit.saturating_sub(started.elapsed());
                    let _ = crate::guest::wait_desktop_ready(
                        ctx,
                        provider,
                        backend_ref,
                        remaining,
                        None,
                    )
                    .await?;
                }
                return Ok(true);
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
            () = tokio::time::sleep(READY_POLL) => {}
            () = ctx.cancellation().cancelled() => return Ok(false),
        }
    }
}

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

pub(crate) async fn run_stop(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
    force: bool,
    limit: Duration,
) -> LabResult<()> {
    let verb = if m.state == MachineState::Hibernated && force {
        "Discarding saved state for"
    } else if force {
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
        Err(e) if !force && now.state != MachineState::Stopped => Err(LabError::Conflict {
            message: e.to_string(),
            hint: Some(FORCE_STOP_HINT.into()),
        }),
        Err(e) => Err(e),
    }
}

/// Save a running machine's memory state to disk (`managedSave`) and power it off.
pub(crate) async fn run_hibernate(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
) -> LabResult<()> {
    ctx.update(format!("Hibernating {}", m.name), Some(0.2))
        .await?;
    let result = provider.hibernate(&m.backend_ref).await;
    refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
    match result {
        Ok(()) => {
            ctx.update(format!("{} is hibernated", m.name), Some(1.0))
                .await
        }
        Err(e) => Err(e),
    }
}

/// Restart a running machine and wait until its guest agent answers from the new boot.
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
        crate::services::archive::discard_archive(&st, &provider, &m).await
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
    crate::api::recordings::cleanup_machine_recordings(&st, m.id).await;
    db::delete_machine(&st.db, m.id).await?;
    crate::netcond::forget(&st, &m).await;
    st.images.release(guest.as_ref()).await;
    st.events.send(Event::MachineDeleted { id: m.id });
    ctx.update(format!("Deleted {}", m.name), Some(1.0)).await
}

/// Resize a machine's resources; when `restart` is true, gracefully stop first, resize,
/// start again, and expand the guest filesystem if the virtual disk grew (or was pending).
#[expect(
    clippy::too_many_arguments,
    reason = "internal job runner carrying validated resize inputs"
)]
pub(crate) async fn run_resize(
    st: AppState,
    ctx: JobCtx,
    provider: Arc<dyn Provider>,
    m: Machine,
    target: Resources,
    restart: bool,
    needs_expand: bool,
    stop_limit: Duration,
) -> LabResult<()> {
    if !restart {
        ctx.step(0, Some(0.2)).await?;
        if let Err(e) = provider.resize(&m.backend_ref, &target).await {
            let _ = refresh_state(&st, &provider, &m, m.state).await;
            return Err(e);
        }
        db::update_machine_resources(&st.db, m.id, &target, needs_expand).await?;
        emit_machine(&st, m.id).await?;
        return ctx.update(format!("Resized {}", m.name), Some(1.0)).await;
    }

    // Step 0: graceful stop.
    ctx.step(0, Some(0.1)).await?;
    set_state(&st, m.id, MachineState::Stopping, m.ip_address.as_deref()).await?;
    let stop_res =
        match tokio::time::timeout(stop_limit, provider.stop(&m.backend_ref, false)).await {
            Ok(r) => r,
            Err(_) => Err(LabError::conflict(
                format!(
                    "{} didn't shut down within {}s",
                    m.name,
                    stop_limit.as_secs()
                ),
                Some(FORCE_STOP_HINT),
            )),
        };
    let now = refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
    match stop_res {
        Ok(()) => {}
        Err(e) if now.state != MachineState::Stopped => {
            return Err(LabError::Conflict {
                message: e.to_string(),
                hint: Some(FORCE_STOP_HINT.into()),
            });
        }
        Err(e) => return Err(e),
    }

    // Step 1: apply new resources on the stopped VM and persist them.
    ctx.step(1, None).await?;
    if let Err(e) = provider.resize(&m.backend_ref, &target).await {
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    db::update_machine_resources(&st.db, m.id, &target, needs_expand).await?;
    emit_machine(&st, m.id).await?;

    // Step 2: start the VM back up, reapply network conditions, and wait for the guest agent.
    ctx.step(2, None).await?;
    set_state(&st, m.id, MachineState::Starting, None).await?;
    if let Err(e) = provider.start(&m.backend_ref).await {
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    refresh_state(&st, &provider, &m, MachineState::Running).await?;
    crate::netcond::after_boot(&st, m.id, Some(&ctx), false).await;
    crate::agent::set_start_on_boot(&st.db, m.id, false).await?;
    let ready_limit = Duration::from_secs(st.config.ready_timeout_secs);
    if !ready_limit.is_zero() && crate::guest::expects_agent(&st, &m).await {
        let took = crate::guest::wait_up(&ctx, &provider, &m, ready_limit, None, 0.7).await?;
        let _ = refresh_state(&st, &provider, &m, MachineState::Running).await;
        ctx.log(format!(
            "{} answered after {} s",
            crate::guest::os_word(m.os),
            took.as_secs()
        ))
        .await?;
    }

    // Step 3 (when disk grew or expansion was pending): expand guest partition & filesystem.
    if needs_expand {
        ctx.step(3, None).await?;
        if crate::guest::expand_disk(&ctx, &provider, &m).await? {
            db::set_disk_expand_pending(&st.db, m.id, false).await?;
        }
    }

    ctx.update(format!("Resized and restarted {}", m.name), Some(1.0))
        .await
}

/// Insert the forked child machine row and enqueue its durable `JobKind::Clone` job.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating validated clone inputs cleanly"
)]
pub(crate) async fn submit_clone(
    st: &AppState,
    user: &CurrentUser,
    source: &Machine,
    provider: Arc<dyn Provider>,
    name: &str,
    snapshot: Option<String>,
    start: bool,
    notes: String,
    req: &CloneMachineRequest,
) -> LabResult<CreateMachineResponse> {
    let id = Uuid::new_v4();
    let now = db::now();
    // Preserve installed agent metadata from the source disk; never carry over a transient
    // `Installing` state from a source machine.
    let agent_state = match source.agent_state {
        lab_core::AgentState::Installing => lab_core::AgentState::NotInstalled,
        other => other,
    };
    let agent_installed = agent_state == lab_core::AgentState::Installed;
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
        backend_ref: backend_name(&user.0.login, name, id),
        state: MachineState::Creating,
        resources: source.resources.clone(),
        agent_profile_id: source.agent_profile_id,
        agent_installed,
        agent_state,
        agent_version: source.agent_version.clone(),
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
    db::insert_machine(&st.db, &child).await?;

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
        Err(e) => {
            // Backend rolled back partial disk files; remove the placeholder DB row so no
            // broken ghost machine remains.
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
