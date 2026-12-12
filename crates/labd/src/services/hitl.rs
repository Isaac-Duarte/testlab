//! Human-in-the-loop (`HITL`) takeover/approval gates and per-machine agent input locking.
//!
//! Backed by the PostgreSQL `hitl_approvals` table and an in-memory [`HitlManager`] cache so
//! guest input handlers can check pause state without a database round-trip on the hot path while
//! remaining restart-safe.
//!
//! Per ADR-0006, approval records expose only a human web UI deep-link (`/machines/{id}`), never
//! a `Bearer`-usable console stream URL, and both `takeover` and `resume` require a human browser
//! session (rejecting API tokens with `403 Forbidden`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lab_core::{HitlApproval, HitlRequest, HitlStatus, LabError, LabResult};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db::{self, Db, DbExt};
use crate::services::machines::{audit, emit_machine, load_usable, load_visible};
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

/// Request body for `POST /api/machines/{id}/hitl/{approval_id}/resume`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HitlResumeRequest {
    /// `true` to mark the gate `approved`, `false` to mark it `denied`.
    pub approved: bool,
    /// Optional human operator note recorded in PostgreSQL and the audit log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Response body for `GET /api/machines/{id}/hitl`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HitlMachineState {
    /// Whether agent input is currently paused on this machine (`HITL` gate or verifier lock).
    pub paused: bool,
    /// Active pending `HITL` approval identifier pausing this machine, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_approval_id: Option<Uuid>,
    /// Whether an out-of-band verifier Runbook currently holds the agent input lock.
    pub verifier_locked: bool,
    /// Recent `HITL` approval records for this machine, newest first.
    pub approvals: Vec<HitlApproval>,
}

#[derive(Default)]
struct HitlInner {
    /// Pending `HITL` approval currently pausing agent input on each machine.
    paused_by_approval: HashMap<Uuid, Uuid>,
    /// Temporary out-of-band verifier Runbook input lock per machine.
    verifier_locks: HashMap<Uuid, Uuid>,
    /// Monotonic generation bumped whenever a human resumes a machine (hooks AX epoch bumps).
    resume_generations: HashMap<Uuid, u64>,
}

/// In-memory coordinator for per-machine `HITL` pause gates and out-of-band verifier input locks.
#[derive(Clone, Default)]
pub struct HitlManager {
    inner: Arc<Mutex<HitlInner>>,
}

/// `RAII` guard that releases a machine's temporary out-of-band verifier input lock on drop.
pub struct VerifierInputLockGuard {
    inner: Arc<Mutex<HitlInner>>,
    machine_id: Uuid,
    lock_id: Uuid,
}

impl Drop for VerifierInputLockGuard {
    fn drop(&mut self) {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner.verifier_locks.get(&self.machine_id) == Some(&self.lock_id) {
            inner.verifier_locks.remove(&self.machine_id);
        }
    }
}

impl HitlManager {
    /// Return the active blocking `UUID` (pending `HITL` approval id or verifier lock id) if
    /// agent input is currently paused on `machine_id`.
    #[must_use]
    pub fn is_paused(&self, machine_id: Uuid) -> Option<Uuid> {
        let inner = crate::lock_unpoison(&self.inner);
        inner
            .paused_by_approval
            .get(&machine_id)
            .copied()
            .or_else(|| inner.verifier_locks.get(&machine_id).copied())
    }

    /// Return whether an out-of-band verifier Runbook currently locks `machine_id`.
    #[must_use]
    pub fn is_verifier_locked(&self, machine_id: Uuid) -> bool {
        let inner = crate::lock_unpoison(&self.inner);
        inner.verifier_locks.contains_key(&machine_id)
    }

    /// Return the monotonic human-resume generation counter for `machine_id`.
    #[must_use]
    pub fn resume_generation(&self, machine_id: Uuid) -> u64 {
        let inner = crate::lock_unpoison(&self.inner);
        inner
            .resume_generations
            .get(&machine_id)
            .copied()
            .unwrap_or(0)
    }

    /// Check in-memory pause state first, falling back to PostgreSQL `hitl_approvals` for
    /// restart safety if the machine is not currently cached as paused.
    ///
    /// # Errors
    ///
    /// Returns a database error if querying pending `HITL` approvals fails.
    pub async fn is_paused_checked(&self, db: &Db, machine_id: Uuid) -> LabResult<Option<Uuid>> {
        if let Some(id) = self.is_paused(machine_id) {
            return Ok(Some(id));
        }
        let pending = latest_pending_approval_id(db, machine_id).await?;
        if let Some(approval_id) = pending {
            self.set_approval_paused(machine_id, approval_id);
        }
        Ok(pending)
    }

    /// Reject agent input with `409 Conflict` (`hitl_paused`) when `machine_id` is paused.
    ///
    /// # Errors
    ///
    /// Returns [`LabError::Conflict`] containing `"hitl_paused"` if agent input is paused.
    pub fn require_unpaused(&self, machine_id: Uuid) -> LabResult<()> {
        if let Some(lock_id) = self.is_paused(machine_id) {
            return Err(LabError::conflict(
                format!("hitl_paused: agent input on this machine is paused ({lock_id})"),
                Some(
                    "Wait for the human operator to resolve the HITL gate or for verification to finish, then retry.",
                ),
            ));
        }
        Ok(())
    }

    /// Acquire a temporary `RAII` agent input lock on `machine_id` for an out-of-band verifier
    /// Runbook.
    ///
    /// # Errors
    ///
    /// Returns [`LabError::Conflict`] if the machine is already paused by a `HITL` gate or another
    /// verifier run.
    pub fn acquire_verifier_lock(&self, machine_id: Uuid) -> LabResult<VerifierInputLockGuard> {
        let mut inner = crate::lock_unpoison(&self.inner);
        if let Some(approval_id) = inner.paused_by_approval.get(&machine_id) {
            return Err(LabError::conflict(
                format!("hitl_paused: machine is paused pending human approval ({approval_id})"),
                Some("Resolve the active HITL gate before running an out-of-band verifier."),
            ));
        }
        if inner.verifier_locks.contains_key(&machine_id) {
            return Err(LabError::conflict(
                "A verifier Runbook is already running on this machine",
                Some("Wait for the current verification run to complete and try again."),
            ));
        }
        let lock_id = Uuid::new_v4();
        inner.verifier_locks.insert(machine_id, lock_id);
        Ok(VerifierInputLockGuard {
            inner: self.inner.clone(),
            machine_id,
            lock_id,
        })
    }

    fn set_approval_paused(&self, machine_id: Uuid, approval_id: Uuid) {
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.paused_by_approval.insert(machine_id, approval_id);
    }

    fn sync_pending_approval(&self, machine_id: Uuid, latest_pending: Option<Uuid>) {
        let mut inner = crate::lock_unpoison(&self.inner);
        match latest_pending {
            Some(id) => {
                inner.paused_by_approval.insert(machine_id, id);
            }
            None => {
                inner.paused_by_approval.remove(&machine_id);
            }
        }
    }

    fn bump_resume_generation(&self, machine_id: Uuid) -> u64 {
        let mut inner = crate::lock_unpoison(&self.inner);
        let generation = inner.resume_generations.entry(machine_id).or_insert(0);
        *generation = generation.saturating_add(1);
        *generation
    }
}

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

    let active_approval_id = approvals
        .iter()
        .find(|a| a.status == HitlStatus::Pending)
        .map(|a| a.id);
    st.hitl.sync_pending_approval(m.id, active_approval_id);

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

    let updated = sqlx::query(
        "UPDATE hitl_approvals
         SET status = $1, resolved_by = $2, resolution_note = $3, resolved_at = $4
         WHERE id = $5 AND machine_id = $6 AND status = 'pending'",
    )
    .bind(status_as_str(next_status))
    .bind(&user.0.login)
    .bind(note)
    .bind(resolved_at)
    .bind(approval_id)
    .bind(m.id)
    .execute(&st.db)
    .await
    .db()?;

    if updated.rows_affected() == 0 {
        let existing = load_approval_row(&st.db, m.id, approval_id).await?;
        return Err(LabError::conflict(
            format!(
                "HITL approval {} is already {}",
                existing.id,
                status_as_str(existing.status)
            ),
            Some("Each HITL approval can only be resolved once."),
        ));
    }

    let remaining_pending = latest_pending_approval_id(&st.db, m.id).await?;
    st.hitl.sync_pending_approval(m.id, remaining_pending);
    let resume_gen = st.hitl.bump_resume_generation(m.id);
    st.ui_epochs.invalidate(m.id);

    let approval = load_approval_row(&st.db, m.id, approval_id).await?;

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

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use crate::test_support::{TEST_USER_HEADER, TestApp};

    pub(crate) const ALICE: &str = "alice@example.com";
    pub(crate) const BOB: &str = "bob@example.com";

    pub(crate) async fn call(
        app: &TestApp,
        method: &str,
        uri: &str,
        user: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(u) = user {
            req = req.header(TEST_USER_HEADER, u);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = app.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, v)
    }

    pub(crate) async fn get(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Value) {
        call(app, "GET", uri, Some(user), None).await
    }

    pub(crate) async fn post(
        app: &TestApp,
        uri: &str,
        user: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(app, "POST", uri, Some(user), Some(body)).await
    }

    pub(crate) async fn create_ready(app: &TestApp, user: &str, name: &str) -> Value {
        let (s, v) = post(
            app,
            "/api/machines",
            user,
            json!({
                "name": name,
                "os": "linux",
                "os_variant": "ubuntu-24.04",
                "size": "small",
            }),
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "create {name}: {v}");
        let jid = v["job"]["id"].as_str().unwrap().to_owned();
        let mid = v["machine"]["id"].as_str().unwrap().to_owned();
        for _ in 0..200 {
            let (_, j) = get(app, &format!("/api/jobs/{jid}"), user).await;
            let state = j["state"].as_str().unwrap();
            if state == "succeeded" {
                let (_, m) = get(app, &format!("/api/machines/{mid}"), user).await;
                return m;
            }
            assert!(
                state != "failed" && state != "cancelled",
                "create {name} job ended in {state}: {j}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("create {name} job timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::{ALICE, BOB, create_ready, get, post};
    use super::*;
    use crate::test_support::test_app;

    #[test]
    fn hitl_manager_pause_verifier_lock_and_generation() {
        let mgr = HitlManager::default();
        let mid = Uuid::new_v4();
        let aid = Uuid::new_v4();

        assert_eq!(mgr.is_paused(mid), None);
        assert!(mgr.require_unpaused(mid).is_ok());
        assert_eq!(mgr.resume_generation(mid), 0);

        // Acquiring a verifier lock pauses agent input and releases cleanly on drop.
        let guard = mgr.acquire_verifier_lock(mid).unwrap();
        assert!(mgr.is_verifier_locked(mid));
        assert!(mgr.is_paused(mid).is_some());
        let err = mgr.require_unpaused(mid).unwrap_err();
        assert!(err.to_string().contains("hitl_paused"));
        // Second verifier lock conflicts.
        assert!(matches!(
            mgr.acquire_verifier_lock(mid),
            Err(LabError::Conflict { .. })
        ));
        drop(guard);

        assert!(!mgr.is_verifier_locked(mid));
        assert_eq!(mgr.is_paused(mid), None);

        // HITL approval pause blocks verifier lock and agent input until synced clear.
        mgr.set_approval_paused(mid, aid);
        assert_eq!(mgr.is_paused(mid), Some(aid));
        assert!(matches!(
            mgr.acquire_verifier_lock(mid),
            Err(LabError::Conflict { .. })
        ));

        mgr.sync_pending_approval(mid, None);
        assert_eq!(mgr.is_paused(mid), None);
        assert_eq!(mgr.bump_resume_generation(mid), 1);
        assert_eq!(mgr.resume_generation(mid), 1);
    }

    #[test]
    fn console_deep_link_is_human_web_route_only() {
        let id = Uuid::nil();
        assert_eq!(
            machine_console_deep_link(id),
            "/machines/00000000-0000-0000-0000-000000000000"
        );
    }

    #[tokio::test]
    async fn hitl_lifecycle_token_rejection_and_restart_recovery() {
        use axum::http::StatusCode;
        use lab_core::TokenScope;
        use serde_json::json;

        use crate::auth::{AuthMethod, TokenClaims};

        let app = test_app().await;
        let m = create_ready(&app, ALICE, "hitl-vm").await;
        let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();
        let other = create_ready(&app, ALICE, "other-vm").await;
        let other_id: Uuid = other["id"].as_str().unwrap().parse().unwrap();

        // 1. Request human takeover via HTTP.
        let (status, body) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/request"),
            ALICE,
            json!({
                "reason": "2FA code required",
                "action_summary": "Enter OTP on SSO prompt"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let approval_id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(body["status"], "pending");
        assert_eq!(body["console_url"], format!("/machines/{mid}"));
        assert!(app.state.hitl.is_paused(mid).is_some());

        // 2. GET /api/machines/{id}/hitl returns paused state + approval list.
        let (status, state_body) = get(&app, &format!("/api/machines/{mid}/hitl"), ALICE).await;
        assert_eq!(status, StatusCode::OK, "{state_body}");
        assert_eq!(state_body["paused"], true);
        assert_eq!(state_body["active_approval_id"], approval_id.to_string());
        assert_eq!(state_body["approvals"].as_array().unwrap().len(), 1);

        // 3. GET /api/machines/{id}/hitl/{approval_id} works on owning machine and 404s on another.
        let (status, single) = get(
            &app,
            &format!("/api/machines/{mid}/hitl/{approval_id}"),
            ALICE,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{single}");
        assert_eq!(single["id"], approval_id.to_string());

        let (status, _) = get(
            &app,
            &format!("/api/machines/{other_id}/hitl/{approval_id}"),
            ALICE,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // 4. Defense-in-depth (ADR-0006): Bearer API tokens are rejected with 403 on takeover & resume.
        let alice_user = crate::db::get_user_by_login(&app.state.db, ALICE)
            .await
            .unwrap()
            .unwrap();
        let token_user = CurrentUser::new(
            alice_user,
            AuthMethod::ApiToken(TokenClaims {
                id: Uuid::new_v4(),
                name: "cua-bot".into(),
                token_prefix: "lab_12345678".into(),
                scopes: vec![TokenScope::Guest, TokenScope::Read, TokenScope::Vm],
                machine_prefix: None,
            }),
        );
        assert!(matches!(
            takeover(&app.state, &token_user, mid, approval_id).await,
            Err(LabError::Forbidden { .. })
        ));
        assert!(matches!(
            resume(
                &app.state,
                &token_user,
                mid,
                approval_id,
                &HitlResumeRequest {
                    approved: true,
                    note: None
                }
            )
            .await,
            Err(LabError::Forbidden { .. })
        ));

        // 5. Non-owner without share cannot take over.
        let _ = get(&app, "/api/me", BOB).await;
        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
            BOB,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // 6. Restart recovery: clear in-memory pause and verify PG restores it.
        app.state.hitl.sync_pending_approval(mid, None);
        assert_eq!(app.state.hitl.is_paused(mid), None);
        assert_eq!(
            app.state
                .hitl
                .is_paused_checked(&app.state.db, mid)
                .await
                .unwrap(),
            Some(approval_id)
        );
        assert_eq!(app.state.hitl.is_paused(mid), Some(approval_id));

        // 7. Human takeover succeeds and keeps machine paused.
        let (status, took) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
            ALICE,
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{took}");
        assert_eq!(took["status"], "pending");
        assert_eq!(app.state.hitl.is_paused(mid), Some(approval_id));

        // 8. Human resume approves, clears pause, bumps resume_generation, and forbids double-resolve.
        let gen_before = app.state.hitl.resume_generation(mid);
        let (status, resumed) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
            ALICE,
            json!({ "approved": true, "note": "Completed 2FA" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resumed}");
        assert_eq!(resumed["status"], "approved");
        assert_eq!(resumed["resolved_by"], ALICE);
        assert!(resumed["resolved_at"].is_string());
        assert_eq!(app.state.hitl.is_paused(mid), None);
        assert_eq!(app.state.hitl.resume_generation(mid), gen_before + 1);

        let (status, _) = post(
            &app,
            &format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
            ALICE,
            json!({ "approved": false }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
}
