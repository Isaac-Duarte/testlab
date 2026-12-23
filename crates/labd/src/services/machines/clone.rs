//! Machine & snapshot copy-on-write cloning service and durable job runner.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    CloneMachineRequest, CloneSpec, CreateMachineResponse, JobKind, LabError, LabResult, Machine,
    MachineState, Provider, ProviderKind,
};
use uuid::Uuid;

use super::admission::{check_disk_quota, check_running_quota, validate_name};
use super::jobs::{backend_name, cleanup_cancelled_machine};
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
    st.jobs.ensure_cloneable(source.id)?;
    not_while_transient(&source)?;
    if source.state == MachineState::Hibernated && !req.warm_checkpoint {
        return Err(LabError::conflict(
            format!(
                "{} is hibernated and can't be cloned right now",
                source.name
            ),
            Some(
                "Resume it, pass warm_checkpoint: true, or use Force stop to discard its saved state before cloning.",
            ),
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
        .or_else(|| {
            req.from_snapshot
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(validate_clone_snapshot)
        .transpose()?;

    // Pre-resolve the source node and validate any named snapshot BEFORE acquiring
    // `st.scheduler_lock` so slow remote WSS `snapshots` RPCs never block cluster placement.
    let pre_node = node_for_machine(st, &source).await?;
    if pre_node.is_draining() {
        return Err(LabError::conflict(
            format!(
                "Compute node '{}' is draining and not accepting new clones",
                pre_node.display_name()
            ),
            Some("Undrain the node before cloning machines hosted on it."),
        ));
    }
    if !pre_node.is_schedulable() {
        return Err(LabError::conflict(
            format!(
                "Compute node '{}' is marked unschedulable",
                pre_node.display_name()
            ),
            Some("Enable scheduling on the node before cloning machines hosted on it."),
        ));
    }
    // Fail fast if a named snapshot does not exist on the source machine (outside scheduler_lock).
    if let Some(ref snap) = snapshot {
        let snaps = pre_node
            .provider()
            .require_snapshots()?
            .snapshots(&source.backend_ref)
            .await?;
        if !snaps.iter().any(|s| s.name == *snap) {
            return Err(LabError::not_found(format!(
                "Snapshot \"{snap}\" on {}",
                source.name
            )));
        }
    }

    // Same-node clone pinning (§5.1): always clone on source.node_id for O(1) CoW/APFS clones.
    let _placement = st.scheduler_lock.lock().await;
    if db::machine_name_taken(&st.db, user.0.id, &name).await? {
        return Err(LabError::invalid(
            format!("You already have a machine called \"{name}\""),
            Some("Pick a different name."),
        )
        .on_field("name"));
    }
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
        iso_boot: false,
        attached_media: Vec::new(),
        hardware: source.hardware.clone(),
        thermal: source.thermal.clone(),
        battery: source.battery.clone(),
        wifi: None,
        visibility: lab_core::MachineVisibility::Private,
        group_id: None,
        group_name: None,
        tags: Vec::new(),
        shares: Vec::new(),
        can_control: true,
    };
    db::insert_machine_on_node(&st.db, &child, source_node_id).await?;
    if let Err(e) =
        crate::packs::store::copy_packs_for_clone(&st.db, source.id, snapshot.as_deref(), id).await
    {
        let _ = db::delete_machine(&st.db, id).await;
        return Err(e);
    }
    let mut child = child;
    child.packs = match crate::packs::store::list_machine_pack_summaries(&st.db, id).await {
        Ok(packs) => packs,
        Err(e) => {
            let _ = db::delete_machine(&st.db, id).await;
            return Err(e);
        }
    };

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
    let st_cancel = st.clone();
    let child_for_job = child.clone();
    let source_id = source.id;
    let source_name = source.name.clone();
    let source_node_id_cancel = source_node_id.to_owned();
    let provider_cancel = provider.clone();
    let cold_boot_from_hibernated =
        req.warm_checkpoint && source.state == MachineState::Hibernated && snapshot.is_none();
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_gated(
            JobSpec {
                kind: JobKind::Clone,
                machine_id: Some(id),
                source_machine_id: Some(source.id),
                // Lock the source machine during Step 0 disk copying (released early once the
                // independent child disk exists, before Step 1 boot/wait_up). Concurrent clones
                // against the same source share this lock and serialize Step 0 via `clone_source_gate`.
                extra_machines: vec![source.id],
                node_ids: vec![source_node_id.to_owned()],
                user_id: Some(user.0.id),
                message: format!("Waiting to clone {source_name} into {name}"),
                steps,
                gate: None,
                on_cancel: Some(Box::new(move |cancel_ctx| {
                    Box::pin(cleanup_cancelled_machine(
                        st_cancel,
                        cancel_ctx,
                        id,
                        source_node_id_cancel,
                        provider_cancel,
                    ))
                })),
            },
            move |ctx| async move {
                let _ = audited_rx.await;
                run_clone(
                    st2,
                    ctx,
                    source_id,
                    child_for_job,
                    provider,
                    spec,
                    start,
                    cold_boot_from_hibernated,
                )
                .await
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
        "warm_checkpoint": req.warm_checkpoint,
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

/// Upper bound on waiting for a cloned guest's agent after boot (Linux: 3 min, Windows/macOS: 5 min).
const CLONE_WAIT_CAP_LINUX_SECS: u64 = 180;
const CLONE_WAIT_CAP_OTHER_SECS: u64 = 300;
/// Bounded wait for DHCP IP acquisition right after a cloned guest's agent comes up.
const CLONE_IP_WAIT_SECS: u64 = 5;
const CLONE_IP_POLL_MS: u64 = 250;

/// Refresh machine state and, when the cloned VM is `Running` without an IP yet (e.g. QGA came
/// up slightly ahead of `systemd-networkd` DHCP), briefly poll `provider.ip_address` up to
/// `max_wait` so the completed clone payload already carries the machine's IP address.
async fn refresh_clone_state_with_ip(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    child: &Machine,
    max_wait: Duration,
    poll: Duration,
) {
    let Ok(mut updated) = refresh_state(st, provider, child, MachineState::Running).await else {
        return;
    };
    if updated.state != MachineState::Running || updated.ip_address.is_some() || max_wait.is_zero()
    {
        return;
    }
    let deadline = tokio::time::Instant::now() + max_wait;
    while tokio::time::Instant::now() < deadline {
        let sleep_for = poll.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if sleep_for.is_zero() {
            break;
        }
        tokio::select! {
            () = tokio::time::sleep(sleep_for) => {}
            () = ctx.cancellation().cancelled() => break,
        }
        if let Ok(m) = refresh_state(st, provider, child, MachineState::Running).await {
            updated = m;
            if updated.state != MachineState::Running || updated.ip_address.is_some() {
                break;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "clone job passes explicit state, context, source id, child, provider, spec, start, and warm-checkpoint flag"
)]
async fn run_clone(
    st: AppState,
    ctx: JobCtx,
    source_id: Uuid,
    mut child: Machine,
    provider: Arc<dyn Provider>,
    spec: CloneSpec,
    start: bool,
    cold_boot_from_hibernated: bool,
) -> LabResult<()> {
    let step_count = if start { 2 } else { 1 };
    // Serialize Step 0 disk clones against the same source machine so concurrent `clone_machine`
    // calls queue cleanly and then boot their children in parallel once the disk copy finishes.
    let source_gate = st.jobs.clone_source_gate(source_id);
    let source_permit = tokio::select! {
        p = source_gate.acquire_owned() => p.map_err(|_| LabError::Other("clone source gate closed".into()))?,
        () = ctx.cancellation().cancelled() => {
            return Err(LabError::conflict("Machine clone was cancelled", None));
        }
    };

    ctx.step(0, Some(0.05)).await?;
    if cold_boot_from_hibernated {
        let _ = ctx
            .log(
                "Warning: saved RAM state is not cloned (fresh MAC/UUID required); cloned quiescent disk only — starting will cold-boot.",
            )
            .await;
    }
    let (report, reporting) = crate::services::archive::reporter(&ctx, 0, step_count);
    let clone_res = match provider.require_machine_ops() {
        Ok(ops) => ops.clone_machine(&spec, &report).await,
        Err(e) => Err(e),
    };
    reporting.finish().await;

    let backend_ref = match clone_res {
        Ok(r) => r,
        Err(e) if ctx.is_user_cancelled() => return Err(e),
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
                st.events.send_machine_deleted(&child);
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
            st.events.send_machine_deleted(&child);
            return Err(e);
        }
    };

    if backend_ref != child.backend_ref {
        db::set_machine_backend_ref(&st.db, child.id, &backend_ref).await?;
        child.backend_ref = backend_ref;
    }

    // Copy stored guest credentials from the source machine with a fresh unique hostname for the
    // child (clearing seed_path so deleting the fork never touches the source's seed ISO).
    let child_hostname = crate::images::seed::guest_hostname(
        &child.name,
        child.id,
        child.os == lab_core::OsFamily::Windows,
    );
    if let Ok(Some(mut guest)) = image_store::get_guest(&st.db, &st.secrets, source_id).await {
        guest.machine_id = child.id;
        guest.hostname.clone_from(&child_hostname);
        guest.seed_path = None;
        if let Err(e) = image_store::insert_guest(&st.db, &st.secrets, &guest).await {
            tracing::warn!(machine = %child.id, error = %e, "failed to copy guest login to forked machine");
        }
    }

    // Step 0 is complete and the child now has its own independent disk: unlock the source machine
    // immediately so queued clones and other source operations don't wait on child boot.
    drop(source_permit);
    ctx.release_extra_machine(source_id);

    // `clone_xml::rewrite_for_clone` strips battery `<qemu:commandline>` from cloned children;
    // re-attach persisted virtual battery hardware while the child is still stopped.
    crate::battery::sync_machine(&st, child.id, Some(&ctx)).await;

    if !start {
        set_state(&st, child.id, MachineState::Stopped, None).await?;
        let msg = if cold_boot_from_hibernated {
            format!(
                "Cloned {} (stopped; saved RAM state not preserved)",
                child.name
            )
        } else {
            format!("Cloned {} (stopped)", child.name)
        };
        return ctx.update(msg, Some(1.0)).await;
    }

    ctx.step(1, None).await?;
    set_state(&st, child.id, MachineState::Starting, None).await?;
    if let Err(e) = provider.start(&child.backend_ref).await {
        let _ = refresh_state(&st, &provider, &child, MachineState::Stopped).await;
        return Err(e);
    }
    refresh_state(&st, &provider, &child, MachineState::Running).await?;
    crate::netcond::after_boot(&st, child.id, Some(&ctx), false).await;
    crate::thermal::sync_machine(&st, child.id, Some(&ctx)).await;
    let wait_cap = if child.os == lab_core::OsFamily::Linux {
        CLONE_WAIT_CAP_LINUX_SECS
    } else {
        CLONE_WAIT_CAP_OTHER_SECS
    };
    let limit = Duration::from_secs(st.config.ready_timeout_secs.min(wait_cap));
    if !limit.is_zero() && crate::guest::expects_agent(&st, &child).await {
        let took = crate::guest::wait_up(&ctx, &provider, &child, limit, None, 0.85).await?;
        ctx.log(format!(
            "{} answered after {} s",
            crate::guest::os_word(child.os),
            took.as_secs()
        ))
        .await?;
        if child.os == lab_core::OsFamily::Linux
            && let Some(guest) = provider.as_guest()
        {
            let args = vec!["set-hostname".to_owned(), child_hostname.clone()];
            if let Err(e) = guest
                .exec(
                    &child.backend_ref,
                    "hostnamectl",
                    &args,
                    Some(Duration::from_secs(10)),
                )
                .await
            {
                tracing::debug!(
                    machine = %child.name,
                    hostname = %child_hostname,
                    error = %e,
                    "best-effort clone hostname sync failed"
                );
            }
        }
        refresh_clone_state_with_ip(
            &st,
            &ctx,
            &provider,
            &child,
            Duration::from_secs(CLONE_IP_WAIT_SECS).min(limit),
            Duration::from_millis(CLONE_IP_POLL_MS),
        )
        .await;
    }
    let done_msg = if cold_boot_from_hibernated {
        format!(
            "Cloned and started {} (cold boot; saved RAM state not preserved)",
            child.name
        )
    } else {
        format!("Cloned and started {}", child.name)
    };
    ctx.update(done_msg, Some(1.0)).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use lab_core::{
        CloneMachineRequest, CloneSpec, ConsoleEndpoint, CreateSpec, DiscoveredMachine, JobState,
        LabError, LabResult, Machine, MachineState, OsFamily, Provider, ProviderKind, Resources,
        Snapshot,
    };
    use tokio::sync::Notify;
    use uuid::Uuid;

    use super::clone_machine;
    use lab_core::{MachineOpsProvider as _, SnapshotProvider as _};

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

    /// Test wrapper over [`FakeProvider`] that supports cloning hibernated warm checkpoints
    /// (matching `lab-libvirt` behavior) and optional `Notify` barriers inside `snapshots()`.
    struct WarmBarrierProvider {
        inner: Arc<FakeProvider>,
        snap_entered: Option<Arc<Notify>>,
        snap_release: Option<Arc<Notify>>,
        recorded_specs: std::sync::Mutex<Vec<CloneSpec>>,
        /// When non-zero, decrements on each `ip_address()` call and returns `Ok(None)` until 0.
        none_ip_remaining: std::sync::atomic::AtomicUsize,
    }

    impl WarmBarrierProvider {
        fn new(
            inner: Arc<FakeProvider>,
            snap_entered: Option<Arc<Notify>>,
            snap_release: Option<Arc<Notify>>,
        ) -> Self {
            Self {
                inner,
                snap_entered,
                snap_release,
                recorded_specs: std::sync::Mutex::new(Vec::new()),
                none_ip_remaining: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Provider for WarmBarrierProvider {
        fn kind(&self) -> ProviderKind {
            self.inner.kind()
        }
        async fn list(&self) -> LabResult<Vec<DiscoveredMachine>> {
            self.inner.list().await
        }
        async fn state(&self, r: &str) -> LabResult<MachineState> {
            self.inner.state(r).await
        }
        async fn create(&self, spec: &CreateSpec) -> LabResult<String> {
            self.inner.create(spec).await
        }
        async fn start(&self, r: &str) -> LabResult<()> {
            self.inner.start(r).await
        }
        async fn stop(&self, r: &str, force: bool) -> LabResult<()> {
            self.inner.stop(r, force).await
        }
        async fn reboot(&self, r: &str) -> LabResult<()> {
            self.inner.reboot(r).await
        }
        async fn delete(&self, r: &str) -> LabResult<()> {
            self.inner.delete(r).await
        }
        async fn consoles(&self, r: &str) -> LabResult<Vec<ConsoleEndpoint>> {
            self.inner.consoles(r).await
        }
        async fn ip_address(&self, r: &str) -> LabResult<Option<String>> {
            if self
                .none_ip_remaining
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                )
                .is_ok()
            {
                return Ok(None);
            }
            self.inner.ip_address(r).await
        }
        fn as_guest(&self) -> Option<&dyn lab_core::GuestProvider> {
            self.inner.as_guest()
        }
        fn as_snapshots(&self) -> Option<&dyn lab_core::SnapshotProvider> {
            Some(self)
        }
        fn as_machine_ops(&self) -> Option<&dyn lab_core::MachineOpsProvider> {
            Some(self)
        }
    }

    #[async_trait]
    impl lab_core::SnapshotProvider for WarmBarrierProvider {
        async fn snapshots(&self, r: &str) -> LabResult<Vec<Snapshot>> {
            if let Some(entered) = &self.snap_entered {
                entered.notify_one();
            }
            if let Some(release) = &self.snap_release {
                release.notified().await;
            }
            self.inner.snapshots(r).await
        }
        async fn snapshot(&self, r: &str, name: &str, desc: &str) -> LabResult<()> {
            self.inner.snapshot(r, name, desc).await
        }
        async fn revert(&self, r: &str, name: &str) -> LabResult<()> {
            self.inner.revert(r, name).await
        }
        async fn delete_snapshot(&self, r: &str, name: &str) -> LabResult<()> {
            self.inner.delete_snapshot(r, name).await
        }
    }

    #[async_trait]
    impl lab_core::MachineOpsProvider for WarmBarrierProvider {
        async fn hibernate(&self, r: &str) -> LabResult<()> {
            self.inner.hibernate(r).await
        }
        async fn resize(&self, r: &str, resources: &Resources) -> LabResult<()> {
            self.inner.resize(r, resources).await
        }
        async fn clone_machine(
            &self,
            spec: &CloneSpec,
            progress: lab_core::ProgressFn<'_>,
        ) -> LabResult<String> {
            self.recorded_specs.lock().unwrap().push(spec.clone());
            // Mirror `lab-libvirt`: allow cloning a hibernated warm checkpoint into a Stopped VM.
            let was_hibernated =
                self.inner.state(&spec.source_backend_ref).await? == MachineState::Hibernated;
            if was_hibernated {
                self.inner
                    .set_state(&spec.source_backend_ref, MachineState::Stopped);
            }
            let res = self.inner.clone_machine(spec, progress).await;
            if was_hibernated {
                self.inner
                    .set_state(&spec.source_backend_ref, MachineState::Hibernated);
            }
            res
        }
    }

    async fn setup_clone_env(
        snap_entered: Option<Arc<Notify>>,
        snap_release: Option<Arc<Notify>>,
    ) -> (
        AppState,
        CurrentUser,
        Machine,
        Arc<WarmBarrierProvider>,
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
        let fake = Arc::new(FakeProvider::new());
        let wrapped = Arc::new(WarmBarrierProvider::new(
            fake.clone(),
            snap_entered,
            snap_release,
        ));
        let nodes = Arc::new(NodeRegistry::new());
        nodes.register(Arc::new(NodeHandle::local(
            "local",
            "Local",
            wrapped.clone(),
            config.memory_reserve_mib,
        )));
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
        let current = CurrentUser::new(user.clone(), AuthMethod::Dev);
        let id = Uuid::new_v4();
        let backend_ref = format!("tl-alice-src-{}", &id.simple().to_string()[..8]);
        let res = Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 25,
        };
        fake.add_ours(&backend_ref, MachineState::Running, res.clone());
        fake.snapshot(&backend_ref, "clean", "baseline")
            .await
            .unwrap();
        fake.snapshot(&backend_ref, "alt", "alternate")
            .await
            .unwrap();
        fake.hibernate(&backend_ref).await.unwrap();
        let now = db::now();
        let m = Machine {
            id,
            name: "hib-src".into(),
            owner_id: user.id,
            owner_login: user.login,
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "Local".into(),
            backend_ref,
            state: MachineState::Hibernated,
            resources: res,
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
            archive: None,
            network_condition: lab_core::NetworkCondition::normal(),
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
        db::insert_machine_on_node(&db, &m, "local").await.unwrap();
        (st, current, m, wrapped, (dir, test_db))
    }

    async fn wait_job_succeeded(st: &AppState, job_id: Uuid) {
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
    async fn clone_warm_checkpoint_allows_hibernated_and_from_snapshot_sets_provenance() {
        let (st, user, src, provider, _guard) = setup_clone_env(None, None).await;

        // 1. Default (`warm_checkpoint: false`) still rejects a hibernated source with 409.
        let err = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "reject-cold".into(),
                ..CloneMachineRequest::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, LabError::Conflict { ref message, .. } if message.contains("hibernated")),
            "expected hibernated conflict, got {err:?}"
        );

        // 2. `warm_checkpoint: true` + `from_snapshot: Some("clean")` succeeds on Hibernated VM
        //    and persists `forked_from_snapshot = Some("clean")` in both DTO and DB.
        let resp = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "warm-fork".into(),
                warm_checkpoint: true,
                from_snapshot: Some("clean".into()),
                ..CloneMachineRequest::default()
            },
        )
        .await
        .expect("warm_checkpoint: true must allow cloning a hibernated machine");
        assert_eq!(resp.machine.forked_from_snapshot.as_deref(), Some("clean"));
        wait_job_succeeded(&st, resp.job.id).await;

        let persisted = db::get_machine(&st.db, resp.machine.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.forked_from_snapshot.as_deref(), Some("clean"));

        // 3. When both `snapshot` and `from_snapshot` are provided, `snapshot` takes precedence.
        let resp2 = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "warm-fork-prec".into(),
                warm_checkpoint: true,
                snapshot: Some("alt".into()),
                from_snapshot: Some("clean".into()),
                ..CloneMachineRequest::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(resp2.machine.forked_from_snapshot.as_deref(), Some("alt"));
        wait_job_succeeded(&st, resp2.job.id).await;

        let specs = provider.recorded_specs.lock().unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].snapshot.as_deref(), Some("clean"));
        assert_eq!(specs[1].snapshot.as_deref(), Some("alt"));
    }

    #[tokio::test]
    async fn clone_does_not_hold_scheduler_lock_during_snapshots_rpc() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (st, user, src, _provider, _guard) =
            setup_clone_env(Some(entered.clone()), Some(release.clone())).await;

        let st_bg = st.clone();
        let user_bg = user.clone();
        let src_id = src.id;
        let clone_task = tokio::spawn(async move {
            clone_machine(
                &st_bg,
                &user_bg,
                src_id,
                &CloneMachineRequest {
                    name: "lock-free-snap".into(),
                    warm_checkpoint: true,
                    from_snapshot: Some("clean".into()),
                    ..CloneMachineRequest::default()
                },
            )
            .await
        });

        // Wait until `clone_machine` is actively blocked inside `provider.snapshots(...)`.
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("clone_machine must reach provider.snapshots");

        // `scheduler_lock` MUST be uncontested while the remote `snapshots` RPC is in flight.
        let lock_res = st.scheduler_lock.try_lock();
        assert!(
            lock_res.is_ok(),
            "scheduler_lock must NOT be held across provider.snapshots RPC"
        );
        drop(lock_res);

        release.notify_one();
        let resp = clone_task.await.unwrap().expect("clone should succeed");
        wait_job_succeeded(&st, resp.job.id).await;
    }

    #[tokio::test]
    async fn concurrent_clones_queue_release_source_early_record_source_jobs_and_warn_warm_checkpoint()
     {
        let (st, user, src, _provider, _guard) = setup_clone_env(None, None).await;

        // 1. Concurrent clones against the same hibernated source (warm_checkpoint: true, no snapshot)
        //    MUST both be accepted (queued on Step 0) rather than rejecting the 2nd with 409.
        let r1 = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "concurrent-c1".into(),
                warm_checkpoint: true,
                ..CloneMachineRequest::default()
            },
        )
        .await
        .expect("first clone must succeed");
        let r2 = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "concurrent-c2".into(),
                warm_checkpoint: true,
                ..CloneMachineRequest::default()
            },
        )
        .await
        .expect("second concurrent clone against the same source must queue, not 409");

        wait_job_succeeded(&st, r1.job.id).await;
        wait_job_succeeded(&st, r2.job.id).await;

        // 2. Both clone jobs must appear in the source machine's job history & paginated page (#9).
        let src_jobs = db::list_jobs(&st.db, Some(src.id), 20).await.unwrap();
        let src_job_ids: Vec<Uuid> = src_jobs.iter().map(|j| j.id).collect();
        assert!(src_job_ids.contains(&r1.job.id), "{src_job_ids:?}");
        assert!(src_job_ids.contains(&r2.job.id), "{src_job_ids:?}");
        let page = db::list_machine_jobs_page(&st.db, src.id, 25, 0)
            .await
            .unwrap();
        assert!(page.items.iter().any(|j| j.id == r1.job.id));
        assert!(page.items.iter().any(|j| j.id == r2.job.id));

        // 3. Warm-checkpoint clone from hibernated VM logs explicit cold-boot warning (#4).
        let j1 = db::get_job(&st.db, r1.job.id).await.unwrap().unwrap();
        assert!(
            j1.message.contains("saved RAM state not preserved"),
            "expected explicit warm_checkpoint completion message, got: {}",
            j1.message
        );
        let logs = db::job_log(&st.db, r1.job.id, 50).await.unwrap();
        assert!(
            logs.iter()
                .any(|l| l.message.contains("saved RAM state is not cloned")),
            "expected warm_checkpoint warning in job log: {logs:?}"
        );

        // 4. Busy conflict error includes the blocking job kind and ID (#9).
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_bg = gate.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_bg = entered.clone();
        let blocker = st
            .jobs
            .submit(
                lab_core::JobKind::Snapshot,
                Some(src.id),
                user.0.id,
                "Holding source",
                move |_ctx| async move {
                    entered_bg.notify_one();
                    gate_bg.notified().await;
                    Ok(())
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let err = st
            .jobs
            .ensure_cloneable(src.id)
            .expect_err("exclusive snapshot job on source must block clone");
        assert!(
            err.to_string().contains("snapshot")
                && err.to_string().contains(&blocker.id.to_string()),
            "conflict message must name blocking kind and job id, got: {err}"
        );
        gate.notify_one();
        wait_job_succeeded(&st, blocker.id).await;
    }

    #[tokio::test]
    async fn clone_start_polls_briefly_so_delayed_dhcp_ip_is_present_on_completion() {
        let (st, user, src, provider, _guard) = setup_clone_env(None, None).await;
        // Seed a `machine_guest` row on the source so the cloned child expects QGA and runs the
        // `wait_up` -> `hostnamectl` -> `refresh_clone_state_with_ip` path.
        crate::images::store::insert_guest(
            &st.db,
            &st.secrets,
            &crate::images::store::GuestRecord {
                machine_id: src.id,
                image_id: None,
                hostname: "hib-src".into(),
                username: "ubuntu".into(),
                password: "secret".into(),
                seed_path: None,
            },
        )
        .await
        .unwrap();

        // Simulate DHCP finishing slightly after QGA comes up: the first 2 `ip_address()` calls
        // (immediately after `start()` and first poll after `wait_up()`) return `None`, and the
        // 3rd call returns the VM's assigned IP.
        provider
            .none_ip_remaining
            .store(2, std::sync::atomic::Ordering::SeqCst);

        let resp = clone_machine(
            &st,
            &user,
            src.id,
            &CloneMachineRequest {
                name: "fast-dhcp-clone".into(),
                start: Some(true),
                warm_checkpoint: true,
                from_snapshot: Some("clean".into()),
                ..CloneMachineRequest::default()
            },
        )
        .await
        .expect("clone should succeed");
        wait_job_succeeded(&st, resp.job.id).await;

        let finished = db::get_machine(&st.db, resp.machine.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(finished.state, MachineState::Running);
        assert!(
            finished.ip_address.is_some(),
            "completed clone machine must carry its DHCP ip_address immediately after job completion"
        );
    }
}
