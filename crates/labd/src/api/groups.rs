//! Project/team groups CRUD and group membership management (`/api/groups/*`).

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    AddGroupMemberRequest, ApiError, CreateGroupRequest, Group, GroupMember, GroupQuota, LabError,
    LabResult, UpdateGroupMemberRequest, UpdateGroupRequest,
};
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::state::AppState;

const MAX_GROUP_NAME_CHARS: usize = 80;
const MAX_GROUP_DESC_CHARS: usize = 500;

fn validate_group_name(raw: &str) -> LabResult<String> {
    let name = raw.trim();
    if name.is_empty()
        || name.chars().count() > MAX_GROUP_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(LabError::invalid(
            format!("Group name must be 1-{MAX_GROUP_NAME_CHARS} printable characters"),
            Some("Enter a short team or project name, such as \"QA Team\"."),
        )
        .on_field("name"));
    }
    Ok(name.to_owned())
}

fn validate_group_description(raw: &str) -> LabResult<String> {
    let desc = raw.trim();
    if desc.chars().count() > MAX_GROUP_DESC_CHARS {
        return Err(LabError::invalid(
            format!("Group description must be at most {MAX_GROUP_DESC_CHARS} characters"),
            Some("Shorten the description."),
        )
        .on_field("description"));
    }
    Ok(desc.to_owned())
}

fn validate_group_quota(quota: &GroupQuota) -> LabResult<()> {
    if quota.max_vcpus.is_some_and(|v| v > 4096)
        || quota.max_memory_mib.is_some_and(|v| v > 64 * 1024 * 1024)
        || quota.max_disk_gib.is_some_and(|v| v > 4 * 1024 * 1024)
        || quota.max_running.is_some_and(|v| v > 4096)
    {
        return Err(LabError::invalid(
            "That group quota is unrealistically large",
            Some("Check the units: memory is in MiB and disk is in GiB."),
        )
        .on_field("quota"));
    }
    Ok(())
}

fn normalize_group_quota(quota: Option<GroupQuota>) -> LabResult<Option<GroupQuota>> {
    let Some(q) = quota else {
        return Ok(None);
    };
    validate_group_quota(&q)?;
    if q.max_vcpus.is_none()
        && q.max_memory_mib.is_none()
        && q.max_disk_gib.is_none()
        && q.max_running.is_none()
    {
        return Ok(None);
    }
    Ok(Some(q))
}

fn require_group_manager_or_admin(user: &CurrentUser, group_id: Uuid) -> LabResult<()> {
    if user.is_admin() || user.is_group_manager(group_id) {
        Ok(())
    } else {
        Err(LabError::forbidden(
            "Only admins or managers of this group can change its members",
            Some("Ask an admin or a group manager."),
        ))
    }
}

/// List project/team groups with member and machine counts.
#[utoipa::path(
    get,
    path = "/api/groups",
    tag = "groups",
    responses((status = 200, body = Vec<Group>))
)]
pub async fn list_groups(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<Group>>> {
    Ok(ApiJson(db::list_groups(&st.db).await?))
}

/// Admins: create a new project/team group.
#[utoipa::path(
    post,
    path = "/api/groups",
    tag = "groups",
    request_body = CreateGroupRequest,
    responses(
        (status = 201, body = Group),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError, description = "Slug already taken")
    )
)]
pub async fn create_group(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<CreateGroupRequest>,
) -> AppResult<(StatusCode, ApiJson<Group>)> {
    user.require_human_session()?;
    user.require_admin()?;
    let slug = lab_core::validate_group_slug(&req.slug).map_err(|e| e.on_field("slug"))?;
    let name = validate_group_name(&req.name)?;
    let description = validate_group_description(&req.description)?;
    let quota = normalize_group_quota(req.quota)?;
    let group = db::create_group(&st.db, &slug, &name, &description, quota.as_ref()).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "group.create",
        "group",
        Some(group.id.to_string()),
        user.audit_detail(serde_json::json!({
            "slug": group.slug,
            "name": group.name,
            "quota": group.quota,
        })),
    )
    .await?;
    Ok((StatusCode::CREATED, ApiJson(group)))
}

/// Fetch one project/team group by ID.
#[utoipa::path(
    get,
    path = "/api/groups/{id}",
    tag = "groups",
    params(("id" = Uuid, Path, description = "Group ID")),
    responses(
        (status = 200, body = Group),
        (status = 404, body = ApiError)
    )
)]
pub async fn get_group(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Group>> {
    let group = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    Ok(ApiJson(group))
}

/// Admins: update a group's slug, name, description, or optional quota caps.
#[utoipa::path(
    patch,
    path = "/api/groups/{id}",
    tag = "groups",
    params(("id" = Uuid, Path, description = "Group ID")),
    request_body = UpdateGroupRequest,
    responses(
        (status = 200, body = Group),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "Slug already taken")
    )
)]
pub async fn update_group(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<UpdateGroupRequest>,
) -> AppResult<ApiJson<Group>> {
    user.require_human_session()?;
    user.require_admin()?;
    let existing = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    let slug = match req.slug.as_deref() {
        Some(s) => lab_core::validate_group_slug(s).map_err(|e| e.on_field("slug"))?,
        None => existing.slug.clone(),
    };
    let name = match req.name.as_deref() {
        Some(n) => validate_group_name(n)?,
        None => existing.name.clone(),
    };
    let description = match req.description.as_deref() {
        Some(d) => validate_group_description(d)?,
        None => existing.description.clone(),
    };
    let quota = if req.clear_quota == Some(true) {
        None
    } else if req.quota.is_some() {
        normalize_group_quota(req.quota)?
    } else {
        existing.quota.clone()
    };
    let updated = db::update_group(&st.db, id, &slug, &name, &description, quota.as_ref())
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    db::audit(
        &st.db,
        Some(&user.0),
        "group.update",
        "group",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "before": {
                "slug": existing.slug,
                "name": existing.name,
                "quota": existing.quota,
            },
            "after": {
                "slug": updated.slug,
                "name": updated.name,
                "quota": updated.quota,
            },
        })),
    )
    .await?;
    Ok(ApiJson(updated))
}

/// Admins: delete a group (machines keep existing ownership with `group_id` cleared).
#[utoipa::path(
    delete,
    path = "/api/groups/{id}",
    tag = "groups",
    params(("id" = Uuid, Path, description = "Group ID")),
    responses(
        (status = 204),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError)
    )
)]
pub async fn delete_group(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_admin()?;
    let existing = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    db::delete_group(&st.db, id).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "group.delete",
        "group",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "slug": existing.slug,
            "name": existing.name,
        })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// List members of a project/team group.
#[utoipa::path(
    get,
    path = "/api/groups/{id}/members",
    tag = "groups",
    params(("id" = Uuid, Path, description = "Group ID")),
    responses(
        (status = 200, body = Vec<GroupMember>),
        (status = 404, body = ApiError)
    )
)]
pub async fn list_group_members(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<Vec<GroupMember>>> {
    let _ = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    Ok(ApiJson(db::list_group_members(&st.db, id).await?))
}

/// Admins or group managers: add a user to a group (or update their group role).
#[utoipa::path(
    post,
    path = "/api/groups/{id}/members",
    tag = "groups",
    params(("id" = Uuid, Path, description = "Group ID")),
    request_body = AddGroupMemberRequest,
    responses(
        (status = 201, body = GroupMember),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError)
    )
)]
pub async fn add_group_member(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(req): ApiJson<AddGroupMemberRequest>,
) -> AppResult<(StatusCode, ApiJson<GroupMember>)> {
    user.require_human_session()?;
    require_group_manager_or_admin(&user, id)?;
    let group = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    let target = db::get_user(&st.db, req.user_id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    if target.disabled {
        return Err(LabError::invalid(
            format!(
                "{} is disabled and cannot be added to a group",
                target.login
            ),
            Some("Re-enable the user first if they should join this group."),
        )
        .on_field("user_id")
        .into());
    }
    let member = db::upsert_group_member(&st.db, id, req.user_id, req.group_role).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "group.member_add",
        "group",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "group_slug": group.slug,
            "user_id": target.id,
            "user_login": target.login,
            "group_role": member.group_role,
        })),
    )
    .await?;
    Ok((StatusCode::CREATED, ApiJson(member)))
}

/// Admins or group managers: change an existing member's role within a group.
#[utoipa::path(
    patch,
    path = "/api/groups/{id}/members/{user_id}",
    tag = "groups",
    params(
        ("id" = Uuid, Path, description = "Group ID"),
        ("user_id" = Uuid, Path, description = "Member user ID")
    ),
    request_body = UpdateGroupMemberRequest,
    responses(
        (status = 200, body = GroupMember),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError)
    )
)]
pub async fn update_group_member(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, user_id)): ApiPath<(Uuid, Uuid)>,
    ApiJson(req): ApiJson<UpdateGroupMemberRequest>,
) -> AppResult<ApiJson<GroupMember>> {
    user.require_human_session()?;
    require_group_manager_or_admin(&user, id)?;
    let group = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    let before = db::get_group_member_role(&st.db, id, user_id).await?;
    let member = db::update_group_member_role(&st.db, id, user_id, req.group_role)
        .await?
        .ok_or_else(|| LabError::not_found("That group membership"))?;
    db::audit(
        &st.db,
        Some(&user.0),
        "group.member_update",
        "group",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "group_slug": group.slug,
            "user_id": member.user_id,
            "user_login": member.user_login,
            "before": before,
            "after": member.group_role,
        })),
    )
    .await?;
    Ok(ApiJson(member))
}

/// Admins or group managers: remove a user from a group.
#[utoipa::path(
    delete,
    path = "/api/groups/{id}/members/{user_id}",
    tag = "groups",
    params(
        ("id" = Uuid, Path, description = "Group ID"),
        ("user_id" = Uuid, Path, description = "Member user ID")
    ),
    responses(
        (status = 204),
        (status = 403, body = ApiError),
        (status = 404, body = ApiError)
    )
)]
pub async fn remove_group_member(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath((id, user_id)): ApiPath<(Uuid, Uuid)>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    require_group_manager_or_admin(&user, id)?;
    let group = db::get_group(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That group"))?;
    let target_login = db::get_user(&st.db, user_id).await?.map(|u| u.login);
    let removed = db::remove_group_member(&st.db, id, user_id).await?;
    if !removed {
        return Err(LabError::not_found("That group membership").into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "group.member_remove",
        "group",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "group_slug": group.slug,
            "user_id": user_id,
            "user_login": target_login,
        })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
