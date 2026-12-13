//! Durable jobs: a row in `jobs` plus a tokio task, limited to `job_workers` at a time.
//! Every state/progress change is persisted and broadcast as an [`Event::Job`].
//!
//! Steps and logs (generic, for any job kind): submit with a list of step labels
//! ([`JobManager::submit_with_steps`]) and call [`JobCtx::step`] as the work moves on; the
//! job then carries `step_index`/`step_count`/`step_label`/`steps`. Every new message, step
//! and [`JobCtx::log`] line goes to the job's log (`GET /api/jobs/{id}/log`, capped at
//! [`db::JOB_LOG_CAP`] lines per job).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use lab_core::{Job, JobKind, JobState, LabError, LabResult};
use tokio::sync::{Notify, Semaphore, oneshot};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::db::{self, Db};
use crate::error::{api_error, is_db_busy};
use crate::events::{Event, EventBus};

pub const BUSY_HINT: &str =
    "Wait for it to finish (see its progress on the machine page), or cancel it.";

/// Maximum time granted to a user-cancel cleanup hook (e.g. deleting a partly created VM).
const CANCEL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Async cleanup callback run when a job is explicitly cancelled by a user (never on shutdown),
/// while the job still holds its `active` machine lock.
pub type CancelHook = Box<dyn FnOnce(JobCtx) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Snapshot of busy machines and per-machine job-transition epochs captured BEFORE a reconciler
/// `provider.list()` RPC so stale observations captured mid-job never overwrite fresh DB state.
#[derive(Debug, Clone)]
pub struct MachineFence {
    busy_before: HashSet<Uuid>,
    epochs_before: HashMap<Uuid, u64>,
}

impl MachineFence {
    /// Returns `true` if `machine_id` was busy when this fence was captured, is busy now, or had
    /// any job start/release/finish since the fence was captured.
    #[must_use]
    pub fn is_stale(&self, jobs: &JobManager, machine_id: Uuid) -> bool {
        if self.busy_before.contains(&machine_id) || jobs.machine_busy(machine_id) {
            return true;
        }
        let before = self.epochs_before.get(&machine_id).copied().unwrap_or(0);
        jobs.machine_epoch(machine_id) != before
    }
}

fn job_kind_label(kind: JobKind) -> &'static str {
    match kind {
        JobKind::CreateMachine => "create",
        JobKind::StartMachine => "start",
        JobKind::StopMachine => "stop",
        JobKind::Hibernate => "hibernate",
        JobKind::RebootMachine => "reboot",
        JobKind::ResizeMachine => "resize",
        JobKind::DeleteMachine => "delete",
        JobKind::Snapshot => "snapshot",
        JobKind::Revert => "revert",
        JobKind::DeleteSnapshot => "delete_snapshot",
        JobKind::DownloadImage => "download_image",
        JobKind::BuildGolden => "build_image",
        JobKind::MakeImage => "make_image",
        JobKind::ArchiveMachine => "archive",
        JobKind::RestoreMachine => "restore",
        JobKind::BackupImage => "backup_image",
        JobKind::RestoreImage => "restore_image",
        JobKind::InstallPack => "install_pack",
        JobKind::UninstallPack => "uninstall_pack",
        JobKind::CheckPackHealth => "check_pack_health",
        JobKind::CollectPackLogs => "collect_pack_logs",
        JobKind::RunPackAction => "run_pack_action",
        JobKind::RunRunbook => "run_runbook",
        JobKind::Clone => "clone",
        JobKind::UpdateMedia => "update_media",
        JobKind::UpdateNode => "update_node",
    }
}

/// Outcome of requesting cancellation for a background job via [`JobManager::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Cancellation token fired for an active cancellable job.
    Cancelled,
    /// Job is no longer queued or running.
    AlreadyFinished,
    /// Job reached a point of no return (e.g. `UpdateNode` in `applying`/`restarting`/`verifying`)
    /// and cannot be cancelled.
    NonCancellable,
}

#[derive(Clone)]
struct Active {
    kind: JobKind,
    token: CancellationToken,
    /// `true` only when explicitly cancelled via [`JobManager::cancel`], never on shutdown.
    user_cancelled: Arc<AtomicBool>,
    /// `false` once a job crosses its point of no return (e.g. `ApplyUpdate`).
    cancellable: Arc<AtomicBool>,
    machine_id: Option<Uuid>,
    /// Additional machines locked for the duration of this job (e.g. clone source machine).
    extra_machines: Vec<Uuid>,
    /// Compute node IDs targeted by this job (for update drain quiesce checks).
    node_ids: Vec<String>,
    /// The job's task, set right after it is spawned.
    task: Option<AbortHandle>,
    since: Instant,
}

impl Active {
    fn locks(&self, machine_id: Uuid) -> bool {
        self.machine_id == Some(machine_id) || self.extra_machines.contains(&machine_id)
    }

    /// True if this active job blocks a new `Clone` targeting `source_id`.
    /// Concurrent `Clone` jobs on the same source share `source_id` in `extra_machines` and
    /// serialize their disk copy via [`JobManager::clone_source_gate`] instead of failing 409.
    fn blocks_clone_of(&self, source_id: Uuid) -> bool {
        if self.machine_id == Some(source_id) {
            return true;
        }
        self.kind != JobKind::Clone && self.extra_machines.contains(&source_id)
    }

    /// Nothing will ever finish this job: its task ended (it panicked, or was aborted)
    /// without freeing the entry, or it never got a task at all.
    fn orphaned(&self) -> bool {
        match &self.task {
            Some(t) => t.is_finished(),
            None => self.since.elapsed() > NO_TASK_GRACE,
        }
    }
}

/// An entry may go this long without a task (normally it gets one at once).
const NO_TASK_GRACE: Duration = Duration::from_secs(60);

/// Parameters for submitting a job via [`JobManager::submit_gated`].
pub struct JobSpec {
    pub kind: JobKind,
    pub machine_id: Option<Uuid>,
    /// Optional source machine ID persisted on the `jobs` row (e.g. for `Clone` jobs so the
    /// source machine's job history and `get_machine` diagnostics include active/past clones).
    pub source_machine_id: Option<Uuid>,
    /// Additional machines to hold busy while this job is queued or running (e.g. clone source).
    pub extra_machines: Vec<Uuid>,
    /// Compute node IDs touched by this job (used by worker update drain/quiesce checks).
    pub node_ids: Vec<String>,
    /// Initiating user (`None` for autonomous system-initiated jobs such as auto node updates).
    pub user_id: Option<Uuid>,
    pub message: String,
    pub steps: Vec<String>,
    pub gate: Option<Arc<Semaphore>>,
    /// Optional async cleanup callback run when explicitly cancelled by a user (not on shutdown),
    /// whether cancelled while `Queued` or `Running`, before releasing the machine lock.
    pub on_cancel: Option<CancelHook>,
}

/// Non-blocking callback invoked when a background job reaches terminal [`JobState::Failed`].
pub type JobFailedListener = Arc<dyn Fn(&Job) + Send + Sync>;

#[derive(Clone)]
pub struct JobManager {
    db: Db,
    events: EventBus,
    workers: Arc<Semaphore>,
    active: Arc<Mutex<HashMap<Uuid, Active>>>,
    /// Per-machine monotonic transition counter bumped on job start, extra-lock release, and finish.
    machine_epochs: Arc<Mutex<HashMap<Uuid, u64>>>,
    /// Per-source 1-permit semaphores serializing Step 0 disk clones against the same source VM.
    clone_source_gates: Arc<Mutex<HashMap<Uuid, Arc<Semaphore>>>>,
    /// Poked after every job so the reconciler refreshes machine state.
    reconcile: Arc<Notify>,
    /// Parent shutdown token: every submitted job derives a child token so leader-lock
    /// self-fencing or graceful shutdown immediately cancels in-flight work.
    shutdown: Arc<OnceLock<CancellationToken>>,
    /// Task tracker owning every job task so shutdown drains active jobs cleanly.
    tracker: Arc<OnceLock<TaskTracker>>,
    /// Optional non-blocking failure listener (e.g. outbound webhook alerts).
    on_failed: Arc<OnceLock<JobFailedListener>>,
}

/// Handed to a job's work function to report progress. Cheap to clone (shared state).
#[derive(Clone)]
pub struct JobCtx {
    job: Arc<Mutex<Job>>,
    db: Db,
    events: EventBus,
    token: CancellationToken,
    user_cancelled: Arc<AtomicBool>,
    cancellable: Arc<AtomicBool>,
    active: Arc<Mutex<HashMap<Uuid, Active>>>,
    machine_epochs: Arc<Mutex<HashMap<Uuid, u64>>>,
    /// What to record this run's duration as, if it succeeds (see [`Self::time_as`]).
    timing: Arc<Mutex<Option<(&'static str, String)>>>,
}

impl JobCtx {
    pub fn id(&self) -> Uuid {
        crate::lock_unpoison(&self.job).id
    }

    /// Set the human-readable message and (optionally) 0.0..=1.0 progress. A new message
    /// is also added to the job's log.
    pub async fn update(&self, message: impl Into<String>, progress: Option<f32>) -> LabResult<()> {
        let message = message.into();
        let (snapshot, changed) = {
            let mut j = crate::lock_unpoison(&self.job);
            let changed = j.message != message;
            j.message = message;
            if progress.is_some() {
                j.progress = progress.map(|p| p.clamp(0.0, 1.0));
            }
            j.updated_at = db::now();
            (j.clone(), changed)
        };
        self.persist(snapshot, changed).await
    }

    /// Move to step `index` of the plan given at submit time: the message becomes the
    /// step's label and progress `index / step_count` unless `progress` says otherwise.
    /// (Use [`update`](Self::update) afterwards for finer-grained messages within a step.)
    pub async fn step(&self, index: usize, progress: Option<f32>) -> LabResult<()> {
        let snapshot = {
            let mut j = crate::lock_unpoison(&self.job);
            let count = j.steps.len().max(1);
            let index = index.min(count - 1);
            let label = j.steps.get(index).cloned().unwrap_or_default();
            j.step_index = Some(index as u32);
            j.step_label = Some(label.clone());
            j.message = label;
            j.progress = Some(
                progress
                    .unwrap_or(index as f32 / count as f32)
                    .clamp(0.0, 1.0),
            );
            j.updated_at = db::now();
            j.clone()
        };
        self.persist(snapshot, true).await
    }

    /// Like [`update`](Self::update), without adding the message to the job's log: for
    /// progress that changes every second ("Saving the base image (42%)").
    pub async fn update_quiet(
        &self,
        message: impl Into<String>,
        progress: Option<f32>,
    ) -> LabResult<()> {
        let snapshot = {
            let mut j = crate::lock_unpoison(&self.job);
            j.message = message.into();
            if progress.is_some() {
                j.progress = progress.map(|p| p.clamp(0.0, 1.0));
            }
            j.updated_at = db::now();
            j.clone()
        };
        self.persist(snapshot, false).await
    }

    /// Label of step `index` of the plan given at submit time.
    pub fn step_label(&self, index: usize) -> String {
        crate::lock_unpoison(&self.job)
            .steps
            .get(index)
            .cloned()
            .unwrap_or_default()
    }

    /// Add a line to the job's log without changing its message.
    pub async fn log(&self, line: impl Into<String>) -> LabResult<()> {
        db::append_job_log(&self.db, self.id(), db::now(), &line.into()).await
    }

    async fn persist(&self, snapshot: Job, log_message: bool) -> LabResult<()> {
        let line = (log_message && !snapshot.message.is_empty()).then_some(&*snapshot.message);
        db::update_job_logged(&self.db, &snapshot, line).await?;
        self.events.send(Event::Job(snapshot));
        Ok(())
    }

    /// Like [`update`](Self::update), also setting the estimated seconds left.
    pub async fn update_eta(
        &self,
        message: impl Into<String>,
        progress: Option<f32>,
        eta_seconds: Option<u64>,
    ) -> LabResult<()> {
        crate::lock_unpoison(&self.job).eta_seconds = eta_seconds;
        self.update(message, progress).await
    }

    /// Record how long this job ran, if it succeeds, as a run of `kind` for `key` (an OS
    /// variant): what estimates are made from (`crate::estimates`).
    pub fn time_as(&self, kind: &'static str, key: impl Into<String>) {
        *crate::lock_unpoison(&self.timing) = Some((kind, key.into()));
    }

    /// For work that wants to stop cleanly at its own checkpoints.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.token
    }

    /// Returns `true` when this job was explicitly cancelled by a user (not controller shutdown).
    pub fn is_user_cancelled(&self) -> bool {
        self.user_cancelled.load(Ordering::SeqCst)
    }

    /// Enable or disable user cancellation (set to `false` once a job crosses its point of no
    /// return, e.g. right before sending `ApplyUpdate` to a worker).
    pub fn set_cancellable(&self, cancellable: bool) {
        self.cancellable.store(cancellable, Ordering::SeqCst);
    }

    /// Returns `true` if user cancellation is currently allowed for this job.
    pub fn is_cancellable(&self) -> bool {
        self.cancellable.load(Ordering::SeqCst)
    }

    /// Release an auxiliary machine lock (e.g. a clone's source machine once Step 0 disk copying
    /// finishes) so the source is unlocked while the child continues booting.
    pub fn release_extra_machine(&self, machine_id: Uuid) {
        let job_id = self.id();
        {
            let mut active = crate::lock_unpoison(&self.active);
            if let Some(a) = active.get_mut(&job_id) {
                a.extra_machines.retain(|&m| m != machine_id);
            }
        }
        bump_machine_epoch(&self.machine_epochs, machine_id);
    }
}

fn bump_machine_epoch(epochs: &Mutex<HashMap<Uuid, u64>>, machine_id: Uuid) {
    let mut map = crate::lock_unpoison(epochs);
    let entry = map.entry(machine_id).or_insert(0);
    *entry = entry.wrapping_add(1);
}

enum Outcome {
    Succeeded,
    Failed(LabError),
    Cancelled,
}

impl JobManager {
    pub fn new(db: Db, events: EventBus, workers: usize, reconcile: Arc<Notify>) -> Self {
        Self {
            db,
            events,
            workers: Arc::new(Semaphore::new(workers.max(1))),
            active: Arc::default(),
            machine_epochs: Arc::default(),
            clone_source_gates: Arc::default(),
            reconcile,
            shutdown: Arc::new(OnceLock::new()),
            tracker: Arc::new(OnceLock::new()),
            on_failed: Arc::new(OnceLock::new()),
        }
    }

    /// Register a non-blocking callback invoked whenever a job finishes in [`JobState::Failed`].
    pub fn set_on_failed(&self, listener: JobFailedListener) {
        let _ = self.on_failed.set(listener);
    }

    /// Construct a [`JobManager`] already bound to `shutdown` and `tracker`.
    pub fn with_lifecycle(
        db: Db,
        events: EventBus,
        workers: usize,
        reconcile: Arc<Notify>,
        shutdown: &CancellationToken,
        tracker: TaskTracker,
    ) -> Self {
        let mgr = Self::new(db, events, workers, reconcile);
        mgr.attach_lifecycle(shutdown, tracker);
        mgr
    }

    /// Attach the controller's shutdown token and [`TaskTracker`] so every subsequently
    /// submitted job derives a child cancellation token and is drained on shutdown/self-fence.
    pub fn attach_lifecycle(&self, shutdown: &CancellationToken, tracker: TaskTracker) {
        let _ = self.shutdown.set(shutdown.clone());
        let _ = self.tracker.set(tracker);
        if shutdown.is_cancelled() {
            self.cancel_all();
        }
    }

    /// Snapshot all currently busy machine IDs and per-machine transition epochs before a
    /// reconciler `provider.list()` RPC.
    #[must_use]
    pub fn snapshot_machine_fence(&self) -> MachineFence {
        let busy_before = {
            let active = crate::lock_unpoison(&self.active);
            let mut ids = HashSet::with_capacity(active.len() * 2);
            for a in active.values() {
                if let Some(mid) = a.machine_id {
                    ids.insert(mid);
                }
                ids.extend(a.extra_machines.iter().copied());
            }
            ids
        };
        let epochs_before = crate::lock_unpoison(&self.machine_epochs).clone();
        MachineFence {
            busy_before,
            epochs_before,
        }
    }

    /// Current monotonic job-transition epoch for `machine_id` (0 if no job has touched it).
    #[must_use]
    pub fn machine_epoch(&self, machine_id: Uuid) -> u64 {
        crate::lock_unpoison(&self.machine_epochs)
            .get(&machine_id)
            .copied()
            .unwrap_or(0)
    }

    /// Return (creating if needed) the 1-permit semaphore serializing Step 0 disk clones against
    /// `source_id`, pruning unreferenced entries to keep memory bounded.
    #[must_use]
    pub fn clone_source_gate(&self, source_id: Uuid) -> Arc<Semaphore> {
        let mut gates = crate::lock_unpoison(&self.clone_source_gates);
        if gates.len() >= 256 {
            gates.retain(|k, v| *k == source_id || Arc::strong_count(v) > 1);
        }
        gates
            .entry(source_id)
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

    /// Is a queued/running job attached to or locking this machine?
    pub fn machine_busy(&self, machine_id: Uuid) -> bool {
        crate::lock_unpoison(&self.active)
            .values()
            .any(|a| a.locks(machine_id))
    }

    pub fn ensure_idle(&self, machine_id: Uuid) -> LabResult<()> {
        let blocker = crate::lock_unpoison(&self.active)
            .iter()
            .find(|(_, a)| a.locks(machine_id))
            .map(|(id, a)| (*id, a.kind));
        if let Some((job_id, kind)) = blocker {
            return Err(LabError::conflict(
                format!(
                    "Another operation ({}, job {job_id}) is already running on this machine",
                    job_kind_label(kind)
                ),
                Some(BUSY_HINT),
            ));
        }
        Ok(())
    }

    /// Ensure `source_id` has no exclusive operation running on it, while permitting concurrent
    /// `Clone` jobs targeting `source_id` to queue behind each other.
    pub fn ensure_cloneable(&self, source_id: Uuid) -> LabResult<()> {
        let blocker = crate::lock_unpoison(&self.active)
            .iter()
            .find(|(_, a)| a.blocks_clone_of(source_id))
            .map(|(id, a)| (*id, a.kind));
        if let Some((job_id, kind)) = blocker {
            return Err(LabError::conflict(
                format!(
                    "Another operation ({}, job {job_id}) is already running on this machine",
                    job_kind_label(kind)
                ),
                Some(BUSY_HINT),
            ));
        }
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        crate::lock_unpoison(&self.active).len()
    }

    /// Whether a specific job id is currently queued or running in memory.
    pub fn is_job_active(&self, job_id: Uuid) -> bool {
        crate::lock_unpoison(&self.active).contains_key(&job_id)
    }

    /// Whether any golden/cloud image build job is currently queued or running.
    pub fn has_active_build_job(&self) -> bool {
        crate::lock_unpoison(&self.active)
            .values()
            .any(|a| a.kind == JobKind::BuildGolden)
    }

    /// Count active jobs currently targeting `node_id` (excluding `exclude_job` when provided,
    /// such as an in-progress `UpdateNode` job checking whether all other workloads have drained).
    #[must_use]
    pub fn active_jobs_on_node(&self, node_id: &str, exclude_job: Option<Uuid>) -> usize {
        crate::lock_unpoison(&self.active)
            .iter()
            .filter(|(id, a)| Some(**id) != exclude_job && a.node_ids.iter().any(|n| n == node_id))
            .count()
    }

    /// Queue `work` as a job. At most one job per machine runs at a time; a second one is
    /// rejected rather than queued, so users never stack up conflicting operations.
    pub async fn submit<F, Fut>(
        &self,
        kind: JobKind,
        machine_id: Option<Uuid>,
        user_id: Uuid,
        message: impl Into<String>,
        work: F,
    ) -> LabResult<Job>
    where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        self.submit_with_steps(kind, machine_id, user_id, message, Vec::new(), work)
            .await
    }

    /// [`submit`](Self::submit) for a job with a known list of steps (shown to the user
    /// from the start); the work reports where it is with [`JobCtx::step`].
    pub async fn submit_with_steps<F, Fut>(
        &self,
        kind: JobKind,
        machine_id: Option<Uuid>,
        user_id: Uuid,
        message: impl Into<String>,
        steps: Vec<String>,
        work: F,
    ) -> LabResult<Job>
    where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        self.submit_gated(
            JobSpec {
                kind,
                machine_id,
                source_machine_id: None,
                extra_machines: Vec::new(),
                node_ids: Vec::new(),
                user_id: Some(user_id),
                message: message.into(),
                steps,
                gate: None,
                on_cancel: None,
            },
            work,
        )
        .await
    }

    /// Submit a job targeting specific compute node(s) with optional `user_id` (`None` for
    /// autonomous system-initiated jobs such as policy-driven worker updates).
    #[expect(
        clippy::too_many_arguments,
        reason = "ergonomic node-scoped job submission helper"
    )]
    pub async fn submit_for_nodes_with_steps<F, Fut>(
        &self,
        kind: JobKind,
        machine_id: Option<Uuid>,
        node_ids: Vec<String>,
        user_id: Option<Uuid>,
        message: impl Into<String>,
        steps: Vec<String>,
        on_cancel: Option<CancelHook>,
        work: F,
    ) -> LabResult<Job>
    where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        self.submit_gated(
            JobSpec {
                kind,
                machine_id,
                source_machine_id: None,
                extra_machines: Vec::new(),
                node_ids,
                user_id,
                message: message.into(),
                steps,
                gate: None,
                on_cancel,
            },
            work,
        )
        .await
    }

    /// Submit a job from a [`JobSpec`], optionally waiting on `spec.gate` before taking a
    /// worker permit (e.g., bulk creation limits its own concurrency so other jobs are not
    /// starved).
    pub async fn submit_gated<F, Fut>(&self, spec: JobSpec, work: F) -> LabResult<Job>
    where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        let JobSpec {
            kind,
            machine_id,
            source_machine_id,
            extra_machines,
            node_ids,
            user_id,
            message,
            steps,
            gate,
            on_cancel,
        } = spec;
        let id = Uuid::new_v4();
        let token = self
            .shutdown
            .get()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        if token.is_cancelled() {
            return Err(LabError::conflict(
                "Server is shutting down",
                Some("Try again once Testlab has restarted."),
            ));
        }
        let user_cancelled = Arc::new(AtomicBool::new(false));
        let cancellable = Arc::new(AtomicBool::new(true));
        {
            let mut active = crate::lock_unpoison(&self.active);
            let primary_blocker = machine_id.and_then(|m| {
                active
                    .iter()
                    .find(|(_, a)| a.locks(m))
                    .map(|(jid, a)| (*jid, a.kind))
            });
            let extra_blocker = if primary_blocker.is_some() {
                None
            } else {
                extra_machines.iter().copied().find_map(|m| {
                    active
                        .iter()
                        .find(|(_, a)| {
                            if kind == JobKind::Clone {
                                a.blocks_clone_of(m)
                            } else {
                                a.locks(m)
                            }
                        })
                        .map(|(jid, a)| (*jid, a.kind))
                })
            };
            if let Some((blocking_id, blocking_kind)) = primary_blocker.or(extra_blocker) {
                return Err(LabError::conflict(
                    format!(
                        "Another operation ({}, job {blocking_id}) is already running on this machine",
                        job_kind_label(blocking_kind)
                    ),
                    Some(BUSY_HINT),
                ));
            }
            for mid in machine_id.into_iter().chain(extra_machines.iter().copied()) {
                bump_machine_epoch(&self.machine_epochs, mid);
            }
            active.insert(
                id,
                Active {
                    kind,
                    token: token.clone(),
                    user_cancelled: user_cancelled.clone(),
                    cancellable: cancellable.clone(),
                    machine_id,
                    extra_machines,
                    node_ids,
                    task: None,
                    since: Instant::now(),
                },
            );
        }
        let now = db::now();
        let job = Job {
            id,
            kind,
            state: JobState::Queued,
            machine_id,
            machine_name: None,
            machine_imported: None,
            user_id,
            message,
            progress: None,
            eta_seconds: None,
            step_index: None,
            step_count: (!steps.is_empty()).then_some(steps.len() as u32),
            step_label: None,
            steps,
            error: None,
            created_at: now,
            updated_at: now,
        };
        // Cancel safety: the caller (an HTTP handler) may be dropped at any await, e.g. when
        // the client gives up on a slow request. So the row is written, and the job run, by
        // a task of its own; the caller only waits for the row. Dropping the caller can't
        // leave a queued row with nothing working on it, nor a busy machine.
        let (queued_tx, queued_rx) = oneshot::channel();
        let this = self.clone();
        let fut = async move {
            if let Err(e) = db::insert_job_with_source(&this.db, &job, source_machine_id).await {
                if let Some(removed) = crate::lock_unpoison(&this.active).remove(&id) {
                    for mid in removed.machine_id.into_iter().chain(removed.extra_machines) {
                        bump_machine_epoch(&this.machine_epochs, mid);
                    }
                }
                let _ = queued_tx.send(Err(e));
                return;
            }
            if let Err(e) = db::append_job_log(&this.db, id, now, &job.message).await {
                tracing::warn!(error = %e, "couldn't write the job log");
            }
            this.events.send(Event::Job(job.clone()));
            let _ = queued_tx.send(Ok(job.clone()));
            this.run(
                job,
                token,
                user_cancelled,
                cancellable,
                gate,
                on_cancel,
                work,
            )
            .await;
        };
        let task = match self.tracker.get() {
            Some(tracker) => tracker.spawn(fut),
            None => tokio::spawn(fut),
        };
        // No await between inserting the entry and this, so nothing can drop us in between.
        if let Some(a) = crate::lock_unpoison(&self.active).get_mut(&id) {
            a.task = Some(task.abort_handle());
        }
        queued_rx
            .await
            .map_err(|_| LabError::Other("the job ended before it was queued".into()))?
    }

    /// Free jobs whose backing task ended unexpectedly: mark them failed and make their
    /// machine actionable again. The reconciler loop runs this every pass and returns the
    /// job IDs freed.
    pub async fn reap_orphans(&self) -> Vec<Uuid> {
        let orphans: Vec<(Uuid, Active)> = {
            let mut active = crate::lock_unpoison(&self.active);
            let ids: Vec<Uuid> = active
                .iter()
                .filter(|(_, a)| a.orphaned())
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| active.remove(&id).map(|a| (id, a)))
                .collect()
        };
        let mut freed = Vec::new();
        for (id, a) in orphans {
            tracing::error!(
                job = %id,
                machine = ?a.machine_id,
                age_secs = a.since.elapsed().as_secs(),
                "job has no task working on it any more: marking it failed and freeing its machine"
            );
            match db::fail_orphaned_job(&self.db, id).await {
                Ok(Some(job)) => {
                    let line = "Failed: stopped unexpectedly";
                    if let Err(e) = db::append_job_log(&self.db, id, job.updated_at, line).await {
                        tracing::warn!(error = %e, "couldn't write the job log");
                    }
                    self.events.send(Event::Job(job));
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(job = %id, error = %e, "couldn't mark the job failed"),
            }
            freed.push(id);
        }
        if !freed.is_empty() {
            self.reconcile.notify_one();
        }
        freed
    }

    /// Request cancellation for an active job.
    ///
    /// Returns [`CancelOutcome::NonCancellable`] without firing the cancellation token if the job
    /// has already crossed its point of no return (e.g. `ApplyUpdate`).
    pub fn cancel(&self, job_id: Uuid) -> CancelOutcome {
        match crate::lock_unpoison(&self.active).get(&job_id) {
            Some(a) => {
                if !a.cancellable.load(Ordering::SeqCst) {
                    return CancelOutcome::NonCancellable;
                }
                a.user_cancelled.store(true, Ordering::SeqCst);
                a.token.cancel();
                CancelOutcome::Cancelled
            }
            None => CancelOutcome::AlreadyFinished,
        }
    }

    /// Cancel everything (shutdown).
    pub fn cancel_all(&self) {
        for a in crate::lock_unpoison(&self.active).values() {
            a.token.cancel();
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal job runner carrying cancellation and lifecycle primitives"
    )]
    async fn run<F, Fut>(
        self,
        job: Job,
        token: CancellationToken,
        user_cancelled: Arc<AtomicBool>,
        cancellable: Arc<AtomicBool>,
        gate: Option<Arc<Semaphore>>,
        on_cancel: Option<CancelHook>,
        work: F,
    ) where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        let shared = Arc::new(Mutex::new(job));
        let timing: Arc<Mutex<Option<(&'static str, String)>>> = Arc::default();
        let ctx = JobCtx {
            job: shared.clone(),
            db: self.db.clone(),
            events: self.events.clone(),
            token: token.clone(),
            user_cancelled: user_cancelled.clone(),
            cancellable,
            active: self.active.clone(),
            machine_epochs: self.machine_epochs.clone(),
            timing: timing.clone(),
        };
        let mut ran_for = Duration::ZERO;
        // The gate first (if any), so a job waiting for it doesn't hold a worker.
        let gated = match gate {
            None => Some(None),
            Some(g) => tokio::select! {
                p = g.acquire_owned() => p.ok().map(Some),
                () = token.cancelled() => None,
            },
        };
        let permit = match gated {
            None => None,
            Some(gate_permit) => tokio::select! {
                p = self.workers.clone().acquire_owned() => p.ok().map(|p| (p, gate_permit)),
                () = token.cancelled() => None,
            },
        };
        let outcome = if permit.is_none() {
            Outcome::Cancelled
        } else {
            let running = {
                let mut j = crate::lock_unpoison(&shared);
                j.state = JobState::Running;
                j.updated_at = db::now();
                j.clone()
            };
            if let Err(e) = db::update_job(&self.db, &running).await {
                tracing::error!(error = %e, "couldn't mark job running");
            }
            self.events.send(Event::Job(running));
            let started = Instant::now();
            let work_fut = work(ctx.clone());
            tokio::pin!(work_fut);
            let outcome = tokio::select! {
                r = &mut work_fut => {
                    if token.is_cancelled() {
                        Outcome::Cancelled
                    } else {
                        match r {
                            Ok(()) => Outcome::Succeeded,
                            Err(e) => Outcome::Failed(e),
                        }
                    }
                }
                () = token.cancelled() => {
                    // Allow cooperative cancellation handlers (such as Protocol v2
                    // `NodeMessage::RpcCancel` transmission) to flush before dropping `work_fut`.
                    let _ = tokio::time::timeout(Duration::from_millis(250), &mut work_fut).await;
                    Outcome::Cancelled
                }
            };
            ran_for = started.elapsed();
            outcome
        };
        let shutdown_cancelled = self
            .shutdown
            .get()
            .is_some_and(CancellationToken::is_cancelled);
        if matches!(outcome, Outcome::Cancelled)
            && user_cancelled.load(Ordering::SeqCst)
            && !shutdown_cancelled
            && let Some(cleanup) = on_cancel
        {
            // Run user-cancel cleanup with a bounded timeout racing only against controller
            // shutdown (not the job's cancel token) while `self.active` still holds the machine
            // lock so the reconciler and concurrent requests cannot race with deletion.
            let cleanup_fut = cleanup(ctx);
            let completed = match self.shutdown.get().cloned() {
                Some(st_tok) => tokio::select! {
                    r = tokio::time::timeout(CANCEL_CLEANUP_TIMEOUT, cleanup_fut) => r.is_ok(),
                    () = st_tok.cancelled() => false,
                },
                None => tokio::time::timeout(CANCEL_CLEANUP_TIMEOUT, cleanup_fut)
                    .await
                    .is_ok(),
            };
            if !completed {
                let job_id = crate::lock_unpoison(&shared).id;
                tracing::warn!(
                    job = %job_id,
                    "user-cancel cleanup did not finish before timeout or shutdown"
                );
            }
        }
        let done = {
            let mut j = crate::lock_unpoison(&shared);
            // Bump machine epochs BEFORE releasing `self.active` so any in-flight reconciler pass
            // whose `provider.list()` overlapped this job sees a changed epoch and skips stale data.
            if let Some(removed) = crate::lock_unpoison(&self.active).remove(&j.id) {
                for mid in removed.machine_id.into_iter().chain(removed.extra_machines) {
                    bump_machine_epoch(&self.machine_epochs, mid);
                }
            } else if let Some(mid) = j.machine_id {
                bump_machine_epoch(&self.machine_epochs, mid);
            }
            j.updated_at = db::now();
            j.eta_seconds = None;
            match &outcome {
                Outcome::Succeeded => {
                    j.state = JobState::Succeeded;
                    j.progress = Some(1.0);
                }
                Outcome::Failed(e) => {
                    j.state = JobState::Failed;
                    j.error = Some(api_error(e));
                    if let LabError::Other(inner) = e {
                        tracing::error!(job = %j.id, error = %inner, "job failed (internal)");
                    }
                }
                Outcome::Cancelled => {
                    j.state = JobState::Cancelled;
                    j.message = "Cancelled".into();
                }
            }
            j.clone()
        };
        match &outcome {
            Outcome::Failed(e) => {
                tracing::warn!(job = %done.id, kind = ?done.kind, error = %e, "job failed");
            }
            _ => {
                tracing::info!(job = %done.id, kind = ?done.kind, state = ?done.state, "job finished");
            }
        }
        let last_line = match &done.state {
            JobState::Succeeded => "Done".to_owned(),
            JobState::Cancelled => "Cancelled".to_owned(),
            _ => match &done.error {
                Some(e) => match &e.hint {
                    Some(h) => format!("Failed: {} ({h})", e.message),
                    None => format!("Failed: {}", e.message),
                },
                None => "Failed".to_owned(),
            },
        };
        // Record how long this run took for duration estimates.
        let timed = crate::lock_unpoison(&timing).take();
        if let (JobState::Succeeded, Some((kind, key))) = (&done.state, timed)
            && let Err(e) = crate::estimates::record(&self.db, kind, &key, ran_for.as_secs()).await
        {
            tracing::warn!(job = %done.id, error = %e, "couldn't record the job's duration");
        }
        // Any job on a machine counts as activity and restarts its idle clock. Run this before
        // persisting the terminal job state so callers polling `GET /api/jobs/{id}` (including
        // E2E fixture seeding) never race with a trailing `last_activity_at` update after the job
        // is already reported finished.
        if let Some(mid) = done.machine_id {
            match db::touch_machine(&self.db, mid, done.updated_at).await {
                Ok(true) => {
                    if let Ok(Some(m)) = db::get_machine(&self.db, mid).await {
                        self.events.send(Event::Machine(m));
                    }
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, "couldn't record activity"),
            }
        }
        // The final state must land, or the row stays "running" until a restart: a busy
        // database is waited out (a few more busy timeouts) rather than given up on.
        for attempt in 1.. {
            match db::update_job_logged(&self.db, &done, Some(&last_line)).await {
                Ok(()) => break,
                Err(e) if is_db_busy(&e) && attempt < 4 => {
                    tracing::warn!(job = %done.id, attempt, "database busy; retrying the job's final state");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Err(e) => {
                    tracing::error!(job = %done.id, error = %e, "couldn't persist finished job");
                    break;
                }
            }
        }
        if done.state == JobState::Failed
            && let Some(cb) = self.on_failed.get()
        {
            cb(&done);
        }
        self.events.send(Event::Job(done));
        self.reconcile.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_cancels_active_jobs_and_tracks_drain() {
        let tdb = db::TestDb::create().await.unwrap();
        let (user, _) = db::upsert_user(&tdb, "ops@example.com", "Ops")
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        let jobs = JobManager::with_lifecycle(
            tdb.pool.clone(),
            EventBus::default(),
            2,
            Arc::new(Notify::new()),
            &shutdown,
            tracker.clone(),
        );

        let started = Arc::new(Notify::new());
        let started_bg = started.clone();
        let job = jobs
            .submit(
                JobKind::CreateMachine,
                None,
                user.id,
                "Long-running job",
                move |ctx| async move {
                    started_bg.notify_one();
                    ctx.cancellation().cancelled().await;
                    Ok(())
                },
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("job should start running");
        assert_eq!(jobs.active_count(), 1);
        assert_eq!(tracker.len(), 1);

        // Cancelling the controller shutdown token (e.g. leader-lock self-fence or SIGTERM)
        // must immediately cancel active child job tokens and drain through TaskTracker.
        shutdown.cancel();
        tracker.close();
        tokio::time::timeout(Duration::from_secs(2), tracker.wait())
            .await
            .expect("tracker.wait() must drain cancelled jobs promptly");

        assert_eq!(jobs.active_count(), 0);
        let stored = db::get_job(&tdb, job.id).await.unwrap().unwrap();
        assert_eq!(stored.state, JobState::Cancelled);

        // Submitting new jobs once shutdown is cancelled is rejected immediately.
        let err = jobs
            .submit(
                JobKind::CreateMachine,
                None,
                user.id,
                "Post-shutdown job",
                |_ctx| async { Ok(()) },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LabError::Conflict { .. }), "got {err:?}");
    }
}
