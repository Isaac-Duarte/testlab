//! Storage retention and orphan artifact GC administration endpoints.
//!
//! * `GET /api/host/retention` — inspect effective retention policies (admin human session only).
//! * `PATCH /api/host/retention` — update retention policies (admin human session only; audited).
//! * `POST /api/host/retention/run` — trigger an immediate retention and orphan GC pass (admin
//!   human session only; audited).

use axum::extract::State;
use lab_core::{RetentionSettings, UpdateRetentionRequest};

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, AppResult};
use crate::lifecycle::retention::{self, RetentionReport};
use crate::state::AppState;

/// Admins: inspect effective automatic retention and orphan artifact GC settings.
#[utoipa::path(
    get,
    path = "/api/host/retention",
    tag = "host",
    responses(
        (status = 200, body = RetentionSettings),
        (status = 403, body = lab_core::ApiError),
    )
)]
pub async fn get_retention(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<RetentionSettings>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;
    let settings = retention::load_retention_settings(&st.db).await?;
    Ok(ApiJson(settings))
}

/// Admin human-only: update data retention day limits (`0` = keep forever, max `3650`) and toggle
/// orphan artifact garbage collection. Persisted in PostgreSQL and audit-logged.
#[utoipa::path(
    patch,
    path = "/api/host/retention",
    tag = "host",
    request_body = UpdateRetentionRequest,
    responses(
        (status = 200, body = RetentionSettings),
        (status = 400, body = lab_core::ApiError, description = "Invalid retention day limit"),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required"),
    )
)]
pub async fn update_retention(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<UpdateRetentionRequest>,
) -> AppResult<ApiJson<RetentionSettings>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let before = retention::load_retention_settings(&st.db).await?;
    let after = retention::save_retention_settings(&st.db, &req, &user.0.login).await?;

    if after != before {
        db::audit(
            &st.db,
            Some(&user.0),
            "host.retention",
            "host",
            None,
            user.audit_detail(serde_json::json!({
                "before": before,
                "after": after,
            })),
        )
        .await?;
    }

    Ok(ApiJson(after))
}

/// Admin human-only: run a retention pruning and orphan artifact GC pass immediately and return
/// counts of pruned records and files.
#[utoipa::path(
    post,
    path = "/api/host/retention/run",
    tag = "host",
    responses(
        (status = 200, body = RetentionReport),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required"),
    )
)]
pub async fn run_retention(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<RetentionReport>> {
    user.require_human_session()?;
    user.require_operator_or_admin()?;

    let report = retention::prune_retention(&st, db::now()).await?;

    db::audit(
        &st.db,
        Some(&user.0),
        "host.retention.run",
        "host",
        None,
        user.audit_detail(serde_json::json!({
            "jobs_pruned": report.jobs_pruned,
            "recordings_pruned": report.recordings_pruned,
            "trajectories_pruned": report.trajectories_pruned,
            "hitl_pruned": report.hitl_pruned,
            "webhook_deliveries_pruned": report.webhook_deliveries_pruned,
            "orphan_blobs_pruned": report.orphan_blobs_pruned,
        })),
    )
    .await?;

    Ok(ApiJson(report))
}
