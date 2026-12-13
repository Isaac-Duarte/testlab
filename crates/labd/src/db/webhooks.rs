//! Outbound webhook endpoint and delivery history persistence (`webhooks`, `webhook_deliveries`).

use std::fmt;
use std::str::FromStr as _;

use lab_core::{
    LabError, LabResult, WebhookDelivery, WebhookEndpoint, WebhookEventKind, WebhookFormat,
};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, now};

/// Persisted webhook row including its sealed optional HMAC signing secret.
///
/// [`fmt::Debug`] intentionally redacts `secret_enc` so encrypted key material is never logged.
#[derive(Clone, FromRow)]
pub struct WebhookRow {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub format: String,
    pub secret_enc: Option<String>,
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_by: Option<Uuid>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl fmt::Debug for WebhookRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookRow")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &self.url)
            .field("format", &self.format)
            .field(
                "secret_enc",
                &self.secret_enc.as_ref().map(|_| "[REDACTED]"),
            )
            .field("events", &self.events)
            .field("enabled", &self.enabled)
            .field("created_by", &self.created_by)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl WebhookRow {
    /// Parse the persisted `format` column into a [`WebhookFormat`].
    pub fn parse_format(&self) -> LabResult<WebhookFormat> {
        WebhookFormat::from_str(&self.format).map_err(|msg| {
            LabError::Other(std::io::Error::new(std::io::ErrorKind::InvalidData, msg).into())
        })
    }

    /// Parse the persisted `events` `TEXT[]` column into [`WebhookEventKind`] values.
    pub fn parse_events(&self) -> LabResult<Vec<WebhookEventKind>> {
        self.events
            .iter()
            .map(|raw| {
                WebhookEventKind::from_str(raw).map_err(|msg| {
                    LabError::Other(
                        std::io::Error::new(std::io::ErrorKind::InvalidData, msg).into(),
                    )
                })
            })
            .collect()
    }

    /// Convert into the public [`WebhookEndpoint`] DTO (sets `has_secret`; never returns the secret).
    pub fn into_endpoint(self) -> LabResult<WebhookEndpoint> {
        let format = self.parse_format()?;
        let events = self.parse_events()?;
        Ok(WebhookEndpoint {
            id: self.id,
            name: self.name,
            url: self.url,
            format,
            has_secret: self.secret_enc.is_some(),
            events,
            enabled: self.enabled,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(FromRow)]
struct WebhookDeliveryRow {
    id: Uuid,
    webhook_id: Uuid,
    event: String,
    status_code: Option<i32>,
    ok: bool,
    error: Option<String>,
    duration_ms: i32,
    created_at: OffsetDateTime,
}

impl WebhookDeliveryRow {
    fn into_delivery(self) -> WebhookDelivery {
        WebhookDelivery {
            id: self.id,
            webhook_id: self.webhook_id,
            event: self.event,
            status_code: self.status_code.and_then(|c| u16::try_from(c).ok()),
            ok: self.ok,
            error: self.error,
            duration_ms: u32::try_from(self.duration_ms).unwrap_or(0),
            created_at: self.created_at,
        }
    }
}

/// Parameters for inserting a new webhook row via [`create_webhook`].
pub struct NewWebhook<'a> {
    pub id: Uuid,
    pub name: &'a str,
    pub url: &'a str,
    pub format: WebhookFormat,
    pub secret_enc: Option<&'a str>,
    pub events: &'a [WebhookEventKind],
    pub enabled: bool,
    pub created_by: Option<Uuid>,
}

/// Replacement fields for updating an existing webhook row via [`update_webhook`].
pub struct WebhookPatch<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub format: WebhookFormat,
    pub secret_enc: Option<&'a str>,
    pub events: &'a [WebhookEventKind],
    pub enabled: bool,
}

/// Parameters for recording one outbound webhook delivery attempt via [`record_delivery`].
pub struct NewWebhookDelivery<'a> {
    pub webhook_id: Uuid,
    pub event: &'a str,
    pub status_code: Option<u16>,
    pub ok: bool,
    pub error: Option<&'a str>,
    pub duration_ms: u32,
}

/// List all configured webhook endpoints ordered by creation time.
pub async fn list_webhooks(db: &Db) -> LabResult<Vec<WebhookRow>> {
    sqlx::query_as::<_, WebhookRow>(
        "SELECT id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at
         FROM webhooks
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(db)
    .await
    .db()
}

/// Fetch one webhook endpoint by ID.
pub async fn get_webhook(db: &Db, id: Uuid) -> LabResult<Option<WebhookRow>> {
    sqlx::query_as::<_, WebhookRow>(
        "SELECT id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at
         FROM webhooks
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .db()
}

/// List all enabled webhooks subscribed to `event` (snake-case event identifier).
pub async fn list_enabled_for_event(db: &Db, event: &str) -> LabResult<Vec<WebhookRow>> {
    sqlx::query_as::<_, WebhookRow>(
        "SELECT id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at
         FROM webhooks
         WHERE enabled = TRUE AND $1 = ANY(events)
         ORDER BY created_at ASC, id ASC",
    )
    .bind(event)
    .fetch_all(db)
    .await
    .db()
}

/// Insert a new webhook endpoint and return the persisted row.
pub async fn create_webhook(db: &Db, new: &NewWebhook<'_>) -> LabResult<WebhookRow> {
    let ts = now();
    let events: Vec<String> = new.events.iter().map(|e| e.as_str().to_owned()).collect();
    sqlx::query_as::<_, WebhookRow>(
        "INSERT INTO webhooks (id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         RETURNING id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at",
    )
    .bind(new.id)
    .bind(new.name)
    .bind(new.url)
    .bind(new.format.as_str())
    .bind(new.secret_enc)
    .bind(&events)
    .bind(new.enabled)
    .bind(new.created_by)
    .bind(ts)
    .bind(ts)
    .fetch_one(db)
    .await
    .db()
}

/// Update an existing webhook endpoint by ID, returning `None` if it does not exist.
pub async fn update_webhook(
    db: &Db,
    id: Uuid,
    patch: &WebhookPatch<'_>,
) -> LabResult<Option<WebhookRow>> {
    let ts = now();
    let events: Vec<String> = patch.events.iter().map(|e| e.as_str().to_owned()).collect();
    sqlx::query_as::<_, WebhookRow>(
        "UPDATE webhooks
         SET name = $2, url = $3, format = $4, secret_enc = $5, events = $6, enabled = $7, updated_at = $8
         WHERE id = $1
         RETURNING id, name, url, format, secret_enc, events, enabled, created_by, created_at, updated_at",
    )
    .bind(id)
    .bind(patch.name)
    .bind(patch.url)
    .bind(patch.format.as_str())
    .bind(patch.secret_enc)
    .bind(&events)
    .bind(patch.enabled)
    .bind(ts)
    .fetch_optional(db)
    .await
    .db()
}

/// Delete a webhook endpoint (and cascade-delete its delivery logs). Returns `true` if a row existed.
pub async fn delete_webhook(db: &Db, id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM webhooks WHERE id = $1")
        .bind(id)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Record one outbound webhook delivery attempt in `webhook_deliveries`.
pub async fn record_delivery(
    db: &Db,
    delivery: &NewWebhookDelivery<'_>,
) -> LabResult<WebhookDelivery> {
    let id = Uuid::new_v4();
    let created_at = now();
    let status_code = delivery.status_code.map(i32::from);
    let duration_ms = i32::try_from(delivery.duration_ms).unwrap_or(i32::MAX);

    let row = sqlx::query_as::<_, WebhookDeliveryRow>(
        "INSERT INTO webhook_deliveries (id, webhook_id, event, status_code, ok, error, duration_ms, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         RETURNING id, webhook_id, event, status_code, ok, error, duration_ms, created_at",
    )
    .bind(id)
    .bind(delivery.webhook_id)
    .bind(delivery.event)
    .bind(status_code)
    .bind(delivery.ok)
    .bind(delivery.error)
    .bind(duration_ms)
    .bind(created_at)
    .fetch_one(db)
    .await
    .db()?;

    Ok(row.into_delivery())
}

/// List recent delivery attempts for one webhook, newest first.
pub async fn list_deliveries(
    db: &Db,
    webhook_id: Uuid,
    limit: u32,
) -> LabResult<Vec<WebhookDelivery>> {
    let rows = sqlx::query_as::<_, WebhookDeliveryRow>(
        "SELECT id, webhook_id, event, status_code, ok, error, duration_ms, created_at \
         FROM webhook_deliveries \
         WHERE webhook_id = $1 \
         ORDER BY created_at DESC, id DESC \
         LIMIT $2",
    )
    .bind(webhook_id)
    .bind(i64::from(limit))
    .fetch_all(db)
    .await
    .db()?;

    Ok(rows
        .into_iter()
        .map(WebhookDeliveryRow::into_delivery)
        .collect())
}

/// Delete webhook delivery log rows strictly older than `cutoff`. Returns rows deleted.
pub async fn prune_old_deliveries(db: &Db, cutoff: OffsetDateTime) -> LabResult<u64> {
    let res = sqlx::query("DELETE FROM webhook_deliveries WHERE created_at < $1")
        .bind(cutoff)
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_row_debug_redacts_secret_and_converts_to_endpoint() {
        let now_ts = now();
        let id = Uuid::new_v4();
        let row = WebhookRow {
            id,
            name: "Ops Slack".into(),
            url: "https://hooks.slack.com/services/T0/B0/XYZ".into(),
            format: "slack".into(),
            secret_enc: Some("v1:sealed-ciphertext-value".into()),
            events: vec!["node_offline".into(), "job_failed".into()],
            enabled: true,
            created_by: None,
            created_at: now_ts,
            updated_at: now_ts,
        };
        let debug = format!("{row:?}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(!debug.contains("sealed-ciphertext-value"), "{debug}");

        let ep = row.into_endpoint().expect("convert to WebhookEndpoint");
        assert_eq!(ep.id, id);
        assert_eq!(ep.format, WebhookFormat::Slack);
        assert!(ep.has_secret);
        assert_eq!(
            ep.events,
            vec![WebhookEventKind::NodeOffline, WebhookEventKind::JobFailed]
        );
    }
}
