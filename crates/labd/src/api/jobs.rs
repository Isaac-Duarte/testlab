//! Jobs: list, get, log, cancel.

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    ApiError, Job, JobKind, JobLogLine, JobLogQuery, JobsPage, JobsQuery, LabError, PageQuery,
};
use sqlx::FromRow;
use sqlx::types::Json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{AuthMethod, CurrentUser};
use crate::db::{self, Db};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, internal};
use crate::services::machines::{can_manage, can_view_machine, load_visible};
use crate::state::AppState;

/// Synchronous coarse visibility check for a job (prefer [`can_view_job_async`] whenever `AppState`
/// is available so private-machine visibility is enforced accurately).
pub fn can_view_job(user: &CurrentUser, job: &Job) -> bool {
    user.is_operator_or_admin() || job.user_id == Some(user.0.id) || job.machine_id.is_some()
}

/// Full visibility check for `job`: admins/operators see all, job creators see their own, and
/// machine-scoped jobs require [`can_view_machine`] on the target machine.
pub async fn can_view_job_async(st: &AppState, user: &CurrentUser, job: &Job) -> bool {
    if user.is_operator_or_admin() || job.user_id == Some(user.0.id) {
        return true;
    }
    let Some(mid) = job.machine_id else {
        return false;
    };
    match db::get_machine(&st.db, mid).await {
        Ok(Some(m)) => can_view_machine(user, &m),
        _ => false,
    }
}

/// Enforce API token prefix & imported-machine isolation for a job.
///
/// When authenticated via an API token:
/// - If the job targets an existing machine, that machine must satisfy
///   [`CurrentUser::check_machine_prefix`].
/// - If the machine was deleted, fail closed for imported machines and whenever
///   `machine_prefix.is_some()` unless the job belongs to this user and the recorded
///   machine name matches the token's `machine_prefix`.
/// - If the token has a `machine_prefix` restriction, non-machine jobs (`machine_id == None`)
///   are refused.
pub(crate) async fn check_job_token_access(
    st: &AppState,
    user: &CurrentUser,
    job: &Job,
) -> lab_core::LabResult<()> {
    let AuthMethod::ApiToken(claims) = user.auth_method() else {
        return Ok(());
    };
    match job.machine_id {
        Some(mid) => {
            if let Some(m) = db::get_machine(&st.db, mid).await? {
                user.check_machine_prefix(&m)?;
                return Ok(());
            }
            // Machine was deleted (or never existed). Consult the job's recorded machine
            // snapshot; fail closed whenever the machine was imported or cannot be proven
            // owned and prefix-matched.
            let meta = db::get_job_machine_meta(&st.db, job.id).await?;
            if let Some((machine_name, machine_imported)) = meta {
                if machine_imported {
                    return Err(LabError::forbidden(
                        "Jobs for imported machines cannot be accessed with an API token",
                        Some("Sign in through the web portal to view imported machine history."),
                    ));
                }
                if let Some(prefix) = &claims.machine_prefix {
                    let owned_and_matched = job.user_id == Some(user.0.id)
                        && machine_name
                            .as_deref()
                            .is_some_and(|n| n.starts_with(prefix));
                    if !owned_and_matched {
                        return Err(LabError::forbidden(
                            format!(
                                "API token '{}' is restricted to machines starting with '{prefix}' and cannot access this deleted machine's job",
                                claims.name,
                            ),
                            None,
                        ));
                    }
                }
                Ok(())
            } else if claims.machine_prefix.is_some() {
                Err(LabError::forbidden(
                    format!(
                        "API token '{}' is restricted to machines starting with '{}' and cannot access jobs for unknown deleted machines",
                        claims.name,
                        claims.machine_prefix.as_deref().unwrap_or_default()
                    ),
                    None,
                ))
            } else {
                Ok(())
            }
        }
        None if claims.machine_prefix.is_some() => Err(LabError::forbidden(
            format!(
                "API token '{}' is restricted to machines starting with '{}' and cannot access non-machine jobs",
                claims.name,
                claims.machine_prefix.as_deref().unwrap_or_default()
            ),
            None,
        )),
        None => Ok(()),
    }
}

/// Default page size for paginated machine activity endpoints.
pub const DEFAULT_PAGE_LIMIT: u32 = 25;
/// Maximum page size for paginated machine activity endpoints.
pub const MAX_PAGE_LIMIT: u32 = 200;

#[derive(FromRow)]
struct TokenJobRow {
    id: Uuid,
    kind: String,
    state: String,
    machine_id: Option<Uuid>,
    machine_name: Option<String>,
    machine_imported: bool,
    user_id: Option<Uuid>,
    message: String,
    progress: Option<f64>,
    eta_seconds: Option<i64>,
    error_json: Option<Json<ApiError>>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    steps_json: Json<Vec<String>>,
    step_index: Option<i64>,
    step_label: Option<String>,
}

impl TryFrom<TokenJobRow> for Job {
    type Error = LabError;

    fn try_from(r: TokenJobRow) -> lab_core::LabResult<Self> {
        let steps = r.steps_json.0;
        Ok(Self {
            id: r.id,
            kind: db::dec(&r.kind)?,
            state: db::dec(&r.state)?,
            machine_id: r.machine_id,
            machine_name: r.machine_name,
            machine_imported: r.machine_id.map(|_| r.machine_imported),
            user_id: r.user_id,
            message: r.message,
            progress: r.progress.map(|p| p as f32),
            eta_seconds: r.eta_seconds.map(|e| e as u64),
            step_count: (!steps.is_empty()).then_some(steps.len() as u32),
            steps,
            step_index: r.step_index.map(|i| i as u32),
            step_label: r.step_label,
            error: r.error_json.map(|e| e.0),
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
    }
}

/// Single-query SQL list for API tokens enforcing visibility, non-imported isolation, and
/// `machine_prefix` BEFORE `LIMIT`/`OFFSET` so pagination is exact and avoids N+1 queries.
async fn list_jobs_for_api_token(
    db: &Db,
    is_admin: bool,
    user_id: Uuid,
    machine_prefix: Option<&str>,
    limit: u32,
    offset: u32,
) -> lab_core::LabResult<Vec<Job>> {
    sqlx::query_as::<_, TokenJobRow>(
        "SELECT j.id, j.kind, j.state, j.machine_id,
                COALESCE(m.name, j.machine_name) AS machine_name,
                COALESCE(m.imported, j.machine_imported) AS machine_imported,
                j.user_id, j.message, j.progress,
                j.eta_seconds, j.error_json, j.created_at, j.updated_at, j.steps_json,
                j.step_index, j.step_label
         FROM jobs j
         LEFT JOIN machines m ON m.id = j.machine_id
         WHERE ($1::boolean OR j.user_id = $2 OR j.machine_id IS NOT NULL)
           AND (
             CASE
               WHEN j.machine_id IS NULL THEN $3::text IS NULL
               WHEN m.id IS NOT NULL THEN
                 NOT m.imported
                 AND ($3::text IS NULL OR starts_with(m.name, $3))
               ELSE
                 NOT j.machine_imported
                 AND (
                   $3::text IS NULL
                   OR (
                     j.user_id = $2
                     AND j.machine_name IS NOT NULL
                     AND starts_with(j.machine_name, $3)
                   )
                 )
             END
           )
         ORDER BY j.created_at DESC, j.id DESC
         LIMIT $4 OFFSET $5",
    )
    .bind(is_admin)
    .bind(user_id)
    .bind(machine_prefix)
    .bind(i64::from(limit))
    .bind(i64::from(offset))
    .fetch_all(db)
    .await
    .map_err(internal)?
    .into_iter()
    .map(Job::try_from)
    .collect()
}

/// List recent jobs visible to the caller (newest first, optional `machine_id` filter).
#[utoipa::path(get, path = "/api/jobs", tag = "jobs", params(JobsQuery),
    responses((status = 200, body = Vec<Job>)))]
pub async fn list_jobs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<JobsQuery>,
) -> AppResult<ApiJson<Vec<Job>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let offset = q.offset.unwrap_or(0);
    if let Some(mid) = q.machine_id {
        load_visible(&st, &user, mid).await?;
        let mut jobs = db::list_jobs_offset(&st.db, Some(mid), limit, offset).await?;
        if let AuthMethod::ApiToken(claims) = user.auth_method() {
            retain_token_visible_child_jobs(&mut jobs, mid, claims.machine_prefix.as_deref());
        }
        return Ok(ApiJson(jobs));
    }
    if let AuthMethod::ApiToken(claims) = user.auth_method() {
        let mut jobs = list_jobs_for_api_token(
            &st.db,
            user.is_operator_or_admin(),
            user.0.id,
            claims.machine_prefix.as_deref(),
            limit,
            offset,
        )
        .await?;
        if !user.is_operator_or_admin() {
            let mut filtered = Vec::with_capacity(jobs.len());
            for j in jobs {
                if can_view_job_async(&st, &user, &j).await {
                    filtered.push(j);
                }
            }
            jobs = filtered;
        }
        return Ok(ApiJson(jobs));
    }
    let mut jobs = if user.is_operator_or_admin() {
        db::list_jobs_offset(&st.db, None, limit, offset).await?
    } else {
        // Filtered in SQL before LIMIT/OFFSET, then scoped to visible machines.
        db::list_jobs_visible_offset(&st.db, user.0.id, None, limit, offset).await?
    };
    if !user.is_operator_or_admin() {
        let mut filtered = Vec::with_capacity(jobs.len());
        for j in jobs {
            if can_view_job_async(&st, &user, &j).await {
                filtered.push(j);
            }
        }
        jobs = filtered;
    }
    Ok(ApiJson(jobs))
}

/// Paginated jobs for one machine, newest first.
#[utoipa::path(get, path = "/api/machines/{id}/jobs", tag = "jobs",
    params(("id" = Uuid, Path, description = "Machine id"), PageQuery),
    responses(
        (status = 200, body = JobsPage),
        (status = 404, body = lab_core::ApiError),
    ))]
pub async fn list_machine_jobs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<PageQuery>,
) -> AppResult<ApiJson<JobsPage>> {
    load_visible(&st, &user, id).await?;
    let limit = q
        .limit
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let mut page = db::list_machine_jobs_page(&st.db, id, limit, offset).await?;
    if let AuthMethod::ApiToken(claims) = user.auth_method() {
        let before = page.items.len();
        retain_token_visible_child_jobs(&mut page.items, id, claims.machine_prefix.as_deref());
        let removed = before.saturating_sub(page.items.len()) as u64;
        page.total = page.total.saturating_sub(removed);
        page.has_more = u64::from(offset).saturating_add(page.items.len() as u64) < page.total;
    }
    Ok(ApiJson(page))
}

/// Filter out child jobs (e.g. clones forked from `source_id`) whose target child machine is
/// imported or outside the API token's `machine_prefix`.
fn retain_token_visible_child_jobs(jobs: &mut Vec<Job>, queried_id: Uuid, prefix: Option<&str>) {
    jobs.retain(|j| {
        if j.machine_id == Some(queried_id) {
            return true;
        }
        if j.machine_imported == Some(true) {
            return false;
        }
        match prefix {
            Some(p) => j.machine_name.as_deref().is_some_and(|n| n.starts_with(p)),
            None => true,
        }
    });
}

/// Inspect one job's current state, progress, and step status.
#[utoipa::path(get, path = "/api/jobs/{id}", tag = "jobs",
    params(("id" = Uuid, Path, description = "Job id")),
    responses((status = 200, body = Job), (status = 404, body = lab_core::ApiError)))]
pub async fn get_job(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Job>> {
    let job = match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job_async(&st, &user, &j).await => j,
        _ => return Err(LabError::not_found("That job").into()),
    };
    check_job_token_access(&st, &user, &job).await?;
    Ok(ApiJson(job))
}

/// What a job reported, line by line: the most recent `limit` lines, oldest first. Kept
/// after the job finishes (up to 500 lines per job).
#[utoipa::path(get, path = "/api/jobs/{id}/log", tag = "jobs",
    params(("id" = Uuid, Path, description = "Job id"), JobLogQuery),
    responses((status = 200, body = Vec<JobLogLine>), (status = 404, body = lab_core::ApiError)))]
pub async fn job_log(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<JobLogQuery>,
) -> AppResult<ApiJson<Vec<JobLogLine>>> {
    let job = match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job_async(&st, &user, &j).await => j,
        _ => return Err(LabError::not_found("That job").into()),
    };
    check_job_token_access(&st, &user, &job).await?;
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    Ok(ApiJson(db::job_log(&st.db, id, limit).await?))
}

/// Ask a queued or running job to stop. Returns 202; watch the job for `cancelled`.
#[utoipa::path(post, path = "/api/jobs/{id}/cancel", tag = "jobs",
    params(("id" = Uuid, Path, description = "Job id")),
    responses((status = 202, body = Job), (status = 409, body = lab_core::ApiError, description = "Already finished")))]
pub async fn cancel_job(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    user.require_not_viewer()?;
    let job = match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job_async(&st, &user, &j).await => j,
        _ => return Err(LabError::not_found("That job").into()),
    };
    // Node update jobs are strictly human-operator/admin only (ADR-0006/0007 token isolation).
    if job.kind == JobKind::UpdateNode {
        user.require_human_session()?;
        user.require_operator_or_admin()?;
    }
    // For API tokens, enforce machine prefix / non-imported isolation before cancelling
    // (even if the token owner is an admin).
    if matches!(user.auth_method(), AuthMethod::ApiToken(_)) {
        match job.machine_id {
            Some(mid) => {
                load_visible(&st, &user, mid).await?;
            }
            None => {
                check_job_token_access(&st, &user, &job).await?;
            }
        }
    }
    let allowed = user.is_admin()
        || job.user_id == Some(user.0.id)
        || match job.machine_id {
            Some(mid) => match db::get_machine(&st.db, mid).await? {
                Some(m) => can_manage(&user, &m),
                None => false,
            },
            None => false,
        };
    if !allowed {
        return Err(LabError::forbidden(
            "Only the person who started this job, the machine's owner or an admin can cancel it",
            None,
        )
        .into());
    }
    match st.jobs.cancel(id) {
        crate::jobs::CancelOutcome::Cancelled => {}
        crate::jobs::CancelOutcome::AlreadyFinished => {
            return Err(LabError::conflict("This job has already finished", None).into());
        }
        crate::jobs::CancelOutcome::NonCancellable => {
            return Err(LabError::conflict(
                "Update is already being applied and cannot be cancelled",
                Some("Wait for the worker restart and verification to complete."),
            )
            .into());
        }
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "job.cancel",
        "job",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({ "kind": job.kind })),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
