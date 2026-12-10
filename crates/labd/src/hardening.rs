//! HTTP hardening middlewares for internet-facing deployments behind Cloudflare Tunnel:
//! - Global in-flight concurrency guard (`503 Service Unavailable` when saturated)
//! - `Host` allowlist check (DNS rebinding defense)
//! - `Origin` exact-match & `Sec-Fetch-Site: cross-site` CSRF/CSWSH defense (including mandatory
//!   `Origin` on `/api/console/ws` when `public_origin` is set)
//! - Three-profile HTTP `Content-Security-Policy` (API/MCP, SvelteKit SPA with SHA-256 bootstrap
//!   hash, built-in Starlight docs)
//! - `Cache-Control: no-store` on all `/api/*` and `/mcp` responses
//! - Defensive response headers (`X-Content-Type-Options`, `X-Frame-Options`, `Referrer-Policy`,
//!   `Permissions-Policy`, `Cross-Origin-Opener-Policy`, `Cross-Origin-Resource-Policy`)
//! - Structured `tracing::warn!` on `401`/`403`/`429` responses (with `client_ip` and path only)

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lab_core::ApiError;

use crate::ratelimit::client_ip_key;
use crate::state::AppState;

/// Strict CSP applied to JSON/API and `/mcp` responses.
pub const API_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

/// CSP applied to the built-in static Astro Starlight docs (`/docs/*`, which use inline theme
/// scripts and Pagefind WASM).
pub const DOCS_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

/// Restrictive `Permissions-Policy` header applied to every response.
pub const PERMISSIONS_POLICY: &str =
    "camera=(), microphone=(), geolocation=(), payment=(), usb=(), interest-cohort=()";

/// Build the strict HTTP `Content-Security-Policy` header value for the SvelteKit SPA using the
/// SHA-256 hash(es) of its inline bootstrap `<script>` tag(s) — never `'unsafe-inline'` in
/// `script-src`.
pub(crate) fn spa_csp_header(public_origin: Option<&str>, script_hashes: &[String]) -> String {
    let ws_scheme =
        if public_origin.is_some_and(|o| o.trim().to_ascii_lowercase().starts_with("https://")) {
            "wss:"
        } else {
            "wss: ws:"
        };
    let script_src = if script_hashes.is_empty() {
        "'self'".to_owned()
    } else {
        format!("'self' {}", script_hashes.join(" "))
    };
    format!(
        "default-src 'self'; script-src {script_src}; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' {ws_scheme}; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )
}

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

/// Build a JSON `503 Service Unavailable` response when a concurrency cap is saturated.
pub(crate) fn service_unavailable_json(message: &str, hint: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(ApiError {
            code: "busy".into(),
            message: message.into(),
            hint: Some(hint.into()),
            field: None,
        }),
    )
        .into_response()
}

fn apply_security_headers(resp: &mut Response, path: &str, public_origin: Option<&str>) {
    let is_api_or_mcp = path.starts_with("/api/") || path == "/mcp";
    let is_docs = path == "/docs" || path.starts_with("/docs/");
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
    headers
        .entry(HeaderName::from_static("permissions-policy"))
        .or_insert_with(|| HeaderValue::from_static(PERMISSIONS_POLICY));
    headers
        .entry(HeaderName::from_static("cross-origin-opener-policy"))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));
    headers
        .entry(HeaderName::from_static("cross-origin-resource-policy"))
        .or_insert_with(|| HeaderValue::from_static("same-origin"));

    if is_api_or_mcp {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(API_CSP),
        );
        // Ensure no browser or proxy caches API/MCP responses (decrypted logins, tokens, reg codes).
        // Preserve `no-cache` for SSE streams while adding `no-store`.
        let cache_val = match headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
        {
            Some(existing) if existing.to_ascii_lowercase().contains("no-cache") => {
                HeaderValue::from_static("no-cache, no-store")
            }
            _ => HeaderValue::from_static("no-store"),
        };
        headers.insert(header::CACHE_CONTROL, cache_val);
    } else if is_docs {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DOCS_CSP),
        );
    } else {
        let csp = spa_csp_header(public_origin, crate::spa::index_inline_script_hashes());
        if let Ok(val) = HeaderValue::from_str(&csp) {
            headers.insert(header::CONTENT_SECURITY_POLICY, val);
        }
    }
}

/// Enforce global concurrency cap, `Host` allowlist (DNS rebinding protection), `Origin`
/// exact-match validation (including mandatory `Origin` on `/api/console/ws`), `Sec-Fetch-Site`
/// CSRF defense, 3-profile CSP, `Cache-Control: no-store` on `/api/*` and `/mcp`, defensive
/// response headers, and structured rejection logs on `401`/`403`/`429`.
pub async fn harden(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let is_api_or_mcp = path.starts_with("/api/") || path == "/mcp";
    let is_console_ws = path == "/api/console/ws";
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let client_ip = client_ip_key(peer, req.headers());

    let mut resp = 'handle: {
        // 0. Global in-flight HTTP concurrency guard.
        let Ok(_http_permit) = st.http_concurrency.clone().try_acquire_owned() else {
            break 'handle service_unavailable_json(
                "Server is busy handling too many concurrent requests",
                "Try again in a moment.",
            );
        };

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
                break 'handle forbidden_json(
                    "Host header is not allowed",
                    "Access Testlab using its configured public hostname.",
                );
            }
        }

        // 2. Origin exact-match check on `/api/*` and `/mcp` when `public_origin` is configured.
        //    For WebSocket upgrades (`/api/console/ws`), the `Origin` header is mandatory to defend
        //    against Cross-Site WebSocket Hijacking (CSWSH).
        if is_api_or_mcp && let Some(expected_origin) = st.config.public_origin.as_deref() {
            match req.headers().get(header::ORIGIN) {
                Some(origin_val) => {
                    let origin_ok = origin_val
                        .to_str()
                        .is_ok_and(|o| o.trim().eq_ignore_ascii_case(expected_origin));
                    if !origin_ok {
                        break 'handle forbidden_json(
                            "Request origin is not allowed",
                            "Open Testlab directly from its configured public origin.",
                        );
                    }
                }
                None if is_console_ws => {
                    break 'handle forbidden_json(
                        "WebSocket Origin header is required",
                        "Open the console from the Testlab web application.",
                    );
                }
                None => {}
            }
        }

        // 3. Reject cross-site mutating browser requests (`Sec-Fetch-Site: cross-site`) on
        //    cookie/CF-Access-authenticated `/api/*` calls (Bearer tokens are immune to cookie CSRF).
        let is_mutating = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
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
            break 'handle forbidden_json(
                "Cross-site mutating request blocked",
                "Submit this request from the Testlab web application.",
            );
        }

        next.run(req).await
    };

    apply_security_headers(&mut resp, &path, st.config.public_origin.as_deref());

    if matches!(
        resp.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        tracing::warn!(
            status = resp.status().as_u16(),
            client_ip = %client_ip,
            method = %method,
            path = %path,
            "request rejected"
        );
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_csp_includes_bootstrap_hash_and_forbids_unsafe_inline_scripts() {
        let hashes = crate::spa::index_inline_script_hashes();
        // `web/build/index.html` is freshly built in this repo and contains SvelteKit's bootstrap script.
        assert!(
            !hashes.is_empty(),
            "expected at least 1 inline <script> SHA-256 hash from web/build/index.html"
        );
        for h in hashes {
            assert!(h.starts_with("'sha256-") && h.ends_with('\''), "{h}");
        }

        let https_csp = spa_csp_header(Some("https://testlab.example.com"), hashes);
        let script_dir = https_csp
            .split(';')
            .find(|d| d.trim().starts_with("script-src "))
            .unwrap();
        assert!(!script_dir.contains("unsafe-inline"), "{script_dir}");
        assert!(!script_dir.contains("unsafe-eval"), "{script_dir}");
        assert!(script_dir.contains("'sha256-"), "{script_dir}");
        assert!(https_csp.contains("font-src 'self' data:;"), "{https_csp}");
        assert!(
            https_csp.contains("connect-src 'self' wss:;"),
            "{https_csp}"
        );
        assert!(https_csp.contains("frame-ancestors 'none'"), "{https_csp}");

        let dev_csp = spa_csp_header(None, hashes);
        assert!(
            dev_csp.contains("connect-src 'self' wss: ws:;"),
            "{dev_csp}"
        );
    }
}
