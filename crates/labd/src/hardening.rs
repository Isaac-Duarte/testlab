//! HTTP hardening middlewares for internet-facing deployments behind Cloudflare Tunnel:
//! - `Host` allowlist check (DNS rebinding defense)
//! - `Origin` exact-match & `Sec-Fetch-Site: cross-site` CSRF/CSWSH defense
//! - Defensive response headers (`X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`)

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lab_core::ApiError;

use crate::state::AppState;

fn forbidden_json(message: &str, hint: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(ApiError {
            code: "forbidden".into(),
            message: message.into(),
            hint: Some(hint.into()),
            field: None,
        }),
    )
        .into_response()
}

/// Enforce `Host` allowlist (DNS rebinding protection) and `Origin` exact-match validation
/// on `/api/*` and `/mcp`, plus defensive security headers on every response.
pub async fn harden(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_api_or_mcp = path.starts_with("/api/") || path == "/mcp";

    // 1. Host allowlist (when configured).
    if !st.config.allowed_hosts.is_empty() {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(|h| h.trim().to_ascii_lowercase());
        let ok = host.as_deref().is_some_and(|h| {
            st.config
                .allowed_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(h))
        });
        if !ok {
            return forbidden_json(
                "Host header is not allowed",
                "Access Testlab using its configured public hostname.",
            );
        }
    }

    // 2. Origin exact-match check on `/api/*` and `/mcp` when `public_origin` is configured.
    if is_api_or_mcp
        && let Some(expected_origin) = st.config.public_origin.as_deref()
        && let Some(origin_val) = req.headers().get(header::ORIGIN)
    {
        let origin_ok = origin_val
            .to_str()
            .is_ok_and(|o| o.trim().eq_ignore_ascii_case(expected_origin));
        if !origin_ok {
            return forbidden_json(
                "Request origin is not allowed",
                "Open Testlab directly from its configured public origin.",
            );
        }
    }

    // 3. Reject cross-site mutating browser requests (`Sec-Fetch-Site: cross-site`) on cookie/CF
    // Access-authenticated `/api/*` calls (requests carrying `Authorization: Bearer ...` are
    // immune to cookie CSRF).
    let is_mutating = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let has_bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.len() >= 7 && v[..7].eq_ignore_ascii_case("bearer "));
    if is_api_or_mcp
        && is_mutating
        && !has_bearer
        && req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
    {
        return forbidden_json(
            "Cross-site mutating request blocked",
            "Submit this request from the Testlab web application.",
        );
    }

    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    resp
}
