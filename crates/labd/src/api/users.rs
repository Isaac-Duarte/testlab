//! The current user, user admin, and the audit log.

use axum::extract::State;
use lab_core::{
    AuditEntry, AuditPage, AuditQuery, LabError, PageQuery, Role, UpdateUserRequest, User,
};
use uuid::Uuid;

use crate::api::jobs::{DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT};
use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::services::machines::load_visible;
use crate::state::AppState;

/// The signed-in user (created on first visit; the very first user is an admin).
#[utoipa::path(get, path = "/api/me", tag = "me",
    responses((status = 200, body = User), (status = 401, body = lab_core::ApiError, description = "Unauthenticated")))]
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
    let role = req.role.unwrap_or(target.role);
    let quota = req.quota.clone().unwrap_or(target.quota.clone());
    if target.role == Role::Admin
        && role != Role::Admin
        && db::count_active_admins(&st.db).await? <= 1
    {
        return Err(LabError::invalid(
            "Testlab needs at least one admin",
            Some("Make someone else an admin first."),
        )
        .into());
    }
    super::team::check_quota(&quota)?;
    db::update_user(&st.db, id, &role, &quota).await?;
    // Role demotion immediately revokes all active browser sessions and tears down SSE/console.
    if target.role == Role::Admin && role != Role::Admin {
        db::revoke_sessions_for_user(&st.db, id).await?;
        st.session_revocations.revoke_user(id);
    }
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
    let offset = q.offset.unwrap_or(0);
    Ok(ApiJson(
        db::list_audit_offset(&st.db, q.target_id.as_deref(), limit, offset).await?,
    ))
}

/// Admins: paginated audit entries for one machine, newest first.
#[utoipa::path(get, path = "/api/machines/{id}/audit", tag = "admin",
    params(("id" = Uuid, Path, description = "Machine id"), PageQuery),
    responses(
        (status = 200, body = AuditPage),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError),
    ))]
pub async fn list_machine_audit(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<PageQuery>,
) -> AppResult<ApiJson<AuditPage>> {
    user.require_admin()?;
    load_visible(&st, &user, id).await?;
    let limit = q
        .limit
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .clamp(1, MAX_PAGE_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let target = id.to_string();
    Ok(ApiJson(
        db::list_audit_page(&st.db, Some(&target), limit, offset).await?,
    ))
}
