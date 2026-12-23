//! One-click cross-node VM migration (`POST /api/machines/{id}/move`).
//!
//! Orchestrates a non-destructive export -> central `ArtifactStore` transit -> target-node import
//! -> atomic DB switchover -> source-node cleanup -> optional restart inside a single tracked job:
//!
//! 1. Gracefully stops the VM on the source node if running (remembering whether to restart it).
//! 2. Exports the VM from the source node to the central [`crate::artifacts::ArtifactStore`] via
//!    Protocol v2 `ExportAndUpload` (or local archive export for dev/test fake nodes).
//! 3. Stages a temporary transit manifest and `restore_target_node_id` authorization so the target
//!    worker can pull the transit archive via `GET /api/node/artifacts/{sha256}`, then invokes
//!    `ImportFromArtifact` (re-linking to its golden image when still present).
//! 4. Atomically flips `machines.node_id` / `backend_ref` in PostgreSQL, clears transit state,
//!    removes the exported VM from the source node, deletes the temporary transit blob, and
//!    optionally restarts the VM on the target node.
//! 5. **Non-destructive failure recovery**: if export or target-node import fails, the source VM
//!    is never deleted; transit artifacts and `restore_target_node_id` are cleaned up and the
//!    machine's state is refreshed from the source node.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lab_core::{
    ImageState, Job, JobKind, LabError, LabResult, Machine, MachineExport, MachineState,
    MoveMachineRequest, NetworkMode, Provider, StorageKind,
};
use serde::Serialize;
use sqlx::types::Json;
use tokio::io::AsyncWriteExt as _;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::config::ArtifactBackend;
use crate::db::{self, DbExt};
use crate::images::download::human_bytes;
use crate::images::store as image_store;
use crate::jobs::JobCtx;
use crate::providers::NodeHandle;
use crate::services::archive::{MANIFEST, MachineManifest, reporter};
use crate::services::machines::{
    AuditedJobSpec, FORCE_STOP_HINT, admit_node, check_running_quota, emit_machine,
    load_manageable, load_visible, node_for_machine, not_archived, not_while_transient,
    refresh_state, set_state,
};
use crate::state::AppState;

const MANIFEST_FORMAT: u32 = 1;

struct MoveJob {
    machine: Machine,
    source_node: Arc<NodeHandle>,
    source_provider: Arc<dyn Provider>,
    target_node: Arc<NodeHandle>,
    target_provider: Arc<dyn Provider>,
    archive_root: PathBuf,
    transit_slug: String,
    flat_bytes: u64,
    restart_after: bool,
    initiated_by: String,
}

fn slug(s: &str) -> String {
    let clean: String = s
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(32)
        .collect();
    clean.trim_matches('-').to_owned()
}

fn stamp() -> String {
    db::fmt_ts(db::now())[..19]
        .replace([':', '-'], "")
        .replace('T', "-")
}

fn io_err(what: &str, path: &Path, e: &std::io::Error) -> LabError {
    LabError::backend(format!("can't {what} {}: {e}", path.display()), None)
}

/// Write JSON atomically to `path` via a unique mode-`0600` sibling temp file + `sync_all()`.
async fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> LabResult<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(crate::error::internal)?;
    let tmp = path.with_extension(format!("json.tmp-{}", Uuid::new_v4().simple()));

    let write_res: LabResult<()> = async {
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts
            .open(&tmp)
            .await
            .map_err(|e| io_err("create", &tmp, &e))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| io_err("write", &tmp, &e))?;
        file.sync_all()
            .await
            .map_err(|e| io_err("sync", &tmp, &e))?;
        drop(file);
        tokio::fs::rename(&tmp, path)
            .await
            .map_err(|e| io_err("rename", path, &e))?;
        Ok(())
    }
    .await;

    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    write_res
}

/// Remove `dir` asynchronously only if its canonical path sits strictly inside `root`.
async fn remove_inside(root: &Path, dir: &Path) {
    let (Ok(canon_root), Ok(canon_dir)) = (
        tokio::fs::canonicalize(root).await,
        tokio::fs::canonicalize(dir).await,
    ) else {
        return;
    };
    if canon_dir == canon_root || !canon_dir.starts_with(&canon_root) {
        tracing::warn!(
            dir = %dir.display(),
            root = %root.display(),
            "refusing to remove move transit folder outside archive root"
        );
        return;
    }
    if let Err(e) = tokio::fs::remove_dir_all(&canon_dir).await {
        tracing::warn!(
            dir = %canon_dir.display(),
            error = %e,
            "couldn't remove move transit folder"
        );
    }
}

/// Compute whether the moved VM should be started on the target node once transfer finishes.
#[must_use]
pub fn resolve_restart_after(was_running: bool, keep_running: Option<bool>) -> bool {
    keep_running.unwrap_or(was_running)
}

/// Validate cross-node move eligibility between `source_node` and `target_node` for `machine`.
pub fn validate_move_nodes(
    machine: &Machine,
    source_node: &NodeHandle,
    target_node: &NodeHandle,
) -> LabResult<()> {
    if machine.wifi.is_some() {
        return Err(LabError::conflict(
            format!(
                "{} has a physical USB Wi-Fi adapter attached on node '{}'",
                machine.name,
                source_node.display_name()
            ),
            Some("Detach the USB Wi-Fi adapter before moving this machine to another node."),
        ));
    }
    if target_node.id == source_node.id || target_node.id == machine.node_id {
        return Err(LabError::invalid(
            format!(
                "{} is already on node '{}'",
                machine.name,
                source_node.display_name()
            ),
            Some("Choose a different target compute node."),
        )
        .on_field("target_node_id"));
    }
    if !target_node.is_online() {
        return Err(LabError::conflict(
            format!("Target node '{}' is offline", target_node.display_name()),
            Some("Wait for the target node to reconnect, or pick another online node."),
        )
        .on_field("target_node_id"));
    }
    if !target_node.is_schedulable() {
        return Err(LabError::conflict(
            format!(
                "Target node '{}' is not schedulable",
                target_node.display_name()
            ),
            Some("Enable scheduling on the target node, or pick another node."),
        )
        .on_field("target_node_id"));
    }
    if target_node.is_draining() {
        return Err(LabError::conflict(
            format!("Target node '{}' is draining", target_node.display_name()),
            Some("Disable draining on the target node, or pick another node."),
        )
        .on_field("target_node_id"));
    }
    if target_node.kind != machine.provider {
        return Err(LabError::invalid(
            format!(
                "Target node '{}' uses a different hypervisor provider than {}",
                target_node.display_name(),
                machine.name
            ),
            Some("Pick a target node with the same provider."),
        )
        .on_field("target_node_id"));
    }
    if !target_node.supported_os().contains(&machine.os) {
        return Err(LabError::invalid(
            format!(
                "Target node '{}' does not support {} machines",
                target_node.display_name(),
                crate::packs::os_label(machine.os)
            ),
            Some("Pick a target node that supports this operating system."),
        )
        .on_field("target_node_id"));
    }
    if !source_node.capabilities().archive_export {
        return Err(LabError::unsupported(format!(
            "Source node '{}' does not support VM archive export for cross-node moves",
            source_node.display_name()
        )));
    }
    if !target_node.capabilities().archive_export {
        return Err(LabError::unsupported(format!(
            "Target node '{}' does not support VM archive import for cross-node moves",
            target_node.display_name()
        )));
    }
    if source_node.is_remote() != target_node.is_remote() {
        return Err(LabError::unsupported(
            "Moving a VM between a local in-memory node and a remote worker node is not supported",
        ));
    }
    Ok(())
}

/// Validate and submit a cross-node VM move job (`POST /api/machines/{id}/move`).
pub async fn submit_move(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    req: MoveMachineRequest,
) -> LabResult<Job> {
    let m = if user.is_operator_or_admin() {
        load_visible(st, user, machine_id).await?
    } else {
        load_manageable(st, user, machine_id, "move this machine").await?
    };
    not_archived(&m)?;
    if m.imported {
        return Err(LabError::forbidden(
            "Imported machines can't be moved between nodes",
            None,
        ));
    }
    not_while_transient(&m)?;
    if m.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some("Resume and stop it, or use Force stop to discard its saved state before moving."),
        ));
    }
    st.jobs.ensure_idle(machine_id)?;

    let target_node_id = req.target_node_id.trim();
    if target_node_id.is_empty() {
        return Err(LabError::invalid(
            "target_node_id must not be empty",
            Some("Specify the destination compute node id."),
        )
        .on_field("target_node_id"));
    }

    let source_node = node_for_machine(st, &m).await?;
    let target_node = st
        .nodes
        .get(target_node_id)
        .ok_or_else(|| LabError::not_found(format!("Compute node '{target_node_id}'")))?;
    validate_move_nodes(&m, &source_node, &target_node)?;

    // Isolated L2 networks are node-local: moving one VM away from siblings on the source node
    // splits their L2 segment unless the caller explicitly confirms `force_break_isolated`.
    if m.network_condition.mode == NetworkMode::Isolated
        && req.force_break_isolated != Some(true)
        && let Some(group_key) = crate::netcond::group_key(&m)
    {
        let siblings: Vec<String> = db::list_machines_on_node(&st.db, &source_node.id)
            .await?
            .into_iter()
            .filter(|peer| {
                peer.id != m.id
                    && !peer.imported
                    && peer.state != MachineState::Archived
                    && crate::netcond::group_key(peer).as_deref() == Some(group_key.as_str())
            })
            .map(|peer| peer.name)
            .collect();
        if !siblings.is_empty() {
            let group_label = m.network_condition.group.as_deref().unwrap_or("default");
            return Err(LabError::conflict(
                format!(
                    "{} shares isolated network '{group_label}' on '{}' with: {}",
                    m.name,
                    source_node.display_name(),
                    siblings.join(", ")
                ),
                Some(
                    "Moving it alone will disconnect it from those peers. Pass force_break_isolated: true to move anyway, or move the sibling machines together.",
                ),
            ));
        }
    }

    let source_provider = source_node.provider();
    let target_provider = target_node.provider();
    let flat_bytes = source_provider
        .require_archive()?
        .export_size(&m.backend_ref)
        .await?;
    let _ = target_provider.require_archive()?;

    let admin = user.is_admin();
    let archive_root = st.storage.require_as(StorageKind::Archive, admin)?;
    if st.artifacts.backend() == ArtifactBackend::LocalFs {
        st.storage.require_space_as(
            StorageKind::Archive,
            flat_bytes,
            &format!("Moving {}", m.name),
            admin,
        )?;
    }

    let was_running = m.state == MachineState::Running;
    let restart_after = resolve_restart_after(was_running, req.keep_running);
    let disk_need_gib = flat_bytes.div_ceil(1 << 30).max(1);

    if restart_after {
        let owner = db::get_user(&st.db, m.owner_id)
            .await?
            .ok_or_else(|| LabError::not_found("The machine's owner"))?;
        let owned = db::list_owned_machines(&st.db, owner.id).await?;
        check_running_quota(&owner, user, &owned, Some(machine_id), &m.resources)?;
        admit_node(
            st,
            &target_node,
            m.resources.memory_mib,
            1,
            disk_need_gib,
            Some(machine_id),
        )
        .await?;
    } else {
        admit_node(st, &target_node, 0, 0, disk_need_gib, Some(machine_id)).await?;
    }

    let transit_slug = format!(
        "move-{}-{}-{}",
        slug(&m.name),
        &machine_id.simple().to_string()[..8],
        stamp()
    );

    let mut steps = vec![
        "Stopping machine on source node".to_owned(),
        "Exporting machine from source node".to_owned(),
        "Importing machine on target node".to_owned(),
        "Switching node assignment and cleaning up source".to_owned(),
    ];
    if restart_after {
        steps.push("Starting machine on target node".to_owned());
    }

    let from_node_id = source_node.id.clone();
    let from_node_name = source_node.display_name();
    let to_node_id = target_node.id.clone();
    let to_node_name = target_node.display_name();

    let st2 = st.clone();
    let job_spec = MoveJob {
        machine: m.clone(),
        source_node,
        source_provider,
        target_node,
        target_provider,
        archive_root,
        transit_slug,
        flat_bytes,
        restart_after,
        initiated_by: user.0.login.clone(),
    };

    let extra_nodes = vec![to_node_id.clone()];
    super::audited_job_with_extra_nodes(
        st,
        user,
        AuditedJobSpec {
            kind: JobKind::RestoreMachine,
            machine: &m,
            message: format!("Waiting to move {} to {to_node_name}", m.name),
            steps,
            action: "machine.move",
            detail: serde_json::json!({
                "from_node": from_node_id,
                "from_node_name": from_node_name,
                "to_node": to_node_id,
                "to_node_name": to_node_name,
                "keep_running": restart_after,
            }),
        },
        extra_nodes,
        move |ctx| run_move(st2, ctx, job_spec),
    )
    .await
}

async fn run_move(st: AppState, ctx: JobCtx, job: MoveJob) -> LabResult<()> {
    let MoveJob {
        machine: m,
        source_node,
        source_provider,
        target_node,
        target_provider,
        archive_root,
        transit_slug,
        flat_bytes,
        restart_after,
        initiated_by,
    } = job;
    let total_steps = if restart_after { 5 } else { 4 };
    let transit_dir = archive_root.join("machines").join(&transit_slug);

    // Step 0: Re-verify Wi-Fi isn't attached (eliminating any TOCTOU window) and stop VM if running.
    ctx.step(0, None).await?;
    if db::get_machine(&st.db, m.id)
        .await?
        .is_some_and(|fresh| fresh.wifi.is_some())
    {
        return Err(LabError::conflict(
            format!(
                "{} has a physical USB Wi-Fi adapter attached on node '{}'",
                m.name,
                source_node.display_name()
            ),
            Some("Detach the USB Wi-Fi adapter before moving this machine to another node."),
        ));
    }
    let current_state = source_provider.state(&m.backend_ref).await?;
    if current_state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some("Resume and stop it, or use Force stop to discard its saved state before moving."),
        ));
    }
    if current_state != MachineState::Stopped {
        set_state(&st, m.id, MachineState::Stopping, m.ip_address.as_deref()).await?;
        let limit = Duration::from_secs(st.config.stop_timeout_secs);
        let stop_res =
            match tokio::time::timeout(limit, source_provider.stop(&m.backend_ref, false)).await {
                Ok(r) => r,
                Err(_) => Err(LabError::conflict(
                    format!("{} didn't shut down within {}s", m.name, limit.as_secs()),
                    Some(&format!("{FORCE_STOP_HINT} Then move it again.")),
                )),
            };
        let refreshed = refresh_state(&st, &source_provider, &m, MachineState::Unknown).await?;
        stop_res?;
        if refreshed.state != MachineState::Stopped {
            return Err(LabError::conflict(
                format!("{} didn't stop", m.name),
                Some(&format!("{FORCE_STOP_HINT} Then move it again.")),
            ));
        }
    }

    let snapshots = match source_provider.as_snapshots() {
        Some(snaps) => snaps.snapshots(&m.backend_ref).await.unwrap_or_default(),
        None => Vec::new(),
    };

    // Resolve golden image reference so target node can re-link when still present.
    let guest = image_store::get_guest_raw(&st.db, m.id).await?;
    let golden_img = match guest
        .as_ref()
        .and_then(|g| g.get("image_id"))
        .and_then(|i| i.as_str())
        .and_then(|i| i.parse::<Uuid>().ok())
    {
        Some(gid) => image_store::get_image(&st.db, gid).await?.map(|r| r.image),
        None => None,
    };
    let remote_golden = golden_img
        .as_ref()
        .filter(|img| img.state == ImageState::Ready)
        .and_then(|img| {
            let sha = img.sha256.as_deref().filter(|s| s.len() == 64)?;
            Some(lab_node::ImageRef::Artifact {
                image_id: img.id,
                sha256: sha.to_ascii_lowercase(),
                size_bytes: img.size_bytes.unwrap_or(0),
                format: "qcow2".into(),
            })
        });

    // Step 1: Export VM from source node.
    ctx.step(1, None).await?;
    let (export, transit_object_key, transit_sha256, transit_size_bytes) =
        if let Some(src_session) = source_node.v2_session() {
            let obj_key = crate::artifacts::archive_key(&transit_slug)?;
            let max_bytes = flat_bytes.saturating_mul(2).max(16 << 30);
            let grant = st.uploads.issue_node_grant(
                &source_node.id,
                Some(ctx.id()),
                lab_core::UploadPurpose::Archive,
                max_bytes,
                time::Duration::hours(6),
                Some(obj_key.clone()),
            );
            let grant_uuid = Uuid::parse_str(&grant.grant_id).ok();
            let remote = lab_node::RemoteProvider::new(
                src_session,
                source_node.kind,
                st.config.stop_timeout_secs,
            );
            let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 1, total_steps);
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
            (
                export,
                Some(completed_key),
                Some(sha),
                Some(uploaded.size_bytes),
            )
        } else {
            let (report, reporting) = reporter(&ctx, 1, total_steps);
            let exported = match source_provider.require_archive() {
                Ok(arch) => arch.export(&m.backend_ref, &transit_dir, &report).await,
                Err(e) => Err(e),
            };
            reporting.finish().await;
            let export = match exported {
                Ok(e) => e,
                Err(e) => {
                    remove_inside(&archive_root, &transit_dir).await;
                    return Err(e);
                }
            };
            (export, None, None, None)
        };

    // Stage transit manifest + temporary restore-target authorization for Protocol v2 target pull.
    if let (Some(art_key), Some(art_sha), Some(art_size)) = (
        transit_object_key.as_ref(),
        transit_sha256.as_ref(),
        transit_size_bytes,
    ) {
        let stage_res: LabResult<()> = async {
            tokio::fs::create_dir_all(&transit_dir)
                .await
                .map_err(|e| io_err("create", &transit_dir, &e))?;
            let manifest = MachineManifest {
                format: MANIFEST_FORMAT,
                kind: "testlab-machine-move".into(),
                machine: m.clone(),
                guest,
                snapshots: snapshots.clone(),
                export: export.clone(),
                golden: golden_img,
                flat_bytes,
                overlay_bytes: m.disk_used_gib.map(|g| (g * (1u64 << 30) as f64) as u64),
                archived_at: db::now(),
                archived_by: initiated_by,
                archive_object_key: Some(art_key.clone()),
                archive_sha256: Some(art_sha.clone()),
                archive_size_bytes: Some(art_size),
            };
            write_json_atomic(&transit_dir.join(MANIFEST), &manifest).await?;
            stage_transit_authorization(
                &st.db,
                m.id,
                &target_node.id,
                &transit_dir,
                art_size,
                &snapshots.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            )
            .await
        }
        .await;
        if let Err(e) = stage_res {
            cleanup_transit(
                &st,
                m.id,
                &archive_root,
                &transit_dir,
                transit_object_key.as_deref(),
            )
            .await;
            let _ = refresh_state(&st, &source_provider, &m, MachineState::Stopped).await;
            return Err(e);
        }
    }

    // Step 2: Import VM onto target node.
    ctx.step(2, Some(0.0)).await?;
    let local_golden = match export.base_image.as_deref() {
        Some(b)
            if tokio::fs::metadata(b)
                .await
                .is_ok_and(|meta| meta.is_file()) =>
        {
            Some(b.to_owned())
        }
        _ => None,
    };
    let imported = if let (Some(target_session), Some(art_sha)) =
        (target_node.v2_session(), transit_sha256.clone())
    {
        let artifact = lab_node::ArtifactRef {
            artifact_id: transit_object_key
                .clone()
                .unwrap_or_else(|| m.id.to_string()),
            sha256: art_sha,
            size_bytes: transit_size_bytes.unwrap_or(export.size_bytes),
        };
        let remote = lab_node::RemoteProvider::new(
            target_session,
            target_node.kind,
            st.config.stop_timeout_secs,
        );
        let bridge = crate::artifacts::JobRpcBridge::start(&ctx, 2, total_steps);
        let res = remote
            .import_from_artifact(export.clone(), artifact, remote_golden, bridge.options())
            .await;
        bridge.finish().await;
        res
    } else {
        let (report, reporting) = reporter(&ctx, 2, total_steps);
        let res = match target_provider.require_archive() {
            Ok(arch) => {
                arch.import_export(&transit_dir, &export, local_golden.as_deref(), &report)
                    .await
            }
            Err(e) => Err(e),
        };
        reporting.finish().await;
        res
    };

    let new_backend_ref = match imported {
        Ok(r) => r,
        Err(e) => {
            // Non-destructive failure recovery: NEVER delete the source VM!
            tracing::warn!(
                machine = %m.name,
                from_node = %source_node.id,
                to_node = %target_node.id,
                error = %e,
                "target import failed during move; preserving source VM intact"
            );
            let _ = ctx
                .log(format!(
                    "Import on {} failed ({e}); keeping {} intact on {}.",
                    target_node.display_name(),
                    m.name,
                    source_node.display_name()
                ))
                .await;
            cleanup_transit(
                &st,
                m.id,
                &archive_root,
                &transit_dir,
                transit_object_key.as_deref(),
            )
            .await;
            let _ = refresh_state(&st, &source_provider, &m, MachineState::Stopped).await;
            return Err(e);
        }
    };

    // Step 3: Atomically switch node ownership in DB, remove source VM, clean up transit blob.
    ctx.step(3, None).await?;
    commit_node_switch(&st.db, m.id, &target_node.id, &new_backend_ref).await?;

    let remove_res = match source_provider.require_archive() {
        Ok(arch) => arch.remove_exported(&m.backend_ref).await,
        Err(e) => Err(e),
    };
    match remove_res {
        Ok(()) | Err(LabError::NotFound { .. }) => {}
        Err(e) => {
            // The VM is already live and assigned to `target_node`; log the source cleanup warning
            // without failing or reverting the completed migration.
            tracing::warn!(
                machine = %m.name,
                from_node = %source_node.id,
                backend_ref = %m.backend_ref,
                error = %e,
                "machine moved to target node, but removing source VM failed"
            );
            let _ = ctx
                .log(format!(
                    "Moved to {}, but removing the old copy on {} failed ({e}); clean it up manually if needed.",
                    target_node.display_name(),
                    source_node.display_name()
                ))
                .await;
        }
    }

    if let Some(ref key) = transit_object_key
        && let Err(e) = st.artifacts.delete(key).await
    {
        tracing::warn!(
            machine = %m.name,
            key,
            error = %e,
            "couldn't delete temporary move transit archive object"
        );
    }
    remove_inside(&archive_root, &transit_dir).await;

    let mut moved_machine = emit_machine(&st, m.id).await?;
    moved_machine.backend_ref.clone_from(&new_backend_ref);

    let size_label =
        transit_size_bytes.map_or_else(String::new, |s| format!(" ({})", human_bytes(s)));
    let mut done = format!(
        "Moved {} to {}{size_label}",
        m.name,
        target_node.display_name()
    );

    // Sync persisted virtual battery state on the target node while stopped so both stopped and
    // restarted moves have `battery-ssdt.aml` and hardware attached cleanly.
    crate::battery::sync_machine(&st, m.id, Some(&ctx)).await;

    // Step 4 (optional): Restart VM on target node.
    if restart_after {
        ctx.step(4, None).await?;
        set_state(&st, m.id, MachineState::Starting, None).await?;
        match target_provider.start(&new_backend_ref).await {
            Ok(()) => {
                refresh_state(&st, &target_provider, &moved_machine, MachineState::Running).await?;
                done = format!(
                    "Moved {} to {} and started it{size_label}",
                    m.name,
                    target_node.display_name()
                );
            }
            Err(e) => {
                refresh_state(&st, &target_provider, &moved_machine, MachineState::Stopped).await?;
                ctx.log(format!(
                    "Moved to {}, but starting it failed: {e}",
                    target_node.display_name()
                ))
                .await?;
                done = format!(
                    "Moved {} to {} (it didn't start: {e})",
                    m.name,
                    target_node.display_name()
                );
            }
        }
        crate::netcond::after_boot(&st, m.id, Some(&ctx), true).await;
        crate::thermal::sync_machine(&st, m.id, Some(&ctx)).await;
    }

    ctx.update(done, Some(1.0)).await
}

/// Insert a temporary `machine_archives` row and set `machines.restore_target_node_id` so
/// `GET /api/node/artifacts/{sha256}` authorizes `target_node_id` to pull the transit archive
/// without changing `machines.state` or removing `snapshot_meta`.
async fn stage_transit_authorization(
    db: &db::Db,
    machine_id: Uuid,
    target_node_id: &str,
    transit_dir: &Path,
    size_bytes: u64,
    snapshots: &[String],
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "INSERT INTO machine_archives (machine_id, path, size_bytes, archived_at, snapshots_json)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (machine_id) DO UPDATE SET
             path = EXCLUDED.path,
             size_bytes = EXCLUDED.size_bytes,
             archived_at = EXCLUDED.archived_at,
             snapshots_json = EXCLUDED.snapshots_json",
    )
    .bind(machine_id)
    .bind(transit_dir.to_string_lossy().as_ref())
    .bind(size_bytes as i64)
    .bind(db::now())
    .bind(Json(snapshots))
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query("UPDATE machines SET restore_target_node_id = $2 WHERE id = $1")
        .bind(machine_id)
        .bind(target_node_id)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

/// Atomically reassign `machines.node_id` and `backend_ref`, clear transit archive metadata, and
/// detach host-bound optical media rows after target-node import succeeds.
async fn commit_node_switch(
    db: &db::Db,
    machine_id: Uuid,
    target_node_id: &str,
    new_backend_ref: &str,
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query("DELETE FROM machine_archives WHERE machine_id = $1")
        .bind(machine_id)
        .execute(&mut *tx)
        .await
        .db()?;
    sqlx::query(
        "UPDATE machines
         SET node_id = $2,
             backend_ref = $3,
             state = 'stopped',
             state_changed_at = $4,
             ip_address = NULL,
             idle_stopped_hours = NULL,
             restore_target_node_id = NULL
         WHERE id = $1",
    )
    .bind(machine_id)
    .bind(target_node_id)
    .bind(new_backend_ref)
    .bind(db::now())
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query("DELETE FROM machine_media WHERE machine_id = $1")
        .bind(machine_id)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

/// Best-effort cleanup of transit DB metadata, transit artifact blob, and transit directory on
/// failure before target import completes.
async fn cleanup_transit(
    st: &AppState,
    machine_id: Uuid,
    archive_root: &Path,
    transit_dir: &Path,
    transit_object_key: Option<&str>,
) {
    let _ = sqlx::query("DELETE FROM machine_archives WHERE machine_id = $1")
        .bind(machine_id)
        .execute(&st.db)
        .await;
    let _ = db::set_machine_restore_target(&st.db, machine_id, None).await;
    if let Some(key) = transit_object_key
        && let Err(e) = st.artifacts.delete(key).await
    {
        tracing::warn!(
            machine = %machine_id,
            key,
            error = %e,
            "couldn't clean up transit archive object after failed move"
        );
    }
    remove_inside(archive_root, transit_dir).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lab_core::{NodeCapabilities, OsFamily, ProviderKind, Resources};

    fn sample_machine(node_id: &str, provider: ProviderKind, os: OsFamily) -> Machine {
        Machine {
            id: Uuid::new_v4(),
            name: "vm-move-test".into(),
            owner_id: Uuid::new_v4(),
            owner_login: "alice@example.com".into(),
            os,
            os_variant: "ubuntu-24.04".into(),
            provider,
            node_id: node_id.into(),
            node_name: node_id.into(),
            backend_ref: "testlab-vm-move".into(),
            state: MachineState::Stopped,
            resources: Resources {
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 40,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: db::now(),
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: db::now(),
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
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
        }
    }

    fn local_node(id: &str) -> NodeHandle {
        NodeHandle::local(id, id, Arc::new(crate::fake::FakeProvider::new()), 0)
    }

    #[test]
    fn resolve_restart_after_defaults_to_previous_running_state() {
        assert!(resolve_restart_after(true, None));
        assert!(!resolve_restart_after(false, None));
        assert!(!resolve_restart_after(true, Some(false)));
        assert!(resolve_restart_after(false, Some(true)));
    }

    #[test]
    fn validate_move_nodes_enforces_eligibility_rules() {
        let m = sample_machine("node-a", ProviderKind::Libvirt, OsFamily::Linux);
        let src = local_node("node-a");
        let dst = local_node("node-b");

        assert!(validate_move_nodes(&m, &src, &dst).is_ok());

        // Same node rejected.
        assert!(matches!(
            validate_move_nodes(&m, &src, &src),
            Err(LabError::Invalid { .. })
        ));

        // Offline target rejected.
        dst.set_local_online(false);
        assert!(matches!(
            validate_move_nodes(&m, &src, &dst),
            Err(LabError::Conflict { .. })
        ));
        dst.set_local_online(true);

        // Unschedulable target rejected.
        dst.set_schedulable(false);
        assert!(matches!(
            validate_move_nodes(&m, &src, &dst),
            Err(LabError::Conflict { .. })
        ));
        dst.set_schedulable(true);

        // Draining target rejected.
        dst.set_draining(true);
        assert!(matches!(
            validate_move_nodes(&m, &src, &dst),
            Err(LabError::Conflict { .. })
        ));
        dst.set_draining(false);

        // Missing archive_export capability on target rejected.
        dst.set_local_capabilities(NodeCapabilities {
            archive_export: false,
            ..NodeCapabilities::default()
        });
        assert!(matches!(
            validate_move_nodes(&m, &src, &dst),
            Err(LabError::Unsupported { .. })
        ));
    }
}
