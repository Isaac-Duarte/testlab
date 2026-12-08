//! Durable jobs: a row in `jobs` plus a tokio task, limited to `job_workers` at a time.
//! Every state/progress change is persisted and broadcast as an [`Event::Job`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use lab_core::{Job, JobKind, JobState, LabError, LabResult};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::db::{self, Db};
use crate::error::api_error;
use crate::events::{Event, EventBus};

pub const BUSY_HINT: &str =
    "Wait for it to finish (see its progress on the machine page), or cancel it.";

#[derive(Clone)]
struct Active {
    token: CancellationToken,
    machine_id: Option<Uuid>,
}

#[derive(Clone)]
pub struct JobManager {
    db: Db,
    events: EventBus,
    workers: Arc<Semaphore>,
    active: Arc<Mutex<HashMap<Uuid, Active>>>,
    /// Poked after every job so the reconciler refreshes machine state.
    reconcile: Arc<Notify>,
}

/// Handed to a job's work function to report progress.
pub struct JobCtx {
    job: Arc<Mutex<Job>>,
    db: Db,
    events: EventBus,
    token: CancellationToken,
}

impl JobCtx {
    pub fn id(&self) -> Uuid {
        self.job.lock().unwrap().id
    }

    /// Set the human-readable step and (optionally) 0.0..=1.0 progress.
    pub async fn update(&self, message: impl Into<String>, progress: Option<f32>) -> LabResult<()> {
        let snapshot = {
            let mut j = self.job.lock().unwrap();
            j.message = message.into();
            if progress.is_some() {
                j.progress = progress.map(|p| p.clamp(0.0, 1.0));
            }
            j.updated_at = db::now();
            j.clone()
        };
        db::update_job(&self.db, &snapshot).await?;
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
        self.job.lock().unwrap().eta_seconds = eta_seconds;
        self.update(message, progress).await
    }

    /// For work that wants to stop cleanly at its own checkpoints.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.token
    }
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
            reconcile,
        }
    }

    /// Is a queued/running job attached to this machine?
    pub fn machine_busy(&self, machine_id: Uuid) -> bool {
        self.active
            .lock()
            .unwrap()
            .values()
            .any(|a| a.machine_id == Some(machine_id))
    }

    pub fn ensure_idle(&self, machine_id: Uuid) -> LabResult<()> {
        if self.machine_busy(machine_id) {
            return Err(LabError::conflict(
                "Another operation is already running on this machine",
                Some(BUSY_HINT),
            ));
        }
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        self.active.lock().unwrap().len()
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
        let id = Uuid::new_v4();
        let token = CancellationToken::new();
        {
            let mut active = self.active.lock().unwrap();
            if let Some(m) = machine_id
                && active.values().any(|a| a.machine_id == Some(m))
            {
                return Err(LabError::conflict(
                    "Another operation is already running on this machine",
                    Some(BUSY_HINT),
                ));
            }
            active.insert(
                id,
                Active {
                    token: token.clone(),
                    machine_id,
                },
            );
        }
        let now = db::now();
        let job = Job {
            id,
            kind,
            state: JobState::Queued,
            machine_id,
            user_id,
            message: message.into(),
            progress: None,
            eta_seconds: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        if let Err(e) = db::insert_job(&self.db, &job).await {
            self.active.lock().unwrap().remove(&id);
            return Err(e);
        }
        self.events.send(Event::Job(job.clone()));
        let this = self.clone();
        let queued = job.clone();
        tokio::spawn(async move { this.run(queued, token, work).await });
        Ok(job)
    }

    /// Request cancellation. `Ok(false)` if the job isn't queued/running any more.
    pub fn cancel(&self, job_id: Uuid) -> bool {
        match self.active.lock().unwrap().get(&job_id) {
            Some(a) => {
                a.token.cancel();
                true
            }
            None => false,
        }
    }

    /// Cancel everything (shutdown).
    pub fn cancel_all(&self) {
        for a in self.active.lock().unwrap().values() {
            a.token.cancel();
        }
    }

    async fn run<F, Fut>(self, job: Job, token: CancellationToken, work: F)
    where
        F: FnOnce(JobCtx) -> Fut + Send + 'static,
        Fut: Future<Output = LabResult<()>> + Send + 'static,
    {
        let shared = Arc::new(Mutex::new(job));
        let ctx = JobCtx {
            job: shared.clone(),
            db: self.db.clone(),
            events: self.events.clone(),
            token: token.clone(),
        };
        let permit = tokio::select! {
            p = self.workers.clone().acquire_owned() => p.ok(),
            _ = token.cancelled() => None,
        };
        let outcome = match permit {
            None => Outcome::Cancelled,
            Some(_) => {
                let running = {
                    let mut j = shared.lock().unwrap();
                    j.state = JobState::Running;
                    j.updated_at = db::now();
                    j.clone()
                };
                if let Err(e) = db::update_job(&self.db, &running).await {
                    tracing::error!(error = %e, "couldn't mark job running");
                }
                self.events.send(Event::Job(running));
                tokio::select! {
                    r = work(ctx) => match r {
                        Ok(()) => Outcome::Succeeded,
                        Err(e) => Outcome::Failed(e),
                    },
                    _ = token.cancelled() => Outcome::Cancelled,
                }
            }
        };
        let done = {
            let mut j = shared.lock().unwrap();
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
                tracing::warn!(job = %done.id, kind = ?done.kind, error = %e, "job failed")
            }
            _ => {
                tracing::info!(job = %done.id, kind = ?done.kind, state = ?done.state, "job finished")
            }
        }
        if let Err(e) = db::update_job(&self.db, &done).await {
            tracing::error!(error = %e, "couldn't persist finished job");
        }
        self.active.lock().unwrap().remove(&done.id);
        self.events.send(Event::Job(done));
        self.reconcile.notify_one();
    }
}
