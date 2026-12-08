//! Org settings (ADR-0002 #11, #12): admin-written text such as "where do I find the
//! registration code?" and the "Ask an admin" contact. Everyone reads, admins write.
//! Only the keys in [`KEYS`] exist; labd's internal settings (default quota, RAM reserve)
//! are not reachable here.

use axum::extract::State;
use lab_core::{LabError, LabResult, PutSettingRequest, Setting};

use crate::auth::CurrentUser;
use crate::db;
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::state::AppState;

/// The settings this API serves, with what each one is for.
pub const KEYS: &[(&str, &str)] = &[
    (
        "agent_code_help",
        "\"Where do I find the registration code?\" help on the Agent profiles screen (Markdown)",
    ),
    (
        "team_contact",
        "The \"Ask an admin\" text on the Help page, e.g. a team channel (Markdown)",
    ),
];

/// Longest value accepted (characters).
pub const MAX_LEN: usize = 20_000;

/// Settings-table key: kept apart from labd's internal settings.
fn db_key(key: &str) -> String {
    format!("text.{key}")
}

fn check_key(key: &str) -> LabResult<()> {
    if KEYS.iter().any(|(k, _)| *k == key) {
        return Ok(());
    }
    let known: Vec<&str> = KEYS.iter().map(|(k, _)| *k).collect();
    Err(LabError::invalid(
        format!("There's no setting called \"{key}\""),
        Some(&format!("Use one of: {}.", known.join(", "))),
    ))
}

async fn load(st: &AppState, key: &str) -> LabResult<Setting> {
    Ok(
        match db::get_setting_meta::<String>(&st.db, &db_key(key)).await? {
            Some((value, at, by)) => Setting {
                key: key.to_owned(),
                value,
                updated_at: Some(at),
                updated_by: by,
            },
            None => Setting {
                key: key.to_owned(),
                value: String::new(),
                updated_at: None,
                updated_by: None,
            },
        },
    )
}

/// Read a setting. Unset settings have an empty value and no `updated_at`.
#[utoipa::path(get, path = "/api/settings/{key}", tag = "settings",
    params(("key" = String, Path, description = "agent_code_help or team_contact")),
    responses((status = 200, body = Setting), (status = 400, body = lab_core::ApiError, description = "Unknown key")))]
pub async fn get_setting(
    State(st): State<AppState>,
    _user: CurrentUser,
    ApiPath(key): ApiPath<String>,
) -> AppResult<ApiJson<Setting>> {
    check_key(&key)?;
    Ok(ApiJson(load(&st, &key).await?))
}

/// Admins: change a setting. Every change is audit-logged.
#[utoipa::path(put, path = "/api/settings/{key}", tag = "settings",
    params(("key" = String, Path, description = "agent_code_help or team_contact")),
    request_body = PutSettingRequest,
    responses((status = 200, body = Setting), (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError)))]
pub async fn put_setting(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(key): ApiPath<String>,
    ApiJson(req): ApiJson<PutSettingRequest>,
) -> AppResult<ApiJson<Setting>> {
    check_key(&key)?;
    user.require_admin()?;
    if req.value.chars().count() > MAX_LEN {
        return Err(LabError::invalid(
            format!("That text is too long (the limit is {MAX_LEN} characters)"),
            Some("Shorten it, or link to a longer page instead."),
        )
        .into());
    }
    let before = load(&st, &key).await?;
    db::set_setting_by(&st.db, &db_key(&key), &req.value, &user.0.login).await?;
    db::audit(
        &st.db,
        Some(&user.0),
        "setting.update",
        "setting",
        Some(key.clone()),
        serde_json::json!({ "key": key, "before": before.value, "after": req.value }),
    )
    .await?;
    Ok(ApiJson(load(&st, &key).await?))
}
