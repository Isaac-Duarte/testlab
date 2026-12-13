//! Outbound webhook endpoint management and delivery history (`/api/webhooks*`).
//!
//! All routes require an authenticated human admin session (`require_admin` +
//! `require_human_session`). Secret-bearing create/update payloads are parsed via
//! [`parse_body_no_echo`] so validation errors never echo signing secrets back to callers.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use lab_core::{
    CreateWebhookRequest, LabError, LabResult, UpdateWebhookRequest, WebhookDelivery,
    WebhookEndpoint, WebhookEventKind, WebhookTestResponse,
};
use serde::Deserialize;
use utoipa::IntoParams;
use uuid::Uuid;

use crate::auth::CurrentUser;
use crate::db;
use crate::db::webhooks::{NewWebhook, WebhookPatch};
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult, parse_body_no_echo};
use crate::state::AppState;
use crate::webhooks::{validate_webhook_url, webhook_secret_purpose};

const MAX_NAME_LEN: usize = 64;
const MAX_SECRET_LEN: usize = 512;
const DEFAULT_DELIVERIES_LIMIT: u32 = 25;
const MAX_DELIVERIES_LIMIT: u32 = 100;

/// Query parameters for `GET /api/webhooks/{id}/deliveries`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WebhookDeliveriesQuery {
    /// Maximum number of delivery rows to return (default 25, max 100).
    pub limit: Option<u32>,
}

fn validate_name(raw: &str) -> LabResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_NAME_LEN {
        return Err(LabError::invalid(
            format!("Webhook name must be 1 to {MAX_NAME_LEN} characters"),
            Some("Give the webhook a short label such as 'Ops Slack'."),
        )
        .on_field("name"));
    }
    Ok(trimmed.to_owned())
}

fn validate_events(events: &[WebhookEventKind]) -> LabResult<Vec<WebhookEventKind>> {
    if events.is_empty() {
        return Err(LabError::invalid(
            "Select at least one webhook event",
            Some("Choose one or more event kinds such as node_offline or job_failed."),
        )
        .on_field("events"));
    }
    let mut deduped = Vec::with_capacity(events.len());
    for &ev in events {
        if !deduped.contains(&ev) {
            deduped.push(ev);
        }
    }
    Ok(deduped)
}

fn validate_secret(raw: &str) -> LabResult<&str> {
    if raw.len() > MAX_SECRET_LEN {
        return Err(LabError::invalid(
            format!("Webhook signing secret cannot exceed {MAX_SECRET_LEN} characters"),
            None,
        )
        .on_field("secret"));
    }
    Ok(raw)
}

/// List all configured outbound webhook endpoints (admin human session only).
#[utoipa::path(
    get,
    path = "/api/webhooks",
    tag = "admin",
    responses(
        (status = 200, body = [WebhookEndpoint]),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required")
    )
)]
pub async fn list_webhooks(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<WebhookEndpoint>>> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;
    let rows = db::webhooks::list_webhooks(&st.db).await?;
    let endpoints: Vec<WebhookEndpoint> = rows
        .into_iter()
        .map(db::webhooks::WebhookRow::into_endpoint)
        .collect::<LabResult<_>>()?;
    Ok(ApiJson(endpoints))
}

/// Create a new outbound webhook endpoint (admin human session only).
#[utoipa::path(
    post,
    path = "/api/webhooks",
    tag = "admin",
    request_body = CreateWebhookRequest,
    responses(
        (status = 201, body = WebhookEndpoint),
        (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError, description = "Admin human session required")
    )
)]
pub async fn create_webhook(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<WebhookEndpoint>)> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;
    let req: CreateWebhookRequest = parse_body_no_echo(&body)?;

    let name = validate_name(&req.name)?;
    let url = validate_webhook_url(&req.url, false)?;
    let events = validate_events(&req.events)?;
    let id = Uuid::new_v4();

    let secret_enc = match req.secret.as_deref() {
        Some(raw) if !raw.is_empty() => {
            let secret = validate_secret(raw)?;
            Some(st.secrets.seal(&webhook_secret_purpose(id), secret)?)
        }
        _ => None,
    };

    let row = db::webhooks::create_webhook(
        &st.db,
        &NewWebhook {
            id,
            name: &name,
            url: &url,
            format: req.format,
            secret_enc: secret_enc.as_deref(),
            events: &events,
            enabled: req.enabled,
            created_by: Some(user.0.id),
        },
    )
    .await?;
    let endpoint = row.into_endpoint()?;

    let detail = user.audit_detail(serde_json::json!({
        "name": endpoint.name,
        "url": endpoint.url,
        "format": endpoint.format,
        "events": endpoint.events,
        "enabled": endpoint.enabled,
        "has_secret": endpoint.has_secret,
    }));
    db::audit(
        &st.db,
        Some(&user.0),
        "webhook.create",
        "webhook",
        Some(endpoint.id.to_string()),
        detail,
    )
    .await?;

    Ok((StatusCode::CREATED, ApiJson(endpoint)))
}

/// Fetch one configured outbound webhook endpoint (admin human session only).
#[utoipa::path(
    get,
    path = "/api/webhooks/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "Webhook ID")),
    responses(
        (status = 200, body = WebhookEndpoint),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn get_webhook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<WebhookEndpoint>> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;
    let row = db::webhooks::get_webhook(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Webhook {id}")))?;
    Ok(ApiJson(row.into_endpoint()?))
}

/// Update an existing outbound webhook endpoint (admin human session only).
#[utoipa::path(
    patch,
    path = "/api/webhooks/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "Webhook ID")),
    request_body = UpdateWebhookRequest,
    responses(
        (status = 200, body = WebhookEndpoint),
        (status = 400, body = lab_core::ApiError),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn update_webhook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<WebhookEndpoint>> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;
    let req: UpdateWebhookRequest = parse_body_no_echo(&body)?;

    let existing = db::webhooks::get_webhook(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Webhook {id}")))?;

    let name = match req.name.as_deref() {
        Some(n) => validate_name(n)?,
        None => existing.name.clone(),
    };
    let url = match req.url.as_deref() {
        Some(u) => validate_webhook_url(u, false)?,
        None => existing.url.clone(),
    };
    let format = match req.format {
        Some(f) => f,
        None => existing.parse_format()?,
    };
    let events = match req.events.as_deref() {
        Some(ev) => validate_events(ev)?,
        None => existing.parse_events()?,
    };
    let enabled = req.enabled.unwrap_or(existing.enabled);

    let secret_updated = req.secret.is_some();
    let secret_enc = match req.secret.as_deref() {
        None => existing.secret_enc,
        Some("") => None,
        Some(raw) => {
            let secret = validate_secret(raw)?;
            Some(st.secrets.seal(&webhook_secret_purpose(id), secret)?)
        }
    };

    let updated = db::webhooks::update_webhook(
        &st.db,
        id,
        &WebhookPatch {
            name: &name,
            url: &url,
            format,
            secret_enc: secret_enc.as_deref(),
            events: &events,
            enabled,
        },
    )
    .await?
    .ok_or_else(|| LabError::not_found(format!("Webhook {id}")))?;
    let endpoint = updated.into_endpoint()?;

    let detail = user.audit_detail(serde_json::json!({
        "name": endpoint.name,
        "url": endpoint.url,
        "format": endpoint.format,
        "events": endpoint.events,
        "enabled": endpoint.enabled,
        "has_secret": endpoint.has_secret,
        "secret_updated": secret_updated,
    }));
    db::audit(
        &st.db,
        Some(&user.0),
        "webhook.update",
        "webhook",
        Some(endpoint.id.to_string()),
        detail,
    )
    .await?;

    Ok(ApiJson(endpoint))
}

/// Delete an outbound webhook endpoint and its delivery history (admin human session only).
#[utoipa::path(
    delete,
    path = "/api/webhooks/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "Webhook ID")),
    responses(
        (status = 204),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn delete_webhook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;

    let existing = db::webhooks::get_webhook(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Webhook {id}")))?;
    let deleted = db::webhooks::delete_webhook(&st.db, id).await?;
    if !deleted {
        return Err(LabError::not_found(format!("Webhook {id}")).into());
    }

    let detail = user.audit_detail(serde_json::json!({
        "name": existing.name,
        "url": existing.url,
    }));
    db::audit(
        &st.db,
        Some(&user.0),
        "webhook.delete",
        "webhook",
        Some(id.to_string()),
        detail,
    )
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Send a synthetic test notification to a webhook endpoint (admin human session only).
#[utoipa::path(
    post,
    path = "/api/webhooks/{id}/test",
    tag = "admin",
    params(("id" = Uuid, Path, description = "Webhook ID")),
    responses(
        (status = 200, body = WebhookTestResponse),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn test_webhook(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<WebhookTestResponse>> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;

    let row = db::webhooks::get_webhook(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found(format!("Webhook {id}")))?;
    let res = st.webhooks.send_test(&st.db, &st.secrets, &row).await?;

    let detail = user.audit_detail(serde_json::json!({
        "name": row.name,
        "ok": res.ok,
        "status_code": res.status_code,
        "duration_ms": res.duration_ms,
    }));
    db::audit(
        &st.db,
        Some(&user.0),
        "webhook.test",
        "webhook",
        Some(id.to_string()),
        detail,
    )
    .await?;

    Ok(ApiJson(res))
}

/// List recent delivery attempts for one webhook endpoint (admin human session only).
#[utoipa::path(
    get,
    path = "/api/webhooks/{id}/deliveries",
    tag = "admin",
    params(
        ("id" = Uuid, Path, description = "Webhook ID"),
        WebhookDeliveriesQuery
    ),
    responses(
        (status = 200, body = [WebhookDelivery]),
        (status = 403, body = lab_core::ApiError),
        (status = 404, body = lab_core::ApiError)
    )
)]
pub async fn list_webhook_deliveries(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(q): ApiQuery<WebhookDeliveriesQuery>,
) -> AppResult<ApiJson<Vec<WebhookDelivery>>> {
    user.require_operator_or_admin()?;
    user.require_human_session()?;

    if db::webhooks::get_webhook(&st.db, id).await?.is_none() {
        return Err(LabError::not_found(format!("Webhook {id}")).into());
    }
    let limit = q
        .limit
        .unwrap_or(DEFAULT_DELIVERIES_LIMIT)
        .clamp(1, MAX_DELIVERIES_LIMIT);
    let deliveries = db::webhooks::list_deliveries(&st.db, id, limit).await?;
    Ok(ApiJson(deliveries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_rejects_empty_name_empty_events_and_oversized_secret() {
        assert_eq!(validate_name("  ").unwrap_err().field(), Some("name"));
        assert_eq!(
            validate_name(&"a".repeat(MAX_NAME_LEN + 1))
                .unwrap_err()
                .field(),
            Some("name")
        );
        assert_eq!(validate_name("  Ops Slack  ").unwrap(), "Ops Slack");

        assert_eq!(validate_events(&[]).unwrap_err().field(), Some("events"));
        assert_eq!(
            validate_events(&[
                WebhookEventKind::NodeOffline,
                WebhookEventKind::JobFailed,
                WebhookEventKind::NodeOffline,
            ])
            .unwrap(),
            vec![WebhookEventKind::NodeOffline, WebhookEventKind::JobFailed]
        );

        assert_eq!(
            validate_secret(&"s".repeat(MAX_SECRET_LEN + 1))
                .unwrap_err()
                .field(),
            Some("secret")
        );
        assert_eq!(validate_secret("top-secret").unwrap(), "top-secret");
    }
}
