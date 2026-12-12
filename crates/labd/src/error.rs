//! One mapping from errors to HTTP responses: every non-2xx body is a `lab_core::ApiError`.

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use lab_core::{ApiError, LabError, LabResult};
use serde::de::DeserializeOwned;

pub const SIGN_IN_HINT: &str =
    "Sign in with a local account, OIDC, or Cloudflare Access, or pass a Bearer API token";

/// The error type of every handler: a [`LabError`] that knows its HTTP status. (A newtype
/// because both `LabError` and axum's `IntoResponse` are foreign to this crate.)
#[derive(Debug)]
pub struct AppError(pub LabError);

pub type AppResult<T> = Result<T, AppError>;

impl From<LabError> for AppError {
    fn from(e: LabError) -> Self {
        Self(e)
    }
}

impl AppError {
    pub fn unauthenticated() -> Self {
        Self(LabError::unauthenticated(SIGN_IN_HINT))
    }

    pub fn status(&self) -> StatusCode {
        match &self.0 {
            LabError::NotFound { .. } => StatusCode::NOT_FOUND,
            LabError::Invalid { .. } => StatusCode::BAD_REQUEST,
            LabError::Capacity { .. } | LabError::Conflict { .. } => StatusCode::CONFLICT,
            LabError::Unauthenticated { .. } => StatusCode::UNAUTHORIZED,
            LabError::Forbidden { .. } => StatusCode::FORBIDDEN,
            LabError::Unsupported { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            LabError::Backend { .. } => StatusCode::BAD_GATEWAY,
            e if is_db_busy(e) => StatusCode::SERVICE_UNAVAILABLE,
            LabError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn body(&self) -> ApiError {
        api_error(&self.0)
    }
}

/// `LabError` → `ApiError`, but never leak internal error text to the browser.
pub fn api_error(e: &LabError) -> ApiError {
    match e {
        e if is_db_busy(e) => ApiError {
            code: "db_busy".into(),
            message: "labd's database is busy right now".into(),
            hint: Some(DB_BUSY_HINT.into()),
            field: None,
        },
        LabError::Other(_) => ApiError {
            code: "internal".into(),
            message: "Something went wrong inside labd".into(),
            hint: Some(
                "Try again. If it keeps happening, check the labd logs (journalctl -u labd)."
                    .into(),
            ),
            field: None,
        },
        LabError::NotFound { what } if what.starts_with("Secret reference ") => ApiError {
            hint: Some(
                "Check available software packs and runbooks, and verify the secret_ref ('pack:<pack_slug>/<param_key>' or 'runbook:<runbook_slug>/<param_key>') has a configured secret value."
                    .into(),
            ),
            ..ApiError::from(e)
        },
        LabError::NotFound { .. } => ApiError {
            hint: Some("It may have been deleted. Refresh the page.".into()),
            ..ApiError::from(e)
        },
        LabError::Unsupported { hint: None, .. } => ApiError {
            hint: Some("This machine's backend can't do that yet.".into()),
            ..ApiError::from(e)
        },
        _ => ApiError::from(e),
    }
}

/// Retry-After (seconds) sent with an [`is_db_busy`] 503.
pub const DB_BUSY_RETRY_SECS: u64 = 30;
const DB_BUSY_HINT: &str = "The host's disk is overloaded (often VMs or image builds writing heavily). Try again in a minute.";

/// PostgreSQL couldn't acquire a lock or connection in time (`PoolTimedOut` or transient
/// PG contention SQLSTATEs `55P03` `lock_not_available`, `40P01` `deadlock_detected`,
/// `40001` `serialization_failure`, `53300` `too_many_connections`). Answered with 503 and a
/// retry hint; background passes back off on it (§4.3).
pub fn is_db_busy(e: &LabError) -> bool {
    let LabError::Other(inner) = e else {
        return false;
    };
    match inner.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::PoolTimedOut) => true,
        Some(sqlx::Error::Database(d)) => matches!(
            d.code().as_deref(),
            Some("55P03" | "40P01" | "40001" | "53300")
        ),
        _ => false,
    }
}

/// Pacing of a periodic background pass (reconciler, lifecycle) when the database is busy
/// ([`is_db_busy`]): the wait doubles with each busy pass in a row, up to `max`, and only
/// the first busy pass of a run is a warning (the rest are debug), so an overloaded disk
/// gets less load from labd and the log isn't flooded.
#[derive(Debug)]
pub struct BusyBackoff {
    what: &'static str,
    base: std::time::Duration,
    max: std::time::Duration,
    streak: u32,
}

impl BusyBackoff {
    pub fn new(what: &'static str, base: std::time::Duration, max: std::time::Duration) -> Self {
        Self {
            what,
            base,
            max,
            streak: 0,
        }
    }

    /// Busy passes in a row so far.
    pub fn streak(&self) -> u32 {
        self.streak
    }

    /// A pass that wasn't stopped by a busy database: back to the normal pace.
    pub fn ok(&mut self) -> std::time::Duration {
        if self.streak > 0 {
            tracing::info!(
                pass = self.what,
                busy_passes = self.streak,
                "database responsive again"
            );
        }
        self.streak = 0;
        self.base
    }

    /// A pass stopped by a busy database: how long to wait before the next one.
    pub fn busy(&mut self, e: &LabError) -> std::time::Duration {
        self.streak += 1;
        let wait = self
            .base
            .saturating_mul(1 << self.streak.min(16))
            .min(self.max);
        if self.streak == 1 {
            tracing::warn!(pass = self.what, error = %e, next_in_secs = wait.as_secs(), "database busy: backing off");
        } else {
            tracing::debug!(
                pass = self.what,
                streak = self.streak,
                next_in_secs = wait.as_secs(),
                "database still busy"
            );
        }
        wait
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = self.status();
        if is_db_busy(&self.0) {
            tracing::warn!(error = ?self.0, "database busy: answered 503");
            let retry = [(
                axum::http::header::RETRY_AFTER,
                DB_BUSY_RETRY_SECS.to_string(),
            )];
            return (status, retry, axum::Json(self.body())).into_response();
        }
        if let LabError::Other(e) = &self.0 {
            tracing::error!(error = %e, "internal error");
        } else if status.is_server_error() {
            tracing::warn!(error = ?self.0, "request failed");
        }
        (status, axum::Json(self.body())).into_response()
    }
}

/// `Box<dyn Error>` → `LabError::Other`, for `?` on sqlx/io errors.
pub fn internal(e: impl std::error::Error + Send + Sync + 'static) -> LabError {
    LabError::Other(Box::new(e))
}

const BODY_HINT: &str = "Check the request against the API schema at /api/openapi.json.";

impl From<JsonRejection> for AppError {
    fn from(r: JsonRejection) -> Self {
        LabError::invalid(
            format!("Invalid request body: {}", r.body_text()),
            Some(BODY_HINT),
        )
        .into()
    }
}
impl From<PathRejection> for AppError {
    fn from(r: PathRejection) -> Self {
        LabError::invalid(format!("Invalid URL: {}", r.body_text()), Some(BODY_HINT)).into()
    }
}
impl From<QueryRejection> for AppError {
    fn from(r: QueryRejection) -> Self {
        LabError::invalid(
            format!("Invalid query string: {}", r.body_text()),
            Some(BODY_HINT),
        )
        .into()
    }
}

/// `Json<T>` whose rejections are `ApiError`s.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(AppError))]
pub struct ApiJson<T>(pub T);

impl<T: serde::Serialize> IntoResponse for ApiJson<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// `Path<T>` whose rejections are `ApiError`s.
#[derive(axum::extract::FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(AppError))]
pub struct ApiPath<T>(pub T);

/// `Query<T>` whose rejections are `ApiError`s.
#[derive(axum::extract::FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(AppError))]
pub struct ApiQuery<T>(pub T);

/// Build a JSON [`ApiError`] HTTP response with an explicit status and error code.
pub fn json_error(status: StatusCode, code: &str, message: &str, hint: Option<&str>) -> Response {
    (
        status,
        axum::Json(ApiError {
            code: code.to_owned(),
            message: message.to_owned(),
            hint: hint.map(str::to_owned),
            field: None,
        }),
    )
        .into_response()
}

/// Build a `429 Too Many Requests` JSON [`ApiError`] response with a `Retry-After` header.
pub fn rate_limited_response(retry_after_secs: u64, message: &str) -> Response {
    let mut resp = json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        message,
        Some(&format!("Try again in {retry_after_secs} seconds.")),
    );
    if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// Parse a JSON body without echoing secret values in `400` validation errors (§9.3).
pub(crate) fn parse_body_no_echo<T: DeserializeOwned>(body: &[u8]) -> LabResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Data => {
                let t = e.to_string();
                if let Some(i) = t.find("missing field") {
                    t[i..].split(" at line").next().unwrap_or("").to_owned()
                } else if let Some(i) = t.find("unknown field") {
                    t[i..].split(" at line").next().unwrap_or("").to_owned()
                } else {
                    "a field has the wrong type or value".to_owned()
                }
            }
            _ => "it isn't valid JSON".to_owned(),
        };
        LabError::invalid(format!("Invalid request body: {what}"), Some(BODY_HINT))
    })
}

/// Optional JSON body extractor: an empty or whitespace-only request body deserializes as
/// `T::default()`; non-empty bodies are parsed with [`parse_body_no_echo`] so malformed inputs
/// never echo secrets back to callers.
pub struct OptionalApiJson<T>(pub T);

impl<S, T> FromRequest<S> for OptionalApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = axum::body::Bytes::from_request(req, state)
            .await
            .map_err(|r| {
                if r.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    return r.into_response();
                }
                AppError::from(LabError::invalid(
                    format!("Invalid request body: {}", r.body_text()),
                    Some(BODY_HINT),
                ))
                .into_response()
            })?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(T::default()));
        }
        parse_body_no_echo(&bytes)
            .map(Self)
            .map_err(|e| AppError::from(e).into_response())
    }
}

#[cfg(test)]
mod tests {
    use lab_core::LabError;

    use super::api_error;

    #[test]
    fn missing_secret_ref_hint_references_packs_and_runbooks_not_browser_refresh() {
        let err = api_error(&LabError::not_found(
            "Secret reference 'pack:missing-pack/api_key'",
        ));
        assert_eq!(err.code, "not_found");
        let hint = err.hint.as_deref().expect("missing secret_ref has hint");
        assert!(hint.contains("software packs and runbooks"), "{hint}");
        assert!(!hint.contains("Refresh the page"), "{hint}");
    }
}
