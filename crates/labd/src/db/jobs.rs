//! Background job and job-log persistence (`jobs` and `job_log` tables).

use lab_core::{ApiError, Job, JobLogLine, JobsPage, LabError, LabResult};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, dec, enc, fmt_ts, now, parse_ts, uuid};
use crate::error::internal;

/// Maximum log lines retained per job; older lines are trimmed on insert.
pub const JOB_LOG_CAP: i64 = 500;

#[derive(FromRow)]
struct JobRow {
    id: String,
    kind: String,
    state: String,
    machine_id: Option<String>,
    user_id: String,
    message: String,
    progress: Option<f64>,
    eta_seconds: Option<i64>,
    error_json: Option<String>,
    created_at: String,
    updated_at: String,
    steps_json: String,
    step_index: Option<i64>,
    step_label: Option<String>,
}

impl TryFrom<JobRow> for Job {
    type Error = LabError;
    fn try_from(r: JobRow) -> LabResult<Self> {
        let steps: Vec<String> = serde_json::from_str(&r.steps_json).unwrap_or_default();
        Ok(Self {
            id: uuid(&r.id)?,
            kind: dec(&r.kind)?,
            state: dec(&r.state)?,
            machine_id: r.machine_id.as_deref().map(uuid).transpose()?,
            user_id: uuid(&r.user_id)?,
            message: r.message,
            progress: r.progress.map(|p| p as f32),
            eta_seconds: r.eta_seconds.map(|e| e as u64),
            step_count: (!steps.is_empty()).then_some(steps.len() as u32),
            steps,
            step_index: r.step_index.map(|i| i as u32),
            step_label: r.step_label,
            error: r
                .error_json
                .as_deref()
                .map(serde_json::from_str::<ApiError>)
                .transpose()
                .map_err(internal)?,
            created_at: parse_ts(&r.created_at)?,
            updated_at: parse_ts(&r.updated_at)?,
        })
    }
}

pub async fn insert_job(db: &Db, job: &Job) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO jobs (id, kind, state, machine_id, user_id, message, progress, eta_seconds,
                           error_json, created_at, updated_at, steps_json, step_index, step_label)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(job.id.to_string())
    .bind(enc(&job.kind)?)
    .bind(enc(&job.state)?)
    .bind(job.machine_id.map(|u| u.to_string()))
    .bind(job.user_id.to_string())
    .bind(&job.message)
    .bind(job.progress.map(f64::from))
    .bind(job.eta_seconds.map(|e| e as i64))
    .bind(
        job.error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal)?,
    )
    .bind(fmt_ts(job.created_at))
    .bind(fmt_ts(job.updated_at))
    .bind(serde_json::to_string(&job.steps).map_err(internal)?)
    .bind(job.step_index.map(i64::from))
    .bind(&job.step_label)
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Persist the mutable fields of a job (state, message, progress, ETA, error).
pub async fn update_job(db: &Db, job: &Job) -> LabResult<()> {
    update_job_logged(db, job, None).await
}

/// [`update_job`] plus, if `line` is given, an entry in its log ([`append_job_log`]) inside
/// a single transaction.
pub async fn update_job_logged(db: &Db, job: &Job, line: Option<&str>) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    sqlx::query(
        "UPDATE jobs SET state = $2, message = $3, progress = $4, eta_seconds = $5,
                         error_json = $6, updated_at = $7, steps_json = $8, step_index = $9,
                         step_label = $10 WHERE id = $1",
    )
    .bind(job.id.to_string())
    .bind(enc(&job.state)?)
    .bind(&job.message)
    .bind(job.progress.map(f64::from))
    .bind(job.eta_seconds.map(|e| e as i64))
    .bind(
        job.error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal)?,
    )
    .bind(fmt_ts(job.updated_at))
    .bind(serde_json::to_string(&job.steps).map_err(internal)?)
    .bind(job.step_index.map(i64::from))
    .bind(&job.step_label)
    .execute(&mut *tx)
    .await
    .db()?;
    if let Some(line) = line {
        add_job_log_line(&mut tx, job.id, job.updated_at, line).await?;
    }
    tx.commit().await.db()
}

pub async fn append_job_log(
    db: &Db,
    job_id: Uuid,
    at: OffsetDateTime,
    message: &str,
) -> LabResult<()> {
    let mut tx = db.begin().await.db()?;
    add_job_log_line(&mut tx, job_id, at, message).await?;
    tx.commit().await.db()
}

async fn add_job_log_line(
    conn: &mut sqlx::PgConnection,
    job_id: Uuid,
    at: OffsetDateTime,
    message: &str,
) -> LabResult<()> {
    let id = job_id.to_string();
    sqlx::query("INSERT INTO job_log (job_id, at, message) VALUES ($1, $2, $3)")
        .bind(&id)
        .bind(fmt_ts(at))
        .bind(message)
        .execute(&mut *conn)
        .await
        .db()?;
    sqlx::query(
        "DELETE FROM job_log WHERE job_id = $1 AND id <= (
             SELECT id FROM job_log WHERE job_id = $1 ORDER BY id DESC LIMIT 1 OFFSET $2)",
    )
    .bind(&id)
    .bind(JOB_LOG_CAP)
    .execute(&mut *conn)
    .await
    .db()?;
    Ok(())
}

/// The last `limit` lines of a job's log, oldest first.
pub async fn job_log(db: &Db, job_id: Uuid, limit: u32) -> LabResult<Vec<JobLogLine>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT at, message FROM (
             SELECT id, at, message FROM job_log WHERE job_id = $1 ORDER BY id DESC LIMIT $2
         ) AS sub ORDER BY id",
    )
    .bind(job_id.to_string())
    .bind(i64::from(limit))
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|(at, message)| {
            Ok(JobLogLine {
                at: parse_ts(&at)?,
                message,
            })
        })
        .collect()
}

pub async fn get_job(db: &Db, id: Uuid) -> LabResult<Option<Job>> {
    sqlx::query_as::<_, JobRow>("SELECT * FROM jobs WHERE id = $1")
        .bind(id.to_string())
        .fetch_optional(db)
        .await
        .db()?
        .map(Job::try_from)
        .transpose()
}

/// Newest first. `machine_id` filters to one machine.
pub async fn list_jobs(db: &Db, machine_id: Option<Uuid>, limit: u32) -> LabResult<Vec<Job>> {
    list_jobs_offset(db, machine_id, limit, 0).await
}

/// Newest first with offset. `machine_id` filters to one machine.
pub async fn list_jobs_offset(
    db: &Db,
    machine_id: Option<Uuid>,
    limit: u32,
    offset: u32,
) -> LabResult<Vec<Job>> {
    sqlx::query_as::<_, JobRow>(
        "SELECT * FROM jobs WHERE ($1::text IS NULL OR machine_id = $1)
         ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
    )
    .bind(machine_id.map(|u| u.to_string()))
    .bind(i64::from(limit))
    .bind(i64::from(offset))
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(Job::try_from)
    .collect()
}

/// Jobs visible to a non-admin member (started by them, or attached to any machine),
/// newest first. Filtering runs before `LIMIT` so members receive up to `limit` rows.
pub async fn list_jobs_visible(
    db: &Db,
    user: Uuid,
    machine_id: Option<Uuid>,
    limit: u32,
) -> LabResult<Vec<Job>> {
    list_jobs_visible_offset(db, user, machine_id, limit, 0).await
}

/// Jobs visible to a non-admin member with offset, newest first.
pub async fn list_jobs_visible_offset(
    db: &Db,
    user: Uuid,
    machine_id: Option<Uuid>,
    limit: u32,
    offset: u32,
) -> LabResult<Vec<Job>> {
    sqlx::query_as::<_, JobRow>(
        "SELECT * FROM jobs
         WHERE ($1::text IS NULL OR machine_id = $1)
           AND (user_id = $2 OR machine_id IS NOT NULL)
         ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4",
    )
    .bind(machine_id.map(|u| u.to_string()))
    .bind(user.to_string())
    .bind(i64::from(limit))
    .bind(i64::from(offset))
    .fetch_all(db)
    .await
    .db()?
    .into_iter()
    .map(Job::try_from)
    .collect()
}

/// One page of jobs for a single machine, newest first (deterministic `id DESC` tie-breaker).
///
/// Runs `COUNT(*)` and `SELECT ... LIMIT $2 OFFSET $3` inside a single
/// `REPEATABLE READ READ ONLY` transaction so `total` and `items` observe the exact same MVCC
/// snapshot (§4.3).
pub async fn list_machine_jobs_page(
    db: &Db,
    machine_id: Uuid,
    limit: u32,
    offset: u32,
) -> LabResult<JobsPage> {
    let mid = machine_id.to_string();
    let mut tx = db.begin().await.db()?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .db()?;
    let (total,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE machine_id = $1")
        .bind(&mid)
        .fetch_one(&mut *tx)
        .await
        .db()?;
    let rows = sqlx::query_as::<_, JobRow>(
        "SELECT * FROM jobs WHERE machine_id = $1
         ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
    )
    .bind(&mid)
    .bind(i64::from(limit))
    .bind(i64::from(offset))
    .fetch_all(&mut *tx)
    .await
    .db()?;
    tx.commit().await.db()?;

    let items: Vec<Job> = rows
        .into_iter()
        .map(Job::try_from)
        .collect::<LabResult<_>>()?;
    let total = total.max(0) as u64;
    let has_more = u64::from(offset).saturating_add(items.len() as u64) < total;
    Ok(JobsPage {
        items,
        total,
        limit,
        offset,
        has_more,
    })
}

/// Mark any jobs still queued or running at startup as interrupted by a restart.
pub async fn fail_interrupted_jobs(db: &Db) -> LabResult<u64> {
    let err = ApiError {
        code: "interrupted".into(),
        message: "This job was interrupted".into(),
        hint: Some("labd restarted during this job — try again".into()),
        field: None,
    };
    let res = sqlx::query(
        "UPDATE jobs SET state = 'failed', error_json = $1, updated_at = $2,
                         message = 'Interrupted by a labd restart'
         WHERE state IN ('running', 'queued')",
    )
    .bind(serde_json::to_string(&err).map_err(internal)?)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    Ok(res.rows_affected())
}

/// Mark a job that has no backing task (see [`crate::jobs::JobManager::reap_orphans`])
/// failed if it is still queued/running, returning the updated row.
pub async fn fail_orphaned_job(db: &Db, id: Uuid) -> LabResult<Option<Job>> {
    let err = ApiError {
        code: "interrupted".into(),
        message: "This job stopped unexpectedly".into(),
        hint: Some(
            "Nothing is working on it any more, so the machine was freed. Try again.".into(),
        ),
        field: None,
    };
    sqlx::query(
        "UPDATE jobs SET state = 'failed', error_json = $2, updated_at = $3,
                         message = 'Stopped unexpectedly'
         WHERE id = $1 AND state IN ('running', 'queued')",
    )
    .bind(id.to_string())
    .bind(serde_json::to_string(&err).map_err(internal)?)
    .bind(fmt_ts(now()))
    .execute(db)
    .await
    .db()?;
    get_job(db, id).await
}
