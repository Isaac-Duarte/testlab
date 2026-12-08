//! The current user, user admin, and the audit log.

use axum::extract::State;
use lab_core::{LabError, Quota, Role, User};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db::{self, AuditEntry};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::state::AppState;

/// The signed-in user (created on first visit; the very first user is an admin).
#[utoipa::path(get, path = "/api/me", tag = "me",
    responses((status = 200, body = User), (status = 401, body = lab_core::ApiError, description = "Not on the tailnet")))]
pub async fn me(user: CurrentUser) -> ApiJson<User> {
    ApiJson(user.0)
}

/// Everyone who has used Testlab.
#[utoipa::path(get, path = "/api/users", tag = "admin", responses((status = 200, body = Vec<User>)))]
pub async fn list_users(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<User>>> {
    Ok(ApiJson(db::list_users(&st.db).await?))
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema)]
pub struct UpdateUserRequest {
    pub role: Option<Role>,
    pub quota: Option<Quota>,
}

/// Admins: change someone's role or quota.
#[utoipa::path(patch, path = "/api/users/{id}", tag = "admin",
    params(("id" = Uuid, Path, description = "User id")),
    request_body = UpdateUserRequest,
    responses((status = 200, body = User), (status = 403, body = lab_core::ApiError)))]
pub async fn update_user(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<UpdateUserRequest>,
) -> AppResult<ApiJson<User>> {
    user.require_admin()?;
    let target = db::get_user(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    let role = req.role.clone().unwrap_or(target.role.clone());
    let quota = req.quota.clone().unwrap_or(target.quota.clone());
    if target.role == Role::Admin && role != Role::Admin && db::count_admins(&st.db).await? <= 1 {
        return Err(LabError::invalid(
            "Testlab needs at least one admin",
            Some("Make someone else an admin first."),
        )
        .into());
    }
    if quota.max_vcpus > 1024
        || quota.max_memory_mib > 16 * 1024 * 1024
        || quota.max_disk_gib > 1024 * 1024
    {
        return Err(LabError::invalid(
            "That quota is unrealistically large",
            Some("Check the units: memory is in MiB, disk in GiB."),
        )
        .into());
    }
    db::update_user(&st.db, id, &role, &quota).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "user.update",
        "user",
        Some(id.to_string()),
        serde_json::json!({
            "login": target.login,
            "before": { "role": target.role, "quota": target.quota },
            "after": { "role": role, "quota": quota },
        }),
    )
    .await?;
    Ok(ApiJson(
        db::get_user(&st.db, id)
            .await?
            .ok_or_else(|| LabError::not_found("That user"))?,
    ))
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct AuditQuery {
    /// Only entries about this target (machine/job/user id).
    pub target_id: Option<String>,
    /// Max results (default 100, max 1000). Newest first.
    pub limit: Option<u32>,
}

/// Admins: who did what.
#[utoipa::path(get, path = "/api/audit", tag = "admin", params(AuditQuery),
    responses((status = 200, body = Vec<AuditEntry>), (status = 403, body = lab_core::ApiError)))]
pub async fn list_audit(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiQuery(q): ApiQuery<AuditQuery>,
) -> AppResult<ApiJson<Vec<AuditEntry>>> {
    user.require_admin()?;
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    Ok(ApiJson(
        db::list_audit(&st.db, q.target_id.as_deref(), limit).await?,
    ))
}
