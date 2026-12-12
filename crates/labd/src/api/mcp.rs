//! Native Streamable HTTP MCP endpoint (`POST /mcp`).
//!
//! Stateless MCP server sharing all tools from [`lab_mcp`] via an in-process
//! [`tower::ServiceExt::oneshot`] transport against [`crate::api::protected_routes`].
//!
//! - `POST /mcp` (optional `?profile=full|cua|infra` or `x-testlab-mcp-profile` header):
//!   requires Bearer API token authentication (or `dev_user` in local dev);
//!   rejects browser session cookies and Cloudflare Access JWTs with `401`.
//! - `GET /mcp` and `DELETE /mcp`: return `405 Method Not Allowed` (stateless).
//! - Long-running tool calls stream `text/event-stream` with 15s `: keep-alive\n\n` heartbeats
//!   when the client sends `Accept: text/event-stream` (defeating Cloudflare's 100s timeout).
//!   JSON-only callers have synchronous job waits capped at 60s.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use lab_core::{ApiError, McpProfile, Role};
use lab_mcp::protocol::{
    INVALID_REQUEST, JsonRpcRequest, JsonRpcResponse, PARSE_ERROR, ProgressEvent, ProgressSink,
    SUPPORTED_PROTOCOL_VERSIONS, extract_progress_token, progress_notification_json,
};
use lab_mcp::schema::is_long_running_tool;
use lab_mcp::{
    ApiTransport, BinaryResponse, ClientError, ClientResult, HttpMethod, McpConfig, handle_request,
    handle_request_with_progress,
};
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt as _;

use crate::auth::{AuthMethod, CurrentUser, check_api_token_route};
use crate::db;
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

/// Maximum JSON-RPC request body size for `POST /mcp` (1 MiB).
const MCP_BODY_LIMIT_BYTES: usize = 1024 * 1024;
/// Maximum synchronous job-wait cap (seconds) when a caller only accepts `application/json`.
const JSON_ONLY_MAX_WAIT_SECS: u64 = 60;
/// Keep-alive heartbeat interval on Streamable HTTP SSE responses (well below Cloudflare's 100s).
const MCP_SSE_KEEPALIVE: Duration = Duration::from_secs(15);

/// Mount `/mcp` with `POST` handler and `405` on `GET`/`DELETE`.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(method_not_allowed)
                .delete(method_not_allowed),
        )
        .layer(DefaultBodyLimit::max(MCP_BODY_LIMIT_BYTES))
        .with_state(state)
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        axum::Json(ApiError {
            code: "method_not_allowed".into(),
            message: "This stateless MCP endpoint only accepts POST".into(),
            hint: Some("Send JSON-RPC 2.0 requests via POST /mcp.".into()),
            field: None,
        }),
    )
        .into_response()
}

fn json_error(status: StatusCode, code: &str, message: &str, hint: Option<&str>) -> Response {
    (
        status,
        axum::Json(ApiError {
            code: code.into(),
            message: message.into(),
            hint: hint.map(str::to_owned),
            field: None,
        }),
    )
        .into_response()
}

fn accepts_sse(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',').any(|part| {
                part.trim()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            })
        })
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
        })
}

/// Optional `MCP-Protocol-Version` header check (when provided, must be a supported version).
fn valid_protocol_version_header(headers: &HeaderMap) -> bool {
    let Some(val) = headers.get("mcp-protocol-version") else {
        return true;
    };
    val.to_str()
        .is_ok_and(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(&v.trim()))
}

fn should_stream_sse(headers: &HeaderMap, req: &JsonRpcRequest) -> bool {
    if !accepts_sse(headers) || req.id.is_none() || req.method != "tools/call" {
        return false;
    }
    if extract_progress_token(req.params.as_ref()).is_some() {
        return true;
    }
    req.params
        .as_ref()
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .is_some_and(is_long_running_tool)
}

/// Optional query parameters on `POST /mcp`.
#[derive(Debug, Default, Deserialize)]
struct McpQuery {
    profile: Option<String>,
}

/// Optional HTTP header selecting the MCP tool surface profile (`full`, `cua`, `infra`).
const MCP_PROFILE_HEADER: &str = "x-testlab-mcp-profile";

/// Resolve the active [`McpProfile`] from `?profile=...` (takes precedence) or
/// `x-testlab-mcp-profile`, defaulting to [`McpProfile::Full`].
fn resolve_mcp_profile(query: &McpQuery, headers: &HeaderMap) -> Result<McpProfile, String> {
    let raw = query.profile.as_deref().or_else(|| {
        headers
            .get(MCP_PROFILE_HEADER)
            .and_then(|v| v.to_str().ok())
    });
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(McpProfile::Full),
        Some(s) => s.parse::<McpProfile>(),
    }
}

async fn handle_mcp_post(
    State(st): State<AppState>,
    Query(query): Query<McpQuery>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip_key = resolve_client_ip(
        peer,
        &headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    );
    if let Some(retry) = st.ratelimit.auth_failures.is_limited(&ip_key) {
        let mut resp = json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many failed authentication attempts",
            Some(&format!("Try again in {retry} seconds.")),
        );
        if let Ok(v) = HeaderValue::from_str(&retry.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    // 1. Authenticate strictly via Bearer API token (or Dev mode for local development/tests).
    // Browser local/OIDC session cookies and Cloudflare Access JWTs are never accepted on `/mcp`.
    let resolved = match st.auth.identify(peer, &headers).await {
        Ok(Some(r)) => match r.method {
            AuthMethod::ApiToken(_) | AuthMethod::Dev => r,
            AuthMethod::LocalSession { .. } | AuthMethod::CloudflareAccess => {
                let _ = st.ratelimit.auth_failures.check(&ip_key);
                let mut resp = json_error(
                    StatusCode::UNAUTHORIZED,
                    "unauthenticated",
                    "MCP endpoint requires a Bearer API token",
                    Some(
                        "Send Authorization: Bearer lab_... (browser sessions are not accepted on /mcp).",
                    ),
                );
                resp.headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                return resp;
            }
        },
        Ok(None) => {
            let _ = st.ratelimit.auth_failures.check(&ip_key);
            let mut resp = json_error(
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                "Missing or invalid Bearer API token",
                Some("Send Authorization: Bearer lab_..."),
            );
            resp.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            return resp;
        }
        Err(e) => {
            return crate::error::AppError(e).into_response();
        }
    };

    // 2. Validate Content-Type and optional MCP-Protocol-Version header.
    if !is_json_content_type(&headers) {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid",
            "Content-Type must be application/json",
            None,
        );
    }
    if !valid_protocol_version_header(&headers) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Unsupported MCP-Protocol-Version header",
            Some("Supported versions: 2024-11-05, 2025-03-26, 2025-06-18."),
        );
    }
    let profile = match resolve_mcp_profile(&query, &headers) {
        Ok(p) => p,
        Err(msg) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid",
                &msg,
                Some(
                    "Pass ?profile=full, ?profile=cua, or ?profile=infra (or header x-testlab-mcp-profile).",
                ),
            );
        }
    };

    // 3. Upsert/load the user.
    let (user, created) = match db::upsert_user(
        &st.db,
        &resolved.identity.login,
        &resolved.identity.display_name,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return crate::error::AppError(e).into_response(),
    };
    match db::is_user_disabled(&st.db, user.id).await {
        Ok(true) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "This account has been disabled",
                Some("Contact your Testlab administrator."),
            );
        }
        Ok(false) => {}
        Err(e) => return crate::error::AppError(e).into_response(),
    }
    if created && user.role == Role::Admin {
        tracing::info!(login = %user.login, "first user signed in; made admin");
        if let Err(e) = crate::reconciler::reconcile_once(&st).await {
            tracing::warn!(error = %e, "initial reconcile failed");
        }
    }

    // 4. Decode JSON-RPC 2.0 request.
    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::OK,
                axum::Json(JsonRpcResponse::err(
                    Value::Null,
                    PARSE_ERROR,
                    format!("Parse error: {e}"),
                )),
            )
                .into_response();
        }
    };

    if req.jsonrpc != "2.0" {
        return match req.id {
            Some(id) => (
                StatusCode::OK,
                axum::Json(JsonRpcResponse::err(
                    id,
                    INVALID_REQUEST,
                    format!(
                        "Unsupported jsonrpc version '{}'; expected '2.0'",
                        req.jsonrpc
                    ),
                )),
            )
                .into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        };
    }

    // Notifications carry no `id`: acknowledge with 202 Accepted and empty body.
    if req.id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    // Extract optional client name for audit logging (from header or initialize params).
    let mcp_client_name = headers
        .get("x-mcp-client")
        .or_else(|| headers.get(header::USER_AGENT))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty());

    let stream_sse = should_stream_sse(&headers, &req);

    // 5. Build server-enforced McpConfig from TokenClaims.
    let mut mcp_cfg = match &resolved.method {
        AuthMethod::ApiToken(claims) => {
            let mut c = McpConfig::new(claims.machine_prefix.clone())
                .unwrap_or_default()
                .with_allowed_scopes(claims.scopes.clone())
                .with_enforce_prefix_on_list(true)
                .with_server_name("labd")
                .with_profile(profile);
            if !stream_sse {
                c = c.with_max_sync_wait_secs(JSON_ONLY_MAX_WAIT_SECS);
            }
            c
        }
        AuthMethod::Dev | AuthMethod::CloudflareAccess | AuthMethod::LocalSession { .. } => {
            let mut c = McpConfig::default()
                .with_server_name("labd")
                .with_profile(profile);
            if !stream_sse {
                c = c.with_max_sync_wait_secs(JSON_ONLY_MAX_WAIT_SECS);
            }
            c
        }
    };
    if !stream_sse && mcp_cfg.max_sync_wait_secs().is_none() {
        mcp_cfg = mcp_cfg.with_max_sync_wait_secs(JSON_ONLY_MAX_WAIT_SECS);
    }

    let current_user = CurrentUser::new(user, resolved.method).with_mcp_client(mcp_client_name);
    let transport = InProcessTransport::new(st, current_user);

    if stream_sse {
        let progress_token = extract_progress_token(req.params.as_ref());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(64);
        tokio::spawn(async move {
            if let Some(token) = progress_token {
                let (prog_tx, mut prog_rx) =
                    tokio::sync::mpsc::unbounded_channel::<ProgressEvent>();
                let mut fut = std::pin::pin!(handle_request_with_progress(
                    &transport,
                    &mcp_cfg,
                    req,
                    Some(ProgressSink::new(prog_tx)),
                ));
                let final_resp = loop {
                    tokio::select! {
                        biased;
                        Some(ev) = prog_rx.recv() => {
                            let notif = progress_notification_json(&token, &ev);
                            if let Ok(json_str) = serde_json::to_string(&notif)
                                && tx.send(Ok(SseEvent::default().data(json_str))).await.is_err()
                            {
                                return;
                            }
                        }
                        resp = &mut fut => break resp,
                    }
                };
                // Drain any remaining progress notifications buffered before the tool resolved.
                while let Ok(ev) = prog_rx.try_recv() {
                    let notif = progress_notification_json(&token, &ev);
                    if let Ok(json_str) = serde_json::to_string(&notif)
                        && tx
                            .send(Ok(SseEvent::default().data(json_str)))
                            .await
                            .is_err()
                    {
                        return;
                    }
                }
                if let Some(resp) = final_resp
                    && let Ok(json_str) = serde_json::to_string(&resp)
                {
                    let _ = tx.send(Ok(SseEvent::default().data(json_str))).await;
                }
            } else if let Some(resp) = handle_request(&transport, &mcp_cfg, req).await
                && let Ok(json_str) = serde_json::to_string(&resp)
            {
                let _ = tx.send(Ok(SseEvent::default().data(json_str))).await;
            }
        });
        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        let sse = Sse::new(stream).keep_alive(
            KeepAlive::new()
                .interval(MCP_SSE_KEEPALIVE)
                .text("keep-alive"),
        );
        let mut resp = sse.into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
        return resp;
    }

    match handle_request(&transport, &mcp_cfg, req).await {
        Some(resp) => (StatusCode::OK, axum::Json(resp)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// In-process [`ApiTransport`] that dispatches directly into `labd`'s internal
/// [`crate::api::protected_routes`] router via [`tower::ServiceExt::oneshot`].
///
/// Preserves every handler's validation, RBAC, `track_activity`, `run_to_completion`,
/// rate limiting, and audit logging with zero TCP loopback hop.
struct InProcessTransport {
    state: AppState,
    user: CurrentUser,
    router: Router,
}

impl InProcessTransport {
    fn new(state: AppState, user: CurrentUser) -> Self {
        let router = crate::api::protected_routes(state.clone()).with_state(state.clone());
        Self {
            state,
            user,
            router,
        }
    }

    async fn dispatch(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> ClientResult<(StatusCode, HeaderMap, Vec<u8>)> {
        let inner_path = path.strip_prefix("/api").unwrap_or(path);
        // Strip query string only for policy check; keep full path+query for Axum routing.
        let path_only = inner_path.split('?').next().unwrap_or(inner_path);

        if let AuthMethod::ApiToken(claims) = self.user.auth_method()
            && let Err(e) = check_api_token_route(&method, path_only, claims)
        {
            return Err(ClientError::Api {
                status: StatusCode::FORBIDDEN.as_u16(),
                error: crate::error::api_error(&e),
            });
        }

        // Enforce per-actor rate limits on expensive mutations just like external HTTP calls.
        let actor_key = match self.user.auth_method() {
            AuthMethod::ApiToken(c) => format!("tok:{}", c.id),
            _ => format!("usr:{}", self.user.0.id),
        };
        if method == Method::POST {
            if (path_only == "/machines" || path_only == "/machines/batch")
                && let Err(retry) = self.state.ratelimit.machine_create.check(&actor_key)
            {
                return Err(ClientError::Api {
                    status: StatusCode::TOO_MANY_REQUESTS.as_u16(),
                    error: ApiError {
                        code: "rate_limited".into(),
                        message: "Too many machine creation requests".into(),
                        hint: Some(format!("Try again in {retry} seconds.")),
                        field: None,
                    },
                });
            }
            if path_only.starts_with("/machines/")
                && (path_only.ends_with("/exec")
                    || path_only.ends_with("/unlock")
                    || path_only.ends_with("/keys")
                    || path_only.ends_with("/mouse")
                    || path_only.ends_with("/ui-tree")
                    || path_only.ends_with("/clipboard")
                    || path_only.ends_with("/act")
                    || path_only.ends_with("/wait-for")
                    || path_only.ends_with("/focus-window")
                    || path_only.ends_with("/release-inputs")
                    || path_only.ends_with("/type-secret"))
                && let Err(retry) = self.state.ratelimit.guest_exec.check(&actor_key)
            {
                return Err(ClientError::Api {
                    status: StatusCode::TOO_MANY_REQUESTS.as_u16(),
                    error: ApiError {
                        code: "rate_limited".into(),
                        message: "Too many guest interaction requests".into(),
                        hint: Some(format!("Try again in {retry} seconds.")),
                        field: None,
                    },
                });
            }
        }

        let mut builder = Request::builder().method(method).uri(inner_path);
        let req_body = match body {
            Some(v) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let mut req = builder.body(req_body).map_err(|e| {
            ClientError::local(format!("couldn't build internal request: {e}"), None)
        })?;
        req.extensions_mut().insert(self.user.clone());

        let resp = self
            .router
            .clone()
            .oneshot(req)
            .await
            .map_err(|e| ClientError::local(format!("internal dispatch error: {e}"), None))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 32 * 1024 * 1024)
            .await
            .map_err(|e| {
                ClientError::local(format!("couldn't read internal response: {e}"), None)
            })?;
        Ok((status, headers, bytes.to_vec()))
    }
}

fn to_axum_method(m: HttpMethod) -> Method {
    match m {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
    }
}

fn decode_api_error(status: StatusCode, bytes: &[u8]) -> ClientError {
    let error = serde_json::from_slice::<ApiError>(bytes).unwrap_or_else(|_| ApiError {
        code: "http".into(),
        message: format!("labd answered with HTTP {}", status.as_u16()),
        hint: None,
        field: None,
    });
    ClientError::Api {
        status: status.as_u16(),
        error,
    }
}

fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
        })
        .collect()
}

#[async_trait]
impl ApiTransport for InProcessTransport {
    async fn request_json(
        &self,
        method: HttpMethod,
        path: &str,
        body: Option<Value>,
        _timeout: Option<Duration>,
    ) -> ClientResult<Value> {
        let (status, _headers, bytes) = self.dispatch(to_axum_method(method), path, body).await?;
        if !status.is_success() {
            return Err(decode_api_error(status, &bytes));
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::local(format!("labd returned invalid JSON: {e}"), None))
    }

    async fn get_bytes(&self, path: &str, _timeout: Option<Duration>) -> ClientResult<Vec<u8>> {
        let (status, _headers, bytes) = self.dispatch(Method::GET, path, None).await?;
        if !status.is_success() {
            return Err(decode_api_error(status, &bytes));
        }
        Ok(bytes)
    }

    async fn get_bytes_with_headers(
        &self,
        path: &str,
        _timeout: Option<Duration>,
    ) -> ClientResult<BinaryResponse> {
        let (status, headers, bytes) = self.dispatch(Method::GET, path, None).await?;
        if !status.is_success() {
            return Err(decode_api_error(status, &bytes));
        }
        Ok(BinaryResponse {
            bytes,
            headers: headers_to_map(&headers),
        })
    }
}
