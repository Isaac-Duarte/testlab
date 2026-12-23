//! Machine archiving, archive restoration, and golden-image backup/restore services.
//!
//! **Archive** (owner or admin): stops the machine, writes a self-contained copy into
//! `<archive_dir>/machines/<name>-<id>-<time>/` with `manifest.json`, then removes the VM
//! and its disk while keeping the row listed as `archived`.
//! **Restore**: copies it back (re-linking to its golden image when still present), defines
//! it again, optionally starts it, and removes the archive copy.
//! **Golden-image backups** (admins): copy a ready golden image into
//! `<archive_dir>/images/<catalog>-<time>/` with a manifest, and restore under the same id.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    Image, ImageBackup, ImageKind, ImageState, Job, JobKind, LabError, LabResult, Machine,
    MachineArchive, MachineExport, MachineState, Provider, RestoreImageRequest,
    RestoreMachineRequest, StorageKind,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::images::download::human_bytes;
use crate::images::store as image_store;
use crate::jobs::JobCtx;
use crate::services::machines::{
    FORCE_STOP_HINT, audit, check_disk_quota, check_running_quota, emit_machine, load_manageable,
    node_for_machine, node_for_provider, refresh_state, set_state,
};
use crate::state::AppState;

/// Filename of the archive and image-backup JSON manifest.
pub const MANIFEST: &str = "manifest.json";
const FORMAT: u32 = 1;

/// `manifest.json` stored inside a machine archive directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineManifest {
    pub format: u32,
    pub kind: String,
    pub machine: Machine,
    /// The guest's login exactly as stored in PostgreSQL (password sealed with labd's key,
    /// bound to the machine id).
    pub guest: Option<serde_json::Value>,
    pub snapshots: Vec<lab_core::Snapshot>,
    pub export: MachineExport,
    /// The golden image it was a linked clone of (restore re-links when still present).
    pub golden: Option<Image>,
    /// Bytes a flattened, uncompressed copy requires.
    pub flat_bytes: u64,
    /// Bytes the machine's overlay disk consumed before archiving.
    pub overlay_bytes: Option<u64>,
    #[serde(with = "time::serde::rfc3339")]
    pub archived_at: time::OffsetDateTime,
    pub archived_by: String,
    /// Object key in `ArtifactStore` (e.g. `archives/<id>.tar`) for cross-node tar archives (§6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_object_key: Option<String>,
    /// Lowercase hex SHA-256 of the cross-node `.tar` archive bundle (§6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_sha256: Option<String>,
    /// Byte length of the cross-node `.tar` archive bundle (§6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_size_bytes: Option<u64>,
}

/// `manifest.json` stored inside a golden-image backup directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageManifest {
    pub format: u32,
    pub kind: String,
    pub image: Image,
    pub file: String,
    pub source_url: Option<String>,
    pub built_from: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub built_from_ids: Vec<Uuid>,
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

fn io_err(what: &str, path: &Path, e: &std::io::Error) -> LabError {
    LabError::backend(format!("can't {what} {}: {e}", path.display()), None)
}

async fn write_json<T: Serialize>(path: &Path, v: &T) -> LabResult<()> {
    let text = serde_json::to_string_pretty(v).map_err(crate::error::internal)?;
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, text)
        .await
        .map_err(|e| io_err("write", &tmp, &e))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| io_err("write", path, &e))
}

async fn dir_size(dir: &Path) -> u64 {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || crate::storage::copy::allocated_dir_size(&dir))
        .await
        .unwrap_or(0)
}

/// Remove a folder only if its canonical path sits strictly inside `root`.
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
        .map_err(|e| io_err("remove", &d, &e))
}

/// Forward `0..=1` progress of step `step` (of `count`) from a synchronous provider callback
/// into `ctx`, throttled to roughly once per second.
///
/// Call [`Reporting::finish`] once the provider call returns so no trailing throttled update
/// overwrites a subsequent step or finished job state.
pub fn reporter(
    ctx: &JobCtx,
    step: usize,
    count: usize,
) -> (impl Fn(f32) + Send + Sync + 'static, Reporting) {
    let (tx, mut rx) = tokio::sync::watch::channel(0f32);
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let ctx = ctx.clone();
    let label = ctx.step_label(step);
    let task = tokio::spawn(async move {
        let mut logged = 0u32;
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => return,
                r = rx.changed() => if r.is_err() {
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
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });
    let report = move |p| {
        let _ = tx.send(p);
    };
    (report, Reporting { stop, task })
}

/// Handle for the background progress writer started by [`reporter`].
pub struct Reporting {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Reporting {
    /// Stop emitting progress updates and wait until any in-flight write completes.
    pub async fn finish(self) {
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

/// Strictly validate a single backup filename from `manifest.json` (`man.file`), rejecting
/// empty names, path separators, traversal (`..`), drive colons (`:`), and control characters.
fn validate_backup_file_name(file: &str) -> LabResult<()> {
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || file.contains(':')
        || file.chars().any(char::is_control)
    {
        return Err(LabError::invalid(
            format!("Invalid backup file name {file:?}"),
            None,
        ));
    }
    let mut comps = Path::new(file).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(LabError::invalid(
            format!("Invalid backup file name {file:?}"),
            None,
        )),
    }
}

pub async fn archive_machine(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    user.require_human_session()?;
    let m = load_manageable(st, user, id, "archive this machine").await?;
    if m.state == MachineState::Archived {
        return Err(LabError::conflict(
            format!("{} is already archived", m.name),
            Some("Restore it to use it again."),
        ));
    }
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be archived",
            None,
        ));
    }
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::conflict(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        ));
    }
    if m.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some(
                "Resume and stop it, or use Force stop to discard its saved state before archiving.",
            ),
        ));
    }
    st.jobs.ensure_idle(id)?;
    let node = node_for_machine(st, &m).await?;
    let provider = node.provider();
    let admin = user.is_operator_or_admin();
    let root = st.storage.require_as(StorageKind::Archive, admin)?;
    let need = provider
        .require_archive()?
        .export_size(&m.backend_ref)
        .await?;
    if st.artifacts.backend() == crate::config::ArtifactBackend::LocalFs {
        st.storage.require_space_as(
            StorageKind::Archive,
            need,
            &format!("Archiving {}", m.name),
            admin,
        )?;
    }
    let archive_slug = format!(
        "{}-{}-{}",
        slug(&m.name),
        &id.simple().to_string()[..8],
        stamp()
    );
    let dir = root.join("machines").join(&archive_slug);
    audit(
        st,
        user,
        "machine.archive",
        &m,
        serde_json::json!({ "path": dir.to_string_lossy() }),
    )
    .await?;
    let (st2, m2, by) = (st.clone(), m.clone(), user.0.login.clone());
    st.jobs
        .submit_with_steps(
            JobKind::ArchiveMachine,
            Some(id),
            user.0.id,
            format!("Waiting to archive {}", m.name),
            ARCHIVE_STEPS.iter().map(|s| (*s).to_owned()).collect(),
            move |ctx| run_archive(st2, ctx, m2, node, provider, dir, archive_slug, need, by),
        )
        .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "archive job keeps node, provider, directory, slug, and byte estimate explicit"
)]
async fn run_archive(
    st: AppState,
    ctx: JobCtx,
    m: Machine,
    node: Arc<crate::providers::NodeHandle>,
    provider: Arc<dyn Provider>,
    dir: PathBuf,
    archive_slug: String,
    flat_bytes: u64,
    by: String,
) -> LabResult<()> {
    ctx.step(0, None).await?;
    let state = provider.state(&m.backend_ref).await?;
    if state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some(
                "Resume and stop it, or use Force stop to discard its saved state before archiving.",
            ),
        ));
    }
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
    let has_wifi = m.wifi.is_some()
        || db::get_machine(&st.db, m.id)
            .await?
            .is_some_and(|cur| cur.wifi.is_some());
    if has_wifi {
        if let Some(wp) = provider.as_wifi() {
            match wp.detach_wifi(&m.backend_ref).await {
                Ok(()) | Err(LabError::NotFound { .. }) => {}
                Err(e) => return Err(e),
            }
        }
        db::set_machine_wifi(&st.db, m.id, None).await?;
    }
    let snapshots = match provider.as_snapshots() {
        Some(snaps) => snaps.snapshots(&m.backend_ref).await.unwrap_or_default(),
        None => Vec::new(),
    };

    ctx.step(1, None).await?;
    let part = dir.with_extension("part");
    let (export, archive_object_key, archive_sha256, archive_size_bytes) = if let Some(session) =
        node.v2_session()
    {
        let obj_key = crate::artifacts::archive_key(&archive_slug)?;
        let max_bytes = flat_bytes.saturating_mul(2).max(16 << 30);
        let grant = st.uploads.issue_node_grant(
            &node.id,
            Some(ctx.id()),
            lab_core::UploadPurpose::Archive,
            max_bytes,
            time::Duration::hours(6),
            Some(obj_key.clone()),
        );
        let grant_uuid = Uuid::parse_str(&grant.grant_id).ok();
        let remote = lab_node::RemoteProvider::new(session, node.kind, st.config.stop_timeout_secs);
        let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 1, ARCHIVE_STEPS.len());
        let uploaded = remote
            .export_and_upload(&m.backend_ref, grant, bridge.options())
            .await;
        bridge.finish().await;
        if let Some(gid) = grant_uuid {
            st.uploads.revoke_grant(gid);
        }
        let uploaded = uploaded?;
        let sha = crate::artifacts::normalize_sha256(&uploaded.sha256)?;
        let completed_key = Uuid::parse_str(&uploaded.upload_id)
            .ok()
            .and_then(|uid| st.uploads.take_completed(uid))
            .map_or(obj_key, |info| info.object_key);
        let export = uploaded.export.unwrap_or(MachineExport {
            backend_ref: m.backend_ref.clone(),
            definition: String::new(),
            files: Vec::new(),
            size_bytes: uploaded.size_bytes,
            base_image: None,
        });
        tokio::fs::create_dir_all(&part)
            .await
            .map_err(|e| io_err("create", &part, &e))?;
        (
            export,
            Some(completed_key),
            Some(sha),
            Some(uploaded.size_bytes),
        )
    } else {
        let (report, reporting) = reporter(&ctx, 1, ARCHIVE_STEPS.len());
        let exported = match provider.require_archive() {
            Ok(arch) => arch.export(&m.backend_ref, &part, &report).await,
            Err(e) => Err(e),
        };
        reporting.finish().await;
        let export = match exported {
            Ok(e) => e,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&part).await;
                return Err(e);
            }
        };
        (export, None, None, None)
    };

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
        archive_object_key,
        archive_sha256,
        archive_size_bytes,
    };
    let finish = async {
        write_json(&part.join(MANIFEST), &manifest).await?;
        tokio::fs::rename(&part, &dir)
            .await
            .map_err(|e| io_err("finish", &dir, &e))
    };
    if let Err(e) = finish.await {
        let _ = tokio::fs::remove_dir_all(&part).await;
        return Err(e);
    }

    ctx.step(3, None).await?;
    let remove_res = match provider.require_archive() {
        Ok(arch) => arch.remove_exported(&m.backend_ref).await,
        Err(e) => Err(e),
    };
    match remove_res {
        Ok(()) | Err(LabError::NotFound { .. }) => {}
        Err(e) => {
            // The archive files and manifest.json are already durably written at `dir`.
            // NEVER delete `dir` here: if the backend already removed the VM before failing or
            // disconnecting, deleting `dir` would permanently destroy both copies.
            tracing::warn!(
                machine = %m.name,
                backend_ref = %m.backend_ref,
                archive_dir = %dir.display(),
                error = %e,
                "archive preserved after remove_exported failed"
            );
            let _ = ctx
                .log(format!(
                    "Archive was saved, but removing the host VM failed ({e}); preserving the archive copy."
                ))
                .await;
            let _ = refresh_state(&st, &provider, &m, MachineState::Unknown).await;
            return Err(LabError::backend(
                format!(
                    "Archive was saved, but removing {} from the host failed: {e}",
                    m.name
                ),
                Some(
                    "The archive copy has been preserved. Verify whether the source VM still exists on the host and remove it if needed.",
                ),
            ));
        }
    }
    let size = match manifest.archive_size_bytes {
        Some(s) => s,
        None => dir_size(&dir).await,
    };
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
    db::clear_machine_media(&st.db, m.id).await?;
    emit_machine(&st, m.id).await?;
    ctx.update(
        format!("{} is archived ({})", m.name, human_bytes(size)),
        Some(1.0),
    )
    .await
}

/// Read and validate an archived machine's manifest.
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

struct RestoreJob {
    machine: Machine,
    target_node: Arc<crate::providers::NodeHandle>,
    target_node_id: String,
    provider: Arc<dyn Provider>,
    dir: PathBuf,
    manifest: MachineManifest,
    golden: Option<String>,
    remote_golden: Option<lab_node::ImageRef>,
    start: bool,
}

pub async fn restore_machine(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: RestoreMachineRequest,
) -> LabResult<Job> {
    user.require_human_session()?;
    let m = load_manageable(st, user, id, "restore this machine").await?;
    let Some(archive) = m
        .archive
        .clone()
        .filter(|_| m.state == MachineState::Archived)
    else {
        return Err(LabError::conflict(
            format!("{} isn't archived", m.name),
            None,
        ));
    };
    st.jobs.ensure_idle(id)?;
    let target_node = match node_for_machine(st, &m).await {
        Ok(n) if n.is_schedulable_online() => n,
        _ => node_for_provider(st, m.provider)?,
    };
    let target_node_id = target_node.id.clone();
    let provider = target_node.provider();
    let dir = PathBuf::from(&archive.path);
    st.storage
        .require_readable_as(&dir, user.is_operator_or_admin())?;
    let manifest = read_manifest(&dir).await?;
    let owner = db::get_user(&st.db, m.owner_id)
        .await?
        .ok_or_else(|| LabError::not_found("The machine's owner"))?;
    let owned: Vec<Machine> = db::list_owned_machines(&st.db, owner.id)
        .await?
        .into_iter()
        .filter(|o| o.id != id)
        .collect();
    check_disk_quota(&owner, user, &owned, &m.resources)?;
    let start = req.start.unwrap_or(false);
    if start {
        check_running_quota(&owner, user, &owned, Some(id), &m.resources)?;
        crate::services::machines::admit_node(
            st,
            &target_node,
            m.resources.memory_mib,
            1,
            0,
            Some(id),
        )
        .await?;
    }
    let golden = manifest
        .export
        .base_image
        .clone()
        .filter(|b| Path::new(b).is_file());
    let remote_golden = if let Some(ref g) = manifest.golden {
        if let Some(rec) = image_store::get_image(&st.db, g.id).await?
            && rec.image.state == ImageState::Ready
            && let Some(sha) = rec.image.sha256.as_deref().filter(|s| s.len() == 64)
        {
            Some(lab_node::ImageRef::Artifact {
                image_id: rec.image.id,
                sha256: sha.to_ascii_lowercase(),
                size_bytes: rec.image.size_bytes.unwrap_or(0),
                format: "qcow2".into(),
            })
        } else {
            None
        }
    } else {
        None
    };
    let need = match (&golden, manifest.overlay_bytes) {
        (Some(_), Some(o)) => o + crate::storage::CLONE_NEED_BYTES,
        _ => manifest.flat_bytes,
    };
    if !target_node.is_remote() {
        st.storage.require_space_as(
            StorageKind::Data,
            need,
            &format!("Restoring {}", m.name),
            user.is_operator_or_admin(),
        )?;
    }
    audit(
        st,
        user,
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
    let st2 = st.clone();
    let job_spec = RestoreJob {
        machine: m.clone(),
        target_node,
        target_node_id,
        provider,
        dir,
        manifest,
        golden,
        remote_golden,
        start,
    };
    st.jobs
        .submit_with_steps(
            JobKind::RestoreMachine,
            Some(id),
            user.0.id,
            format!("Waiting to restore {}", m.name),
            steps,
            move |ctx| run_restore(st2, ctx, job_spec),
        )
        .await
}

async fn run_restore(st: AppState, ctx: JobCtx, job: RestoreJob) -> LabResult<()> {
    let RestoreJob {
        machine: m,
        target_node,
        target_node_id,
        provider,
        dir,
        manifest,
        golden,
        remote_golden,
        start,
    } = job;
    ctx.step(0, Some(0.0)).await?;
    // §3.2 Restore disconnect recovery + §8.2 scoped archive download authorization: persist
    // target_node_id BEFORE invoking ImportFromArtifact so GET /api/node/artifacts/{sha256}
    // authorizes *this* node and reconnect reconciles the restored domain back into this row.
    db::set_machine_restore_target(&st.db, m.id, Some(&target_node_id)).await?;
    if golden.is_none() && remote_golden.is_none() && manifest.export.base_image.is_some() {
        ctx.log(
            "Its golden image is gone, so it comes back as a full copy (no base image needed).",
        )
        .await?;
    }
    let step_count = if start { 3 } else { 2 };
    let imported = if let (Some(session), Some(art_sha)) =
        (target_node.v2_session(), manifest.archive_sha256.clone())
    {
        let artifact = lab_node::ArtifactRef {
            artifact_id: manifest
                .archive_object_key
                .clone()
                .unwrap_or_else(|| m.id.to_string()),
            sha256: art_sha,
            size_bytes: manifest
                .archive_size_bytes
                .unwrap_or(manifest.export.size_bytes),
        };
        let remote =
            lab_node::RemoteProvider::new(session, target_node.kind, st.config.stop_timeout_secs);
        let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 0, step_count);
        let res = remote
            .import_from_artifact(
                manifest.export.clone(),
                artifact,
                remote_golden,
                bridge.options(),
            )
            .await;
        bridge.finish().await;
        res
    } else {
        let (report, reporting) = reporter(&ctx, 0, step_count);
        let res = match provider.require_archive() {
            Ok(arch) => {
                arch.import_export(&dir, &manifest.export, golden.as_deref(), &report)
                    .await
            }
            Err(e) => Err(e),
        };
        reporting.finish().await;
        res
    };
    let backend_ref = match imported {
        Ok(r) => r,
        Err(e @ LabError::Backend { .. }) => {
            // Keep restore_target_node_id set so node reconnect reconciles any domain that
            // actually completed before the disconnect.
            return Err(e);
        }
        Err(e) => {
            let _ = db::set_machine_restore_target(&st.db, m.id, None).await;
            return Err(e);
        }
    };
    ctx.step(1, None).await?;
    if backend_ref != m.backend_ref {
        db::set_machine_backend_ref(&st.db, m.id, &backend_ref).await?;
    }
    db::set_machine_node_id(&st.db, m.id, &target_node_id).await?;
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
    crate::netcond::after_boot(&st, m.id, Some(&ctx), true).await;
    crate::thermal::sync_machine(&st, m.id, Some(&ctx)).await;
    crate::battery::sync_machine(&st, m.id, Some(&ctx)).await;
    if let Some(ref key) = manifest.archive_object_key
        && let Err(e) = st.artifacts.delete(key).await
    {
        tracing::warn!(machine = %m.name, key, error = %e, "couldn't delete restored archive object");
    }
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

/// Remove host-side state (such as TPM state) and archive files when deleting an archived machine.
pub async fn discard_archive(
    st: &AppState,
    provider: &Arc<dyn Provider>,
    m: &Machine,
) -> LabResult<()> {
    let Some(a) = &m.archive else { return Ok(()) };
    let dir = PathBuf::from(&a.path);
    if let Ok(man) = read_manifest(&dir).await {
        if let Some(arch) = provider.as_archive()
            && let Err(e) = arch.discard_export(&man.export).await
        {
            tracing::warn!(machine = %m.name, error = %e, "couldn't clean up the archived machine's TPM state");
        }
        if let Some(ref key) = man.archive_object_key
            && let Err(e) = st.artifacts.delete(key).await
        {
            tracing::warn!(machine = %m.name, key, error = %e, "couldn't delete discarded archive object");
        }
    }
    remove_inside(st.storage.path(StorageKind::Archive), &dir).await
}

// ------------------------------------------------------ image backups ---

pub async fn backup_image(st: &AppState, user: &CurrentUser, id: Uuid) -> LabResult<Job> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let rec = image_store::get_image(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That image"))?;
    let built_from_ids = image_store::list_image_build_inputs(&st.db, id).await?;
    let img = rec.image.clone();
    if img.kind != ImageKind::Golden || img.state != ImageState::Ready {
        return Err(LabError::invalid(
            format!("{} isn't a ready golden image", img.name),
            Some(
                "Only golden images (what machines are cloned from) are backed up; installers can be downloaded again.",
            ),
        ));
    }
    let root = st.storage.require(StorageKind::Archive)?;
    let is_r2 = st.artifacts.backend() == crate::config::ArtifactBackend::R2;
    let r2_key = if is_r2 {
        let key = if crate::artifacts::is_valid_r2_image_key(&img.path) {
            img.path.clone()
        } else if let Some(ref sha) = img.sha256 {
            crate::artifacts::golden_key(sha)?
        } else {
            return Err(LabError::invalid(
                format!("{} has no valid R2 object key or SHA-256", img.name),
                None,
            ));
        };
        Some(key)
    } else {
        None
    };

    let (size, src_local) = if let Some(ref key) = r2_key {
        let meta = st.artifacts.head(key).await?.ok_or_else(|| {
            LabError::not_found(format!("Golden image object {key} in artifact store"))
        })?;
        (meta.size_bytes, None)
    } else {
        let src = PathBuf::from(&img.path);
        let len = tokio::fs::metadata(&src)
            .await
            .map_err(|e| io_err("read", &src, &e))?
            .len();
        (len, Some(src))
    };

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
        user.audit_detail(serde_json::json!({ "name": img.name, "path": dir.to_string_lossy() })),
    )
    .await?;
    let artifacts = st.artifacts.clone();
    st.jobs
        .submit_with_steps(
            JobKind::BackupImage,
            None,
            user.0.id,
            format!("Waiting to back up {}", img.name),
            vec!["Copying the image".into(), "Checking the copy".into()],
            move |ctx| async move {
                let raw_file = if let Some(ref key) = r2_key {
                    key.rsplit('/').next().unwrap_or("golden.qcow2").to_owned()
                } else if let Some(ref src) = src_local {
                    src.file_name().map_or_else(
                        || "golden.qcow2".into(),
                        |f| f.to_string_lossy().into_owned(),
                    )
                } else {
                    "golden.qcow2".into()
                };
                let file = if validate_backup_file_name(&raw_file).is_ok() {
                    raw_file
                } else {
                    "golden.qcow2".into()
                };
                let part = dir.with_extension("part");
                let dest = part.join(&file);
                let r = if let Some(ref key) = r2_key {
                    async {
                        if let Some(d) = dest.parent() {
                            tokio::fs::create_dir_all(d)
                                .await
                                .map_err(|e| io_err("create", d, &e))?;
                        }
                        ctx.step(0, Some(0.0)).await?;
                        artifacts.get_to_local_file(key, &dest).await?;
                        ctx.step(1, Some(0.5)).await?;
                        let (_, got) =
                            crate::images::download::hash_file(Some(&ctx), &dest, "the copy")
                                .await?;
                        if let Some(exp) = img.sha256.as_deref()
                            && !exp.eq_ignore_ascii_case(&got)
                        {
                            let _ = tokio::fs::remove_file(&dest).await;
                            return Err(LabError::backend(
                                format!(
                                    "the downloaded copy of {key} doesn't match the expected SHA-256"
                                ),
                                Some("Retry the backup or check the object store."),
                            ));
                        }
                        Ok(())
                    }
                    .await
                } else {
                    let src = src_local
                        .as_ref()
                        .ok_or_else(|| LabError::Other("missing local image source".into()))?;
                    copy_and_check(&ctx, src, &dest, img.sha256.as_deref(), size).await
                };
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
                                built_from_ids: built_from_ids.clone(),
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
                        .map_err(|e| io_err("finish", &dir, &e)),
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
        .await
}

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
            .map_err(|e| io_err("create", d, &e))?;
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
        .map_err(|e| io_err("copy to", dest, &e))?;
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
            Some("The disk may be failing. Check host storage health and try again."),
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

pub async fn list_backups(st: &AppState, user: &CurrentUser) -> LabResult<Vec<ImageBackup>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let root = st.storage.require(StorageKind::Archive)?;
    Ok(list_backups_in(&root).await)
}

pub async fn restore_image(
    st: &AppState,
    user: &CurrentUser,
    req: &RestoreImageRequest,
) -> LabResult<Job> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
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
            Some("Pick one from the Images page (Backups) in the web portal."),
        ));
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
            Some(
                "Nothing to restore: the image exists. Delete it first if you want the backup instead.",
            ),
        ));
    }
    validate_backup_file_name(&man.file)?;
    let src = dir.join(&man.file);
    if !tokio::fs::metadata(&src).await.is_ok_and(|m| m.is_file()) {
        return Err(LabError::invalid(
            format!("{} is missing from the backup", man.file),
            None,
        ));
    }
    let size = tokio::fs::metadata(&src)
        .await
        .map_err(|e| io_err("read", &src, &e))?
        .len();
    let is_r2 = st.artifacts.backend() == crate::config::ArtifactBackend::R2;
    let local_dest = if is_r2 {
        None
    } else {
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
            ));
        }
        st.storage.require_space(
            StorageKind::Data,
            size,
            &format!("Restoring {}", man.image.name),
        )?;
        Some(dest)
    };
    db::audit(
        &st.db,
        Some(&user.0),
        "image.restore",
        "image",
        Some(man.image.id.to_string()),
        user.audit_detail(serde_json::json!({ "name": man.image.name, "from": req.path })),
    )
    .await?;
    let st2 = st.clone();
    let steps = if is_r2 {
        vec!["Checking the backup".into(), "Uploading the image".into()]
    } else {
        vec!["Copying the image".into(), "Checking the copy".into()]
    };
    st.jobs
        .submit_with_steps(
            JobKind::RestoreImage,
            None,
            user.0.id,
            format!("Waiting to restore {}", man.image.name),
            steps,
            move |ctx| async move {
                let mut image = man.image.clone();
                if is_r2 {
                    ctx.step(0, Some(0.0)).await?;
                    let (_, got) =
                        crate::images::download::hash_file(Some(&ctx), &src, "the backup").await?;
                    if let Some(exp) = man.image.sha256.as_deref()
                        && !exp.eq_ignore_ascii_case(&got)
                    {
                        return Err(LabError::backend(
                            format!(
                                "the backup file {} doesn't match the manifest SHA-256",
                                src.display()
                            ),
                            Some("The backup archive may be corrupted."),
                        ));
                    }
                    let key = crate::artifacts::golden_key(&got)?;
                    ctx.step(1, Some(0.5)).await?;
                    let uploaded_size = st2.artifacts.put_local_file(&key, &src).await?;
                    image.path = key;
                    image.sha256 = Some(got);
                    image.size_bytes = Some(uploaded_size);
                } else {
                    let dest = local_dest.as_ref().ok_or_else(|| {
                        LabError::Other("missing local restore destination".into())
                    })?;
                    let part = dest.with_extension("qcow2.part");
                    let _ = tokio::fs::remove_file(&part).await;
                    copy_and_check(&ctx, &src, &part, man.image.sha256.as_deref(), size).await?;
                    tokio::fs::rename(&part, dest)
                        .await
                        .map_err(|e| io_err("finish", dest, &e))?;
                    crate::images::golden::make_read_only(dest).await?;
                    image.path = dest.to_string_lossy().into_owned();
                }
                image.state = ImageState::Ready;
                image.job_id = None;
                image.error = None;
                image.managed = true;
                image_store::insert_image_with_inputs(
                    &st2.db,
                    &image_store::ImageRecord {
                        image,
                        source_url: man.source_url.clone(),
                        built_from: man.built_from,
                    },
                    &man.built_from_ids,
                )
                .await?;
                ctx.update(
                    format!("{} is back in the library", man.image.name),
                    Some(1.0),
                )
                .await
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("My Box #1"), "my-box--1");
        assert_eq!(stamp().len(), 15);
    }

    #[test]
    fn image_manifest_built_from_ids_defaults_when_absent() {
        let iso = Uuid::new_v4();
        let virtio = Uuid::new_v4();
        let manifest = ImageManifest {
            format: FORMAT,
            kind: "testlab-image-backup".into(),
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "win11-24h2".into(),
                kind: ImageKind::Golden,
                name: "Windows 11 base image".into(),
                path: "/var/lib/testlab/images/golden/win11.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(1024),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            file: "win11.qcow2".into(),
            source_url: None,
            built_from: Some(iso),
            built_from_ids: vec![iso, virtio],
            created_at: db::now(),
        };
        let encoded = serde_json::to_string(&manifest).unwrap();
        let decoded: ImageManifest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.built_from_ids, vec![iso, virtio]);

        // Legacy manifests without `built_from_ids` still deserialize cleanly.
        let mut legacy: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        legacy.as_object_mut().unwrap().remove("built_from_ids");
        let decoded_legacy: ImageManifest = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded_legacy.built_from, Some(iso));
        assert!(decoded_legacy.built_from_ids.is_empty());
    }

    #[test]
    fn validate_backup_file_name_rejects_traversal_and_special_chars() {
        for bad in [
            "",
            ".",
            "..",
            "../escape.qcow2",
            "..\\escape.qcow2",
            "sub/file.qcow2",
            "sub\\file.qcow2",
            "C:golden.qcow2",
            "bad\x00name.qcow2",
            "bad\nname.qcow2",
            "a..b.qcow2",
        ] {
            assert!(
                validate_backup_file_name(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        for good in ["golden.qcow2", "win11-24h2.qcow2", "abcdef0123456789.qcow2"] {
            assert!(
                validate_backup_file_name(good).is_ok(),
                "expected {good:?} to be accepted"
            );
        }
    }

    #[tokio::test]
    async fn backup_and_restore_image_r2_round_trip_and_traversal_rejection() {
        use std::collections::HashMap;
        use std::sync::Mutex;

        use axum::Router;
        use axum::body::Bytes;
        use axum::extract::{Path as AxumPath, State as AxumState};
        use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
        use axum::response::{IntoResponse, Response};
        use axum::routing::get;
        use lab_core::JobState;
        use sha2::{Digest as _, Sha256};

        use crate::auth::AuthMethod;
        use crate::capacity::FixedProbe;
        use crate::config::{ArtifactBackend, ArtifactsConfig, Config};
        use crate::db::TestDb;
        use crate::events::Event;
        use crate::images::FakeImages;
        use crate::providers::NodeRegistry;
        use crate::secrets::SecretBox;
        use crate::state::Deps;
        use crate::test_support::{HeaderIdentity, roomy_host};

        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        type StoreMap = Arc<Mutex<HashMap<String, Vec<u8>>>>;

        async fn s3_head(
            AxumState(store): AxumState<StoreMap>,
            AxumPath((_bucket, key)): AxumPath<(String, String)>,
        ) -> Response {
            let guard = store.lock().unwrap();
            match guard.get(&key) {
                Some(data) => {
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&data.len().to_string()).unwrap(),
                    );
                    headers.insert(header::ETAG, HeaderValue::from_static("\"test-etag\""));
                    (StatusCode::OK, headers).into_response()
                }
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn s3_get(
            AxumState(store): AxumState<StoreMap>,
            AxumPath((_bucket, key)): AxumPath<(String, String)>,
        ) -> Response {
            let guard = store.lock().unwrap();
            match guard.get(&key) {
                Some(data) => (
                    StatusCode::OK,
                    [(header::ETAG, HeaderValue::from_static("\"test-etag\""))],
                    data.clone(),
                )
                    .into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }

        async fn s3_put(
            AxumState(store): AxumState<StoreMap>,
            AxumPath((_bucket, key)): AxumPath<(String, String)>,
            body: Bytes,
        ) -> Response {
            store.lock().unwrap().insert(key, body.to_vec());
            (
                StatusCode::OK,
                [(header::ETAG, HeaderValue::from_static("\"test-etag\""))],
            )
                .into_response()
        }

        async fn s3_delete(
            AxumState(store): AxumState<StoreMap>,
            AxumPath((_bucket, key)): AxumPath<(String, String)>,
        ) -> Response {
            store.lock().unwrap().remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }

        let store: StoreMap = Arc::new(Mutex::new(HashMap::new()));
        let app = Router::new()
            .route(
                "/{bucket}/{*key}",
                get(s3_get).head(s3_head).put(s3_put).delete(s3_delete),
            )
            .with_state(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = AbortOnDrop(tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        }));

        let tdb = TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let archive_dir = tmp.path().join("archive");
        tokio::fs::create_dir_all(&archive_dir).await.unwrap();
        let config = Config {
            data_dir: tmp.path().join("data"),
            archive_dir: Some(archive_dir.clone()),
            artifacts: ArtifactsConfig {
                backend: ArtifactBackend::R2,
                endpoint: Some(format!("http://{addr}")),
                bucket: Some("testlab".into()),
                region: "auto".into(),
                access_key_id: Some("test-ak".into()),
                secret_access_key: Some("test-sk".into()),
                allow_http: true,
                ..ArtifactsConfig::default()
            },
            ..Config::default()
        };
        tokio::fs::create_dir_all(&config.data_dir).await.unwrap();
        let st = AppState::try_new(Deps {
            config,
            db: tdb.pool.clone(),
            nodes: Arc::new(NodeRegistry::new()),
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();

        let (admin_user, _) = db::upsert_user(&tdb, "admin@example.com", "Admin")
            .await
            .unwrap();
        let admin = CurrentUser::new(admin_user, AuthMethod::Dev);

        // Seed a golden image object in mock R2 and in PostgreSQL (path = R2 object key).
        let payload = b"qcow2-fake-r2-golden-image-bytes".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let key = crate::artifacts::golden_key(&sha).unwrap();
        store.lock().unwrap().insert(key.clone(), payload.clone());

        let img_id = Uuid::new_v4();
        image_store::insert_image(
            &tdb,
            &image_store::ImageRecord {
                image: Image {
                    id: img_id,
                    catalog_id: "ubuntu-24.04".into(),
                    kind: ImageKind::Golden,
                    name: "Ubuntu Golden".into(),
                    path: key.clone(),
                    state: ImageState::Ready,
                    size_bytes: Some(payload.len() as u64),
                    sha256: Some(sha.clone()),
                    managed: true,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: db::now(),
                    custom: None,
                    custom_iso: None,
                    baked_packs: vec![],
                    required_node_labels: vec![],
                },
                source_url: None,
                built_from: None,
            },
        )
        .await
        .unwrap();

        // 1. Backup image from R2 -> archive directory.
        let mut rx = st.events.subscribe();
        let backup_job = backup_image(&st, &admin, img_id).await.unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let Event::Job(j) = env.event
                && j.id == backup_job.id
                && matches!(j.state, JobState::Succeeded | JobState::Failed)
            {
                assert_eq!(j.state, JobState::Succeeded, "backup failed: {:?}", j.error);
                break;
            }
        }
        let backups = list_backups(&st, &admin).await.unwrap();
        assert_eq!(backups.len(), 1);
        let backup_path = backups[0].path.clone();

        // 2. Delete original DB row + R2 object, then restore from backup back into R2.
        image_store::delete_image(&tdb, img_id).await.unwrap();
        store.lock().unwrap().remove(&key);
        assert!(!store.lock().unwrap().contains_key(&key));

        let restore_job = restore_image(
            &st,
            &admin,
            &RestoreImageRequest {
                path: backup_path.clone(),
            },
        )
        .await
        .unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let Event::Job(j) = env.event
                && j.id == restore_job.id
                && matches!(j.state, JobState::Succeeded | JobState::Failed)
            {
                assert_eq!(
                    j.state,
                    JobState::Succeeded,
                    "restore failed: {:?}",
                    j.error
                );
                break;
            }
        }
        assert_eq!(
            store.lock().unwrap().get(&key).map(Vec::as_slice),
            Some(payload.as_slice()),
            "restored golden image must be uploaded back to R2"
        );
        let restored = image_store::get_image(&tdb, img_id).await.unwrap().unwrap();
        assert_eq!(restored.image.path, key);
        assert_eq!(restored.image.sha256.as_deref(), Some(sha.as_str()));

        // 3. Traversal in manifest `file` (e.g. `..\\escape.qcow2`) must be rejected.
        image_store::delete_image(&tdb, img_id).await.unwrap();
        let bad_dir = archive_dir.join("images").join("bad-manifest");
        tokio::fs::create_dir_all(&bad_dir).await.unwrap();
        let mut man: ImageManifest = serde_json::from_str(
            &tokio::fs::read_to_string(Path::new(&backup_path).join(MANIFEST))
                .await
                .unwrap(),
        )
        .unwrap();
        man.file = "..\\escape.qcow2".into();
        write_json(&bad_dir.join(MANIFEST), &man).await.unwrap();
        let err = restore_image(
            &st,
            &admin,
            &RestoreImageRequest {
                path: bad_dir.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LabError::Invalid { .. }), "got {err:?}");
    }
}
