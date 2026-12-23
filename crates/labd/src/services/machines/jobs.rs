//! Asynchronous job bodies for machine creation, shutdown, reboot, and deletion.

use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    BaseImageBootMode, CreateMachineRequest, CreateMachineResponse, CreateSpec, DiskBus, JobKind,
    LabError, LabResult, Machine, MachineState, OsFamily, Provider, ProviderKind, User,
};
use uuid::Uuid;

use super::admission::CheckedCreate;
use super::scheduler::PlacedNode;
use super::{FORCE_STOP_HINT, audit_submitted, refresh_state, set_state};
use crate::auth::CurrentUser;
use crate::db;
use crate::events::Event;
use crate::images::store as image_store;
use crate::images::{NewMachine, Prepared};
use crate::jobs::{JobCtx, JobSpec};
use crate::state::AppState;

/// Name and descriptions of the automatic "clean" snapshot taken during machine creation.
pub const CLEAN_SNAPSHOT: &str = "clean";
pub const CLEAN_DESCRIPTION: &str =
    "Right after setup, before post-boot software packs and your changes";
/// Description used when the base image already carries baked software packs so Reset to clean
/// preserves them.
pub const CLEAN_DESCRIPTION_WITH_BAKED_PACKS: &str =
    "Right after setup, with the software packs baked into the base image, before your changes";

/// Polling interval while waiting for a newly created guest to report readiness.
const READY_POLL: Duration = Duration::from_secs(2);

pub(super) fn backend_name(login: &str, name: &str, id: Uuid) -> String {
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

/// Step labels for an interactive ISO-boot create job (no guest-agent wait or auto clean snapshot).
pub fn iso_create_steps() -> Vec<String> {
    vec![
        "Preparing blank disk and media".to_owned(),
        "Starting the machine".to_owned(),
    ]
}

/// Step labels for a raw custom base-image clone (no guest-agent wait).
pub fn raw_clone_steps(clean: bool) -> Vec<String> {
    let mut steps = vec!["Copying the image".to_owned()];
    if clean {
        steps.push("Taking the clean snapshot".to_owned());
    }
    steps.push("Starting the machine".to_owned());
    steps
}

/// Compute libvirt SATA optical device name (`sda`, `sdb`, ...) matching `lab-libvirt/src/xml.rs`.
fn sata_cdrom_dev(index: usize, disk_bus: DiskBus) -> String {
    let mut n = index + usize::from(disk_bus == DiskBus::Sata);
    let mut s = Vec::new();
    loop {
        s.push(b'a' + (n % 26) as u8);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    s.reverse();
    format!("sd{}", String::from_utf8_lossy(&s))
}

/// Insert machine `name` and submit its creation job.
///
/// `gate` limits concurrency for batch creations; `batch` records `(index_from_1, count)` in
/// the audit entry.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating create job inputs cleanly"
)]
pub(crate) async fn submit_create(
    st: &AppState,
    user: &CurrentUser,
    req: &CreateMachineRequest,
    checked: &CheckedCreate,
    placed: &PlacedNode,
    name: &str,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    batch: Option<(u32, u32)>,
) -> LabResult<CreateMachineResponse> {
    let id = Uuid::new_v4();
    let resources = checked.resources.clone();
    let iso_boot = checked.iso.is_some();
    let raw_base = checked
        .custom
        .as_ref()
        .and_then(|r| r.image.custom.as_ref())
        .is_some_and(|c| c.boot_mode == BaseImageBootMode::Raw);
    let hardware_opt = (placed.kind == ProviderKind::Libvirt).then(|| checked.hardware.clone());
    let machine = Machine {
        id,
        name: name.to_owned(),
        owner_id: user.0.id,
        owner_login: user.0.login.clone(),
        os: req.os,
        os_variant: checked.os_variant.clone(),
        provider: placed.kind,
        node_id: placed.node_id.clone(),
        node_name: placed.node_name.clone(),
        backend_ref: backend_name(&user.0.login, name, id),
        state: MachineState::Creating,
        resources: resources.clone(),
        packs: Vec::new(),
        ip_address: None,
        notes: String::new(),
        shared: checked.visibility != lab_core::MachineVisibility::Private,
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
        iso_boot,
        attached_media: Vec::new(),
        hardware: hardware_opt,
        thermal: checked.thermal.clone(),
        battery: checked.battery.clone(),
        wifi: placed
            .wifi_adapter
            .as_ref()
            .map(|a| lab_core::MachineWifiAttachment {
                adapter_id: a.id.clone(),
                vendor_id: a.vendor_id.clone(),
                product_id: a.product_id.clone(),
                label: a.label.clone(),
                active: false,
            }),
        visibility: checked.visibility,
        group_id: checked.group_id,
        group_name: checked.group_name.clone(),
        tags: checked.tags.clone(),
        shares: Vec::new(),
        can_control: true,
    };
    db::insert_machine_on_node(&st.db, &machine, &placed.node_id).await?;
    if let Some(r) = &checked.custom {
        db::set_machine_base_image_id(&st.db, id, Some(r.image.id)).await?;
    }
    // Software packs baked into a custom base image propagate to every clone (§9.6).
    if let Some(r) = &checked.custom
        && !r.image.baked_packs.is_empty()
    {
        for baked in &r.image.baked_packs {
            let exists = match crate::packs::store::get_pack(&st.db, baked.pack_id).await {
                Ok(p) => p.is_some(),
                Err(e) => {
                    let _ = db::delete_machine(&st.db, id).await;
                    return Err(e);
                }
            };
            if !exists {
                continue;
            }
            let summary = if baked.ready_for_clones {
                format!(
                    "Baked into base image \"{}\"; prepared for clone first boot.",
                    r.image.name
                )
            } else {
                format!(
                    "Baked into base image \"{}\". Warning: pack was not generalized for unique clone identity.",
                    r.image.name
                )
            };
            if let Err(e) = crate::packs::store::upsert_machine_pack(
                &st.db,
                &crate::packs::store::UpsertMachinePack {
                    machine_id: id,
                    pack_id: baked.pack_id,
                    profile_id: baked.profile_id,
                    state: lab_core::HealthState::Installed,
                    healthy: true,
                    deferred_start: false,
                    version: baked.version.clone(),
                    summary: Some(summary),
                    health: None,
                    options: std::collections::BTreeMap::new(),
                    installed_at: Some(db::now()),
                    checked_at: None,
                },
            )
            .await
            {
                let _ = db::delete_machine(&st.db, id).await;
                return Err(e);
            }
        }
    }
    let spec = CreateSpec {
        backend_name: machine.backend_ref.clone(),
        os: req.os,
        os_variant: checked.os_variant.clone(),
        resources,
        base_image: None,
        install_media: vec![],
        network: checked.network.clone(),
        hardware: checked.hardware.clone(),
    };
    let new = NewMachine {
        id,
        name: name.to_owned(),
        backend_ref: machine.backend_ref.clone(),
        os: req.os,
        os_variant: checked.os_variant.clone(),
        base_image: req.base_image_id,
        iso_image: checked.iso.as_ref().map(|r| r.image.id),
        virtio_win_image: checked.virtio_win.as_ref().map(|r| r.image.id),
        hardware: checked.hardware.clone(),
    };
    let clean = (!iso_boot && req.take_clean_snapshot).then(|| user.0.clone());
    let auto_packs: Vec<crate::services::packs::ValidatedCreatePack> = checked
        .packs
        .iter()
        .filter(|p| p.mode == lab_core::PackMode::Automatic)
        .cloned()
        .collect();
    let mut steps = if iso_boot {
        iso_create_steps()
    } else if raw_base {
        raw_clone_steps(clean.is_some())
    } else {
        create_steps(&req.os, clean.is_some())
    };
    for p in &auto_packs {
        steps.extend(
            crate::packs::jobs::install_steps(clean.is_none())
                .into_iter()
                .map(|s| format!("{}: {s}", p.pack.name)),
        );
    }
    let pack_plan = (auto_packs, user.0.clone());
    let st2 = st.clone();
    let st_cancel = st.clone();
    let provider = placed.provider.clone();
    let provider_cancel = placed.provider.clone();
    let node_id = placed.node_id.clone();
    let node_id_cancel = placed.node_id.clone();
    let step_count = steps.len();
    let (audited_tx, audited_rx) = tokio::sync::oneshot::channel::<()>();
    let job = st
        .jobs
        .submit_gated(
            JobSpec {
                kind: JobKind::CreateMachine,
                machine_id: Some(id),
                source_machine_id: None,
                extra_machines: Vec::new(),
                node_ids: vec![node_id.clone()],
                user_id: Some(user.0.id),
                message: format!("Waiting to create {name}"),
                steps,
                gate,
                on_cancel: Some(Box::new(move |cancel_ctx| {
                    Box::pin(cleanup_cancelled_machine(
                        st_cancel,
                        cancel_ctx,
                        id,
                        node_id_cancel,
                        provider_cancel,
                    ))
                })),
            },
            move |ctx| async move {
                let _ = audited_rx.await;
                run_create(
                    st2, ctx, new, node_id, provider, spec, step_count, clean, pack_plan,
                )
                .await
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

#[expect(
    clippy::too_many_arguments,
    reason = "create job passes explicit node, provider, spec, and pack plan"
)]
async fn run_create(
    st: AppState,
    ctx: JobCtx,
    new: NewMachine,
    node_id: String,
    provider: Arc<dyn Provider>,
    mut spec: CreateSpec,
    step_count: usize,
    clean: Option<User>,
    pack_plan: (Vec<crate::services::packs::ValidatedCreatePack>, User),
) -> LabResult<()> {
    let id = new.id;
    let mut prepared: Option<Prepared> = None;
    let remote_session = st
        .nodes
        .get(&node_id)
        .and_then(|n| n.v2_session().map(|s| (n.kind, s)));
    let mut actual_backend_ref = spec.backend_name.clone();
    let result = async {
        ctx.step(0, Some(0.05)).await?;
        let p = if remote_session.is_some() {
            // Remote Protocol v2 worker: resolve logical ImageRef + in-memory SeedSpec
            // (zero controller xorriso or plaintext seed files on labd's disk, §6.3).
            st.images.prepare_remote(&st.db, &new).await?
        } else {
            st.images.prepare(&st.db, &new).await?
        };
        spec.base_image.clone_from(&p.media.base_image);
        spec.install_media.clone_from(&p.media.install_media);
        if let Some(g) = &p.guest {
            image_store::insert_guest(&st.db, &st.secrets, g).await?;
        }
        if let Some(base_id) = p.base_image_id {
            db::set_machine_base_image_id(&st.db, id, Some(base_id)).await?;
        }
        let remote_base = p.remote_base_image.clone();
        let remote_install_media = p.remote_install_media.clone();
        let attached_media = p.attached_media.clone();
        let raw_boot = p.raw_boot;
        let is_iso_boot = new.iso_image.is_some();
        let seed_spec = p.seed_spec.clone();
        prepared = Some(p);
        let backend_ref = if let Some((kind, session)) = remote_session {
            let mut remote_spec = lab_node::RemoteCreateSpec::from_create_spec(&spec, kind);
            if let Some(base_ref) = remote_base {
                remote_spec.base_image = Some(base_ref);
            }
            if !remote_install_media.is_empty() {
                remote_spec.install_media = remote_install_media;
            }
            if let Some(seed) = seed_spec {
                remote_spec.seed = Some(seed);
                remote_spec.install_media.clear();
            }
            let remote =
                lab_node::RemoteProvider::new(session, kind, st.config.stop_timeout_secs);
            let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 0, step_count);
            let res = remote.create_remote(remote_spec, bridge.options()).await;
            bridge.finish().await;
            res?
        } else {
            provider.create(&spec).await?
        };
        if backend_ref != spec.backend_name {
            db::set_machine_backend_ref(&st.db, id, &backend_ref).await?;
        }
        actual_backend_ref.clone_from(&backend_ref);
        for (idx, (img_id, boot_order)) in attached_media.iter().enumerate() {
            let target_dev = sata_cdrom_dev(idx, spec.hardware.disk_bus);
            db::upsert_machine_media(&st.db, id, &target_dev, *img_id, *boot_order).await?;
        }
        // Push initial thermal sensor readings to the node's virtual BMC before first boot.
        crate::thermal::sync_machine(&st, id, Some(&ctx)).await;
        // Push initial virtual battery state to the node's ACPI device before first boot.
        crate::battery::sync_machine(&st, id, Some(&ctx)).await;

        // ISO-boot path: start immediately and hand off to interactive console installation.
        if is_iso_boot {
            // Attach leased physical USB Wi-Fi passthrough adapter before first boot (no live snapshot).
            crate::wifi::sync_machine(&st, id, Some(&ctx)).await;
            ctx.step(1, None).await?;
            provider.start(&backend_ref).await?;
            let state = provider
                .state(&backend_ref)
                .await
                .unwrap_or(MachineState::Running);
            let _ = set_state(&st, id, state, None).await?;
            crate::netcond::after_boot(&st, id, Some(&ctx), false).await;
            return ctx
                .update(
                    "Machine started from ISO — open the console to install the OS",
                    Some(1.0),
                )
                .await;
        }

        // Raw custom base-image clone path: optional cold clean snapshot before start, skip guest wait.
        if raw_boot {
            let mut done = "Machine created and started".to_owned();
            if let Some(by) = &clean {
                ctx.step(1, None).await?;
                let snap_res = match provider.require_snapshots() {
                    Ok(snaps) => snaps
                        .snapshot(&backend_ref, CLEAN_SNAPSHOT, CLEAN_DESCRIPTION)
                        .await,
                    Err(e) => Err(e),
                };
                done = match snap_res {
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
                    Err(LabError::Unsupported { .. }) => "Machine created and started".to_owned(),
                    Err(_) if ctx.cancellation().is_cancelled() => {
                        return Err(LabError::conflict("Machine creation was cancelled", None));
                    }
                    Err(e) => {
                        let line = format!(
                            "The machine is ready, but the clean snapshot failed: {e}. Take one on its Snapshots tab."
                        );
                        ctx.log(line.clone()).await?;
                        line
                    }
                };
                ctx.step(2, None).await?;
            } else {
                ctx.step(1, None).await?;
            }
            // Attach leased physical USB Wi-Fi after any cold clean snapshot and before first boot.
            crate::wifi::sync_machine(&st, id, Some(&ctx)).await;
            provider.start(&backend_ref).await?;
            let state = provider
                .state(&backend_ref)
                .await
                .unwrap_or(MachineState::Running);
            let ip = provider.ip_address(&backend_ref).await.ok().flatten();
            let _ = set_state(&st, id, state, ip.as_deref()).await?;
            crate::netcond::after_boot(&st, id, Some(&ctx), false).await;
            return ctx.update(done, Some(1.0)).await;
        }

        // When no live clean snapshot will be taken, attach leased USB Wi-Fi before first boot.
        // When a live clean snapshot is requested, defer USB Wi-Fi hot-plug until after the
        // snapshot completes because QEMU marks `usb-host` passthrough devices as unmigratable.
        if clean.is_none() {
            crate::wifi::sync_machine(&st, id, Some(&ctx)).await;
        }
        ctx.step(1, None).await?;
        provider.start(&backend_ref).await?;
        let mut done = "Machine created and started".to_owned();
        ctx.time_as(crate::estimates::CREATE, new.os_variant.clone());
        ctx.step(2, None).await?;
        let limit = Duration::from_secs(st.config.ready_timeout_secs);
        // Made from a golden image: Windows/Linux report their renamed hostname once first-boot
        // setup completes; macOS (Tart) is ready once IP + tart-guest-agent ping succeed.
        let desired_hostname = prepared
            .as_ref()
            .and_then(|p| p.guest.as_ref())
            .map(|g| g.hostname.clone());
        let ready_check = if spec.os == OsFamily::MacOs {
            ReadyCheck::MacOsGuest { desired_hostname }
        } else if let Some(want) = desired_hostname {
            ReadyCheck::Hostname { want, os: spec.os }
        } else {
            ReadyCheck::IpOnly
        };
        let wait_desktop = crate::guest::is_linux_desktop(spec.os, &spec.os_variant);
        match wait_ready(&ctx, &provider, &backend_ref, limit, ready_check, wait_desktop).await? {
            WaitReady::Ready => {}
            WaitReady::TimedOut => {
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
            WaitReady::Cancelled => {
                return Err(LabError::conflict("Machine creation was cancelled", None));
            }
        }
        if let Some(by) = &clean {
            ctx.step(3, None).await?;
            let with_baked = db::get_machine(&st.db, id).await?.is_some_and(|m| {
                m.packs
                    .iter()
                    .any(|p| p.state == lab_core::HealthState::Installed)
            });
            let description = if with_baked {
                CLEAN_DESCRIPTION_WITH_BAKED_PACKS
            } else {
                CLEAN_DESCRIPTION
            };
            // Flush dirty guest filesystem buffers to disk before taking the `clean` snapshot so
            // disk-only clones forked from `clean` never observe unflushed dpkg/systemd files.
            if spec.os == OsFamily::Linux
                && let Some(guest) = provider.as_guest()
                && let Err(e) = guest
                    .exec(&backend_ref, "/bin/sync", &[], Some(Duration::from_secs(30)))
                    .await
            {
                tracing::debug!(
                    backend_ref = %backend_ref,
                    error = %e,
                    "best-effort guest sync before clean snapshot failed"
                );
            }
            let snap_res = match provider.require_snapshots() {
                Ok(snaps) => snaps.snapshot(&backend_ref, CLEAN_SNAPSHOT, description).await,
                Err(e) => Err(e),
            };
            done = match snap_res {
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
                Err(LabError::Unsupported { .. }) => {
                    ctx.log(
                        "Skipped the automatic clean snapshot (live snapshots aren't supported while macOS is running; stop the machine first to take a snapshot).",
                    )
                    .await?;
                    "Machine created and started".to_owned()
                }
                Err(_) if ctx.cancellation().is_cancelled() => {
                    return Err(LabError::conflict("Machine creation was cancelled", None));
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
        // Hot-plug leased USB Wi-Fi now that the live clean snapshot has completed.
        if clean.is_some() {
            crate::wifi::sync_machine(&st, id, Some(&ctx)).await;
        }
        let state = provider
            .state(&backend_ref)
            .await
            .unwrap_or(MachineState::Running);
        let ip = provider.ip_address(&backend_ref).await.ok().flatten();
        let m = set_state(&st, id, state, ip.as_deref()).await?;
        let (auto_packs, by) = pack_plan;
        let per_pack_steps = crate::packs::jobs::install_steps(clean.is_none()).len();
        let mut step_base = if clean.is_some() { 4 } else { 3 };
        for item in &auto_packs {
            if ctx.cancellation().is_cancelled() {
                return Err(LabError::conflict("Machine creation was cancelled", None));
            }
            match crate::packs::jobs::install_pack(
                &st,
                &ctx,
                crate::packs::jobs::InstallPackJob {
                    provider: &provider,
                    machine: &m,
                    pack: &item.pack,
                    profile: item.profile.as_ref(),
                    options: &item.options,
                    by: &by,
                    take_snapshot: clean.is_none(),
                    step_base,
                    health_poll_interval: None,
                },
            )
            .await
            {
                Ok(msg) => {
                    done = format!("{done}; {msg}");
                }
                Err(_) if ctx.cancellation().is_cancelled() => {
                    return Err(LabError::conflict("Machine creation was cancelled", None));
                }
                Err(e) => {
                    let line = format!(
                        "Warning: installing pack '{}' failed: {e}. See the Software tab.",
                        item.pack.name
                    );
                    ctx.log(line).await?;
                }
            }
            step_base += per_pack_steps;
        }
        crate::netcond::after_boot(&st, id, Some(&ctx), false).await;
        ctx.update(done, Some(1.0)).await
    }
    .await;
    if result.is_err() && !ctx.is_user_cancelled() {
        // §3.2 Create disconnect recovery: keep node_id + backend_ref and mark setup_incomplete
        // so the reconciler never silently flips a half-initialized VM to healthy Running/Stopped.
        // User-initiated cancellations skip this because `on_cancel` cleans up and deletes the
        // partly created machine immediately before the job finishes.
        let _ = db::set_machine_setup_incomplete(&st.db, id, true).await;
        let _ = set_state(&st, id, MachineState::Error, None).await;
        if let Some(p) = &prepared
            && provider.state(&actual_backend_ref).await.is_err()
        {
            st.images.release(p.guest.as_ref()).await;
        }
    }
    result
}

/// Remove all controller-side DB rows, recordings, network conditions, cached guest handles, and
/// seed files for a machine whose backend domain has already been removed, then broadcast
/// `Event::MachineDeleted`.
pub(super) async fn cleanup_machine_records(st: &AppState, m: &Machine) -> LabResult<()> {
    let guest = image_store::get_guest(&st.db, &st.secrets, m.id)
        .await
        .ok()
        .flatten();
    crate::api::recordings::cleanup_machine_recordings(st, m.id).await;
    st.ui_epochs.invalidate(m.id);
    st.display_geometry_cache.invalidate(m.id);
    db::delete_machine(&st.db, m.id).await?;
    crate::netcond::forget(st, m).await;
    st.wifi.forget(m.id);
    st.images.release(guest.as_ref()).await;
    st.events.send_machine_deleted(m);
    Ok(())
}

/// Clean up a partly created or cloned machine after a user explicitly cancels its job.
///
/// When the compute node is online and deleting the backend VM succeeds (or confirms `NotFound`),
/// removes all controller records and broadcasts `Event::MachineDeleted`. When the node is offline
/// or deletion fails, preserves §3.2 disconnect-recovery safety by keeping the row under its owner
/// in `MachineState::Error` + `setup_incomplete = true`.
pub(super) async fn cleanup_cancelled_machine(
    st: AppState,
    ctx: JobCtx,
    machine_id: Uuid,
    node_id: String,
    provider: Arc<dyn Provider>,
) {
    let Ok(Some(m)) = db::get_machine(&st.db, machine_id).await else {
        return;
    };
    let _ = ctx.log("Cleaning up partly created machine").await;
    let node_online = st.nodes.get(&node_id).is_some_and(|n| n.is_online());
    if !node_online {
        let _ = db::set_machine_setup_incomplete(&st.db, m.id, true).await;
        let _ = set_state(&st, m.id, MachineState::Error, None).await;
        let _ = ctx
            .log(format!(
                "Compute node '{node_id}' is offline; left {} in error state — delete it once the node reconnects.",
                m.name
            ))
            .await;
        return;
    }
    match provider.delete(&m.backend_ref).await {
        Ok(()) | Err(LabError::NotFound { .. }) => {
            if let Err(e) = cleanup_machine_records(&st, &m).await {
                tracing::warn!(
                    machine = %m.name,
                    id = %m.id,
                    error = %e,
                    "couldn't remove DB records for cancelled machine"
                );
                let _ = db::set_machine_setup_incomplete(&st.db, m.id, true).await;
                let _ = set_state(&st, m.id, MachineState::Error, None).await;
            }
        }
        Err(e) => {
            tracing::warn!(
                machine = %m.name,
                id = %m.id,
                backend_ref = %m.backend_ref,
                error = %e,
                "couldn't delete partly created machine on cancel; keeping row in Error for retry"
            );
            let _ = db::set_machine_setup_incomplete(&st.db, m.id, true).await;
            let _ = set_state(&st, m.id, MachineState::Error, None).await;
            let _ = ctx
                .log(format!(
                    "Couldn't delete partly created machine ({e}); delete it from the machine page."
                ))
                .await;
        }
    }
}

enum ReadyCheck {
    IpOnly,
    Hostname { want: String, os: OsFamily },
    MacOsGuest { desired_hostname: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitReady {
    Ready,
    TimedOut,
    Cancelled,
}

async fn wait_ready(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    backend_ref: &str,
    limit: Duration,
    check: ReadyCheck,
    wait_desktop: bool,
) -> LabResult<WaitReady> {
    let started = tokio::time::Instant::now();
    let mut last_note = 0;
    loop {
        if ctx.cancellation().is_cancelled() {
            return Ok(WaitReady::Cancelled);
        }
        if let Ok(Some(ip)) = provider.ip_address(backend_ref).await {
            if ctx.cancellation().is_cancelled() {
                return Ok(WaitReady::Cancelled);
            }
            let ready = match &check {
                ReadyCheck::IpOnly => {
                    ctx.log(format!("It's up: network address {ip}")).await?;
                    true
                }
                ReadyCheck::Hostname { want, os } => {
                    if guest_hostname_is(provider, backend_ref, want, os).await {
                        if ctx.cancellation().is_cancelled() {
                            return Ok(WaitReady::Cancelled);
                        }
                        if *os == OsFamily::Linux
                            && !linux_cloud_init_finished(provider, backend_ref).await
                        {
                            false
                        } else {
                            if ctx.cancellation().is_cancelled() {
                                return Ok(WaitReady::Cancelled);
                            }
                            ctx.log(format!("It's up as {want}: network address {ip}"))
                                .await?;
                            true
                        }
                    } else {
                        false
                    }
                }
                ReadyCheck::MacOsGuest { desired_hostname } => {
                    let ping_ok = match provider.as_guest() {
                        Some(guest) => guest.guest_ping(backend_ref).await.unwrap_or(false),
                        None => false,
                    };
                    if ping_ok {
                        if ctx.cancellation().is_cancelled() {
                            return Ok(WaitReady::Cancelled);
                        }
                        if let Some(host) = desired_hostname
                            && let Some(guest) = provider.as_guest()
                        {
                            let args = vec![
                                "scutil".to_owned(),
                                "--set".to_owned(),
                                "LocalHostName".to_owned(),
                                host.clone(),
                            ];
                            if let Err(e) = guest
                                .exec(
                                    backend_ref,
                                    "/usr/bin/sudo",
                                    &args,
                                    Some(Duration::from_secs(10)),
                                )
                                .await
                            {
                                tracing::debug!(
                                    backend_ref,
                                    hostname = %host,
                                    error = %e,
                                    "best-effort macOS LocalHostName update failed"
                                );
                            }
                            if ctx.cancellation().is_cancelled() {
                                return Ok(WaitReady::Cancelled);
                            }
                        }
                        ctx.log(format!("It's up: network address {ip}")).await?;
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
                    if ctx.cancellation().is_cancelled() {
                        return Ok(WaitReady::Cancelled);
                    }
                }
                return Ok(WaitReady::Ready);
            }
        }
        if ctx.cancellation().is_cancelled() {
            return Ok(WaitReady::Cancelled);
        }
        let waited = started.elapsed();
        if waited >= limit {
            return Ok(WaitReady::TimedOut);
        }
        let minutes = waited.as_secs() / 60;
        if minutes > last_note {
            last_note = minutes;
            ctx.log(format!("Still setting up ({minutes} min so far)"))
                .await?;
        }
        let sleep_for = READY_POLL.min(limit.saturating_sub(waited));
        tokio::select! {
            () = tokio::time::sleep(sleep_for) => {}
            () = ctx.cancellation().cancelled() => return Ok(WaitReady::Cancelled),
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
    let Some(guest) = provider.as_guest() else {
        return false;
    };
    match guest
        .exec(backend_ref, prog, &[], Some(Duration::from_secs(10)))
        .await
    {
        Ok(o) if o.exit_code == 0 => o.stdout.trim().eq_ignore_ascii_case(want),
        _ => false,
    }
}

/// Returns `true` once Linux `cloud-init status` reports first-boot setup is no longer running
/// (or when `cloud-init` is absent / empty output on fake providers).
async fn linux_cloud_init_finished(provider: &Arc<dyn Provider>, backend_ref: &str) -> bool {
    let Some(guest) = provider.as_guest() else {
        return true;
    };
    let args = [
        "-c".to_owned(),
        "cloud-init status 2>/dev/null || true".to_owned(),
    ];
    match guest
        .exec(backend_ref, "/bin/sh", &args, Some(Duration::from_secs(15)))
        .await
    {
        Ok(o) if o.exit_code == 0 => {
            let lower = o.stdout.to_ascii_lowercase();
            !lower.contains("status: running") && !lower.contains("status: not started")
        }
        _ => true,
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
    st.ui_epochs.invalidate(m.id);
    st.display_geometry_cache.invalidate(m.id);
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
    let result = match provider.require_machine_ops() {
        Ok(ops) => ops.hibernate(&m.backend_ref).await,
        Err(e) => Err(e),
    };
    refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
    st.ui_epochs.invalidate(m.id);
    st.display_geometry_cache.invalidate(m.id);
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
    st.ui_epochs.invalidate(m.id);
    st.display_geometry_cache.invalidate(m.id);
    crate::netcond::after_boot(&st, m.id, Some(&ctx), false).await;
    let limit = Duration::from_secs(st.config.ready_timeout_secs);
    if !has_agent || limit.is_zero() {
        crate::packs::health::after_boot(&st, &provider, m.id).await;
        // Note: `lab-mcp`'s `needs_reboot_drop_wait` checks for `" is rebooting"` to tell
        // whether `run_reboot` returned without waiting vs already waited for the new boot.
        return ctx
            .update(format!("{} is rebooting", m.name), Some(1.0))
            .await;
    }
    let took = crate::guest::wait_up(&ctx, &provider, &m, limit, Some(asked), 0.5).await?;
    let _ = refresh_state(&st, &provider, &m, MachineState::Running).await;
    crate::packs::health::after_boot(&st, &provider, m.id).await;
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
    run_delete_maybe_provider(st, ctx, m, Some(provider)).await
}

pub(super) async fn run_delete_maybe_provider(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    provider: Option<Arc<dyn Provider>>,
) -> LabResult<()> {
    set_state(&st, m.id, MachineState::Deleting, None).await?;
    ctx.update(format!("Deleting {} and its disks", m.name), Some(0.2))
        .await?;
    let r = if m.state == MachineState::Archived {
        if let Some(ref p) = provider {
            crate::services::archive::discard_archive(&st, p, &m).await
        } else {
            discard_archive_offline(&st, &m).await
        }
    } else if let Some(ref p) = provider {
        p.delete(&m.backend_ref).await
    } else {
        Err(LabError::backend(
            format!("Compute node '{}' is offline", m.node_id),
            Some("Wait for the compute node to reconnect and try again."),
        ))
    };
    match r {
        Ok(()) | Err(LabError::NotFound { .. }) => {}
        Err(e @ LabError::Backend { .. }) => {
            // §3.2 Delete disconnect recovery: keep MachineState::Deleting on Backend/disconnect
            // errors (never overwrite to Error) so reconciler::handle_missing cleans up the row,
            // recordings, and netcond state once the node reconnects and confirms deletion.
            return Err(e);
        }
        Err(e) => {
            if let Some(ref p) = provider {
                let _ = refresh_state(&st, p, &m, MachineState::Error).await;
            } else {
                let _ = set_state(&st, m.id, MachineState::Error, None).await;
            }
            return Err(e);
        }
    }
    cleanup_machine_records(&st, &m).await?;
    ctx.update(format!("Deleted {}", m.name), Some(1.0)).await
}

/// Clean up an archived machine's central artifact blob and local archive directory when its
/// original compute node is offline or decommissioned (best-effort skipping host TPM cleanup).
async fn discard_archive_offline(st: &AppState, m: &Machine) -> LabResult<()> {
    let Some(a) = &m.archive else { return Ok(()) };
    tracing::warn!(
        machine = %m.name,
        node_id = %m.node_id,
        "original compute node is offline while deleting archived machine; skipping host TPM cleanup"
    );
    let dir = std::path::PathBuf::from(&a.path);
    if let Ok(bytes) = tokio::fs::read(dir.join("manifest.json")).await
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(key) = val.get("archive_object_key").and_then(|v| v.as_str())
        && let Err(e) = st.artifacts.delete(key).await
    {
        tracing::warn!(machine = %m.name, key, error = %e, "couldn't delete discarded archive object");
    }
    let root = st.storage.path(lab_core::StorageKind::Archive);
    let (Ok(r), Ok(d)) = (
        tokio::fs::canonicalize(root).await,
        tokio::fs::canonicalize(&dir).await,
    ) else {
        return Ok(());
    };
    if d == r || !d.starts_with(&r) {
        tracing::warn!(dir = %dir.display(), "not removing a folder outside the archive");
        return Ok(());
    }
    tokio::fs::remove_dir_all(&d)
        .await
        .map_err(|e| LabError::backend(format!("can't remove {}: {e}", d.display()), None))
}
