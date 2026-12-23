//! Base images made from machines ("custom" images, ADR-0004).
//!
//! A Windows or Linux machine becomes a base image in one job, and survives it:
//!
//! 1. a safety snapshot of the machine ([`SAFETY_SNAPSHOT`]; with its memory if it runs, so
//!    any deferred-start software pack stays unstarted on the original machine),
//! 2. if it was stopped, it is started and the job waits for the guest agent,
//! 3. generalization:
//!    - Windows: sysprep `/generalize /oobe /shutdown` with the same answer file catalog
//!      golden images use, so clones get the seed-disc first boot (host name, local account
//!      and password, sign-in, RDP, guest agent) exactly like clones of a catalog image,
//!    - Linux: `cloud-init clean --logs --seed`, empty `/etc/machine-id`, fresh SSH host
//!      keys and clean shutdown, so each clone runs cloud-init from its own NoCloud seed
//!      ISO (host name, password, SSH keys, instance-id) while keeping installed packages,
//!      files and settings,
//! 4. the shut-down disk is flattened into one independent qcow2 in `images/golden/`
//!    (no backing file: the catalog image it came from can be deleted or rebuilt),
//! 5. the machine goes back to the safety snapshot (running again if it was) and the
//!    snapshot is deleted.
//!
//! A failure or cancel after step 1 puts the machine back the same way and removes the
//! image row and file. If even that fails, the snapshot is kept and the error says so.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use lab_core::{
    BakedPackInfo, BaseImageBootMode, CustomImageInfo, Image, ImageKind, ImageState, Job, JobKind,
    LabError, LabResult, Machine, MachineState, MakeImageMode, MakeImageRequest, OsFamily,
    Provider, StorageKind, User,
};
use uuid::Uuid;

use super::golden::{self, ps};
use super::seed;
use super::store::{self, ImageRecord};
use crate::catalog::InstallMethod;
use crate::db;
use crate::jobs::JobCtx;
use crate::services::machines::{admit, node_for_machine, refresh_state};
use crate::state::AppState;

/// The snapshot the job takes first and goes back to at the end.
pub const SAFETY_SNAPSHOT: &str = "before-base-image";
const SAFETY_DESCRIPTION: &str =
    "Taken while making a base image; Testlab goes back to it and deletes it when done";
/// First line of the sysprep script (the fake provider shuts down on it).
pub const SYSPREP_MARKER: &str = "# testlab: sysprep for a base image";
/// First line of the Linux generalization script (the fake provider shuts down on it).
pub const LINUX_GENERALIZE_MARKER: &str = "# testlab: generalize Linux for a base image";

pub const MAKE_STEPS: [&str; 6] = [
    "Checking the machine",
    "Taking a safety snapshot",
    "Waiting for Windows",
    "Generalizing Windows with sysprep",
    "Saving the base image",
    "Putting the machine back",
];

pub const LINUX_MAKE_STEPS: [&str; 6] = [
    "Checking the machine",
    "Taking a safety snapshot",
    "Waiting for Linux",
    "Generalizing Linux with cloud-init",
    "Saving the base image",
    "Putting the machine back",
];

pub const RAW_STOPPED_MAKE_STEPS: [&str; 2] = ["Checking the machine", "Saving the base image"];

pub const RAW_RUNNING_MAKE_STEPS: [&str; 5] = [
    "Checking the machine",
    "Taking a safety snapshot",
    "Shutting down cleanly",
    "Saving the base image",
    "Putting the machine back",
];

/// Concrete execution mode resolved from [`MakeImageMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedMode {
    Generalize,
    Raw,
}

/// Rough minutes for the whole job on Windows (shown before it starts).
pub const TYPICAL_MINUTES: u32 = 15;
/// Rough minutes for the whole job on Linux (shown before it starts).
pub const LINUX_TYPICAL_MINUTES: u32 = 3;

pub fn make_steps() -> Vec<String> {
    MAKE_STEPS.iter().map(|s| (*s).to_owned()).collect()
}

pub fn make_steps_for(os: OsFamily) -> Vec<String> {
    let steps = match os {
        OsFamily::Linux => &LINUX_MAKE_STEPS,
        _ => &MAKE_STEPS,
    };
    steps.iter().map(|s| (*s).to_owned()).collect()
}

pub fn validate_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid image name"),
            Some("Use 1-64 characters, like \"Win11 + Office\"."),
        ));
    }
    Ok(name.to_owned())
}

pub fn validate_description(raw: &str) -> LabResult<String> {
    let d = raw.trim();
    if d.chars().count() > 500 {
        return Err(LabError::invalid(
            "The description is longer than 500 characters",
            Some("Shorten it."),
        ));
    }
    Ok(d.to_owned())
}

struct Plan {
    image_id: Uuid,
    name: String,
    m: Machine,
    was_running: bool,
    mode: ResolvedMode,
    by: User,
    dest: PathBuf,
    timeouts: golden::BuildTimeouts,
    ready_timeout: Duration,
}

fn make_steps_for_plan(os: OsFamily, mode: ResolvedMode, was_running: bool) -> Vec<String> {
    match mode {
        ResolvedMode::Generalize => make_steps_for(os),
        ResolvedMode::Raw if was_running => RAW_RUNNING_MAKE_STEPS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        ResolvedMode::Raw => RAW_STOPPED_MAKE_STEPS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }
}

/// Check everything, add the pending image row and submit the job. The caller checked that
/// `by` may manage `m` (its owner or an admin).
pub async fn start(
    st: &AppState,
    by: &User,
    m: Machine,
    req: &MakeImageRequest,
) -> LabResult<(Image, Job)> {
    let lib = st.images.library().ok_or_else(|| {
        LabError::unsupported("Making base images (this labd runs without an image library)")
    })?;
    crate::services::machines::not_archived(&m)?;
    if !matches!(m.os, OsFamily::Windows | OsFamily::Linux) {
        return Err(LabError::invalid(
            format!("{} machines can't become base images yet", os_name(m.os)),
            Some("Only Windows and Linux machines can, for now."),
        ));
    }
    if m.imported {
        return Err(LabError::invalid(
            format!("{} wasn't created in Testlab", m.name),
            Some("Only machines created in Testlab can become base images."),
        ));
    }
    let supported_install = |o: &crate::catalog::OsEntry| match m.os {
        OsFamily::Windows => o.install == InstallMethod::Autounattend,
        OsFamily::Linux => matches!(
            o.install,
            InstallMethod::CloudInit | InstallMethod::CloudBuild
        ),
        OsFamily::MacOs => false,
    };
    let catalog_entry = (!m.iso_boot)
        .then(|| {
            lib.catalog_def()
                .os_entry(&m.os_variant)
                .filter(|o| o.os == m.os && supported_install(o))
        })
        .flatten();
    let source_base_is_raw = match db::get_machine_base_image_id(&st.db, m.id).await? {
        Some(bid) => store::get_image(&st.db, bid)
            .await?
            .and_then(|r| r.image.custom)
            .is_some_and(|c| c.boot_mode == BaseImageBootMode::Raw),
        None => false,
    };
    let is_catalog_generalizable = catalog_entry.is_some() && !source_base_is_raw;
    let mode = match req.mode {
        MakeImageMode::Auto => {
            if is_catalog_generalizable {
                ResolvedMode::Generalize
            } else {
                ResolvedMode::Raw
            }
        }
        MakeImageMode::Generalize => {
            if m.os == OsFamily::Windows && !is_catalog_generalizable {
                return Err(LabError::invalid(
                    format!(
                        "{} wasn't created from a Testlab Windows base image, so automatic Sysprep generalization isn't available",
                        m.name
                    ),
                    Some(
                        "Use mode \"raw\" (Copy disk as-is) to save its disk directly as a base image.",
                    ),
                ));
            }
            ResolvedMode::Generalize
        }
        MakeImageMode::Raw => ResolvedMode::Raw,
    };
    let was_running = match m.state {
        MachineState::Running => true,
        MachineState::Stopped => false,
        other => {
            return Err(LabError::conflict(
                format!("{} is {}", m.name, db::enc(&other)?),
                Some("Start or stop it first, then try again."),
            ));
        }
    };
    if was_running && m.wifi.is_some() {
        return Err(LabError::conflict(
            format!("{} has a physical USB Wi-Fi adapter attached", m.name),
            Some("Detach the USB Wi-Fi adapter or stop the machine before making a base image."),
        ));
    }
    st.jobs.ensure_idle(m.id)?;
    let name = validate_name(&req.name)?;
    let description = validate_description(&req.description)?;
    let required_node_labels = lab_core::validate_node_labels(&req.required_node_labels)
        .map_err(|e| e.on_field("required_node_labels"))?;
    if store::custom_name_taken(&st.db, ImageKind::Golden, &name, None).await? {
        return Err(LabError::invalid(
            format!("There's already a base image called \"{name}\""),
            Some("Pick a different name."),
        ));
    }
    let provider = node_for_machine(st, &m).await?.provider();
    let needs_snapshot = mode == ResolvedMode::Generalize || was_running;
    if needs_snapshot
        && provider
            .require_snapshots()?
            .snapshots(&m.backend_ref)
            .await?
            .iter()
            .any(|s| s.name == SAFETY_SNAPSHOT)
    {
        return Err(LabError::conflict(
            format!(
                "{} still has the \"{SAFETY_SNAPSHOT}\" snapshot from an earlier attempt",
                m.name
            ),
            Some(
                "Go back to it if the machine doesn't work as before, or delete it; then try again.",
            ),
        ));
    }
    // Room for the flattened image, plus the machine's memory in the safety snapshot when taken running.
    let image_bytes = provider
        .require_archive()?
        .export_size(&m.backend_ref)
        .await?;
    let memory = if was_running {
        m.resources.memory_mib.saturating_mul(1 << 20)
    } else {
        0
    };
    if st.artifacts.backend() == crate::config::ArtifactBackend::LocalFs {
        st.storage.require_space(
            StorageKind::Data,
            image_bytes.saturating_add(memory),
            &format!("Making the base image \"{name}\""),
        )?;
    }
    if mode == ResolvedMode::Generalize && !was_running {
        admit(st, m.resources.memory_mib, Some(m.id)).await?;
    }

    let catalog_id = match catalog_entry {
        Some(entry) => entry.id.clone(),
        None => super::CUSTOM_CATALOG_ID.to_owned(),
    };
    let boot_mode = match mode {
        ResolvedMode::Generalize => BaseImageBootMode::Generalized,
        ResolvedMode::Raw => BaseImageBootMode::Raw,
    };

    let image_id = Uuid::new_v4();
    let dest = lib
        .images_dir()
        .join("golden")
        .join(format!("custom-{image_id}.qcow2"));
    let image = Image {
        id: image_id,
        catalog_id,
        kind: ImageKind::Golden,
        name: name.clone(),
        path: dest.to_string_lossy().into_owned(),
        state: ImageState::Pending,
        size_bytes: None,
        sha256: None,
        managed: true,
        used_by: 0,
        used_by_names: vec![],
        job_id: None,
        error: None,
        created_at: db::now(),
        custom: Some(CustomImageInfo {
            description,
            os: m.os,
            created_by: by.id,
            created_by_login: by.login.clone(),
            source_machine_id: m.id,
            source_machine_name: m.name.clone(),
            disk_gib: m.resources.disk_gib,
            boot_mode,
            hardware: m.hardware.clone(),
        }),
        custom_iso: None,
        baked_packs: Vec::new(),
        required_node_labels,
    };
    store::insert_image(
        &st.db,
        &ImageRecord {
            image: image.clone(),
            source_url: None,
            built_from: None,
        },
    )
    .await?;
    let plan = Plan {
        image_id,
        name: name.clone(),
        m: m.clone(),
        was_running,
        mode,
        by: by.clone(),
        dest,
        timeouts: lib.timeouts.clone(),
        ready_timeout: Duration::from_secs(st.config.ready_timeout_secs),
    };
    let steps = make_steps_for_plan(m.os, mode, was_running);
    let st2 = st.clone();
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::MakeImage,
            Some(m.id),
            by.id,
            format!("Waiting to make the base image \"{name}\""),
            steps,
            move |ctx| async move {
                tokio::spawn(run(st2, ctx, plan)).await.map_err(|e| {
                    LabError::backend(format!("the job stopped unexpectedly: {e}"), None)
                })?
            },
        )
        .await;
    let job = match job {
        Ok(j) => j,
        Err(e) => {
            store::delete_image(&st.db, image_id).await?;
            return Err(e);
        }
    };
    store::set_image_job(&st.db, image_id, job.id).await?;
    // The image as accepted (pending), not re-read: the job may already have moved it on.
    let mut image = image;
    image.job_id = Some(job.id);
    Ok((image, job))
}

fn os_name(os: OsFamily) -> &'static str {
    match os {
        OsFamily::Windows => "Windows",
        OsFamily::Linux => "Linux",
        OsFamily::MacOs => "macOS",
    }
}

fn cancelled() -> LabError {
    LabError::conflict("Making the base image was cancelled", None)
}

fn check_cancelled(token: &tokio_util::sync::CancellationToken) -> LabResult<()> {
    if token.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// Where the job got to, for cleanup.
#[derive(Default)]
struct Progress {
    snapshot: bool,
}

/// Format a job elapsed duration cleanly (`45s`, `1m`, `2m 5s`) instead of rounding up to
/// whole minutes with `div_ceil(60)`.
fn format_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins == 0 {
        format!("{secs}s")
    } else if secs == 0 {
        format!("{mins}m")
    } else {
        format!("{mins}m {secs}s")
    }
}

async fn run(st: AppState, ctx: JobCtx, p: Plan) -> LabResult<()> {
    let node = match node_for_machine(&st, &p.m).await {
        Ok(node) => node,
        Err(e) => {
            let _ = ctx.log(format!("FAILED: {e}")).await;
            let _ = store::set_image_result(
                &st.db,
                p.image_id,
                ImageState::Failed,
                None,
                None,
                Some(&e.to_string()),
            )
            .await;
            return Err(e);
        }
    };
    let provider = node.provider();
    let mut prog = Progress::default();
    let started = Instant::now();
    let token = ctx.cancellation().clone();
    let make_result = tokio::select! {
        r = make_disk(&st, &ctx, &node, &provider, &p, &mut prog) => r,
        () = token.cancelled() => Err(cancelled()),
    };
    let result = match make_result {
        Ok((size, sha)) => match check_cancelled(&token) {
            Ok(()) => finish_make(&st, &ctx, &provider, &p, &mut prog, size, &sha).await,
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            ctx.log(format!(
                "Base image \"{}\" ready after {}",
                p.name,
                format_duration(started.elapsed()),
            ))
            .await?;
            db::audit(
                &st.db,
                Some(&p.by),
                "image.create_from_machine.done",
                "image",
                Some(p.image_id.to_string()),
                serde_json::json!({ "name": p.name, "machine": p.m.name }),
            )
            .await?;
            Ok(())
        }
        Err(e) => {
            let _ = ctx.log(format!("FAILED: {e}")).await;
            let _ = tokio::fs::remove_file(part_path(&p.dest)).await;
            remove_image_file(&p.dest).await;
            // §3.2 MakeImage disconnect recovery: attempt to revert to `before-base-image`.
            // If revert succeeds (normal online failure), remove the pending image row as before.
            // If revert fails (e.g. node disconnected after generalization), preserve the
            // `before-base-image` snapshot metadata and mark the image row Failed so the user
            // can revert cleanly once the node reconnects.
            let mut revert_failed = false;
            let e = if prog.snapshot {
                match put_back(&st, &ctx, &provider, &p).await {
                    Ok(()) => e,
                    Err(e2) => {
                        revert_failed = true;
                        LabError::backend(
                            format!("{e}. Putting {} back failed too: {e2}", p.m.name),
                            Some(&format!(
                                "Go back to its \"{SAFETY_SNAPSHOT}\" snapshot on the Snapshots tab, then delete that snapshot."
                            )),
                        )
                    }
                }
            } else {
                e
            };
            if revert_failed || !node.is_online() {
                let _ = store::set_image_result(
                    &st.db,
                    p.image_id,
                    ImageState::Failed,
                    None,
                    None,
                    Some(&e.to_string()),
                )
                .await;
            } else {
                let _ = store::delete_image(&st.db, p.image_id).await;
            }
            if node.is_online() {
                let _ = refresh_state(&st, &provider, &p.m, MachineState::Unknown).await;
            }
            Err(e)
        }
    }
}

fn part_path(dest: &Path) -> PathBuf {
    dest.with_extension("qcow2.part")
}

async fn remove_image_file(dest: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = tokio::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o644)).await;
    let _ = tokio::fs::remove_file(dest).await;
}

async fn make_disk(
    st: &AppState,
    ctx: &JobCtx,
    node: &Arc<crate::providers::NodeHandle>,
    provider: &Arc<dyn Provider>,
    p: &Plan,
    prog: &mut Progress,
) -> LabResult<(u64, String)> {
    let vm = p.m.backend_ref.as_str();
    let token = ctx.cancellation().clone();
    let check = || check_cancelled(&token);

    // 0. The machine is still as it was when the job was asked for.
    ctx.time_as(crate::estimates::MAKE_IMAGE, p.m.os_variant.clone());
    ctx.step(0, None).await?;
    let state = provider.state(vm).await?;
    if state != MachineState::Running && state != MachineState::Stopped {
        return Err(LabError::conflict(
            format!("{} is {}", p.m.name, db::enc(&state)?),
            Some("Start or stop it, then try again."),
        ));
    }
    let running = state == MachineState::Running;
    if p.mode == ResolvedMode::Raw {
        return make_disk_raw(st, ctx, node, provider, p, prog, running).await;
    }
    ctx.log(format!(
        "{} is {}: {}",
        p.m.name,
        if running { "running" } else { "stopped" },
        if running {
            "the safety snapshot keeps its memory, so it comes back running"
        } else if p.m.os == OsFamily::Linux {
            "it is started to generalize and stopped again afterwards"
        } else {
            "it is started for sysprep and stopped again afterwards"
        }
    ))
    .await?;
    if running != p.was_running {
        ctx.log("(its state changed since the request; going by the current one)")
            .await?;
    }
    check()?;

    // 1. Safety snapshot.
    ctx.step(1, None).await?;
    provider
        .require_snapshots()?
        .snapshot(vm, SAFETY_SNAPSHOT, SAFETY_DESCRIPTION)
        .await?;
    prog.snapshot = true;
    db::record_snapshot(&st.db, p.m.id, SAFETY_SNAPSHOT, &p.by.login).await?;
    check()?;

    // 2. Guest running, guest agent answering and first-boot setup finished.
    ctx.step(2, None).await?;
    if !running {
        provider.start(vm).await?;
        let _ = refresh_state(st, provider, &p.m, MachineState::Running).await;
    }
    match p.m.os {
        OsFamily::Windows => wait_windows_ready(provider, vm, p, &token).await?,
        OsFamily::Linux => wait_linux_ready(provider, vm, p, &token).await?,
        OsFamily::MacOs => {
            return Err(LabError::invalid(
                "macOS machines can't become base images yet",
                None,
            ));
        }
    }
    check()?;

    // 3. Run per-pack `pre_image_generalize` hooks inside `before-base-image`, then OS generalization.
    ctx.step(3, None).await?;
    let baked_packs =
        crate::packs::jobs::run_pre_image_generalize(st, ctx, provider, &p.m, running).await?;
    store::set_image_baked_packs(&st.db, p.image_id, &baked_packs).await?;
    match p.m.os {
        OsFamily::Windows => generalize_windows(ctx, provider, vm, p, &token).await?,
        OsFamily::Linux => generalize_linux(ctx, provider, vm, p, &token).await?,
        OsFamily::MacOs => unreachable!(),
    }
    check()?;

    // 4. Flatten into an independent image (remote worker uses UploadGrant + FlattenAndUpload;
    //    local FakeProvider uses provider.flatten_disk).
    ctx.step(4, None).await?;
    let (size, sha, stored_path) =
        flatten_and_save(st, ctx, node, provider, p, 4, MAKE_STEPS.len()).await?;
    // The host path goes to the journal only: the job log is for people.
    tracing::info!(
        image = %p.image_id,
        path = %stored_path,
        bytes = size,
        sha256 = %sha,
        "base image saved"
    );
    ctx.log(format!(
        "Saved the base image ({:.1} GB)",
        size as f64 / 1e9
    ))
    .await?;
    check()?;
    Ok((size, sha))
}

async fn make_disk_raw(
    st: &AppState,
    ctx: &JobCtx,
    node: &Arc<crate::providers::NodeHandle>,
    provider: &Arc<dyn Provider>,
    p: &Plan,
    prog: &mut Progress,
    running: bool,
) -> LabResult<(u64, String)> {
    let vm = p.m.backend_ref.as_str();
    let token = ctx.cancellation().clone();
    let check = || check_cancelled(&token);

    let (flatten_step, total_steps) = if running {
        ctx.log(format!(
            "{} is running: taking a safety snapshot, shutting it down cleanly to copy the disk, then putting it back running",
            p.m.name
        ))
        .await?;
        check()?;

        // 1. Safety snapshot (keeps live RAM + disk state).
        ctx.step(1, None).await?;
        provider
            .require_snapshots()?
            .snapshot(vm, SAFETY_SNAPSHOT, SAFETY_DESCRIPTION)
            .await?;
        prog.snapshot = true;
        db::record_snapshot(&st.db, p.m.id, SAFETY_SNAPSHOT, &p.by.login).await?;
        check()?;

        // 2. Clean graceful shutdown (never force-kill before raw disk flatten).
        ctx.step(2, None).await?;
        let limit = Duration::from_secs(st.config.stop_timeout_secs);
        let stop_res = tokio::time::timeout(limit, provider.stop(vm, false)).await;
        match stop_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(LabError::conflict(
                    format!(
                        "Couldn't shut down {} cleanly to save a raw base image: {e}",
                        p.m.name
                    ),
                    Some(
                        "Stop the machine from the console, then save the base image while stopped.",
                    ),
                ));
            }
            Err(_) => {
                return Err(LabError::conflict(
                    format!(
                        "{} didn't shut down cleanly within {}s",
                        p.m.name,
                        limit.as_secs()
                    ),
                    Some(
                        "Stop the machine from the console, then save the base image while stopped.",
                    ),
                ));
            }
        }
        if provider.state(vm).await? != MachineState::Stopped {
            return Err(LabError::conflict(
                format!("{} didn't stop cleanly before disk copy", p.m.name),
                Some("Stop the machine from the console, then save the base image while stopped."),
            ));
        }
        check()?;
        (3, RAW_RUNNING_MAKE_STEPS.len())
    } else {
        ctx.log(format!(
            "{} is stopped: copying its disk directly as a raw base image",
            p.m.name
        ))
        .await?;
        check()?;
        (1, RAW_STOPPED_MAKE_STEPS.len())
    };

    // Preserve installed software pack summaries (marked not generalized for clones).
    let baked: Vec<BakedPackInfo> =
        crate::packs::store::list_machine_pack_summaries(&st.db, p.m.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|pk| pk.state == lab_core::HealthState::Installed)
            .map(|pk| BakedPackInfo {
                pack_id: pk.pack_id,
                pack_slug: pk.pack_slug,
                profile_id: pk.profile_id,
                version: pk.version,
                ready_for_clones: false,
            })
            .collect();
    if !baked.is_empty() {
        store::set_image_baked_packs(&st.db, p.image_id, &baked).await?;
    }

    ctx.step(flatten_step, None).await?;
    let (size, sha, stored_path) =
        flatten_and_save(st, ctx, node, provider, p, flatten_step, total_steps).await?;
    tracing::info!(
        image = %p.image_id,
        path = %stored_path,
        bytes = size,
        sha256 = %sha,
        mode = "raw",
        "base image saved"
    );
    ctx.log(format!(
        "Saved the base image ({:.1} GB)",
        size as f64 / 1e9
    ))
    .await?;
    check()?;
    Ok((size, sha))
}

async fn flatten_and_save(
    st: &AppState,
    ctx: &JobCtx,
    node: &Arc<crate::providers::NodeHandle>,
    provider: &Arc<dyn Provider>,
    p: &Plan,
    step: usize,
    total_steps: usize,
) -> LabResult<(u64, String, String)> {
    let vm = p.m.backend_ref.as_str();
    if node.is_remote() {
        let (stored_path, size, sha) =
            golden::remote_flatten_golden(st, ctx, node, vm, step, total_steps).await?;
        store::set_image_path(&st.db, p.image_id, &stored_path).await?;
        Ok((size, sha, stored_path))
    } else {
        let part = part_path(&p.dest);
        let _ = tokio::fs::remove_file(&part).await;
        let (report, reporting) = crate::services::archive::reporter(ctx, step, total_steps);
        let flattened = match provider.require_archive() {
            Ok(arch) => arch.flatten_disk(vm, &part, &report).await,
            Err(e) => Err(e),
        };
        reporting.finish().await;
        let size = flattened?;
        tokio::fs::rename(&part, &p.dest).await.map_err(|e| {
            LabError::backend(format!("can't move the image into place: {e}"), None)
        })?;
        golden::make_read_only(&p.dest).await?;
        let (_, sha) = super::download::hash_file(None, &p.dest, "the base image").await?;
        Ok((size, sha, p.dest.to_string_lossy().into_owned()))
    }
}

async fn finish_make(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    p: &Plan,
    prog: &mut Progress,
    size: u64,
    sha: &str,
) -> LabResult<()> {
    // Restore safety snapshot when one was taken (generalize mode, or running raw mode).
    if prog.snapshot {
        let restore_step = match p.mode {
            ResolvedMode::Generalize => 5,
            ResolvedMode::Raw => 4,
        };
        ctx.step(restore_step, None).await?;
        put_back(st, ctx, provider, p).await?;
        prog.snapshot = false;
    }
    store::set_image_result(
        &st.db,
        p.image_id,
        ImageState::Ready,
        Some(size),
        Some(sha),
        None,
    )
    .await?;
    ctx.update(format!("Base image \"{}\" is ready", p.name), Some(1.0))
        .await
}

/// Go back to the safety snapshot (running again if it was taken running) and delete it.
async fn put_back(
    st: &AppState,
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    p: &Plan,
) -> LabResult<()> {
    let vm = p.m.backend_ref.as_str();
    if provider.state(vm).await.ok() == Some(MachineState::Running) {
        let _ = provider.stop(vm, true).await;
    }
    let snaps = provider.require_snapshots()?;
    snaps.revert(vm, SAFETY_SNAPSHOT).await?;
    snaps.delete_snapshot(vm, SAFETY_SNAPSHOT).await?;
    db::forget_snapshot(&st.db, p.m.id, SAFETY_SNAPSHOT).await?;
    let m = refresh_state(st, provider, &p.m, MachineState::Unknown).await?;
    // The safety snapshot's definition carries the network it was taken with; reapply.
    crate::netcond::after_boot(st, p.m.id, Some(ctx), true).await;
    crate::battery::sync_machine(st, p.m.id, Some(ctx)).await;
    crate::wifi::reconcile_after_revert(st, p.m.id, Some(ctx)).await;
    let _ = ctx
        .log(format!(
            "{} is back as it was ({})",
            p.m.name,
            db::enc(&m.state)?
        ))
        .await;
    if m.state == MachineState::Running
        && let Some(guest) = provider.as_guest()
    {
        // Its clock stood still while it was away.
        match p.m.os {
            OsFamily::Windows => {
                let args = ["/resync".to_owned(), "/nowait".to_owned()];
                let _ = guest
                    .exec(
                        vm,
                        r"C:\Windows\System32\w32tm.exe",
                        &args,
                        Some(Duration::from_secs(20)),
                    )
                    .await;
            }
            OsFamily::Linux => {
                let args = [
                    "-c".to_owned(),
                    "hwclock --hctosys 2>/dev/null || systemctl try-restart systemd-timesyncd 2>/dev/null || true"
                        .to_owned(),
                ];
                let _ = guest
                    .exec(vm, "/bin/sh", &args, Some(Duration::from_secs(20)))
                    .await;
            }
            OsFamily::MacOs => {}
        }
    }
    Ok(())
}

async fn wait_windows_ready(
    provider: &Arc<dyn Provider>,
    vm: &str,
    p: &Plan,
    token: &tokio_util::sync::CancellationToken,
) -> LabResult<()> {
    let started = Instant::now();
    loop {
        // Ready once the guest agent answers and Windows setup has finished: a machine
        // created moments ago may still be in its own first-boot setup, and sysprep must not
        // run then.
        let query = [
            "/c".to_owned(),
            r"reg query HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State /v ImageState"
                .to_owned(),
        ];
        let answer = provider
            .require_guest()?
            .exec(
                vm,
                r"C:\Windows\System32\cmd.exe",
                &query,
                Some(Duration::from_secs(20)),
            )
            .await;
        if answer.is_ok_and(|out| setup_finished(&out.stdout)) {
            return Ok(());
        }
        if started.elapsed() > p.ready_timeout {
            return Err(LabError::backend(
                format!(
                    "Windows didn't finish starting up (guest agent and setup) within {} minutes",
                    p.ready_timeout.as_secs() / 60
                ),
                Some("Open the machine's console to see where it is stuck, then try again."),
            ));
        }
        check_cancelled(token)?;
        tokio::time::sleep(p.timeouts.poll).await;
    }
}

async fn wait_linux_ready(
    provider: &Arc<dyn Provider>,
    vm: &str,
    p: &Plan,
    token: &tokio_util::sync::CancellationToken,
) -> LabResult<()> {
    let started = Instant::now();
    let args = [
        "-c".to_owned(),
        "cloud-init status 2>/dev/null || true".to_owned(),
    ];
    loop {
        // Ready once the guest agent answers and cloud-init is no longer running first-boot
        // setup.
        let answer = provider
            .require_guest()?
            .exec(vm, "/bin/sh", &args, Some(Duration::from_secs(20)))
            .await;
        if answer.is_ok_and(|out| out.exit_code == 0 && linux_setup_finished(&out.stdout)) {
            return Ok(());
        }
        if started.elapsed() > p.ready_timeout {
            return Err(LabError::backend(
                format!(
                    "Linux didn't finish starting up (guest agent and cloud-init) within {} minutes",
                    p.ready_timeout.as_secs() / 60
                ),
                Some("Open the machine's console to see where it is stuck, then try again."),
            ));
        }
        check_cancelled(token)?;
        tokio::time::sleep(p.timeouts.poll).await;
    }
}

async fn generalize_windows(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    vm: &str,
    p: &Plan,
    token: &tokio_util::sync::CancellationToken,
) -> LabResult<()> {
    let out = ps(provider, vm, &sysprep_script(), Duration::from_mins(10)).await?;
    for l in out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        ctx.log(l.to_owned()).await?;
    }
    match out.exit_code {
        0 => {}
        4 => {
            return Err(LabError::conflict(
                "Windows has updates waiting for a restart, so sysprep can't run",
                Some("Restart the machine, let the updates finish, then try again."),
            ));
        }
        c => {
            return Err(LabError::backend(
                format!("sysprep couldn't start (exit {c}): {}", out.stdout.trim()),
                Some("Read the job log; check the machine was made from a Testlab base image."),
            ));
        }
    }
    let started = Instant::now();
    let mut gone = 0;
    loop {
        if provider.state(vm).await? == MachineState::Stopped {
            break;
        }
        // sysprep stops on an error without shutting down (and may stay open): its log says
        // so. Notice that early and say why.
        if started.elapsed() > Duration::from_secs(20)
            && let Some(why) = sysprep_failure(provider, vm).await
        {
            log_sysprep_errors(ctx, provider, vm).await;
            return Err(LabError::backend(
                format!("sysprep stopped with an error instead of shutting Windows down: {why}"),
                Some(
                    "Read the sysprep log lines in the job log. Fix that in the machine (it is put back as it was), then try again.",
                ),
            ));
        }
        if started.elapsed() > Duration::from_secs(60) {
            let tl = [
                "/c".to_owned(),
                r#"tasklist /NH /FI "IMAGENAME eq sysprep.exe""#.to_owned(),
            ];
            match provider
                .require_guest()?
                .exec(
                    vm,
                    r"C:\Windows\System32\cmd.exe",
                    &tl,
                    Some(Duration::from_secs(20)),
                )
                .await
            {
                Ok(o)
                    if o.exit_code == 0
                        && !o.stdout.to_ascii_lowercase().contains("sysprep.exe") =>
                {
                    gone += 1;
                }
                _ => gone = 0,
            }
            if gone >= 3 {
                log_sysprep_errors(ctx, provider, vm).await;
                return Err(LabError::backend(
                    "sysprep stopped with an error instead of shutting Windows down",
                    Some(
                        "Read the sysprep log lines in the job log. A common cause is a Store app installed or updated for one user only.",
                    ),
                ));
            }
        }
        if started.elapsed() > p.timeouts.sysprep {
            log_sysprep_errors(ctx, provider, vm).await;
            return Err(LabError::backend(
                format!(
                    "sysprep didn't shut Windows down within {} minutes",
                    p.timeouts.sysprep.as_secs() / 60
                ),
                Some("Read the sysprep log lines in the job log."),
            ));
        }
        let frac = (started.elapsed().as_secs_f32() / 300.0).min(0.95);
        ctx.update(
            format!(
                "{} ({} min so far, usually 2-5)",
                MAKE_STEPS[3],
                started.elapsed().as_secs() / 60
            ),
            Some((3.0 + frac) / MAKE_STEPS.len() as f32),
        )
        .await?;
        check_cancelled(token)?;
        tokio::time::sleep(p.timeouts.poll).await;
    }
    ctx.log(format!(
        "sysprep shut Windows down after {}",
        format_duration(started.elapsed()),
    ))
    .await
}

async fn generalize_linux(
    ctx: &JobCtx,
    provider: &Arc<dyn Provider>,
    vm: &str,
    p: &Plan,
    token: &tokio_util::sync::CancellationToken,
) -> LabResult<()> {
    let script = linux_generalize_script();
    let out = provider
        .require_guest()?
        .exec(
            vm,
            "/bin/sh",
            &["-c".to_owned(), script],
            Some(Duration::from_mins(5)),
        )
        .await?;
    for l in out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        ctx.log(l.to_owned()).await?;
    }
    if out.exit_code != 0 {
        let detail = if !out.stderr.trim().is_empty() {
            out.stderr.trim()
        } else {
            out.stdout.trim()
        };
        return Err(LabError::backend(
            format!(
                "Linux generalization failed (exit {}): {detail}",
                out.exit_code
            ),
            Some(
                "Read the job log; check that cloud-init is installed and the machine was made from a Testlab base image.",
            ),
        ));
    }
    let started = Instant::now();
    loop {
        if provider.state(vm).await? == MachineState::Stopped {
            break;
        }
        if started.elapsed() > p.timeouts.sysprep {
            return Err(LabError::backend(
                format!(
                    "Linux didn't shut down after generalization within {} minutes",
                    p.timeouts.sysprep.as_secs() / 60
                ),
                Some("Open the machine's console to see why shutdown hung, then try again."),
            ));
        }
        let frac = (started.elapsed().as_secs_f32() / 60.0).min(0.95);
        ctx.update(
            format!("{} (waiting for clean shutdown)", LINUX_MAKE_STEPS[3]),
            Some((3.0 + frac) / LINUX_MAKE_STEPS.len() as f32),
        )
        .await?;
        check_cancelled(token)?;
        tokio::time::sleep(p.timeouts.poll.min(Duration::from_secs(3))).await;
    }
    ctx.log(format!(
        "Linux generalized and shut down after {} s",
        started.elapsed().as_secs()
    ))
    .await
}

/// sysprep's log says it gave up: the first error worth showing, else a generic reason.
async fn sysprep_failure(provider: &Arc<dyn Provider>, vm: &str) -> Option<String> {
    let stdout = golden::win_guest_file(
        provider,
        vm,
        r"C:\Windows\System32\Sysprep\Panther\setupact.log",
    )
    .await?;
    sysprep_failure_in(&stdout)
}

fn sysprep_failure_in(log: &str) -> Option<String> {
    let failed = log.lines().any(|l| {
        l.contains("SYSPRP")
            && (l.contains("halting sysprep execution") || l.contains("Hit failure"))
    });
    if !failed {
        return None;
    }
    let first = log
        .lines()
        .filter(|l| l.contains(", Error") && l.contains("SYSPRP"))
        .map(|l| l.split("SYSPRP").nth(1).unwrap_or(l).trim().to_owned())
        .next()
        .unwrap_or_else(|| "see the job log".to_owned());
    Some(first)
}

async fn log_sysprep_errors(ctx: &JobCtx, provider: &Arc<dyn Provider>, vm: &str) {
    for f in [
        r"C:\Windows\System32\Sysprep\Panther\setuperr.log",
        r"C:\Windows\System32\Sysprep\Panther\setupact.log",
    ] {
        if let Some(stdout) = golden::win_guest_file(provider, vm, f).await {
            let lines: Vec<&str> = stdout.lines().collect();
            let tail = &lines[lines.len().saturating_sub(40)..];
            let _ = ctx.log(format!("--- {f} (last lines) ---")).await;
            for l in tail {
                let _ = ctx.log((*l).to_owned()).await;
            }
        }
    }
}

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

/// Windows has finished its own setup (`ImageState` is `IMAGE_STATE_COMPLETE`). An answer
/// without the value (older builds, the fake provider) counts as finished.
fn setup_finished(reg_query: &str) -> bool {
    !reg_query.contains("IMAGE_STATE_") || reg_query.contains("IMAGE_STATE_COMPLETE")
}

/// Linux has finished first-boot cloud-init setup (`cloud-init status` is no longer running
/// or waiting to start). An empty/unrecognized answer (fake provider) counts as finished.
fn linux_setup_finished(status_out: &str) -> bool {
    let lower = status_out.to_ascii_lowercase();
    !lower.contains("status: running") && !lower.contains("status: not started")
}

/// Runs in a Linux machine via QEMU Guest Agent right before flattening its disk into a
/// custom base image: resets cloud-init, machine IDs, netplan, SSH host keys, and ephemeral
/// Testlab staging directories so every clone gets its own identity while keeping installed
/// packages, files and settings, then flushes disks and powers off cleanly.
///
/// Pack-specific identity scrubbing runs beforehand via each installed pack's optional
/// `pre_image_generalize` hook (ADR-0008).
pub fn linux_generalize_script() -> String {
    format!(
        r"{LINUX_GENERALIZE_MARKER}
set -e
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
systemctl stop unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer 2>/dev/null || true
# Remove ephemeral Testlab pack staging directories.
rm -rf /var/tmp/testlab-run-* /var/tmp/testlab-out-* /var/tmp/testlab-logs-*
# Reset cloud-init so every clone runs fresh from its own NoCloud seed ISO
# (new instance-id, hostname, password, and SSH authorized keys).
cloud-init clean --logs --seed
rm -f /etc/netplan/50-cloud-init.yaml
# Reset systemd / D-Bus machine IDs so clones get unique machine IDs and DHCP leases.
: > /etc/machine-id
if [ -f /var/lib/dbus/machine-id ] && [ ! -L /var/lib/dbus/machine-id ]; then
    rm -f /var/lib/dbus/machine-id
fi
rm -f /var/lib/systemd/random-seed
# Remove SSH host keys so clones generate unique keys on first boot.
rm -f /etc/ssh/ssh_host_*
sync
# Power off cleanly once this guest-agent command has answered.
systemd-run --on-active=3 /bin/systemctl poweroff >/dev/null
echo generalized
"
    )
}

/// Runs in the machine: put this labd's clone first-boot files in place (the same ones a
/// catalog golden build bakes in), clear what blocks or confuses sysprep, start
/// `sysprep /generalize /oobe /shutdown`. Exit 4: updates wait for a restart.
pub fn sysprep_script() -> String {
    format!(
        r#"{SYSPREP_MARKER}
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Stop-Process -Name sysprep -Force -ErrorAction SilentlyContinue
foreach ($k in 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending',
               'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') {{
    if (Test-Path $k -ErrorAction SilentlyContinue) {{ 'Windows has updates waiting for a restart'; exit 4 }}
}}
# The clone first-boot files (see labd's golden build): sysprep's answer file, the script it
# runs early in each clone's first boot, and the script that grows C: at the end of setup.
try {{
    New-Item -ItemType Directory -Force -Path 'C:\Windows\Setup\Scripts' -ErrorAction Stop | Out-Null
    [IO.File]::WriteAllBytes('C:\Windows\System32\Sysprep\testlab-generalize.xml', [Convert]::FromBase64String('{generalize}'))
    [IO.File]::WriteAllBytes('C:\Windows\Setup\Scripts\testlab-specialize.ps1', [Convert]::FromBase64String('{bootstrap}'))
    [IO.File]::WriteAllBytes('C:\Windows\Setup\Scripts\testlab-grow-c.ps1', [Convert]::FromBase64String('{grow}'))
    $grow = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\Windows\Setup\Scripts\testlab-grow-c.ps1 > C:\Windows\Temp\testlab-clone.log 2>&1'
    Set-Content -Path 'C:\Windows\Setup\Scripts\SetupComplete.cmd' -Value $grow -Encoding Ascii -ErrorAction Stop
}} catch {{
    Write-Output "failed writing clone first-boot files: $($_.Exception.Message)"
    exit 5
}}
# Leftovers of this machine's own first boot.
Remove-Item -Force -ErrorAction SilentlyContinue -Path 'C:\Windows\Panther\unattend.xml', 'C:\Windows\Panther\autounattend.xml', 'C:\Windows\Panther\Unattend\*', 'C:\Windows\System32\Sysprep\unattend.xml'
Remove-ItemProperty -ErrorAction SilentlyContinue -Path 'HKLM:\SYSTEM\Setup' -Name UnattendFile
Remove-Item -Force -ErrorAction SilentlyContinue -Path 'C:\Windows\System32\Sysprep\Panther\setupact.log', 'C:\Windows\System32\Sysprep\Panther\setuperr.log'
# Sign everyone out: a Store app can't be removed for a signed-in user (it stays "pending
# removal" and sysprep still refuses it). The safety snapshot brings the session back.
try {{
    foreach ($line in @(query session 2>$null)) {{
        if ($line -match '\s(\d+)\s+(Active|Disc)') {{
            if ([int]$Matches[1] -gt 0) {{ logoff $Matches[1] 2>$null; "Signed out session $($Matches[1]) (Store apps can't be removed while it's signed in)" }}
        }}
    }}
}} catch {{}}
Start-Sleep -Seconds 10
# Store apps installed or updated for one user but not provisioned for all make sysprep fail.
# Get-AppxProvisionedPackage names bundles (..._neutral_~_..., with a bundle version such as
# Calculator 2021.x for package 11.x), which never equal an installed package's full name:
# comparing those flagged ~40 inbox apps (Notepad, Calculator, Terminal...) and removed them.
# AppxProvisioning.xml lists the provisioned packages' own full names.
$prov = @{{}}
$x = "$env:ProgramData\Microsoft\Windows\AppxProvisioning.xml"
try {{
    if (Test-Path $x -ErrorAction SilentlyContinue) {{ foreach ($p in ([xml](Get-Content -Raw $x)).AppxProvisionList.Provisioned.Package) {{ $prov[$p.FullName] = 1 }} }}
}} catch {{}}
Get-AppxProvisionedPackage -Online -ErrorAction SilentlyContinue | ForEach-Object {{ $prov["$($_.DisplayName)_$($_.Version)"] = 1 }}
Get-AppxPackage -AllUsers -ErrorAction SilentlyContinue | Where-Object {{
    -not $_.NonRemovable -and -not $_.IsFramework -and $_.SignatureKind -eq 'Store' -and
    -not $prov.ContainsKey($_.PackageFullName) -and -not $prov.ContainsKey("$($_.Name)_$($_.Version)")
}} | ForEach-Object {{
    try {{
        Remove-AppxPackage -Package $_.PackageFullName -AllUsers -ErrorAction Stop
        "Removed Store app $($_.Name) (installed for one user only; sysprep refuses those)"
    }} catch {{
        "Couldn't remove Store app $($_.Name): $($_.Exception.Message)"
    }}
}}
try {{
    Start-Process -FilePath 'C:\Windows\System32\Sysprep\sysprep.exe' -ArgumentList '/generalize', '/oobe', '/shutdown', '/quiet', '/mode:vm', '/unattend:C:\Windows\System32\Sysprep\testlab-generalize.xml' -ErrorAction Stop
}} catch {{
    Write-Output "failed to start sysprep.exe: $($_.Exception.Message)"
    exit 5
}}
'sysprep started'
"#,
        generalize = b64(seed::WIN_GENERALIZE_UNATTEND),
        bootstrap = b64(seed::WIN_SPECIALIZE_BOOTSTRAP),
        grow = b64(crate::guest::WINDOWS_EXPAND_DISK_SCRIPT),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_state() {
        assert!(setup_finished(""));
        assert!(setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_COMPLETE"
        ));
        assert!(!setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_UNDEPLOYABLE"
        ));
        assert!(!setup_finished(
            "    ImageState    REG_SZ    IMAGE_STATE_SPECIALIZE_RESEAL_TO_OOBE"
        ));
    }

    #[test]
    fn sysprep_log_failures() {
        assert_eq!(sysprep_failure_in(""), None);
        assert_eq!(
            sysprep_failure_in("2026-12-08 19:24:43, Info  SYSPRP Shutting down SysPrep log"),
            None
        );
        let log = "2026-12-08 19:24:43, Error                 SYSPRP Package Microsoft.RawImageExtension_2.5.24.0_x64__8wekyb3d8bbwe was installed for a user, but not provisioned for all users. This package will not function properly in the sysprep image.\n\
                   2026-12-08 19:24:43, Error      [0x0f0070] SYSPRP RunDlls:An error occurred while running registry sysprep DLLs, halting sysprep execution. dwRet = 0x3cf2";
        let why = sysprep_failure_in(log).unwrap();
        assert!(
            why.starts_with("Package Microsoft.RawImageExtension"),
            "{why}"
        );
    }

    #[test]
    fn names() {
        assert_eq!(
            validate_name("  Win11 + Office ").unwrap(),
            "Win11 + Office"
        );
        assert!(validate_name("").is_err());
        assert!(validate_name(&"x".repeat(65)).is_err());
        assert!(validate_name("a\nb").is_err());
        assert!(validate_description(&"d".repeat(501)).is_err());
    }

    #[test]
    fn sysprep_script_fits_one_command_line() {
        let s = sysprep_script();
        assert!(s.starts_with(SYSPREP_MARKER));
        assert!(s.contains("/generalize"));
        assert!(s.contains("testlab-grow-c.ps1"));
        assert!(s.contains(&b64(crate::guest::WINDOWS_EXPAND_DISK_SCRIPT)));
        // powershell -EncodedCommand: UTF-16LE + base64, under Windows' 32767-char limit.
        assert!(
            golden::encoded(&s).len() < 30_000,
            "{}",
            golden::encoded(&s).len()
        );
        assert!(
            s.contains("$ErrorActionPreference = 'Stop'"),
            "sysprep_script must enforce ErrorActionPreference = 'Stop'"
        );
        assert!(
            s.contains("-ErrorAction Stop") && s.contains("exit 5"),
            "sysprep_script must fail loudly (exit 5) on file-write or Start-Process errors"
        );
    }

    #[test]
    fn linux_setup_state() {
        assert!(linux_setup_finished(""));
        assert!(linux_setup_finished("status: done\n"));
        assert!(linux_setup_finished("status: degraded\n"));
        assert!(linux_setup_finished("status: disabled\n"));
        assert!(!linux_setup_finished("status: running\n"));
        assert!(!linux_setup_finished("status: not started\n"));
    }

    #[test]
    fn linux_generalize_script_resets_identity_and_shuts_down() {
        let s = linux_generalize_script();
        assert!(s.starts_with(LINUX_GENERALIZE_MARKER));
        for want in [
            "set -e",
            "rm -rf /var/tmp/testlab-run-* /var/tmp/testlab-out-* /var/tmp/testlab-logs-*",
            "cloud-init clean --logs --seed",
            ": > /etc/machine-id",
            "[ -f /var/lib/dbus/machine-id ] && [ ! -L /var/lib/dbus/machine-id ]",
            "rm -f /var/lib/dbus/machine-id",
            "rm -f /etc/ssh/ssh_host_*",
            "sync",
            "systemctl poweroff",
        ] {
            assert!(s.contains(want), "missing {want:?} in:\n{s}");
        }
    }

    #[tokio::test]
    async fn custom_image_persists_real_sha256_of_flattened_file() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let mut lib =
            crate::images::ImageLibrary::new(crate::catalog::Catalog::embedded().clone(), &data);
        lib.timeouts.poll = Duration::from_millis(10);
        let data_for_cfg = data.clone();
        let app = crate::test_support::test_app_custom(Arc::new(lib), move |c| {
            c.data_dir = data_for_cfg;
        })
        .await;
        let fs = Arc::new(crate::storage::fs::FakeFs::default());
        fs.mount("/", 1, "/dev/test", "8:1", 2 << 40, 1 << 40);
        fs.dir(&data.to_string_lossy());
        app.state.storage.replace_fs(fs);

        let (owner, _) = db::upsert_user(&app.state.db, "owner@test.local", "Owner")
            .await
            .unwrap();
        let backend_ref = "tl-sha-test";
        app.provider
            .create(&lab_core::CreateSpec {
                backend_name: backend_ref.to_owned(),
                os: OsFamily::Windows,
                os_variant: "win11-24h2".to_owned(),
                resources: lab_core::Resources {
                    vcpus: 2,
                    memory_mib: 4096,
                    disk_gib: 64,
                },
                base_image: None,
                install_media: vec![],
                network: "default".to_owned(),
                hardware: lab_core::MachineHardwareConfig::default(),
            })
            .await
            .unwrap();
        app.provider.start(backend_ref).await.unwrap();

        let now = db::now();
        let machine = Machine {
            id: Uuid::new_v4(),
            name: "sha-src".to_owned(),
            owner_id: owner.id,
            owner_login: owner.login.clone(),
            os: OsFamily::Windows,
            os_variant: "win11-24h2".to_owned(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: db::LOCAL_NODE_ID.to_owned(),
            node_name: "Local host".to_owned(),
            backend_ref: backend_ref.to_owned(),
            state: MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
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
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: vec![],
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
        db::insert_machine(&app.state.db, &machine).await.unwrap();

        let (img, job) = start(
            &app.state,
            &owner,
            machine,
            &MakeImageRequest {
                name: "Hashed Custom".to_owned(),
                description: "verifies sha256 persistence".to_owned(),
                mode: lab_core::MakeImageMode::Auto,
                required_node_labels: Vec::new(),
            },
        )
        .await
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let final_job = loop {
            let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
            if matches!(
                j.state,
                lab_core::JobState::Succeeded
                    | lab_core::JobState::Failed
                    | lab_core::JobState::Cancelled
            ) {
                break j;
            }
            assert!(Instant::now() < deadline, "make_image job timed out: {j:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            final_job.state,
            lab_core::JobState::Succeeded,
            "{final_job:?}"
        );

        let saved = store::get_image(&app.state.db, img.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.image.state, ImageState::Ready);
        let bytes = std::fs::read(&saved.image.path).unwrap();
        let expected_sha = hex::encode(Sha256::digest(&bytes));
        assert_eq!(saved.image.size_bytes, Some(bytes.len() as u64));
        assert_eq!(saved.image.sha256.as_deref(), Some(expected_sha.as_str()));
    }

    #[tokio::test]
    async fn custom_run_marks_image_failed_when_node_missing() {
        let app = crate::test_support::test_app().await;
        // Remove all compute nodes so `node_for_machine` fails at the start of `custom::run`.
        app.state.nodes.remove(db::LOCAL_NODE_ID);
        let (owner, _) = db::upsert_user(&app.state.db, "cust-fail@test.local", "CustFail")
            .await
            .unwrap();
        let now = db::now();
        let machine = Machine {
            id: Uuid::new_v4(),
            name: "offline-box".to_owned(),
            owner_id: owner.id,
            owner_login: owner.login.clone(),
            os: OsFamily::Windows,
            os_variant: "win11-24h2".to_owned(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: "node-gone".to_owned(),
            node_name: "Gone".to_owned(),
            backend_ref: "tl-gone".to_owned(),
            state: MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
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
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: vec![],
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
        db::insert_machine(&app.state.db, &machine).await.unwrap();

        let image_id = Uuid::new_v4();
        let pending = ImageRecord {
            image: Image {
                id: image_id,
                catalog_id: "win11-24h2".to_owned(),
                kind: ImageKind::Golden,
                name: "Pending Custom".to_owned(),
                path: String::new(),
                state: ImageState::Pending,
                size_bytes: None,
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: now,
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        };
        store::insert_image(&app.state.db, &pending).await.unwrap();

        let plan = Plan {
            image_id,
            name: "Pending Custom".to_owned(),
            m: machine.clone(),
            mode: ResolvedMode::Generalize,
            was_running: true,
            by: owner.clone(),
            dest: app.state.config.data_dir.join("images/golden/custom.qcow2"),
            timeouts: golden::BuildTimeouts::default(),
            ready_timeout: Duration::from_secs(10),
        };
        let st2 = app.state.clone();
        let job = app
            .state
            .jobs
            .submit_with_steps(
                JobKind::MakeImage,
                Some(machine.id),
                owner.id,
                "offline node test",
                make_steps_for(OsFamily::Windows),
                move |ctx| run(st2, ctx, plan),
            )
            .await
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let final_job = loop {
            let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
            if matches!(
                j.state,
                lab_core::JobState::Succeeded
                    | lab_core::JobState::Failed
                    | lab_core::JobState::Cancelled
            ) {
                break j;
            }
            assert!(Instant::now() < deadline, "job timed out: {j:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(final_job.state, lab_core::JobState::Failed);

        let img = store::get_image(&app.state.db, image_id)
            .await
            .unwrap()
            .expect("image row exists");
        assert_eq!(
            img.image.state,
            ImageState::Failed,
            "node_for_machine failure must mark custom image Failed instead of leaking Pending"
        );
    }

    #[tokio::test]
    async fn custom_run_aborts_promptly_when_cancelled_during_make() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let mut lib =
            crate::images::ImageLibrary::new(crate::catalog::Catalog::embedded().clone(), &data);
        // Set a very long poll interval so without `tokio::select!` on `token.cancelled()`,
        // cancellation would block for 60 seconds inside wait_windows_ready.
        lib.timeouts.poll = Duration::from_secs(60);
        let data_for_cfg = data.clone();
        let app = crate::test_support::test_app_custom(Arc::new(lib), move |c| {
            c.data_dir = data_for_cfg;
        })
        .await;
        let fs = Arc::new(crate::storage::fs::FakeFs::default());
        fs.mount("/", 1, "/dev/test", "8:1", 2 << 40, 1 << 40);
        fs.dir(&data.to_string_lossy());
        app.state.storage.replace_fs(fs);

        let (owner, _) = db::upsert_user(&app.state.db, "cancel@test.local", "Cancel")
            .await
            .unwrap();
        let backend_ref = "tl-cancel-custom";
        app.provider
            .create(&lab_core::CreateSpec {
                backend_name: backend_ref.to_owned(),
                os: OsFamily::Windows,
                os_variant: "win11-24h2".to_owned(),
                resources: lab_core::Resources {
                    vcpus: 2,
                    memory_mib: 4096,
                    disk_gib: 64,
                },
                base_image: None,
                install_media: vec![],
                network: "default".to_owned(),
                hardware: lab_core::MachineHardwareConfig::default(),
            })
            .await
            .unwrap();
        app.provider.start(backend_ref).await.unwrap();
        // Keep guest setup reporting "not complete" so wait_windows_ready sleeps on `poll`.
        *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
            Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: "    ImageState    REG_SZ    IMAGE_STATE_UNDEPLOYABLE".to_owned(),
                stderr: String::new(),
            })
        }));

        let now = db::now();
        let machine = Machine {
            id: Uuid::new_v4(),
            name: "cancel-src".to_owned(),
            owner_id: owner.id,
            owner_login: owner.login.clone(),
            os: OsFamily::Windows,
            os_variant: "win11-24h2".to_owned(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: db::LOCAL_NODE_ID.to_owned(),
            node_name: "Local host".to_owned(),
            backend_ref: backend_ref.to_owned(),
            state: MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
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
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: vec![],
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
        db::insert_machine(&app.state.db, &machine).await.unwrap();

        let (img, job) = start(
            &app.state,
            &owner,
            machine,
            &MakeImageRequest {
                name: "Cancelled Custom".to_owned(),
                description: "verifies prompt cancellation".to_owned(),
                mode: lab_core::MakeImageMode::Auto,
                required_node_labels: Vec::new(),
            },
        )
        .await
        .unwrap();

        // Wait until safety snapshot has been taken and job is waiting in step 2.
        let step_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
            if j.step_index.unwrap_or(0) >= 2 {
                break;
            }
            assert!(
                Instant::now() < step_deadline,
                "job did not reach step 2: {j:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let cancelled_at = Instant::now();
        assert_eq!(
            app.state.jobs.cancel(job.id),
            crate::jobs::CancelOutcome::Cancelled
        );

        let cancel_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
            if matches!(
                j.state,
                lab_core::JobState::Cancelled | lab_core::JobState::Failed
            ) {
                break;
            }
            assert!(
                Instant::now() < cancel_deadline,
                "cancellation did not abort promptly: {j:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(5),
            "cancel must abort immediately instead of waiting out 60s poll"
        );
        // After clean revert on cancel, pending custom image row is deleted.
        assert!(
            store::get_image(&app.state.db, img.id)
                .await
                .unwrap()
                .is_none(),
            "cancelled custom image should be cleaned up after revert"
        );
    }

    #[test]
    fn format_duration_renders_seconds_and_minutes() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m");
        assert_eq!(format_duration(Duration::from_millis(125_180)), "2m 5s");
        assert_eq!(format_duration(Duration::from_secs(3661)), "61m 1s");
    }
}
