//! Human-in-the-loop (`HITL`) takeover/approval gates and per-machine agent input locking.
//!
//! Backed by the PostgreSQL `hitl_approvals` table and an in-memory [`HitlManager`] cache so
//! guest input handlers can check pause state without a database round-trip on the hot path while
//! remaining restart-safe.
//!
//! Per ADR-0006, approval records expose only a human web UI deep-link (`/machines/{id}`), never
//! a `Bearer`-usable console stream URL, and both `takeover` and `resume` require a human browser
//! session (rejecting API tokens with `403 Forbidden`).

mod ops;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lab_core::{HitlApproval, LabError, LabResult};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use self::ops::all_pending_approval_ids;
use crate::db::Db;

pub use ops::{
    get_approval, list_approvals, machine_console_deep_link, request_human, resume, takeover,
};

#[cfg(test)]
pub(crate) use tests::test_helpers;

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
    warmed: Arc<AtomicBool>,
    warm_lock: Arc<tokio::sync::Mutex<()>>,
    /// Per-machine async locks serializing DB mutations and in-memory pause-gate cache updates
    /// across `request_human`, `takeover`, and `resume` so concurrent calls can never wipe a
    /// live pause gate.
    machine_locks: Arc<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>,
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

    /// Return whether pending `HITL` approvals have already been loaded from PostgreSQL.
    #[must_use]
    pub fn is_warmed(&self) -> bool {
        self.warmed.load(Ordering::Acquire)
    }

    /// Populate the in-memory `HITL` pause map from PostgreSQL `hitl_approvals` once.
    ///
    /// Because `labd` runs as a single-active leader (ADR-0007), loading all pending approvals
    /// once at startup or on the first check keeps subsequent [`Self::is_paused_checked`] calls
    /// completely free of database round-trips while remaining restart-safe.
    ///
    /// # Errors
    ///
    /// Returns a database error if querying pending `HITL` approvals fails.
    pub async fn ensure_warmed(&self, db: &Db) -> LabResult<()> {
        if self.warmed.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.warm_lock.lock().await;
        if self.warmed.load(Ordering::Acquire) {
            return Ok(());
        }
        let pending = all_pending_approval_ids(db).await?;
        {
            let mut inner = crate::lock_unpoison(&self.inner);
            for (machine_id, approval_id) in pending {
                // Preserve any newer approval inserted concurrently while the warm-up query ran.
                inner
                    .paused_by_approval
                    .entry(machine_id)
                    .or_insert(approval_id);
            }
        }
        self.warmed.store(true, Ordering::Release);
        Ok(())
    }

    /// Clear cached pending approvals and mark the warm-up cache cold (for restart-recovery tests).
    #[cfg(test)]
    pub fn reset_warm_cache(&self) {
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.paused_by_approval.clear();
        self.warmed.store(false, Ordering::Release);
    }

    /// Ensure pending `HITL` approvals have been warmed once from PostgreSQL, then return the
    /// in-memory pause state with zero database round-trips on the hot path.
    ///
    /// # Errors
    ///
    /// Returns a database error if the initial one-shot warm-up query fails.
    pub async fn is_paused_checked(&self, db: &Db, machine_id: Uuid) -> LabResult<Option<Uuid>> {
        self.ensure_warmed(db).await?;
        Ok(self.is_paused(machine_id))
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

    /// Return a per-machine async mutex serializing DB + cache updates on `machine_id`.
    pub(super) fn machine_lock(&self, machine_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = crate::lock_unpoison(&self.machine_locks);
        if locks.len() >= 1024 {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        locks
            .entry(machine_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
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
