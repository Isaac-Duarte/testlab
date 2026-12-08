//! Jobs: list, get, cancel.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{Job, LabError, LabResult};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use super::machines::{can_act, load_visible};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::state::AppState;

#[derive(Debug, Deserialize, IntoParams)]
pub struct JobsQuery {
    /// Only jobs for this machine.
    pub machine_id: Option<Uuid>,
    /// Max results (default 50, max 500). Newest first.
    pub limit: Option<u32>,
}

/// May `user` see `job`? Admins: all. Members: jobs they started, or on machines they can see.
pub async fn can_view_job(st: &AppState, user: &CurrentUser, job: &Job) -> LabResult<bool> {
    if user.is_admin() || job.user_id == user.0.id {
        return Ok(true);
    }
    let Some(mid) = job.machine_id else {
        return Ok(false);
    };
    Ok(load_visible(st, user, mid).await.is_ok())
}

#[utoipa::path(get, path = "/api/jobs", tag = "jobs", params(JobsQuery),
    responses((status = 200, body = Vec<Job>)))]
pub async fn list_jobs(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<JobsQuery>,
) -> AppResult<ApiJson<Vec<Job>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    if let Some(mid) = q.machine_id {
        load_visible(&st, &user, mid).await?;
        return Ok(ApiJson(db::list_jobs(&st.db, Some(mid), limit).await?));
    }
    let jobs = db::list_jobs(&st.db, None, limit).await?;
    if user.is_admin() {
        return Ok(ApiJson(jobs));
    }
    let visible: HashSet<Uuid> = db::list_visible_machines(&st.db, user.0.id)
        .await?
        .into_iter()
        .map(|m| m.machine.id)
        .collect();
    Ok(ApiJson(
        jobs.into_iter()
            .filter(|j| {
                j.user_id == user.0.id || j.machine_id.is_some_and(|m| visible.contains(&m))
            })
            .collect(),
    ))
}

#[utoipa::path(get, path = "/api/jobs/{id}", tag = "jobs",
    params(("id" = Uuid, Path, description = "Job id")),
    responses((status = 200, body = Job), (status = 404, body = lab_core::ApiError)))]
pub async fn get_job(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Job>> {
    match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job(&st, &user, &j).await? => Ok(ApiJson(j)),
        _ => Err(LabError::not_found("That job").into()),
    }
}

/// Ask a queued or running job to stop. Returns 202; watch the job for `cancelled`.
#[utoipa::path(post, path = "/api/jobs/{id}/cancel", tag = "jobs",
    params(("id" = Uuid, Path, description = "Job id")),
    responses((status = 202, body = Job), (status = 400, body = lab_core::ApiError, description = "Already finished")))]
pub async fn cancel_job(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<Job>)> {
    let job = match db::get_job(&st.db, id).await? {
        Some(j) if can_view_job(&st, &user, &j).await? => j,
        _ => return Err(LabError::not_found("That job").into()),
    };
    let allowed = user.is_admin()
        || job.user_id == user.0.id
        || match job.machine_id {
            Some(mid) => match db::get_machine(&st.db, mid).await? {
                Some(rec) => can_act(&user, &rec),
                None => false,
            },
            None => false,
        };
    if !allowed {
        return Err(LabError::Forbidden.into());
    }
    if !st.jobs.cancel(id) {
        return Err(LabError::invalid("This job has already finished", None).into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "job.cancel",
        "job",
        Some(id.to_string()),
        serde_json::json!({ "kind": job.kind }),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, ApiJson(job)))
}
