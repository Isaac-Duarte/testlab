//! Snapshots of a machine. Taking, reverting and deleting run as jobs; listing is direct.
//!
//! Everyone can list a machine's snapshots; whoever may use the machine can take one;
//! going back to one and deleting one stay with the owner and admins (ADR-0002 #2).

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{CreateSnapshotRequest, Job, JobKind, LabError, LabResult, MachineState, Snapshot};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::services::machines::{
    self, AuditedJobSpec, emit_machine, load_manageable, load_usable, load_visible,
    node_for_machine,
};
use crate::state::AppState;

fn validate_snapshot_name(name: &str) -> LabResult<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err(LabError::invalid(
            format!("\"{name}\" isn't a valid snapshot name"),
            Some("Use up to 64 letters, numbers, dots, dashes or underscores, like before-update."),
        ));
    }
    Ok(())
}

/// The "clean" snapshot (taken when the machine is created) is what "Reset to clean" goes
/// back to, so nobody deletes it through Testlab, admins included (ADR-0002 has no admin
/// override for it). Deleting the machine removes it with the rest.
fn refuse_clean(name: &str) -> LabResult<()> {
    if name == machines::CLEAN_SNAPSHOT {
        return Err(LabError::invalid(
            "The \"clean\" snapshot can't be deleted: Reset to clean needs it",
            Some(
                "Delete other snapshots to free space, or delete the machine to remove all of them.",
            ),
        ));
    }
    Ok(())
}

/// List snapshots saved on a machine, enriched with creator and installed-pack metadata.
#[utoipa::path(get, path = "/machines/{id}/snapshots", tag = "snapshots", params(("id" = Uuid, Path, description = "Machine id")), responses((status = 200, body = Vec<Snapshot>)))]
pub async fn list_snapshots(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<Snapshot>>> {
    let m = load_visible(&st, &user, id).await?;
    if m.state == MachineState::Archived {
        // Its snapshots were folded into the archive (names are in `machine.archive`).
        return Ok(ApiJson(vec![]));
    }
    let provider = node_for_machine(&st, &m).await?.provider();
    let mut list = provider
        .require_snapshots()?
        .snapshots(&m.backend_ref)
        .await?;
    let meta = db::snapshot_meta_map(&st.db, id).await?;
    let clean_pack_ids = meta
        .get(machines::CLEAN_SNAPSHOT)
        .map(|cm| db::installed_pack_ids(&cm.packs_snapshot))
        .unwrap_or_default();
    for s in &mut list {
        if let Some(m_entry) = meta.get(&s.name) {
            if s.created_by.is_none() {
                s.created_by = Some(m_entry.created_by.clone());
            }
            s.packs_snapshot = m_entry.packs_snapshot.clone();
        }
        s.clean_packs.clone_from(&clean_pack_ids);
    }
    Ok(ApiJson(list))
}

/// Take a named snapshot of a machine (runs asynchronously as a job).
#[utoipa::path(post, path = "/machines/{id}/snapshots", tag = "snapshots", params(("id" = Uuid, Path, description = "Machine id")), request_body = CreateSnapshotRequest, responses((status = 202, body = Job)))]
pub async fn create_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<CreateSnapshotRequest>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    validate_snapshot_name(&req.name)?;
    let m = load_usable(&st, &user, id).await?;
    if matches!(m.state, MachineState::Creating | MachineState::Deleting) {
        return Err(LabError::conflict(
            "This machine is still being set up or removed",
            Some("Wait for that to finish first."),
        )
        .into());
    }
    if m.state == MachineState::Hibernated {
        return Err(LabError::conflict(
            format!("{} is hibernated", m.name),
            Some(
                "Resume it or use Force stop to discard its saved state before taking a snapshot.",
            ),
        )
        .into());
    }
    if m.state == MachineState::Running && m.wifi.is_some() {
        return Err(LabError::conflict(
            format!(
                "Can't take a live snapshot of {} while a physical USB Wi-Fi adapter is attached",
                m.name
            ),
            Some("Detach the USB Wi-Fi adapter or stop the machine first."),
        )
        .into());
    }
    let provider = node_for_machine(&st, &m).await?.provider();
    let (name, desc, backend_ref) = (
        req.name.clone(),
        req.description.clone(),
        m.backend_ref.clone(),
    );
    let (st2, login, variant, was_running) = (
        st.clone(),
        user.0.login.clone(),
        m.os_variant.clone(),
        m.state == MachineState::Running,
    );
    let job = machines::audited_job(
        &st,
        &user,
        AuditedJobSpec {
            kind: JobKind::Snapshot,
            machine: &m,
            message: format!("Waiting to snapshot {}", m.name),
            steps: vec![],
            action: "snapshot.create",
            detail: serde_json::json!({ "snapshot": &req.name }),
        },
        move |ctx| async move {
            ctx.time_as(crate::estimates::SNAPSHOT, variant);
            ctx.update(format!("Taking snapshot \"{name}\""), Some(0.2))
                .await?;
            provider
                .require_snapshots()?
                .snapshot(&backend_ref, &name, &desc)
                .await?;
            // QEMU internal `savevm` transiently pauses vCPUs while capturing RAM state.
            // Briefly wait for the hypervisor to report non-Paused before releasing the job lock
            // so the post-job reconciler pass does not observe a lingering Paused frame.
            if was_running {
                for _ in 0..20 {
                    if ctx.cancellation().is_cancelled() {
                        break;
                    }
                    match provider.state(&backend_ref).await {
                        Ok(MachineState::Paused) => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        _ => break,
                    }
                }
            }
            db::record_snapshot(&st2.db, id, &name, &login).await?;
            ctx.update(format!("Snapshot \"{name}\" taken"), Some(1.0))
                .await
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Roll the machine back to a snapshot (everything since is lost).
#[utoipa::path(post, path = "/machines/{id}/snapshots/{name}/revert", tag = "snapshots", params(("id" = Uuid, Path, description = "Machine id"), ("name" = String, Path, description = "Snapshot name")), responses((status = 202, body = Job)))]
pub async fn revert_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    validate_snapshot_name(&name)?;
    let m = load_manageable(&st, &user, id, "go back to a snapshot").await?;
    machines::not_archived(&m)?;
    // A snapshot taken while the machine ran brings it back running: on a stopped machine
    // that's a start, so Start's checks apply (unknown snapshots are treated the same way).
    if !machines::is_active(&m.state)
        && db::snapshot_was_running(&st.db, id, &name).await? != Some(false)
    {
        machines::check_can_run(&st, &user, &m).await?;
    }
    let provider = node_for_machine(&st, &m).await?.provider();
    let (st2, snap, backend_ref, m2) = (st.clone(), name.clone(), m.backend_ref.clone(), m.clone());
    let job = machines::audited_job(
        &st,
        &user,
        AuditedJobSpec {
            kind: JobKind::Revert,
            machine: &m,
            message: format!("Waiting to revert {}", m.name),
            steps: vec![],
            action: "snapshot.revert",
            detail: serde_json::json!({ "snapshot": &name }),
        },
        move |ctx| async move {
            ctx.update(format!("Reverting to \"{snap}\""), Some(0.2))
                .await?;
            provider
                .require_snapshots()?
                .revert(&backend_ref, &snap)
                .await?;
            st2.ui_epochs.invalidate(id);
            st2.display_geometry_cache.invalidate(id);
            // Reverting can change power state (snapshots of running machines resume running).
            let mut is_running = false;
            if let Ok(state) = provider.state(&backend_ref).await {
                is_running = state == MachineState::Running;
                let ip = provider.ip_address(&backend_ref).await.ok().flatten();
                db::set_machine_state(&st2.db, id, &state, ip.as_deref()).await?;
            }
            if is_running {
                // Live RAM+disk snapshot revert restores the guest clock from the snapshot's
                // timestamp; briefly wait for QGA and sync the clock (best-effort, never fails revert).
                let wait_limit =
                    std::time::Duration::from_secs(st2.config.ready_timeout_secs.min(15));
                if !wait_limit.is_zero() && crate::guest::expects_agent(&st2, &m2).await {
                    match crate::guest::wait_up(&ctx, &provider, &m2, wait_limit, None, 0.75).await
                    {
                        Ok(_) => {
                            machines::sync_guest_clock(&ctx, &provider, &m2, "revert").await;
                        }
                        Err(_) if ctx.cancellation().is_cancelled() => {
                            let _ = ctx
                                .log("Cancelled while waiting for guest agent after revert; skipping clock sync")
                                .await;
                        }
                        Err(e) => {
                            tracing::warn!(
                                machine = %m2.name,
                                backend_ref = %m2.backend_ref,
                                error = %e,
                                "guest agent did not respond after revert; attempting clock sync anyway"
                            );
                            let _ = ctx
                                .log(format!(
                                    "Guest agent didn't answer within {} s after revert; attempting clock sync anyway",
                                    wait_limit.as_secs()
                                ))
                                .await;
                            machines::sync_guest_clock(&ctx, &provider, &m2, "revert").await;
                        }
                    }
                } else {
                    machines::sync_guest_clock(&ctx, &provider, &m2, "revert").await;
                }
            }
            // Restore software pack states from snapshot_meta.packs_snapshot_json and recheck on_revert packs.
            crate::packs::health::after_revert(&st2, &provider, id, &snap, is_running).await?;
            emit_machine(&st2, id).await?;
            // The snapshot's definition carries the network it was taken with; reapply.
            crate::netcond::after_boot(&st2, id, Some(&ctx), true).await;
            crate::thermal::sync_machine(&st2, id, Some(&ctx)).await;
            crate::battery::sync_machine(&st2, id, Some(&ctx)).await;
            crate::wifi::reconcile_after_revert(&st2, id, Some(&ctx)).await;
            ctx.update(format!("Reverted to \"{snap}\""), Some(1.0))
                .await
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}

/// Delete a named snapshot from a machine (the baseline `clean` snapshot cannot be deleted).
#[utoipa::path(delete, path = "/machines/{id}/snapshots/{name}", tag = "snapshots", params(("id" = Uuid, Path, description = "Machine id"), ("name" = String, Path, description = "Snapshot name")), responses((status = 202, body = Job)))]
pub async fn delete_snapshot(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, name)): ApiPath<(Uuid, String)>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    validate_snapshot_name(&name)?;
    let m = load_manageable(&st, &user, id, "delete snapshots").await?;
    machines::not_archived(&m)?;
    refuse_clean(&name)?;
    let provider = node_for_machine(&st, &m).await?.provider();
    let (st2, snap, backend_ref) = (st.clone(), name.clone(), m.backend_ref.clone());
    let job = machines::audited_job(
        &st,
        &user,
        AuditedJobSpec {
            kind: JobKind::DeleteSnapshot,
            machine: &m,
            message: format!("Waiting to delete snapshot \"{name}\""),
            steps: vec![],
            action: "snapshot.delete",
            detail: serde_json::json!({ "snapshot": &name }),
        },
        move |ctx| async move {
            ctx.update(format!("Deleting snapshot \"{snap}\""), Some(0.2))
                .await?;
            provider
                .require_snapshots()?
                .delete_snapshot(&backend_ref, &snap)
                .await?;
            db::forget_snapshot(&st2.db, id, &snap).await?;
            ctx.update(format!("Snapshot \"{snap}\" deleted"), Some(1.0))
                .await
        },
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
