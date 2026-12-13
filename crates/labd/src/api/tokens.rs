//! Scoped Bearer API token management (`GET/POST /api/tokens`, `DELETE /api/tokens/{id}`).
//!
//! All routes require a human session (`require_human_session`); Bearer API tokens are
//! unconditionally refused with `403` so a leaked token can never mint or revoke tokens.

use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{ApiToken, CreateTokenRequest, CreateTokenResponse, LabError, TokenScope};
use time::Duration;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db::{self, DEFAULT_TOKEN_EXPIRES_DAYS, MAX_TOKEN_EXPIRES_DAYS};
use crate::error::{ApiJson, ApiPath, AppResult};
use crate::state::AppState;

const MAX_NAME_LEN: usize = 64;
const MAX_PREFIX_LEN: usize = 32;
const MAX_ALLOWED_SECRET_REFS: usize = 64;

/// Validate and normalize an optional per-token `allowed_secret_refs` allowlist.
///
/// Preserves the distinction between `None` (unrestricted beyond manifest opt-in + machine/OS
/// scope) and `Some([])` (deny all `type-secret` calls).
pub fn validate_allowed_secret_refs(
    refs: Option<&[String]>,
) -> lab_core::LabResult<Option<Vec<String>>> {
    let Some(list) = refs else {
        return Ok(None);
    };
    if list.len() > MAX_ALLOWED_SECRET_REFS {
        return Err(LabError::invalid(
            format!("allowed_secret_refs cannot exceed {MAX_ALLOWED_SECRET_REFS} entries"),
            None,
        )
        .on_field("allowed_secret_refs"));
    }
    let mut normalized = Vec::with_capacity(list.len());
    for raw in list {
        let canonical = crate::services::secret_input::validate_secret_ref(raw).map_err(|_| {
            LabError::invalid(
                format!("Invalid secret reference '{raw}' in allowed_secret_refs"),
                Some("Use 'pack:<pack_slug>/<param_key>' or 'runbook:<runbook_slug>/<param_key>'."),
            )
            .on_field("allowed_secret_refs")
        })?;
        if !normalized.contains(&canonical) {
            normalized.push(canonical);
        }
    }
    Ok(Some(normalized))
}

/// Validate token name, scopes, optional machine prefix, and expiry days.
pub fn validate_token_request(
    name: &str,
    scopes: &[TokenScope],
    machine_prefix: Option<&str>,
    expires_in_days: Option<u32>,
) -> lab_core::LabResult<(String, Vec<TokenScope>, Option<String>, u32)> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(LabError::invalid(
            format!("Token name must be 1 to {MAX_NAME_LEN} characters"),
            Some("Give the token a descriptive label such as 'work-laptop-claude-code'."),
        )
        .on_field("name"));
    }
    if scopes.is_empty() {
        return Err(LabError::invalid(
            "Select at least one scope",
            Some("Choose from lab:read, lab:vm, lab:agent, or lab:guest."),
        )
        .on_field("scopes"));
    }
    // Deduplicate scopes while preserving order.
    let mut deduped = Vec::with_capacity(scopes.len());
    for &s in scopes {
        if !deduped.contains(&s) {
            deduped.push(s);
        }
    }
    let prefix = match machine_prefix.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            if p.len() > MAX_PREFIX_LEN
                || !p
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err(LabError::invalid(
                    format!(
                        "machine_prefix must be 1 to {MAX_PREFIX_LEN} characters (letters, digits, '.', '_', '-')"
                    ),
                    Some("Example: 'ai-' or 'e2e-'."),
                )
                .on_field("machine_prefix"));
            }
            Some(p.to_owned())
        }
        None => None,
    };
    let days = expires_in_days.unwrap_or(DEFAULT_TOKEN_EXPIRES_DAYS);
    if days == 0 || days > MAX_TOKEN_EXPIRES_DAYS {
        return Err(LabError::invalid(
            format!("expires_in_days must be between 1 and {MAX_TOKEN_EXPIRES_DAYS}"),
            None,
        )
        .on_field("expires_in_days"));
    }
    Ok((name.to_owned(), deduped, prefix, days))
}

/// List the signed-in user's API tokens (human session only).
#[utoipa::path(
    get,
    path = "/api/tokens",
    tag = "tokens",
    responses(
        (status = 200, body = [ApiToken]),
        (status = 403, body = lab_core::ApiError, description = "API tokens cannot manage tokens")
    )
)]
pub async fn list_tokens(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<ApiToken>>> {
    user.require_human_session()?;
    let tokens = db::list_tokens_for_user(&st.db, user.0.id).await?;
    Ok(ApiJson(tokens))
}

/// Create a new scoped API token (human session only; plaintext secret returned once).
#[utoipa::path(
    post,
    path = "/api/tokens",
    tag = "tokens",
    request_body = CreateTokenRequest,
    responses(
        (status = 201, body = CreateTokenResponse),
        (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError, description = "API tokens cannot mint tokens")
    )
)]
pub async fn create_token(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiJson(req): ApiJson<CreateTokenRequest>,
) -> AppResult<(StatusCode, ApiJson<CreateTokenResponse>)> {
    user.require_human_session()?;
    user.require_not_viewer()?;
    let (name, scopes, machine_prefix, days) = validate_token_request(
        &req.name,
        &req.scopes,
        req.machine_prefix.as_deref(),
        req.expires_in_days,
    )?;
    let allowed_secret_refs = validate_allowed_secret_refs(req.allowed_secret_refs.as_deref())?;
    let expires_at = db::now() + Duration::days(i64::from(days));
    let (token, secret) = db::create_token_with_secret_allowlist(
        &st.db,
        user.0.id,
        &name,
        &scopes,
        machine_prefix.as_deref(),
        allowed_secret_refs.as_deref(),
        Some(expires_at),
    )
    .await?;

    let detail = user.audit_detail(serde_json::json!({
        "name": token.name,
        "token_prefix": token.token_prefix,
        "scopes": token.scopes,
        "machine_prefix": token.machine_prefix,
        "allowed_secret_refs": token.allowed_secret_refs,
        "expires_in_days": days,
    }));
    db::audit(
        &st.db,
        Some(&user.0),
        "token.create",
        "token",
        Some(token.id.to_string()),
        detail,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        ApiJson(CreateTokenResponse { token, secret }),
    ))
}

/// Revoke an API token immediately (human session only; owner or admin).
#[utoipa::path(
    delete,
    path = "/api/tokens/{id}",
    tag = "tokens",
    params(("id" = Uuid, Path, description = "Token id")),
    responses(
        (status = 204),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn revoke_token(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_not_viewer()?;
    let Some(token) = db::get_token(&st.db, id).await? else {
        return Err(LabError::not_found("That API token").into());
    };
    if token.user_id != user.0.id && !user.is_admin() {
        return Err(LabError::forbidden(
            "Only the token owner or an admin can revoke this token",
            None,
        )
        .into());
    }
    let changed = db::revoke_token(&st.db, id).await?;
    if changed {
        let detail = user.audit_detail(serde_json::json!({
            "name": token.name,
            "token_prefix": token.token_prefix,
        }));
        db::audit(
            &st.db,
            Some(&user.0),
            "token.revoke",
            "token",
            Some(token.id.to_string()),
            detail,
        )
        .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}
