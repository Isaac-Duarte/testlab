//! Archiving machines and backing up golden images (WP-18).
//!
//! **Archive** (owner or admin): stop the machine, write a self-contained copy into
//! `<archive_dir>/machines/<name>-<id>-<time>/` (its disks flattened and compressed, so the
//! golden image isn't needed, plus `manifest.json`: name, owner, OS, size, the snapshots it
//! had, the guest login sealed as in the database, and the backend definition), then remove
//! the VM and its disk. The machine stays listed as `archived`: no RAM, not counted in the
//! disk quota. **Restore** copies it back (re-linked to its golden image when that still
//! exists), defines it again, optionally starts it, and removes the archive copy.
//!
//! **Golden-image backups** (admins): copy a ready golden image into
//! `<archive_dir>/images/<catalog>-<time>/` with a manifest; restoring puts it back into the
//! library under the same id, so machines (and archives) made from it find it again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    Image, ImageBackup, ImageKind, ImageState, Job, JobKind, LabError, LabResult, Machine,
    MachineArchive, MachineExport, MachineState, Provider, RestoreImageRequest,
    RestoreMachineRequest, StorageKind,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::machines::{
    FORCE_STOP_HINT, audit, check_disk_quota, check_running_quota, emit_machine, load_manageable,
    provider_for, refresh_state, set_state,
};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::images::download::human_bytes;
use crate::images::store as image_store;
use crate::jobs::JobCtx;
use crate::state::AppState;

pub const MANIFEST: &str = "manifest.json";
const FORMAT: u32 = 1;

/// `manifest.json` of a machine archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineManifest {
    pub format: u32,
    pub kind: String,
    pub machine: Machine,
    /// The guest's login, exactly as the database keeps it (password sealed with labd's key,
    /// bound to the machine id).
    pub guest: Option<serde_json::Value>,
    pub snapshots: Vec<lab_core::Snapshot>,
    pub export: MachineExport,
    /// The golden image it was a linked clone of (restore re-links when it still exists).
    pub golden: Option<Image>,
    /// Bytes a flattened, uncompressed copy needs (what a restore without the golden
    /// image writes).
    pub flat_bytes: u64,
    /// Bytes its own disk took before archiving (a linked clone's overlay).
    pub overlay_bytes: Option<u64>,
    #[serde(with = "time::serde::rfc3339")]
    pub archived_at: time::OffsetDateTime,
    pub archived_by: String,
}

/// `manifest.json` of a golden-image backup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageManifest {
    pub format: u32,
    pub kind: String,
    pub image: Image,
    pub file: String,
    pub source_url: Option<String>,
    pub built_from: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: time::OffsetDateTime,
}

fn slug(s: &str) -> String {
    let c: String = s
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    c.trim_matches('-').to_owned()
}

fn stamp() -> String {
    db::fmt_ts(db::now())[..19]
        .replace([':', '-'], "")
        .replace('T', "-")
}

fn io_err(what: &str, path: &Path, e: std::io::Error) -> LabError {
    LabError::backend(format!("can't {what} {}: {e}", path.display()), None)
}

async fn write_json<T: Serialize>(path: &Path, v: &T) -> LabResult<()> {
    let text = serde_json::to_string_pretty(v).map_err(crate::error::internal)?;
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, text)
        .await
        .map_err(|e| io_err("write", &tmp, e))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| io_err("write", path, e))
}

async fn dir_size(dir: &Path) -> u64 {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::storage::copy::walk(&dir, &|_| true)
            .map(|e| crate::storage::copy::allocated(&e))
            .unwrap_or(0)
    })
    .await
    .unwrap_or(0)
}

/// Remove a folder only if it's inside `root` (never anything else on the host).
async fn remove_inside(root: &Path, dir: &Path) -> LabResult<()> {
    let (Ok(r), Ok(d)) = (root.canonicalize(), dir.canonicalize()) else {
        return Ok(());
    };
    if d == r || !d.starts_with(&r) {
        tracing::warn!(dir = %dir.display(), "not removing a folder outside the archive");
        return Ok(());
    }
    tokio::fs::remove_dir_all(&d)
        .await
        .map_err(|e| io_err("remove", &d, e))
}

/// 0..1 progress of step `step` (of `count`) from a provider callback to the job, as
/// overall progress, throttled to about once a second. Call [`Reporting::finish`] once the
/// provider call returns, before the job moves on: a progress write still pending (it
/// waits up to a second) would otherwise land later and put the job back on this step, or
/// mark a finished job running again.
pub(crate) fn reporter(
    ctx: &JobCtx,
    step: usize,
    count: usize,
) -> (impl Fn(f32) + Send + Sync + 'static, Reporting) {
    let (tx, mut rx) = tokio::sync::watch::channel(0f32);
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let ctx = ctx.clone();
    let label = ctx.step_label(step);
    let task = tokio::spawn(async move {
        // The message shows the percentage each second; the log gets a line per 10%.
        let mut logged = 0u32;
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => return,
                r = rx.changed() => if r.is_err() {
                    // The callback is gone; wait to be told to stop.
                    let _ = (&mut stopped).await;
                    return;
                },
            }
            let p = *rx.borrow_and_update();
            let p = p.clamp(0.0, 1.0);
            let overall = (step as f32 + p) / count.max(1) as f32;
            let pct = (p * 100.0).floor() as u32;
            let _ = ctx
                .update_quiet(format!("{label} ({pct}%)"), Some(overall))
                .await;
            if pct / 10 > logged / 10 {
                logged = pct;
                let _ = ctx.log(format!("{label}: {pct}%")).await;
            }
            tokio::select! {
                _ = &mut stopped => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });
    let report = move |p| {
        let _ = tx.send(p);
    };
    (report, Reporting { stop, task })
}

/// The progress writer of a [`reporter`].
pub(crate) struct Reporting {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Reporting {
    /// Stop writing progress, and wait until a write in flight is done.
    pub(crate) async fn finish(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

// ------------------------------------------------------------ archive ---

const ARCHIVE_STEPS: [&str; 4] = [
    "Stopping it",
    "Copying its disks into the archive",
    "Writing the archive's manifest",
    "Removing the machine's disk from the host",
];

/// Archive a machine: stop it, copy it into the archive (self-contained, compressed), then
/// remove its VM and disk. It stays listed as archived until restored or deleted.
#[utoipa::path(post, path = "/api/machines/{id}/archive", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    responses((status = 202, body = Job),
        (status = 409, body = lab_core::ApiError, description = "Busy, already archived, archive drive missing or too full")))]
pub async fn archive_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let m = load_manageable(&st, &user, id, "archive this machine").await?;
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is already archived", m.name),
            Some("Restore it to use it again."),
        )
        .into());
    }
    if m.imported {
        return Err(LabError::forbidden("Imported machines can't be archived", None).into());
    }
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::conflict(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        )
        .into());
    }
    st.jobs.ensure_idle(id)?;
    let provider = provider_for(&st, &m.provider)?;
    let admin = user.is_admin();
    let root = st.storage.require_as(StorageKind::Archive, admin)?;
    // Room for a flattened copy (compression usually saves a third or more, so this is
    // the most it can take).
    let need = provider.export_size(&m.backend_ref).await?;
    st.storage.require_space_as(
        StorageKind::Archive,
        need,
        &format!("Archiving {}", m.name),
        admin,
    )?;
    let dir = root.join("machines").join(format!(
        "{}-{}-{}",
        slug(&m.name),
        &id.simple().to_string()[..8],
        stamp()
    ));
    audit(
        &st,
        &user,
        "machine.archive",
        &m,
        serde_json::json!({ "path": dir.to_string_lossy() }),
    )
    .await?;
    let (st2, m2, by) = (st.clone(), m.clone(), user.0.login.clone());
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::ArchiveMachine,
            Some(id),
            user.0.id,
            format!("Waiting to archive {}", m.name),
            ARCHIVE_STEPS.iter().map(|s| (*s).to_owned()).collect(),
            move |ctx| run_archive(st2, ctx, m2, provider, dir, need, by),
        )
        .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

async fn run_archive(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    provider: Arc<dyn Provider>,
    dir: PathBuf,
    flat_bytes: u64,
    by: String,
) -> LabResult<()> {
    // 1. Stop it (gracefully; a machine that won't shut down needs Force stop first).
    ctx.step(0, None).await?;
    let state = provider.state(&m.backend_ref).await?;
    if state != MachineState::Stopped {
        set_state(&st, m.id, MachineState::Stopping, m.ip_address.as_deref()).await?;
        let limit = Duration::from_secs(st.config.stop_timeout_secs);
        let r = match tokio::time::timeout(limit, provider.stop(&m.backend_ref, false)).await {
            Ok(r) => r,
            Err(_) => Err(LabError::conflict(
                format!("{} didn't shut down within {}s", m.name, limit.as_secs()),
                Some(&format!("{FORCE_STOP_HINT} Then archive it again.")),
            )),
        };
        let now = refresh_state(&st, &provider, &m, MachineState::Unknown).await?;
        r?;
        if now.state != MachineState::Stopped {
            return Err(LabError::conflict(
                format!("{} didn't stop", m.name),
                Some(&format!("{FORCE_STOP_HINT} Then archive it again.")),
            ));
        }
    }
    let snapshots = provider.snapshots(&m.backend_ref).await.unwrap_or_default();

    // 2. Copy (into `<dir>.part`, renamed when complete).
    ctx.step(1, None).await?;
    let part = dir.with_extension("part");
    let (report, reporting) = reporter(&ctx, 1, ARCHIVE_STEPS.len());
    let exported = provider.export(&m.backend_ref, &part, &report).await;
    reporting.finish().await;
    let export = match exported {
        Ok(e) => e,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&part).await;
            return Err(e);
        }
    };

    // 3. Manifest, then the folder gets its final name.
    ctx.step(2, None).await?;
    let guest = image_store::get_guest_raw(&st.db, m.id).await?;
    let golden = match guest
        .as_ref()
        .and_then(|g| g.get("image_id"))
        .and_then(|i| i.as_str())
        .and_then(|i| i.parse::<Uuid>().ok())
    {
        Some(gid) => image_store::get_image(&st.db, gid).await?.map(|r| r.image),
        None => None,
    };
    let manifest = MachineManifest {
        format: FORMAT,
        kind: "testlab-machine-archive".into(),
        machine: m.clone(),
        guest,
        snapshots: snapshots.clone(),
        export,
        golden,
        flat_bytes,
        overlay_bytes: m.disk_used_gib.map(|g| (g * (1u64 << 30) as f64) as u64),
        archived_at: db::now(),
        archived_by: by,
    };
    let finish = async {
        write_json(&part.join(MANIFEST), &manifest).await?;
        tokio::fs::rename(&part, &dir)
            .await
            .map_err(|e| io_err("finish", &dir, e))
    };
    if let Err(e) = finish.await {
        let _ = tokio::fs::remove_dir_all(&part).await;
        return Err(e);
    }

    // 4. Remove the VM and its disk (the TPM state stays for the restore).
    ctx.step(3, None).await?;
    if let Err(e) = provider.remove_exported(&m.backend_ref).await {
        // The machine is still whole: drop the copy so there's one truth.
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let _ = refresh_state(&st, &provider, &m, MachineState::Stopped).await;
        return Err(e);
    }
    let size = dir_size(&dir).await;
    db::set_archive(
        &st.db,
        m.id,
        &MachineArchive {
            path: dir.to_string_lossy().into_owned(),
            size_bytes: size,
            archived_at: manifest.archived_at,
            snapshots: snapshots.iter().map(|s| s.name.clone()).collect(),
        },
    )
    .await?;
    emit_machine(&st, m.id).await?;
    ctx.update(
        format!("{} is archived ({})", m.name, human_bytes(size)),
        Some(1.0),
    )
    .await
}

/// Read and check an archived machine's manifest.
pub async fn read_manifest(dir: &Path) -> LabResult<MachineManifest> {
    let p = dir.join(MANIFEST);
    let text = tokio::fs::read_to_string(&p).await.map_err(|e| {
        LabError::conflict(
            format!(
                "the archive's manifest can't be read ({}): {e}",
                p.display()
            ),
            Some("Check that the archive folder is still there and readable."),
        )
    })?;
    let m: MachineManifest = serde_json::from_str(&text)
        .map_err(|e| LabError::conflict(format!("the archive's manifest is damaged: {e}"), None))?;
    if m.format != FORMAT {
        return Err(LabError::conflict(
            format!(
                "this archive has format {}, which this Testlab can't read",
                m.format
            ),
            Some("Upgrade Testlab."),
        ));
    }
    Ok(m)
}

// ------------------------------------------------------------ restore ---

/// Put an archived machine back: copy it to the data disk, define it, and start it if asked.
/// The archive copy is removed once it's back.
#[utoipa::path(post, path = "/api/machines/{id}/restore", tag = "machines",
    params(("id" = Uuid, Path, description = "Machine id")),
    request_body(content = Option<RestoreMachineRequest>, description = "Optional"),
    responses((status = 202, body = Job),
        (status = 409, body = lab_core::ApiError, description = "Not archived, archive drive missing, no room, or over quota")))]
pub async fn restore_machine(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let req: RestoreMachineRequest = if body.iter().all(u8::is_ascii_whitespace) {
        RestoreMachineRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            LabError::invalid(
                format!("Invalid request body: {e}"),
                Some("Send {\"start\": true|false}."),
            )
        })?
    };
    let m = load_manageable(&st, &user, id, "restore this machine").await?;
    let Some(archive) = m
        .archive
        .clone()
        .filter(|_| m.state == MachineState::Archived)
    else {
        return Err(LabError::conflict(format!("{} isn't archived", m.name), None).into());
    };
    st.jobs.ensure_idle(id)?;
    let provider = provider_for(&st, &m.provider)?;
    let dir = PathBuf::from(&archive.path);
    st.storage.require_readable_as(&dir, user.is_admin())?;
    let manifest = read_manifest(&dir).await?;
    // Quotas: it counts against the owner's disk quota again (and running ones if started).
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned: Vec<Machine> = db::list_owned_machines(&st.db, owner.id)
        .await?
        .into_iter()
        .filter(|o| o.id != id)
        .collect();
    check_disk_quota(&owner, &user, &owned, &m.resources)?;
    let start = req.start.unwrap_or(false);
    if start {
        check_running_quota(&owner, &user, &owned, Some(id), &m.resources)?;
        super::machines::admit(&st, m.resources.memory_mib, Some(id)).await?;
    }
    // Room on the data disk: relinked to its golden image it only needs its own changes,
    // otherwise the whole flattened disk.
    let golden = manifest
        .export
        .base_image
        .clone()
        .filter(|b| Path::new(b).is_file());
    let need = match (&golden, manifest.overlay_bytes) {
        (Some(_), Some(o)) => o + crate::storage::CLONE_NEED_BYTES,
        _ => manifest.flat_bytes,
    };
    st.storage.require_space_as(
        StorageKind::Data,
        need,
        &format!("Restoring {}", m.name),
        user.is_admin(),
    )?;
    audit(
        &st,
        &user,
        "machine.restore",
        &m,
        serde_json::json!({ "start": start }),
    )
    .await?;
    let mut steps = vec![
        "Copying its disks back".to_owned(),
        "Setting the machine up again".to_owned(),
    ];
    if start {
        steps.push("Starting it".to_owned());
    }
    let (st2, m2) = (st.clone(), m.clone());
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::RestoreMachine,
            Some(id),
            user.0.id,
            format!("Waiting to restore {}", m.name),
            steps,
            move |ctx| run_restore(st2, ctx, m2, provider, dir, manifest, golden, start),
        )
        .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[allow(clippy::too_many_arguments)]
async fn run_restore(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    provider: Arc<dyn Provider>,
    dir: PathBuf,
    manifest: MachineManifest,
    golden: Option<String>,
    start: bool,
) -> LabResult<()> {
    ctx.step(0, Some(0.0)).await?;
    if golden.is_none() && manifest.export.base_image.is_some() {
        ctx.log(
            "Its golden image is gone, so it comes back as a full copy (no base image needed).",
        )
        .await?;
    }
    let (report, reporting) = reporter(&ctx, 0, if start { 3 } else { 2 });
    let imported = provider
        .import_export(&dir, &manifest.export, golden.as_deref(), &report)
        .await;
    reporting.finish().await;
    let backend_ref = imported?;
    ctx.step(1, None).await?;
    if backend_ref != m.backend_ref {
        db::set_machine_backend_ref(&st.db, m.id, &backend_ref).await?;
    }
    db::clear_archive(&st.db, m.id, &MachineState::Stopped).await?;
    let mut done = format!("{} is back", m.name);
    if start {
        ctx.step(2, None).await?;
        set_state(&st, m.id, MachineState::Starting, None).await?;
        match provider.start(&backend_ref).await {
            Ok(()) => {
                refresh_state(&st, &provider, &m, MachineState::Running).await?;
                done = format!("{} is back and running", m.name);
            }
            Err(e) => {
                refresh_state(&st, &provider, &m, MachineState::Stopped).await?;
                ctx.log(format!("It's back, but starting it failed: {e}"))
                    .await?;
                done = format!("{} is back (it didn't start: {e})", m.name);
            }
        }
    } else {
        emit_machine(&st, m.id).await?;
    }
    // WP-15: the archived definition has the network it was archived with.
    crate::netcond::after_boot(&st, m.id, Some(&ctx), true).await;
    let root = st.storage.path(StorageKind::Archive).to_owned();
    if let Err(e) = remove_inside(&root, &dir).await {
        ctx.log(format!(
            "The archive copy couldn't be removed ({e}); delete {} manually.",
            dir.display()
        ))
        .await?;
    }
    ctx.update(done, Some(1.0)).await
}

/// Deleting an archived machine: forget host-side state its archive kept, then remove the
/// archive folder (only inside the archive). Called by the delete job.
pub async fn discard_archive(
    st: &AppState,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<()> {
    let Some(a) = &m.archive else { return Ok(()) };
    let dir = PathBuf::from(&a.path);
    if let Ok(man) = read_manifest(&dir).await
        && let Err(e) = provider.discard_export(&man.export).await
    {
        tracing::warn!(machine = %m.name, error = %e, "couldn't clean up the archived machine's TPM state");
    }
    remove_inside(st.storage.path(StorageKind::Archive), &dir).await
}

// ------------------------------------------------------ image backups ---

/// Admins: copy a ready golden image into the archive (`labctl image backup`).
#[utoipa::path(post, path = "/api/images/{id}/backup", tag = "images",
    params(("id" = Uuid, Path, description = "Image id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn backup_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_admin()?;
    let rec = image_store::get_image(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That image"))?;
    let img = rec.image.clone();
    if img.kind != ImageKind::Golden || img.state != ImageState::Ready {
        return Err(LabError::invalid(
            format!("{} isn't a ready golden image", img.name),
            Some("Only golden images (what machines are cloned from) are backed up; installers can be downloaded again."),
        )
        .into());
    }
    let src = PathBuf::from(&img.path);
    let root = st.storage.require(StorageKind::Archive)?;
    let size = tokio::fs::metadata(&src)
        .await
        .map_err(|e| io_err("read", &src, e))?
        .len();
    st.storage.require_space(
        StorageKind::Archive,
        size,
        &format!("Backing up {}", img.name),
    )?;
    let dir = root
        .join("images")
        .join(format!("{}-{}", slug(&img.catalog_id), stamp()));
    db::audit(
        &st.db,
        Some(&user.0),
        "image.backup",
        "image",
        Some(id.to_string()),
        serde_json::json!({ "name": img.name, "path": dir.to_string_lossy() }),
    )
    .await?;
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::BackupImage,
            None,
            user.0.id,
            format!("Waiting to back up {}", img.name),
            vec!["Copying the image".into(), "Checking the copy".into()],
            move |ctx| async move {
                let file = src
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "golden.qcow2".into());
                let part = dir.with_extension("part");
                let r = copy_and_check(&ctx, &src, &part.join(&file), img.sha256.as_deref(), size)
                    .await;
                let r = match r {
                    Ok(()) => {
                        write_json(
                            &part.join(MANIFEST),
                            &ImageManifest {
                                format: FORMAT,
                                kind: "testlab-image-backup".into(),
                                image: img.clone(),
                                file,
                                source_url: rec.source_url.clone(),
                                built_from: rec.built_from,
                                created_at: db::now(),
                            },
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                let r = match r {
                    Ok(()) => tokio::fs::rename(&part, &dir)
                        .await
                        .map_err(|e| io_err("finish", &dir, e)),
                    Err(e) => Err(e),
                };
                if r.is_err() {
                    let _ = tokio::fs::remove_dir_all(&part).await;
                }
                r?;
                ctx.update(
                    format!("Backed up {} to {}", img.name, dir.display()),
                    Some(1.0),
                )
                .await
            },
        )
        .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Copy `src` → `dest` (sparse), then check its SHA-256 against `expected` (if known).
async fn copy_and_check(
    ctx: &JobCtx,
    src: &Path,
    dest: &Path,
    expected: Option<&str>,
    size: u64,
) -> LabResult<()> {
    if let Some(d) = dest.parent() {
        tokio::fs::create_dir_all(d)
            .await
            .map_err(|e| io_err("create", d, e))?;
    }
    ctx.step(0, Some(0.0)).await?;
    let (report, reporting) = reporter(ctx, 0, 2);
    let (s, d) = (src.to_owned(), dest.to_owned());
    let copied = tokio::task::spawn_blocking(move || {
        crate::storage::copy::copy_sparse(&s, &d, &mut |n| {
            report(n as f32 / size.max(1) as f32);
        })
    })
    .await;
    reporting.finish().await;
    copied
        .map_err(crate::error::internal)?
        .map_err(|e| io_err("copy to", dest, e))?;
    ctx.step(1, Some(0.5)).await?;
    let (_, got) = crate::images::download::hash_file(Some(ctx), dest, "the copy").await?;
    if let Some(exp) = expected
        && !exp.eq_ignore_ascii_case(&got)
    {
        let _ = tokio::fs::remove_file(dest).await;
        return Err(LabError::backend(
            format!(
                "the copy of {} doesn't match the original (SHA-256)",
                src.display()
            ),
            Some("The disk may be failing. Run `labctl doctor` and try again."),
        ));
    }
    Ok(())
}

async fn list_backups_in(root: &Path) -> Vec<ImageBackup> {
    let mut out = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(root.join("images")).await else {
        return out;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let dir = e.path();
        let Ok(text) = tokio::fs::read_to_string(dir.join(MANIFEST)).await else {
            continue;
        };
        let Ok(m) = serde_json::from_str::<ImageManifest>(&text) else {
            continue;
        };
        out.push(ImageBackup {
            path: dir.to_string_lossy().into_owned(),
            image_id: m.image.id,
            catalog_id: m.image.catalog_id,
            name: m.image.name,
            size_bytes: m.image.size_bytes.unwrap_or(0),
            sha256: m.image.sha256,
            created_at: m.created_at,
        });
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    out
}

/// Admins: golden-image backups in the archive, newest first.
#[utoipa::path(get, path = "/api/images/backups", tag = "images",
    responses((status = 200, body = Vec<ImageBackup>), (status = 409, body = lab_core::ApiError)))]
pub async fn list_backups(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<ImageBackup>>> {
    user.require_admin()?;
    let root = st.storage.require(StorageKind::Archive)?;
    Ok(ApiJson(list_backups_in(&root).await))
}

/// Admins: copy a golden-image backup back into the library (same image id).
#[utoipa::path(post, path = "/api/images/restore", tag = "images",
    request_body = RestoreImageRequest,
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError)))]
pub async fn restore_image(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<RestoreImageRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_admin()?;
    let root = st.storage.require(StorageKind::Archive)?;
    let dir = PathBuf::from(&req.path);
    let inside = dir
        .canonicalize()
        .ok()
        .zip(root.join("images").canonicalize().ok())
        .is_some_and(|(d, r)| d.starts_with(&r) && d != r);
    if !inside {
        return Err(LabError::invalid(
            format!("{} isn't a backup in the archive", req.path),
            Some("Pick one from `labctl image backups`."),
        )
        .into());
    }
    let text = tokio::fs::read_to_string(dir.join(MANIFEST))
        .await
        .map_err(|e| {
            LabError::invalid(format!("{} has no readable manifest: {e}", req.path), None)
        })?;
    let man: ImageManifest = serde_json::from_str(&text)
        .map_err(|e| LabError::invalid(format!("the backup's manifest is damaged: {e}"), None))?;
    if image_store::get_image(&st.db, man.image.id)
        .await?
        .is_some()
    {
        return Err(LabError::conflict(
            format!("{} is still in the library", man.image.name),
            Some("Nothing to restore: the image exists. Delete it first if you want the backup instead."),
        )
        .into());
    }
    let src = dir.join(&man.file);
    if man.file.contains('/') || !src.is_file() {
        return Err(
            LabError::invalid(format!("{} is missing from the backup", man.file), None).into(),
        );
    }
    let golden_dir = st
        .storage
        .require(StorageKind::Data)?
        .join("images")
        .join("golden");
    let dest = golden_dir.join(&man.file);
    if dest.exists() {
        return Err(LabError::conflict(
            format!("{} already exists", dest.display()),
            Some("Another image has that file name; remove it first."),
        )
        .into());
    }
    let size = tokio::fs::metadata(&src)
        .await
        .map_err(|e| io_err("read", &src, e))?
        .len();
    st.storage.require_space(
        StorageKind::Data,
        size,
        &format!("Restoring {}", man.image.name),
    )?;
    db::audit(
        &st.db,
        Some(&user.0),
        "image.restore",
        "image",
        Some(man.image.id.to_string()),
        serde_json::json!({ "name": man.image.name, "from": req.path }),
    )
    .await?;
    let st2 = st.clone();
    let job = st
        .jobs
        .submit_with_steps(
            JobKind::RestoreImage,
            None,
            user.0.id,
            format!("Waiting to restore {}", man.image.name),
            vec!["Copying the image".into(), "Checking the copy".into()],
            move |ctx| async move {
                let part = dest.with_extension("qcow2.part");
                let _ = tokio::fs::remove_file(&part).await;
                copy_and_check(&ctx, &src, &part, man.image.sha256.as_deref(), size).await?;
                tokio::fs::rename(&part, &dest)
                    .await
                    .map_err(|e| io_err("finish", &dest, e))?;
                crate::images::golden::make_read_only(&dest).await?;
                let mut image = man.image.clone();
                image.path = dest.to_string_lossy().into_owned();
                image.state = ImageState::Ready;
                image.job_id = None;
                image.error = None;
                image.managed = true;
                image_store::insert_image(
                    &st2.db,
                    &image_store::ImageRecord {
                        image,
                        source_url: man.source_url.clone(),
                        built_from: man.built_from,
                    },
                )
                .await?;
                ctx.update(
                    format!("{} is back in the library", man.image.name),
                    Some(1.0),
                )
                .await
            },
        )
        .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("My Box #1"), "my-box--1");
        assert_eq!(stamp().len(), 15);
    }
}
