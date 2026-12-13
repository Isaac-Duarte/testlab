//! The current user, user admin, and the audit log.

use axum::extract::State;
use lab_core::{
    AuditEntry, AuditPage, AuditQuery, LabError, PageQuery, Quota, Role, UpdateUserRequest, User,
    UserSummary,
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
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<User>>> {
    user.require_human_session()?;
    let mut users = db::list_users(&st.db).await?;
    if !user.is_admin() {
        for peer in &mut users {
            if peer.id != user.0.id {
                peer.quota = Quota {
                    max_vcpus: 0,
                    max_memory_mib: 0,
                    max_disk_gib: 0,
                    max_running: 0,
                };
            }
        }
    }
    Ok(ApiJson(users))
}

/// Compact non-sensitive directory of active users for machine sharing and pickers.
#[utoipa::path(get, path = "/api/users/directory", tag = "users",
    responses((status = 200, body = Vec<UserSummary>)))]
pub async fn user_directory(
    State(st): State<AppState>,
    _user: CurrentUser,
) -> AppResult<ApiJson<Vec<UserSummary>>> {
    Ok(ApiJson(db::list_user_directory(&st.db).await?))
}

fn role_rank(role: Role) -> u8 {
    match role {
        Role::Viewer => 0,
        Role::Member => 1,
        Role::Operator => 2,
        Role::Admin => 3,
    }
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
    user.require_human_session()?;
    user.require_admin()?;
    let target = db::get_user(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    let role = req.role.unwrap_or(target.role);
    let quota = req.quota.clone().unwrap_or(target.quota.clone());
    super::team::check_quota(&quota)?;
    db::update_user_checked(&st.db, id, &role, &quota).await?;
    // Role demotion immediately revokes all active browser sessions and tears down SSE/console.
    if role_rank(role) < role_rank(target.role) {
        db::revoke_sessions_for_user(&st.db, id).await?;
        st.session_revocations.revoke_user(id);
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "user.update",
        "user",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({
            "login": target.login,
            "before": { "role": target.role, "quota": target.quota },
            "after": { "role": role, "quota": quota },
        })),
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
    user.require_human_session()?;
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
    user.require_human_session()?;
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use lab_core::TokenScope;
    use uuid::Uuid;

    use super::*;
    use crate::auth::{AuthMethod, TokenClaims};
    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::TestDb;
    use crate::images::FakeImages;
    use crate::providers::NodeRegistry;
    use crate::secrets::SecretBox;
    use crate::state::Deps;
    use crate::test_support::{HeaderIdentity, roomy_host};

    #[tokio::test]
    async fn list_users_requires_human_session_and_redacts_peer_quotas_for_members() {
        let tdb = TestDb::create().await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let st = AppState::try_new(Deps {
            config: Config {
                data_dir: tmp.path().to_path_buf(),
                ..Config::default()
            },
            db: tdb.pool.clone(),
            nodes: Arc::new(NodeRegistry::new()),
            auth: Arc::new(HeaderIdentity),
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();

        let (admin_user, _) = db::upsert_user(&tdb, "admin@example.com", "Admin")
            .await
            .unwrap();
        let (member_user, _) = db::upsert_user(&tdb, "member@example.com", "Member")
            .await
            .unwrap();

        // Non-admin member human session gets directory names/roles (for Shell & /help),
        // sees their own quota, and has peer quotas redacted to zero.
        let member = CurrentUser::new(member_user.clone(), AuthMethod::Dev);
        let ApiJson(member_view) = list_users(State(st.clone()), member).await.unwrap();
        assert_eq!(member_view.len(), 2);
        let peer_admin = member_view
            .iter()
            .find(|u| u.id == admin_user.id)
            .expect("admin present in directory");
        assert_eq!(peer_admin.display_name, "Admin");
        assert_eq!(peer_admin.role, Role::Admin);
        assert_eq!(peer_admin.quota.max_vcpus, 0);
        assert_eq!(peer_admin.quota.max_memory_mib, 0);
        let self_row = member_view
            .iter()
            .find(|u| u.id == member_user.id)
            .expect("self present in directory");
        assert_eq!(self_row.quota.max_vcpus, member_user.quota.max_vcpus);

        // Admin API token is rejected with 403 (handler-level human session guard).
        let admin_tok = CurrentUser::new(
            admin_user.clone(),
            AuthMethod::ApiToken(TokenClaims {
                id: Uuid::new_v4(),
                name: "ci".into(),
                token_prefix: "lab_12345678".into(),
                scopes: vec![TokenScope::Read],
                machine_prefix: None,
                allowed_secret_refs: None,
            }),
        );
        let Err(err) = list_users(State(st.clone()), admin_tok).await else {
            panic!("expected admin token list_users to fail with 403");
        };
        assert_eq!(err.into_response().status(), StatusCode::FORBIDDEN);

        // Admin human session succeeds and sees unredacted quotas and authoritative disabled state.
        let admin = CurrentUser::new(admin_user, AuthMethod::Dev);
        let ApiJson(users) = list_users(State(st.clone()), admin.clone()).await.unwrap();
        assert_eq!(users.len(), 2);
        let member_row = users
            .iter()
            .find(|u| u.id == member_user.id)
            .expect("member present for admin");
        assert_eq!(member_row.quota.max_vcpus, member_user.quota.max_vcpus);
        assert!(!member_row.disabled);

        // Disabling and re-enabling a user propagates authoritatively onto `User.disabled`.
        db::set_user_disabled_checked(&tdb, member_user.id, true)
            .await
            .unwrap();
        let ApiJson(users_after_disable) =
            list_users(State(st.clone()), admin.clone()).await.unwrap();
        let disabled_row = users_after_disable
            .iter()
            .find(|u| u.id == member_user.id)
            .expect("member present after disable");
        assert!(disabled_row.disabled);
        assert!(
            db::get_user_auth_record(&tdb, member_user.id)
                .await
                .unwrap()
                .expect("auth record")
                .user
                .disabled
        );

        db::set_user_disabled_checked(&tdb, member_user.id, false)
            .await
            .unwrap();
        let ApiJson(users_after_enable) = list_users(State(st), admin).await.unwrap();
        let enabled_row = users_after_enable
            .iter()
            .find(|u| u.id == member_user.id)
            .expect("member present after enable");
        assert!(!enabled_row.disabled);
    }
}
