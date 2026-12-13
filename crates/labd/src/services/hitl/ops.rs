//! PostgreSQL `hitl_approvals` operations: `request_human`, `get_approval`, `list_approvals`,
//! `takeover`, and `resume`.

use lab_core::{
    HitlApproval, HitlRequest, HitlStatus, LabError, LabResult, MachineState, OsFamily,
};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{HitlMachineState, HitlResumeRequest};
use crate::auth::CurrentUser;
use crate::db::{self, Db, DbExt};
use crate::services::machines::{audit, emit_machine, load_usable, load_visible, node_for_machine};
use crate::services::trajectory::{NewTrajectoryEvent, actor_label, append_event};
use crate::state::AppState;

/// Maximum length of a `HITL` request reason string (in Unicode scalar values).
const MAX_REASON_CHARS: usize = 1000;
/// Maximum length of an optional `HITL` action summary (in Unicode scalar values).
const MAX_ACTION_SUMMARY_CHARS: usize = 2000;
/// Maximum length of an optional human resolution note (in Unicode scalar values).
const MAX_RESOLUTION_NOTE_CHARS: usize = 2000;
/// Maximum recent approval rows returned by `GET /api/machines/{id}/hitl`.
const MAX_LIST_APPROVALS: i64 = 50;

#[derive(FromRow)]
struct HitlRow {
    id: Uuid,
    machine_id: Uuid,
    status: String,
    reason: String,
    resolved_by: Option<String>,
    created_at: OffsetDateTime,
    resolved_at: Option<OffsetDateTime>,
}

impl HitlRow {
    fn into_model(self) -> LabResult<HitlApproval> {
        let status = parse_status(&self.status)?;
        Ok(HitlApproval {
            id: self.id,
            machine_id: self.machine_id,
            status,
            reason: self.reason,
            console_url: machine_console_deep_link(self.machine_id),
            created_at: self.created_at,
            resolved_at: self.resolved_at,
            resolved_by: self.resolved_by,
        })
    }
}

/// Human web UI deep-link for a machine (`ADR-0006`: never a `Bearer`-usable console stream URL).
#[must_use]
pub fn machine_console_deep_link(machine_id: Uuid) -> String {
    format!("/machines/{machine_id}")
}

fn status_as_str(status: HitlStatus) -> &'static str {
    match status {
        HitlStatus::Pending => "pending",
        HitlStatus::Approved => "approved",
        HitlStatus::Denied => "denied",
        HitlStatus::Expired => "expired",
    }
}

fn parse_status(raw: &str) -> LabResult<HitlStatus> {
    match raw {
        "pending" => Ok(HitlStatus::Pending),
        "approved" => Ok(HitlStatus::Approved),
        "denied" => Ok(HitlStatus::Denied),
        "expired" => Ok(HitlStatus::Expired),
        other => Err(LabError::Other(
            format!("unknown hitl_approvals.status value '{other}'").into(),
        )),
    }
}

async fn latest_pending_approval_id(db: &Db, machine_id: Uuid) -> LabResult<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM hitl_approvals
         WHERE machine_id = $1 AND status = 'pending'
         ORDER BY created_at DESC
         LIMIT 1",
    )
    .bind(machine_id)
    .fetch_optional(db)
    .await
    .db()
}

pub(super) async fn all_pending_approval_ids(db: &Db) -> LabResult<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(
        "SELECT DISTINCT ON (machine_id) machine_id, id
         FROM hitl_approvals
         WHERE status = 'pending'
         ORDER BY machine_id, created_at DESC",
    )
    .fetch_all(db)
    .await
    .db()
}

async fn load_approval_row(
    db: &Db,
    machine_id: Uuid,
    approval_id: Uuid,
) -> LabResult<HitlApproval> {
    let row: Option<HitlRow> = sqlx::query_as(
        "SELECT id, machine_id, status, reason, resolved_by, created_at, resolved_at
         FROM hitl_approvals
         WHERE id = $1 AND machine_id = $2",
    )
    .bind(approval_id)
    .bind(machine_id)
    .fetch_optional(db)
    .await
    .db()?;
    row.ok_or_else(|| LabError::not_found("That HITL approval"))?
        .into_model()
}

/// Pause agent input on `machine_id` and open a new `Pending` `HITL` approval gate.
///
/// # Errors
///
/// Returns an error if validation fails, the machine is not usable or is imported, or PostgreSQL
/// fails to record the approval.
pub async fn request_human(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    req: &HitlRequest,
) -> LabResult<HitlApproval> {
    let reason = req.reason.trim();
    if reason.is_empty() {
        return Err(LabError::invalid(
            "Provide a non-empty reason for human takeover or approval",
            Some("Example: {\"reason\": \"2FA challenge on sign-in screen\"}."),
        )
        .on_field("reason"));
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(LabError::invalid(
            format!("reason exceeds {MAX_REASON_CHARS} characters"),
            None,
        )
        .on_field("reason"));
    }
    let action_summary = req
        .action_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(summary) = action_summary
        && summary.chars().count() > MAX_ACTION_SUMMARY_CHARS
    {
        return Err(LabError::invalid(
            format!("action_summary exceeds {MAX_ACTION_SUMMARY_CHARS} characters"),
            None,
        )
        .on_field("action_summary"));
    }

    let m = load_usable(st, user, machine_id).await?;
    if m.imported {
        return Err(LabError::forbidden(
            format!(
                "{} is an imported machine, so HITL agent gates are not allowed",
                m.name
            ),
            Some("Only Testlab-created machines support CUA HITL gates."),
        ));
    }

    let id = Uuid::new_v4();
    let created_at = db::now();
    let requested_by = actor_label(user);
    {
        let lock = st.hitl.machine_lock(m.id);
        let _guard = lock.lock().await;
        st.hitl.ensure_warmed(&st.db).await?;
        sqlx::query(
            "INSERT INTO hitl_approvals
                (id, machine_id, status, reason, action_summary, requested_by, created_at)
             VALUES ($1, $2, 'pending', $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(m.id)
        .bind(reason)
        .bind(action_summary)
        .bind(&requested_by)
        .bind(created_at)
        .execute(&st.db)
        .await
        .db()?;

        st.hitl.set_approval_paused(m.id, id);
    }

    let approval = HitlApproval {
        id,
        machine_id: m.id,
        status: HitlStatus::Pending,
        reason: reason.to_owned(),
        console_url: machine_console_deep_link(m.id),
        created_at,
        resolved_at: None,
        resolved_by: None,
    };

    if let Err(e) = audit(
        st,
        user,
        "machine.hitl.request",
        &m,
        serde_json::json!({
            "approval_id": id,
            "reason": reason,
            "has_action_summary": action_summary.is_some(),
        }),
    )
    .await
    {
        tracing::warn!(error = %e, approval_id = %id, "hitl request audit failed");
    }

    let _ = append_event(
        st,
        NewTrajectoryEvent {
            machine_id: m.id,
            actor: requested_by,
            tool: "guest_request_human".into(),
            intent: Some(reason.to_owned()),
            args_redacted: serde_json::json!({
                "approval_id": id,
                "has_action_summary": action_summary.is_some(),
            }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: None,
        },
    )
    .await;

    let _ = emit_machine(st, m.id).await;
    st.webhooks.emit(
        st,
        lab_core::WebhookEventKind::HitlRequested,
        format!("Human input requested on {}", m.name),
        reason.to_owned(),
        serde_json::json!({
            "approval_id": id,
            "machine_id": m.id,
            "machine_name": m.name,
            "console_url": approval.console_url,
        }),
    );
    Ok(approval)
}

/// Fetch one `HITL` approval record scoped strictly to `machine_id`.
///
/// # Errors
///
/// Returns `NotFound` if the machine or approval does not exist on that machine.
pub async fn get_approval(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    approval_id: Uuid,
) -> LabResult<HitlApproval> {
    let m = load_visible(st, user, machine_id).await?;
    load_approval_row(&st.db, m.id, approval_id).await
}

/// List recent `HITL` approvals for `machine_id` together with the current pause state.
///
/// # Errors
///
/// Returns an error if the machine is not visible or querying PostgreSQL fails.
pub async fn list_approvals(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
) -> LabResult<HitlMachineState> {
    let m = load_visible(st, user, machine_id).await?;
    // Ensure one-shot restart warm-up has run, but NEVER overwrite `paused_by_approval` from this
    // read-only endpoint (doing so would race concurrent `request_human` / truncate at LIMIT 50).
    st.hitl.ensure_warmed(&st.db).await?;
    let rows: Vec<HitlRow> = sqlx::query_as(
        "SELECT id, machine_id, status, reason, resolved_by, created_at, resolved_at
         FROM hitl_approvals
         WHERE machine_id = $1
         ORDER BY created_at DESC
         LIMIT $2",
    )
    .bind(m.id)
    .bind(MAX_LIST_APPROVALS)
    .fetch_all(&st.db)
    .await
    .db()?;

    let approvals: Vec<HitlApproval> = rows
        .into_iter()
        .map(HitlRow::into_model)
        .collect::<LabResult<_>>()?;

    let active_approval_id = latest_pending_approval_id(&st.db, m.id).await?;

    let verifier_locked = st.hitl.is_verifier_locked(m.id);
    let paused = active_approval_id.is_some() || verifier_locked;

    Ok(HitlMachineState {
        paused,
        active_approval_id,
        verifier_locked,
        approvals,
    })
}

/// Human-only acknowledgement that an operator is taking over the live console for a pending
/// `HITL` approval gate. Keeps agent input paused until [`resume`] is called.
///
/// # Errors
///
/// Returns `403 Forbidden` for `Bearer` API tokens (ADR-0006), `404` if unknown, or `409 Conflict`
/// if the approval is no longer `Pending`.
pub async fn takeover(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    approval_id: Uuid,
) -> LabResult<HitlApproval> {
    // Defense in depth alongside `auth.rs` route scope enforcement (ADR-0006).
    user.require_human_session()?;
    let m = load_usable(st, user, machine_id).await?;
    let approval = {
        let lock = st.hitl.machine_lock(m.id);
        let _guard = lock.lock().await;
        st.hitl.ensure_warmed(&st.db).await?;
        let approval = load_approval_row(&st.db, m.id, approval_id).await?;
        if approval.status != HitlStatus::Pending {
            return Err(LabError::conflict(
                format!(
                    "HITL approval {} is already {}",
                    approval.id,
                    status_as_str(approval.status)
                ),
                Some("Only pending HITL requests can be taken over."),
            ));
        }
        // Ensure the pause lock is present in memory even after a controller restart.
        st.hitl.set_approval_paused(m.id, approval.id);
        approval
    };

    if let Err(e) = audit(
        st,
        user,
        "machine.hitl.takeover",
        &m,
        serde_json::json!({
            "approval_id": approval.id,
            "operator": &user.0.login,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, approval_id = %approval.id, "hitl takeover audit failed");
    }

    let _ = append_event(
        st,
        NewTrajectoryEvent {
            machine_id: m.id,
            actor: user.0.login.clone(),
            tool: "hitl_takeover".into(),
            intent: Some("Human operator took over console".into()),
            args_redacted: serde_json::json!({
                "approval_id": approval.id,
            }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: None,
        },
    )
    .await;

    let _ = emit_machine(st, m.id).await;
    Ok(approval)
}

/// Human-only resolution of a pending `HITL` approval gate. Marks the row `approved` or `denied`,
/// clears the machine's pause lock (if no other pending gates remain), and bumps the machine's
/// resume generation (invalidating prior accessibility-tree epochs once integrated).
///
/// # Errors
///
/// Returns `403 Forbidden` for `Bearer` API tokens (ADR-0006), `400` on invalid note length,
/// `404` if unknown, or `409 Conflict` if the approval was already resolved.
pub async fn resume(
    st: &AppState,
    user: &CurrentUser,
    machine_id: Uuid,
    approval_id: Uuid,
    req: &HitlResumeRequest,
) -> LabResult<HitlApproval> {
    // Defense in depth alongside `auth.rs` route scope enforcement (ADR-0006).
    user.require_human_session()?;
    let note = req.note.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(n) = note
        && n.chars().count() > MAX_RESOLUTION_NOTE_CHARS
    {
        return Err(LabError::invalid(
            format!("note exceeds {MAX_RESOLUTION_NOTE_CHARS} characters"),
            None,
        )
        .on_field("note"));
    }

    let m = load_usable(st, user, machine_id).await?;
    let next_status = if req.approved {
        HitlStatus::Approved
    } else {
        HitlStatus::Denied
    };
    let resolved_at = db::now();

    let (approval, remaining_pending, resume_gen) = {
        let lock = st.hitl.machine_lock(m.id);
        let _guard = lock.lock().await;
        st.hitl.ensure_warmed(&st.db).await?;

        let updated_row: Option<HitlRow> = sqlx::query_as(
            "UPDATE hitl_approvals
             SET status = $1, resolved_by = $2, resolution_note = $3, resolved_at = $4
             WHERE id = $5 AND machine_id = $6 AND status = 'pending'
             RETURNING id, machine_id, status, reason, resolved_by, created_at, resolved_at",
        )
        .bind(status_as_str(next_status))
        .bind(&user.0.login)
        .bind(note)
        .bind(resolved_at)
        .bind(approval_id)
        .bind(m.id)
        .fetch_optional(&st.db)
        .await
        .db()?;

        let Some(row) = updated_row else {
            let existing = load_approval_row(&st.db, m.id, approval_id).await?;
            return Err(LabError::conflict(
                format!(
                    "HITL approval {} is already {}",
                    existing.id,
                    status_as_str(existing.status)
                ),
                Some("Each HITL approval can only be resolved once."),
            ));
        };
        let approval = row.into_model()?;

        let remaining_pending = latest_pending_approval_id(&st.db, m.id).await?;
        st.hitl.sync_pending_approval(m.id, remaining_pending);
        let resume_gen = st.hitl.bump_resume_generation(m.id);
        st.ui_epochs.invalidate(m.id);
        (approval, remaining_pending, resume_gen)
    };

    // On Windows, a human browser takeover uses RDP, which detaches the console desktop session
    // upon disconnect. Best-effort reattach via `tscon.exe /dest:console` so post-takeover
    // `guest_ui_tree` works immediately without requiring a separate `guest_unlock` call.
    if m.os == OsFamily::Windows
        && m.state == MachineState::Running
        && remaining_pending.is_none()
        && let Ok(node) = node_for_machine(st, &m).await
    {
        let provider = node.provider();
        if crate::services::guest::unlock::reattach_windows_console(st, &m, provider.as_ref()).await
        {
            tracing::info!(
                machine = %m.id,
                approval_id = %approval.id,
                "reattached Windows console session via tscon after HITL resume"
            );
        }
    }

    if let Err(e) = audit(
        st,
        user,
        "machine.hitl.resume",
        &m,
        serde_json::json!({
            "approval_id": approval.id,
            "status": status_as_str(next_status),
            "resolved_by": &user.0.login,
            "has_note": note.is_some(),
            "resume_generation": resume_gen,
        }),
    )
    .await
    {
        tracing::warn!(error = %e, approval_id = %approval.id, "hitl resume audit failed");
    }

    let _ = append_event(
        st,
        NewTrajectoryEvent {
            machine_id: m.id,
            actor: user.0.login.clone(),
            tool: "hitl_resume".into(),
            intent: Some(if req.approved {
                "Human operator approved and resumed agent".into()
            } else {
                "Human operator denied HITL request".into()
            }),
            args_redacted: serde_json::json!({
                "approval_id": approval.id,
                "approved": req.approved,
                "resume_generation": resume_gen,
            }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: None,
        },
    )
    .await;

    let _ = emit_machine(st, m.id).await;
    Ok(approval)
}
