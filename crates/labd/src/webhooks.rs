//! Outbound alerting webhook dispatcher with SSRF protection, HMAC-SHA256 signing,
//! Slack/Discord/Generic payload formatting, bounded concurrency, and alert cooldown deduplication.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use lab_core::{LabError, LabResult, WebhookEventKind, WebhookFormat, WebhookTestResponse};
use lab_ssrf::{SafeDnsResolver, validate_url_syntax};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::db::Db;
use crate::db::webhooks::{
    NewWebhookDelivery, WebhookRow, list_enabled_for_event, record_delivery,
};
use crate::secrets::{SecretBox, redact};
use crate::state::AppState;

/// Maximum length of a stored webhook URL.
pub const MAX_WEBHOOK_URL_LEN: usize = 2048;
/// TCP connect timeout for outbound webhook deliveries.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Total request timeout for outbound webhook deliveries.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum concurrent in-flight outbound webhook HTTP requests.
const MAX_CONCURRENT_DELIVERIES: usize = 16;
/// Default deduplication cooldown for noisy threshold alerts (`NodeDiskLow`, `NodeHighLoad`).
pub const DEFAULT_COOLDOWN: Duration = Duration::from_mins(15);
/// Maximum entries kept in the in-memory cooldown map before sweeping expired keys.
const MAX_COOLDOWN_ENTRIES: usize = 512;
/// Maximum response bytes read from a remote webhook endpoint for non-2xx diagnostics.
const MAX_ERROR_BODY_BYTES: usize = 1024;
/// Maximum characters persisted in `webhook_deliveries.error`.
const MAX_ERROR_SUMMARY_CHARS: usize = 256;

/// Header carrying the `sha256=<hex>` HMAC-SHA256 digest of the raw JSON request body.
pub const SIGNATURE_HEADER: &str = "X-Testlab-Signature-256";
/// Header carrying the snake-case webhook event name (e.g. `node_offline`, `test`).
pub const EVENT_HEADER: &str = "X-Testlab-Event";
/// Header carrying a unique UUID per outbound delivery attempt.
pub const DELIVERY_HEADER: &str = "X-Testlab-Delivery";

/// Build the [`SecretBox`] AAD purpose string binding a sealed signing secret to one webhook row.
pub fn webhook_secret_purpose(id: Uuid) -> String {
    format!("webhook.secret:{id}")
}

/// Validate a webhook destination URL with [`validate_url_syntax`] (HTTPS-only and SSRF-safe in
/// production).
pub fn validate_webhook_url(raw: &str, allow_private: bool) -> LabResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_WEBHOOK_URL_LEN {
        return Err(LabError::invalid(
            format!("Webhook URL must be 1 to {MAX_WEBHOOK_URL_LEN} characters"),
            Some("Provide a public https:// webhook URL."),
        )
        .on_field("url"));
    }
    validate_url_syntax(trimmed, allow_private).map_err(|err| match err {
        LabError::Invalid { message, hint, .. } => LabError::Invalid {
            message: message.replace("Download", "Webhook"),
            hint: hint.map(|h| h.replace("Downloads", "Webhooks")),
            field: Some("url".into()),
        },
        other => other,
    })?;
    Ok(trimmed.to_owned())
}

/// Fail-closed DNS resolver used by `labd-e2e` when `TESTLAB_E2E_BLOCK_OUTBOUND` is set.
#[cfg(feature = "test-support")]
struct OfflineWebhookResolver;

#[cfg(feature = "test-support")]
impl reqwest::dns::Resolve for OfflineWebhookResolver {
    fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "outbound webhooks disabled in E2E fake mode",
            )) as Box<dyn std::error::Error + Send + Sync>)
        })
    }
}

/// Build a dedicated outbound `reqwest::Client` for webhook deliveries with explicit connect/total
/// timeouts, zero redirect following, and [`SafeDnsResolver`] SSRF blocking.
fn build_webhook_client(allow_private: bool) -> LabResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("testlab-labd/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none());

    #[cfg(feature = "test-support")]
    if !allow_private && std::env::var_os("TESTLAB_E2E_BLOCK_OUTBOUND").is_some() {
        return builder
            .dns_resolver(Arc::new(OfflineWebhookResolver))
            .no_proxy()
            .build()
            .map_err(|e| {
                LabError::backend(format!("can't initialize webhook HTTP client: {e}"), None)
            });
    }

    if !allow_private {
        builder = builder.dns_resolver(Arc::new(SafeDnsResolver)).no_proxy();
    }

    builder
        .build()
        .map_err(|e| LabError::backend(format!("can't initialize webhook HTTP client: {e}"), None))
}

/// Compute `sha256=<lowercase-hex>` HMAC-SHA256 signature over `body` using `secret`.
pub fn sign_payload(secret: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, body);
    format!("sha256={}", hex::encode(tag.as_ref()))
}

/// Canonical event envelope before format-specific rendering.
#[derive(Debug, Clone)]
pub struct WebhookPayload {
    pub event: String,
    pub timestamp: OffsetDateTime,
    pub title: String,
    pub message: String,
    pub details: Value,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn format_timestamp(ts: OffsetDateTime) -> String {
    ts.format(&Rfc3339)
        .unwrap_or_else(|_| ts.unix_timestamp().to_string())
}

fn discord_color(event: &str) -> u32 {
    match event {
        "node_offline" | "job_failed" | "node_update_failed" => 0x00DC_2626, // red
        "node_disk_low" | "node_high_load" | "machine_expiring" | "hitl_requested" => 0x00D9_7706, // amber
        "node_online" | "node_update_succeeded" | "test" => 0x0016_A34A, // green
        _ => 0x0052_525B,                                                // neutral zinc
    }
}

fn detail_pairs(details: &Value) -> Vec<(String, String)> {
    let Some(map) = details.as_object() else {
        return Vec::new();
    };
    map.iter()
        .take(10)
        .map(|(k, v)| {
            let rendered = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (truncate_chars(k, 64), truncate_chars(&rendered, 256))
        })
        .collect()
}

/// Render a [`WebhookPayload`] into the wire JSON body expected by `format`.
pub fn format_payload(format: WebhookFormat, payload: &WebhookPayload) -> Value {
    let ts = format_timestamp(payload.timestamp);
    match format {
        WebhookFormat::Generic => json!({
            "event": payload.event,
            "timestamp": ts,
            "title": payload.title,
            "message": payload.message,
            "details": payload.details,
        }),
        WebhookFormat::Slack => {
            let mut blocks = vec![
                json!({
                    "type": "header",
                    "text": {
                        "type": "plain_text",
                        "text": truncate_chars(&payload.title, 145),
                        "emoji": false,
                    }
                }),
                json!({
                    "type": "section",
                    "text": {
                        "type": "mrkdwn",
                        "text": format!(
                            "{}\n*Event:* `{}` · *Time:* `{}`",
                            truncate_chars(&payload.message, 2500),
                            payload.event,
                            ts
                        ),
                    }
                }),
            ];
            let pairs = detail_pairs(&payload.details);
            if !pairs.is_empty() {
                let fields: Vec<Value> = pairs
                    .into_iter()
                    .map(|(k, v)| {
                        json!({
                            "type": "mrkdwn",
                            "text": format!("*{k}*\n`{v}`"),
                        })
                    })
                    .collect();
                blocks.push(json!({
                    "type": "section",
                    "fields": fields,
                }));
            }
            json!({
                "text": format!("[Testlab] {}: {}", payload.title, payload.message),
                "blocks": blocks,
            })
        }
        WebhookFormat::Discord => {
            let fields: Vec<Value> = detail_pairs(&payload.details)
                .into_iter()
                .map(|(k, v)| {
                    json!({
                        "name": k,
                        "value": v,
                        "inline": true,
                    })
                })
                .collect();
            let mut embed = json!({
                "title": truncate_chars(&payload.title, 250),
                "description": truncate_chars(&payload.message, 4000),
                "timestamp": ts,
                "color": discord_color(&payload.event),
                "footer": { "text": format!("Testlab · {}", payload.event) },
            });
            if !fields.is_empty()
                && let Some(obj) = embed.as_object_mut()
            {
                obj.insert("fields".into(), Value::Array(fields));
            }
            json!({
                "content": format!(
                    "[Testlab] **{}** — {}",
                    truncate_chars(&payload.title, 200),
                    truncate_chars(&payload.message, 1500),
                ),
                "embeds": [embed],
            })
        }
    }
}

/// Bounded asynchronous dispatcher for outbound Testlab alerting webhooks.
#[derive(Clone)]
pub struct WebhookDispatcher {
    client: reqwest::Client,
    allow_private: bool,
    permits: Arc<Semaphore>,
    cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    cooldown_duration: Duration,
}

impl fmt::Debug for WebhookDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookDispatcher")
            .field("allow_private", &self.allow_private)
            .field("available_permits", &self.permits.available_permits())
            .field("cooldown_duration", &self.cooldown_duration)
            .finish_non_exhaustive()
    }
}

impl WebhookDispatcher {
    /// Construct the production dispatcher with [`SafeDnsResolver`] SSRF blocking and default 15m
    /// alert cooldown.
    pub fn new() -> LabResult<Self> {
        Self::new_with_cooldown(DEFAULT_COOLDOWN)
    }

    /// Construct a production dispatcher with an explicit deduplication cooldown duration.
    pub fn new_with_cooldown(cooldown_duration: Duration) -> LabResult<Self> {
        let client = build_webhook_client(false)?;
        Ok(Self {
            client,
            allow_private: false,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES)),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            cooldown_duration,
        })
    }

    /// Construct a test-only dispatcher permitting loopback HTTP mock receivers.
    #[cfg(test)]
    pub(crate) fn new_for_tests(cooldown_duration: Duration) -> Self {
        let client = build_webhook_client(true).expect("test webhook client builds");
        Self {
            client,
            allow_private: true,
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES)),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            cooldown_duration,
        }
    }

    /// Return `true` and record `now` if `dedupe_key` is outside its cooldown window, or `false`
    /// if a recent alert for the same key should suppress this emission.
    pub fn should_emit_deduped(&self, dedupe_key: &str, now: Instant) -> bool {
        let mut map = crate::lock_unpoison(&self.cooldowns);
        if let Some(&prev) = map.get(dedupe_key)
            && now.saturating_duration_since(prev) < self.cooldown_duration
        {
            return false;
        }
        if map.len() >= MAX_COOLDOWN_ENTRIES {
            let window = self.cooldown_duration;
            map.retain(|_, &mut ts| now.saturating_duration_since(ts) < window);
        }
        map.insert(dedupe_key.to_owned(), now);
        true
    }

    /// Fire-and-forget dispatch for `event` to all enabled subscribed webhooks.
    pub fn emit(
        &self,
        st: &AppState,
        event: WebhookEventKind,
        title: impl Into<String>,
        message: impl Into<String>,
        details: Value,
    ) {
        self.emit_with(
            st.db.clone(),
            Arc::clone(&st.secrets),
            st.shutdown.clone(),
            &st.tracker,
            event,
            title.into(),
            message.into(),
            details,
        );
    }

    /// Deduplicated fire-and-forget dispatch for noisy periodic alerts (e.g. `node_disk_low:<id>`).
    pub fn emit_deduped(
        &self,
        st: &AppState,
        dedupe_key: &str,
        event: WebhookEventKind,
        title: impl Into<String>,
        message: impl Into<String>,
        details: Value,
    ) {
        if !self.should_emit_deduped(dedupe_key, Instant::now()) {
            tracing::debug!(
                event = event.as_str(),
                dedupe_key,
                "webhook alert suppressed by cooldown"
            );
            return;
        }
        self.emit(st, event, title, message, details);
    }

    /// Decoupled fire-and-forget dispatch accepting explicit runtime handles (usable outside handlers).
    #[expect(
        clippy::too_many_arguments,
        reason = "decoupled background spawn takes explicit Db/SecretBox/CancellationToken/TaskTracker handles alongside payload fields"
    )]
    pub fn emit_with(
        &self,
        db: Db,
        secrets: Arc<SecretBox>,
        shutdown: CancellationToken,
        tracker: &TaskTracker,
        event: WebhookEventKind,
        title: String,
        message: String,
        details: Value,
    ) {
        if shutdown.is_cancelled() {
            return;
        }
        let dispatcher = self.clone();
        let payload = WebhookPayload {
            event: event.as_str().to_owned(),
            timestamp: OffsetDateTime::now_utc(),
            title,
            message,
            details,
        };
        let inner_tracker = tracker.clone();
        tracker.spawn(async move {
            let rows = match list_enabled_for_event(&db, event.as_str()).await {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(
                        event = event.as_str(),
                        error = %err,
                        "webhook: failed to query subscribed endpoints"
                    );
                    return;
                }
            };
            for row in rows {
                if shutdown.is_cancelled() {
                    break;
                }
                let Ok(permit) = dispatcher.permits.clone().try_acquire_owned() else {
                    tracing::warn!(
                        webhook_id = %row.id,
                        event = event.as_str(),
                        "webhook: concurrency limit reached, dropping delivery"
                    );
                    continue;
                };
                let d = dispatcher.clone();
                let db_clone = db.clone();
                let secrets_clone = Arc::clone(&secrets);
                let payload_clone = payload.clone();
                let shutdown_clone = shutdown.clone();
                inner_tracker.spawn(async move {
                    let _permit = permit;
                    tokio::select! {
                        () = shutdown_clone.cancelled() => {}
                        () = async {
                            let _ = d.deliver_and_record(&db_clone, &secrets_clone, &row, &payload_clone).await;
                        } => {}
                    }
                });
            }
        });
    }

    /// Synchronously send one synthetic `"test"` payload to `row`, record the delivery attempt,
    /// and return [`WebhookTestResponse`].
    pub async fn send_test(
        &self,
        db: &Db,
        secrets: &SecretBox,
        row: &WebhookRow,
    ) -> LabResult<WebhookTestResponse> {
        let payload = WebhookPayload {
            event: "test".into(),
            timestamp: OffsetDateTime::now_utc(),
            title: format!("Test webhook delivery ({})", row.name),
            message: "This is a synthetic test notification from Testlab.".into(),
            details: json!({
                "webhook_id": row.id.to_string(),
                "webhook_name": row.name,
            }),
        };
        let outcome = self.deliver_and_record(db, secrets, row, &payload).await;
        Ok(outcome)
    }

    async fn deliver_and_record(
        &self,
        db: &Db,
        secrets: &SecretBox,
        row: &WebhookRow,
        payload: &WebhookPayload,
    ) -> WebhookTestResponse {
        let outcome = self.deliver_once(secrets, row, payload).await;
        let record = NewWebhookDelivery {
            webhook_id: row.id,
            event: &payload.event,
            status_code: outcome.status_code,
            ok: outcome.ok,
            error: outcome.error.as_deref(),
            duration_ms: outcome.duration_ms,
        };
        if let Err(err) = record_delivery(db, &record).await {
            tracing::warn!(
                webhook_id = %row.id,
                event = %payload.event,
                error = %err,
                "webhook: failed to record delivery attempt"
            );
        }
        outcome
    }

    async fn deliver_once(
        &self,
        secrets: &SecretBox,
        row: &WebhookRow,
        payload: &WebhookPayload,
    ) -> WebhookTestResponse {
        let started = Instant::now();
        let elapsed_ms = || u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);

        if let Err(err) = validate_webhook_url(&row.url, self.allow_private) {
            return WebhookTestResponse {
                ok: false,
                status_code: None,
                duration_ms: elapsed_ms(),
                error: Some(truncate_chars(&err.to_string(), MAX_ERROR_SUMMARY_CHARS)),
            };
        }

        let format = match row.parse_format() {
            Ok(f) => f,
            Err(err) => {
                return WebhookTestResponse {
                    ok: false,
                    status_code: None,
                    duration_ms: elapsed_ms(),
                    error: Some(truncate_chars(&err.to_string(), MAX_ERROR_SUMMARY_CHARS)),
                };
            }
        };

        let secret_plain: Option<Zeroizing<String>> = match row.secret_enc.as_deref() {
            Some(enc) => match secrets.open(&webhook_secret_purpose(row.id), enc) {
                Ok(plain) => Some(Zeroizing::new(plain)),
                Err(err) => {
                    return WebhookTestResponse {
                        ok: false,
                        status_code: None,
                        duration_ms: elapsed_ms(),
                        error: Some(truncate_chars(&err.to_string(), MAX_ERROR_SUMMARY_CHARS)),
                    };
                }
            },
            None => None,
        };

        let body_value = format_payload(format, payload);
        let body_bytes = match serde_json::to_vec(&body_value) {
            Ok(b) => b,
            Err(err) => {
                return WebhookTestResponse {
                    ok: false,
                    status_code: None,
                    duration_ms: elapsed_ms(),
                    error: Some(truncate_chars(
                        &format!("failed to serialize webhook body: {err}"),
                        MAX_ERROR_SUMMARY_CHARS,
                    )),
                };
            }
        };

        let sig = secret_plain
            .as_deref()
            .map(|secret| sign_payload(secret, &body_bytes));

        let delivery_id = Uuid::new_v4().to_string();
        let mut req = self
            .client
            .post(&row.url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(EVENT_HEADER, &payload.event)
            .header(DELIVERY_HEADER, delivery_id)
            .body(body_bytes);

        if let Some(sig) = sig {
            req = req.header(SIGNATURE_HEADER, sig);
        }

        let scrub_needles: Vec<&str> = secret_plain
            .as_deref()
            .map(String::as_str)
            .into_iter()
            .collect();

        match req.send().await {
            Ok(mut resp) => {
                let status = resp.status();
                let code = status.as_u16();
                if status.is_success() {
                    return WebhookTestResponse {
                        ok: true,
                        status_code: Some(code),
                        duration_ms: elapsed_ms(),
                        error: None,
                    };
                }
                let snippet = read_bounded_error_body(&mut resp).await;
                let raw_err = if snippet.is_empty() {
                    format!("HTTP {code}")
                } else {
                    format!("HTTP {code}: {snippet}")
                };
                let safe_err = redact(&raw_err, &scrub_needles);
                WebhookTestResponse {
                    ok: false,
                    status_code: Some(code),
                    duration_ms: elapsed_ms(),
                    error: Some(truncate_chars(&safe_err, MAX_ERROR_SUMMARY_CHARS)),
                }
            }
            Err(err) => {
                let safe_err = redact(&err.to_string(), &scrub_needles);
                WebhookTestResponse {
                    ok: false,
                    status_code: None,
                    duration_ms: elapsed_ms(),
                    error: Some(truncate_chars(&safe_err, MAX_ERROR_SUMMARY_CHARS)),
                }
            }
        }
    }
}

async fn read_bounded_error_body(resp: &mut reqwest::Response) -> String {
    let mut buf = Vec::new();
    while buf.len() < MAX_ERROR_BODY_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> WebhookPayload {
        WebhookPayload {
            event: WebhookEventKind::NodeOffline.as_str().into(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            title: "Node kvm-01 offline".into(),
            message: "Worker node kvm-01 disconnected from controller.".into(),
            details: json!({
                "node_id": "kvm-01",
                "running_vms": 3,
            }),
        }
    }

    #[test]
    fn url_validation_enforces_https_and_ssrf_blocks() {
        assert!(validate_webhook_url("https://hooks.slack.com/services/T0/B0/X", false).is_ok());
        assert!(validate_webhook_url("https://discord.com/api/webhooks/1/abc", false).is_ok());

        for bad in [
            "",
            "   ",
            "http://hooks.example.com/test",
            "ftp://hooks.example.com/test",
            "https://localhost/webhook",
            "https://127.0.0.1/webhook",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.5/webhook",
            "https://192.168.1.10/webhook",
            "https://[::1]/webhook",
            "https://[::ffff:127.0.0.1]/webhook",
            "https://user:pass@hooks.example.com/webhook",
        ] {
            let Err(err) = validate_webhook_url(bad, false) else {
                panic!("{bad} must fail");
            };
            assert_eq!(err.field(), Some("url"), "{bad} should attach field='url'");
        }
    }

    #[test]
    fn payload_formatting_covers_generic_slack_and_discord() {
        let payload = sample_payload();

        let generic = format_payload(WebhookFormat::Generic, &payload);
        assert_eq!(generic["event"], "node_offline");
        assert_eq!(generic["title"], "Node kvm-01 offline");
        assert_eq!(generic["details"]["node_id"], "kvm-01");
        assert!(
            generic["timestamp"]
                .as_str()
                .unwrap()
                .contains("1970-01-01")
        );

        let slack = format_payload(WebhookFormat::Slack, &payload);
        assert!(
            slack["text"]
                .as_str()
                .unwrap()
                .contains("Node kvm-01 offline")
        );
        let blocks = slack["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0]["type"], "header");
        assert_eq!(blocks[1]["type"], "section");
        assert_eq!(blocks[2]["type"], "section");

        let discord = format_payload(WebhookFormat::Discord, &payload);
        assert!(
            discord["content"]
                .as_str()
                .unwrap()
                .contains("Node kvm-01 offline")
        );
        let embeds = discord["embeds"].as_array().unwrap();
        assert_eq!(embeds.len(), 1);
        assert_eq!(embeds[0]["title"], "Node kvm-01 offline");
        assert_eq!(embeds[0]["color"], 0x00DC_2626);
        assert_eq!(embeds[0]["fields"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn hmac_sha256_signature_matches_rfc_vector() {
        // Known HMAC-SHA256 vector: key="secret", msg="hello"
        let sig = sign_payload("secret", b"hello");
        assert_eq!(
            sig,
            "sha256=88aab3ede8d3adf94d26ab90d3bafd4a2083070c3bcce9c014ee04a443847c0b"
        );
        assert_ne!(sig, sign_payload("other-secret", b"hello"));
        assert_ne!(sig, sign_payload("secret", b"hello!"));
    }

    #[test]
    fn cooldown_deduplication_suppresses_until_window_elapses() {
        let dispatcher = WebhookDispatcher::new_for_tests(Duration::from_mins(15));
        let t0 = Instant::now();

        assert!(dispatcher.should_emit_deduped("node_disk_low:kvm-01", t0));
        // Duplicate within 15m window is suppressed.
        assert!(
            !dispatcher.should_emit_deduped("node_disk_low:kvm-01", t0 + Duration::from_secs(60))
        );
        // Different target key is not suppressed.
        assert!(
            dispatcher.should_emit_deduped("node_disk_low:kvm-02", t0 + Duration::from_secs(60))
        );
        // After cooldown expires, original key fires again.
        assert!(
            dispatcher.should_emit_deduped("node_disk_low:kvm-01", t0 + Duration::from_secs(901))
        );
    }
}
