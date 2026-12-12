//! Jobs: list, get, log, cancel.

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{Job, JobLogLine, JobLogQuery, JobsPage, JobsQuery, LabError, PageQuery};
use uuid::Uuid;

use crate::auth::{AuthMethod, CurrentUser};
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::machines::{can_manage, load_visible};
use crate::state::AppState;

/// May `user` see `job`? Admins: all. Members: jobs they started, and every job on a
/// machine (everyone sees every machine and its activity, ADR-0002 #2), even one that has
/// since been deleted.
pub fn can_view_job(user: &CurrentUser, job: &Job) -> bool {
    user.is_admin() || job.user_id == user.0.id || job.machine_id.is_some()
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
                    let owned_and_matched = job.user_id == user.0.id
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
        return Ok(ApiJson(
            db::list_jobs_offset(&st.db, Some(mid), limit, offset).await?,
        ));
    }
    let mut jobs = if user.is_admin() {
        db::list_jobs_offset(&st.db, None, limit, offset).await?
    } else {
        // Filtered in SQL before LIMIT/OFFSET, so members get up to `limit` visible jobs.
        db::list_jobs_visible_offset(&st.db, user.0.id, None, limit, offset).await?
    };
    if matches!(user.auth_method(), AuthMethod::ApiToken(_)) {
        let mut filtered = Vec::with_capacity(jobs.len());
        for job in jobs {
            if check_job_token_access(&st, &user, &job).await.is_ok() {
                filtered.push(job);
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
    Ok(ApiJson(
        db::list_machine_jobs_page(&st.db, id, limit, offset).await?,
    ))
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
        Some(j) if can_view_job(&user, &j) => j,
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
        Some(j) if can_view_job(&user, &j) => j,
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
    let job = match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job(&user, &j) => j,
        _ => return Err(LabError::not_found("That job").into()),
    };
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
        || job.user_id == user.0.id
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
    if !st.jobs.cancel(id) {
        return Err(LabError::conflict("This job has already finished", None).into());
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
