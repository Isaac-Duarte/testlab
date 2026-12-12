//! Headless background `.guac` session recording and intent-annotated `JSONL` trajectory logs.
//!
//! - Manages per-machine background read-only `.guac` recorders via [`lab_guac::record_headless_session`],
//!   connecting `labd` -> `guacd` -> lazy zero-`SSRF` [`lab_node::TcpBridge`] (for remote nodes)
//!   without any browser client.
//! - Registers each active recorder's [`lab_guac::RecordingControl`] in [`crate::console::ActiveConsoles`]
//!   so vault-backed secret typing blanks headless recordings atomically and `elapsed_ms()` supplies
//!   synchronized `guac_offset_ms` offsets for every [`lab_core::TrajectoryEvent`].
//! - Persists trajectory rows in PostgreSQL (`cua_trajectory_events`) and appends paired `JSONL`
//!   lines to `<data_dir>/recordings/<recording_id>.jsonl` when a recording is active.

mod headless;
mod store;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use lab_core::{LabError, LabResult};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::auth::{AuthMethod, CurrentUser};

pub use headless::{
    StartHeadlessRecordingRequest, StartHeadlessRecordingResponse, StopHeadlessRecordingResponse,
    start_headless_recording, stop_headless_recording,
};
pub use store::{
    DEFAULT_MACHINE_TRAJECTORY_LIMIT, DEFAULT_RECORDING_TRAJECTORY_LIMIT,
    MAX_MACHINE_TRAJECTORY_LIMIT, MAX_RECORDING_TRAJECTORY_LIMIT, NewTrajectoryEvent, append_event,
    list_machine_trajectory, list_recording_trajectory,
};

#[derive(Clone)]
struct HeadlessSessionHandle {
    recording_id: Uuid,
    cancel: CancellationToken,
    done_rx: watch::Receiver<bool>,
}

#[derive(Default)]
struct TrajectoryInner {
    /// Active headless `.guac` recorder per machine (`machine_id -> handle`).
    active_headless: HashMap<Uuid, HeadlessSessionHandle>,
}

/// In-memory coordinator for headless background `.guac` recorders.
#[derive(Clone, Default)]
pub struct TrajectoryManager {
    inner: Arc<Mutex<TrajectoryInner>>,
}

impl TrajectoryManager {
    /// Return the active headless recording id on `machine_id`, if one is running.
    #[must_use]
    pub fn active_headless_recording(&self, machine_id: Uuid) -> Option<Uuid> {
        let inner = crate::lock_unpoison(&self.inner);
        inner
            .active_headless
            .get(&machine_id)
            .map(|h| h.recording_id)
    }

    fn insert_headless(&self, machine_id: Uuid, handle: HeadlessSessionHandle) -> LabResult<()> {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner.active_headless.contains_key(&machine_id) {
            return Err(LabError::conflict(
                "A headless recording is already running on this machine",
                Some("Stop the active headless recording first."),
            ));
        }
        inner.active_headless.insert(machine_id, handle);
        Ok(())
    }

    fn take_headless(&self, machine_id: Uuid) -> Option<HeadlessSessionHandle> {
        let mut inner = crate::lock_unpoison(&self.inner);
        inner.active_headless.remove(&machine_id)
    }

    fn clear_headless_if_matches(&self, machine_id: Uuid, recording_id: Uuid) {
        let mut inner = crate::lock_unpoison(&self.inner);
        if inner
            .active_headless
            .get(&machine_id)
            .is_some_and(|h| h.recording_id == recording_id)
        {
            inner.active_headless.remove(&machine_id);
        }
    }
}

/// Non-secret actor label for trajectory events: token prefix for API tokens, login for humans.
#[must_use]
pub fn actor_label(user: &CurrentUser) -> String {
    match &user.1 {
        AuthMethod::ApiToken(claims) => claims.token_prefix.clone(),
        AuthMethod::LocalSession { .. } | AuthMethod::CloudflareAccess | AuthMethod::Dev => {
            user.0.login.clone()
        }
    }
}
