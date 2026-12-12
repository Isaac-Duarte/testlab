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
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures_util::Stream;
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
use time::OffsetDateTime;
use tokio::sync::{OwnedSemaphorePermit, broadcast};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::auth::{
    AuthMethod, CurrentUser, PostRateLimitBucket, check_api_token_route, classify_post_rate_limit,
    extract_bearer, plausible_api_token_prefix, post_rate_limit_key,
};
use crate::auth_local::SessionRevocation;
use crate::db::{self, Db};
use crate::error::{json_error, rate_limited_response};
use crate::hardening::service_unavailable_json;
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

/// Maximum JSON-RPC request body size for `POST /mcp` (24 MiB, matching `lab-mcp` stdio to
/// accommodate base64-encoded `MAX_FILE_BYTES = 16 MiB` payloads in `guest_push_file`).
const MCP_BODY_LIMIT_BYTES: usize = 24 * 1024 * 1024;
/// Maximum synchronous job-wait cap (seconds) when a caller only accepts `application/json`.
const JSON_ONLY_MAX_WAIT_SECS: u64 = 60;
/// Keep-alive heartbeat interval on Streamable HTTP SSE responses (well below Cloudflare's 100s).
const MCP_SSE_KEEPALIVE: Duration = Duration::from_secs(15);
/// Interval between database revocation checks for long-lived `POST /mcp` API-token SSE streams.
const MCP_SSE_TOKEN_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Lazily initialized cache of the internal `/api/*` [`Router`] used by [`InProcessTransport`].
///
/// Attached to the mounted `/mcp` router layer rather than [`crate::state::Inner`] so dropping the
/// top-level [`Router`] drops the cached sub-router without forming an `Arc<Inner>` reference cycle.
#[derive(Clone, Default)]
struct McpRouterCache(Arc<OnceLock<Router>>);

impl McpRouterCache {
    fn get_or_init(&self, state: &AppState) -> Router {
        self.0
            .get_or_init(|| crate::api::protected_routes(state.clone()).with_state(state.clone()))
            .clone()
    }
}

/// Wrapper holding a concurrency semaphore permit for the exact lifetime of an MCP SSE stream.
struct PermitStream<S> {
    inner: Pin<Box<S>>,
    _permit: OwnedSemaphorePermit,
}

impl<S: Stream> Stream for PermitStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

/// Mount `/mcp` with `POST` handler and `405` on `GET`/`DELETE`.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(method_not_allowed)
                .delete(method_not_allowed),
        )
        .layer(axum::Extension(McpRouterCache::default()))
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
    let raw_bearer = extract_bearer(&headers);
    let plausible_prefix = raw_bearer.and_then(plausible_api_token_prefix);
    let prefix_key = plausible_prefix
        .as_deref()
        .map(|p| format!("mcp-prefix:{ip_key}:{p}"));
    if let Some(ref pk) = prefix_key
        && let Some(retry) = st.ratelimit.auth_failures.is_limited(pk)
    {
        return rate_limited_response(retry, "Too many failed authentication attempts");
    }

    let limited_retry = st.ratelimit.auth_failures.is_limited(&ip_key);
    let lockout_probe_key = limited_retry.map(|_| format!("mcp-lockout:{ip_key}"));
    if let Some(retry) = limited_retry {
        // Keep missing/malformed credentials and random-prefix sprays hard-blocked during IP
        // lockout while allowing legitimate agents carrying a syntactically plausible 256-bit
        // `lab_...` Bearer token behind the same NAT/proxy IP to authenticate.
        let probe_limited = lockout_probe_key
            .as_deref()
            .and_then(|k| st.ratelimit.auth_failures.is_limited(k))
            .is_some();
        if plausible_prefix.is_none() || probe_limited {
            return rate_limited_response(retry, "Too many failed authentication attempts");
        }
    }

    // 1. Authenticate strictly via Bearer API token (or Dev mode for local development/tests).
    // Browser local/OIDC session cookies and Cloudflare Access JWTs are never accepted on `/mcp`.
    let resolved = match st.auth.identify(peer, &headers).await {
        Ok(Some(r)) => match r.method {
            AuthMethod::ApiToken(_) | AuthMethod::Dev => r,
            AuthMethod::LocalSession { .. } | AuthMethod::CloudflareAccess => {
                if let Some(retry) = limited_retry {
                    if let Some(ref probe_key) = lockout_probe_key {
                        let _ = st.ratelimit.auth_failures.check(probe_key);
                        let _ = st.ratelimit.auth_failures.check(probe_key);
                    }
                    return rate_limited_response(retry, "Too many failed authentication attempts");
                }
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
            if let Some(ref pk) = prefix_key {
                let _ = st.ratelimit.auth_failures.check(pk);
            }
            if let Some(retry) = limited_retry {
                if let Some(ref probe_key) = lockout_probe_key {
                    let _ = st.ratelimit.auth_failures.check(probe_key);
                    let _ = st.ratelimit.auth_failures.check(probe_key);
                }
                return rate_limited_response(retry, "Too many failed authentication attempts");
            }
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

    // 5. Build server-enforced McpConfig from TokenClaims (fail closed on invalid prefix).
    let mut mcp_cfg = match &resolved.method {
        AuthMethod::ApiToken(claims) => match McpConfig::new(claims.machine_prefix.clone()) {
            Ok(c) => c
                .with_allowed_scopes(claims.scopes.clone())
                .with_enforce_prefix_on_list(true)
                .with_server_name("labd")
                .with_profile(profile),
            Err(e) => {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    &format!("Invalid API token machine_prefix configuration: {e}"),
                    Some("Revoke and recreate this API token with a valid machine prefix."),
                );
            }
        },
        AuthMethod::Dev | AuthMethod::CloudflareAccess | AuthMethod::LocalSession { .. } => {
            McpConfig::default()
                .with_server_name("labd")
                .with_profile(profile)
        }
    };
    if !stream_sse {
        mcp_cfg = mcp_cfg.with_max_sync_wait_secs(JSON_ONLY_MAX_WAIT_SECS);
    }

    let cached_router = extensions.get::<McpRouterCache>().map_or_else(
        || crate::api::protected_routes(st.clone()).with_state(st.clone()),
        |cache| cache.get_or_init(&st),
    );
    let user_id = user.id;
    let token_id = match &resolved.method {
        AuthMethod::ApiToken(c) => Some(c.id),
        _ => None,
    };
    let current_user = CurrentUser::new(user, resolved.method).with_mcp_client(mcp_client_name);

    if stream_sse {
        let Ok(permit) = st.sse_concurrency.clone().try_acquire_owned() else {
            return service_unavailable_json(
                "Too many active SSE streams",
                "Close unused event or MCP streams or try again shortly.",
            );
        };
        let shutdown = st.shutdown.clone();
        let tracker = st.tracker.clone();
        let db_pool = st.db.clone();
        // Subscribe eagerly before spawning so revocation broadcasts cannot race task startup.
        let rev_rx = st.session_revocations.subscribe();
        let transport = InProcessTransport::new(st, current_user, cached_router);
        let progress_token = extract_progress_token(req.params.as_ref());
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(64);
        tracker.spawn(async move {
            let revoked = watch_mcp_revoked(db_pool, rev_rx, user_id, token_id);
            tokio::pin!(revoked);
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
                        () = shutdown.cancelled() => return,
                        () = tx.closed() => return,
                        () = &mut revoked => return,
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
                    if shutdown.is_cancelled() || tx.is_closed() {
                        return;
                    }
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
            } else {
                let mut fut = std::pin::pin!(handle_request(&transport, &mcp_cfg, req));
                let final_resp = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    () = tx.closed() => return,
                    () = &mut revoked => return,
                    resp = &mut fut => resp,
                };
                if let Some(resp) = final_resp
                    && let Ok(json_str) = serde_json::to_string(&resp)
                {
                    let _ = tx.send(Ok(SseEvent::default().data(json_str))).await;
                }
            }
        });
        let stream = PermitStream {
            inner: Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)),
            _permit: permit,
        };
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

    let transport = InProcessTransport::new(st, current_user, cached_router);
    match handle_request(&transport, &mcp_cfg, req).await {
        Some(resp) => (StatusCode::OK, axum::Json(resp)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// Resolves as soon as the user is disabled/revoked via [`SessionRevocation`] or the backing API
/// token is revoked/expired in PostgreSQL.
async fn watch_mcp_revoked(
    db: Db,
    mut rx: broadcast::Receiver<SessionRevocation>,
    user_id: Uuid,
    token_id: Option<Uuid>,
) {
    let mut poll = tokio::time::interval(MCP_SSE_TOKEN_POLL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick (the request was just authenticated).
    poll.tick().await;
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(SessionRevocation::User(uid)) if uid == user_id => return,
                Ok(SessionRevocation::UserExcept { user_id: uid, keep_session_id: None })
                    if uid == user_id => return,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => return,
                Err(broadcast::error::RecvError::Closed) => {
                    if token_id.is_none() {
                        std::future::pending::<()>().await;
                    }
                }
            },
            _ = poll.tick(), if token_id.is_some() => {
                if let Some(tid) = token_id {
                    let now = OffsetDateTime::now_utc();
                    match db::get_token(&db, tid).await {
                        Ok(Some(t))
                            if t.revoked_at.is_none()
                                && t.expires_at.is_none_or(|exp| exp > now) => {}
                        Ok(_) => return,
                        Err(_) => {}
                    }
                    if matches!(db::is_user_disabled(&db, user_id).await, Ok(true)) {
                        return;
                    }
                }
            }
        }
    }
}

/// In-process [`ApiTransport`] that dispatches directly into `labd`'s cached internal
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
    fn new(state: AppState, user: CurrentUser, router: Router) -> Self {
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

        // Enforce per-actor rate limits using the exact same bucket classifier as external HTTP.
        let actor_key = match self.user.auth_method() {
            AuthMethod::ApiToken(c) => format!("tok:{}", c.id),
            _ => format!("usr:{}", self.user.0.id),
        };
        if method == Method::POST
            && let Some((bucket, mid)) = classify_post_rate_limit(path_only)
        {
            let rate_key = post_rate_limit_key(&actor_key, mid);
            let (limiter, message) = match bucket {
                PostRateLimitBucket::MachineCreate => (
                    &self.state.ratelimit.machine_create,
                    "Too many machine creation requests",
                ),
                PostRateLimitBucket::GuestExec => (
                    &self.state.ratelimit.guest_exec,
                    "Too many guest command requests",
                ),
                PostRateLimitBucket::GuestInput => (
                    &self.state.ratelimit.guest_input,
                    "Too many guest interaction requests",
                ),
            };
            if let Err(retry) = limiter.check(&rate_key) {
                return Err(ClientError::Api {
                    status: StatusCode::TOO_MANY_REQUESTS.as_u16(),
                    error: ApiError {
                        code: "rate_limited".into(),
                        message: message.into(),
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use lab_core::{ProviderKind, TokenScope};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use crate::auth::{CompositeAuth, TokenClaims};
    use crate::capacity::FixedProbe;
    use crate::config::Config;
    use crate::db::{self, TestDb};
    use crate::fake::FakeProvider;
    use crate::images::FakeImages;
    use crate::providers::{NodeHandle, NodeRegistry};
    use crate::secrets::SecretBox;
    use crate::state::{AppState, Deps};
    use crate::test_support::roomy_host;

    struct McpTestHarness {
        router: axum::Router,
        state: AppState,
        provider: Arc<FakeProvider>,
        token_secret: String,
        user_id: uuid::Uuid,
        _dir: tempfile::TempDir,
        _db: TestDb,
    }

    async fn build_mcp_harness(machine_prefix: Option<&str>) -> McpTestHarness {
        let dir = tempfile::tempdir().unwrap();
        let test_db = TestDb::create().await.unwrap();
        let config = Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            allowed_hosts: vec!["testlab.example.com".into()],
            public_origin: Some("https://testlab.example.com".into()),
            ..Config::default()
        };
        let db = test_db.pool.clone();
        db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
            .await
            .unwrap();
        let provider = Arc::new(FakeProvider::new());
        let nodes = Arc::new(NodeRegistry::new());
        nodes.register(Arc::new(NodeHandle::local(
            "local",
            "Local",
            provider.clone(),
            config.memory_reserve_mib,
        )));
        let auth = Arc::new(CompositeAuth::new(db.clone(), None));
        let state = AppState::try_new(Deps {
            config,
            db: db.clone(),
            nodes,
            auth,
            probe: Arc::new(FixedProbe::new(roomy_host())),
            images: Arc::new(FakeImages),
            secrets: Arc::new(SecretBox::ephemeral()),
        })
        .unwrap();
        crate::lifecycle::init(&state).await.unwrap();
        let (user, _) = db::upsert_user(&db, "cua@example.com", "CUA User")
            .await
            .unwrap();
        let (_tok, secret) = db::create_token(
            &db,
            user.id,
            "cua-token",
            &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
            machine_prefix,
            None,
        )
        .await
        .unwrap();
        let router = crate::app(state.clone());
        McpTestHarness {
            router,
            state,
            provider,
            token_secret: secret,
            user_id: user.id,
            _dir: dir,
            _db: test_db,
        }
    }

    async fn call_mcp(
        router: &axum::Router,
        token: &str,
        accept: &str,
        payload: Value,
    ) -> (StatusCode, Value) {
        let req = Request::post("/mcp")
            .header(header::HOST, "testlab.example.com")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, accept)
            .body(Body::from(payload.to_string()))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    #[tokio::test]
    async fn mcp_cua_sequential_burst_zero_429_and_enforces_clone_and_abuse_limits() {
        let h = build_mcp_harness(None).await;

        // Provision one running Linux VM to target with CUA calls.
        let (s, create_resp) = call_mcp(
            &h.router,
            &h.token_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "create_machine",
                    "arguments": {
                        "name": "cua-burst-vm",
                        "os_variant": "ubuntu-24.04-server",
                        "size": "small",
                        "wait": true
                    }
                }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{create_resp}");
        assert_ne!(
            create_resp["result"]["isError"],
            json!(true),
            "{create_resp}"
        );

        // Configure realistic fake display & guest exec output so screenshot, mouse, act, and
        // ui_tree all succeed cleanly through `/mcp`.
        let fake_png =
            lab_core::png::encode_rgb8_png(320, 200, &vec![24u8; 320 * 200 * 3]).unwrap();
        *h.provider.screenshot_bytes.lock().unwrap() = Some(fake_png);
        let ui_tree_stdout = format!(
            "{}{{\"windows\":[],\"elements\":[],\"truncated\":false}}\n",
            crate::services::guest::UITREE_JSON_PREFIX
        );
        *h.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
            Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: ui_tree_stdout.clone(),
                stderr: String::new(),
            })
        }));

        // 1. Run 80 rapid sequential CUA calls (screenshot, mouse click, send_keys, ui_tree, act):
        //    previously this tripped 429 on call #61 because CUA landed in `guest_exec` (60/60s).
        for i in 0..80u32 {
            let (tool, args) = match i % 5 {
                0 => (
                    "guest_screenshot",
                    json!({ "machine": "cua-burst-vm", "format": "png" }),
                ),
                1 => (
                    "guest_mouse",
                    json!({
                        "machine": "cua-burst-vm",
                        "action": "click",
                        "x": 100,
                        "y": 100
                    }),
                ),
                2 => (
                    "guest_send_keys",
                    json!({
                        "machine": "cua-burst-vm",
                        "keys": ["enter"]
                    }),
                ),
                3 => (
                    "guest_ui_tree",
                    json!({
                        "machine": "cua-burst-vm"
                    }),
                ),
                _ => (
                    "guest_act",
                    json!({
                        "machine": "cua-burst-vm",
                        "steps": [{ "action": "click", "x": 50, "y": 50 }],
                        "include_screenshot": false
                    }),
                ),
            };
            let (status, body) = call_mcp(
                &h.router,
                &h.token_secret,
                "application/json",
                json!({
                    "jsonrpc": "2.0",
                    "id": 100 + i,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "step {i} ({tool}): {body}");
            assert_ne!(
                body["result"]["isError"],
                json!(true),
                "step {i} ({tool}) unexpectedly errored (must not 429): {body}"
            );
        }

        // 2. Abuse flood (>300 guest_input burst) MUST still enforce 429.
        let mut saw_429 = false;
        for i in 0..320u32 {
            let (_s, body) = call_mcp(
                &h.router,
                &h.token_secret,
                "application/json",
                json!({
                    "jsonrpc": "2.0",
                    "id": 500 + i,
                    "method": "tools/call",
                    "params": {
                        "name": "guest_mouse",
                        "arguments": {
                            "machine": "cua-burst-vm",
                            "action": "move",
                            "x": 10,
                            "y": 10
                        }
                    }
                }),
            )
            .await;
            if body["result"]["isError"] == json!(true)
                && body
                    .to_string()
                    .contains("Too many guest interaction requests")
            {
                saw_429 = true;
                break;
            }
        }
        assert!(
            saw_429,
            "excessive CUA abuse burst (>300) must still trigger 429 rate limiting"
        );

        // 3. `clone_machine` MUST be bucketed under `machine_create` (40/60s), not unthrottled.
        //    (1 create_machine already consumed 1 token, so <= 40 clone attempts must hit 429.)
        let mut clone_rate_limited = false;
        for i in 0..45u32 {
            let (_s, body) = call_mcp(
                &h.router,
                &h.token_secret,
                "application/json",
                json!({
                    "jsonrpc": "2.0",
                    "id": 900 + i,
                    "method": "tools/call",
                    "params": {
                        "name": "clone_machine",
                        "arguments": {
                            "machine": "cua-burst-vm",
                            "name": format!("clone-rl-{i}"),
                            "wait": false
                        }
                    }
                }),
            )
            .await;
            if body["result"]["isError"] == json!(true)
                && body
                    .to_string()
                    .contains("Too many machine creation requests")
            {
                clone_rate_limited = true;
                break;
            }
        }
        assert!(
            clone_rate_limited,
            "clone_machine through /mcp must enforce machine_create rate limit"
        );

        // 4. Unauthenticated requests still trip 429 after 10 failures.
        let mut saw_auth_429 = false;
        for _ in 0..12 {
            let (status, _) = call_mcp(
                &h.router,
                "lab_deadbeef_invalid_token_secret",
                "application/json",
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            )
            .await;
            if status == StatusCode::TOO_MANY_REQUESTS {
                saw_auth_429 = true;
                break;
            }
        }
        assert!(
            saw_auth_429,
            "unauthenticated /mcp failures must still trip 429"
        );
    }

    #[tokio::test]
    async fn mcp_sse_enforces_sse_concurrency_and_cancels_on_shutdown_and_revocation() {
        let h = build_mcp_harness(None).await;

        // 1. Exhaust `sse_concurrency` permits -> POST /mcp in SSE mode must return 503.
        let total_permits = h.state.sse_concurrency.available_permits();
        let held = h
            .state
            .sse_concurrency
            .clone()
            .acquire_many_owned(total_permits as u32)
            .await
            .unwrap();

        let (status, body) = call_mcp(
            &h.router,
            &h.token_secret,
            "text/event-stream, application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "list_machines",
                    "arguments": {},
                    "_meta": { "progressToken": "p1" }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        drop(held);

        // 2. With permits available, SSE stream holds a permit until dropped and cancels cleanly
        //    when `state.shutdown` fires or user is revoked (verified via `tracker.wait()`).
        let req = Request::post("/mcp")
            .header(header::HOST, "testlab.example.com")
            .header(header::AUTHORIZATION, format!("Bearer {}", h.token_secret))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "list_machines",
                        "arguments": {},
                        "_meta": { "progressToken": "p2" }
                    }
                })
                .to_string(),
            ))
            .unwrap();
        let resp = h.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            h.state.sse_concurrency.available_permits(),
            total_permits - 1,
            "SSE response must hold an sse_concurrency permit until body is drained/dropped"
        );
        // Drain body and confirm permit returns cleanly.
        let _bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            h.state.sse_concurrency.available_permits(),
            total_permits,
            "sse_concurrency permit must be released once SSE stream finishes"
        );

        // 3. Revocation broadcast terminates `watch_mcp_revoked` promptly.
        let rev_rx = h.state.session_revocations.subscribe();
        let watch = tokio::spawn(super::watch_mcp_revoked(
            h.state.db.clone(),
            rev_rx,
            h.user_id,
            None,
        ));
        h.state.session_revocations.revoke_user(h.user_id);
        tokio::time::timeout(Duration::from_secs(2), watch)
            .await
            .expect("watch_mcp_revoked must resolve immediately on user revocation")
            .unwrap();

        // 4. TaskTracker drains cleanly on shutdown.
        h.state.shutdown.cancel();
        h.state.tracker.close();
        tokio::time::timeout(Duration::from_secs(2), h.state.tracker.wait())
            .await
            .expect("MCP SSE tracked tasks must drain promptly on shutdown");
    }

    #[tokio::test]
    async fn mcp_fails_closed_on_invalid_machine_prefix() {
        let h = build_mcp_harness(None).await;
        // Inject a whitespace-only machine_prefix directly into the DB row so `McpConfig::new`
        // returns Err and we verify the endpoint fails closed (403) instead of falling back to
        // an unrestricted default config.
        let (tok, bad_secret) = db::create_token(
            &h.state.db,
            h.user_id,
            "corrupt-prefix-token",
            &[TokenScope::Read],
            Some("   "),
            None,
        )
        .await
        .unwrap();
        let _ = TokenClaims {
            id: tok.id,
            name: tok.name,
            token_prefix: tok.token_prefix,
            scopes: tok.scopes,
            machine_prefix: tok.machine_prefix,
            allowed_secret_refs: tok.allowed_secret_refs,
        };
        let (status, body) = call_mcp(
            &h.router,
            &bad_secret,
            "application/json",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "invalid McpConfig::new must fail closed with 403, got: {body}"
        );
    }

    #[tokio::test]
    async fn mcp_router_cache_initializes_once_without_state_cycle() {
        let h = build_mcp_harness(None).await;
        let cache = super::McpRouterCache::default();
        assert!(cache.0.get().is_none());
        let _r1 = cache.get_or_init(&h.state);
        assert!(cache.0.get().is_some());
        let ptr1 = std::ptr::from_ref(cache.0.get().unwrap());
        let _r2 = cache.get_or_init(&h.state);
        let ptr2 = std::ptr::from_ref(cache.0.get().unwrap());
        assert_eq!(ptr1, ptr2, "cached router must not be rebuilt across calls");
    }

    #[tokio::test]
    async fn mcp_guest_exec_is_scoped_per_machine_and_valid_bearer_bypasses_ip_lockout() {
        let h = build_mcp_harness(None).await;

        // 1. Exhaust `auth_failures` on the shared IP with 10 invalid/missing Bearer attempts.
        for _ in 0..10 {
            let (status, _) = call_mcp(
                &h.router,
                "lab_deadbeef_short",
                "application/json",
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        // Attempt 11 with a malformed token is hard-blocked with 429.
        let (blocked_status, _) = call_mcp(
            &h.router,
            "lab_deadbeef_short",
            "application/json",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .await;
        assert_eq!(blocked_status, StatusCode::TOO_MANY_REQUESTS);

        // A valid `lab_...` Bearer token from the exact same locked-out IP MUST still succeed.
        let (ok_status, ok_body) = call_mcp(
            &h.router,
            &h.token_secret,
            "application/json",
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
        )
        .await;
        assert_eq!(
            ok_status,
            StatusCode::OK,
            "valid Bearer API token must bypass unrelated IP auth_failures lockout: {ok_body}"
        );

        // 2. `guest_exec` rate limit (120/60s) is isolated per (actor, machine): exhausting
        //    machine A never throttles machine B sharing the same API token.
        let (_, m1) = call_mcp(
            &h.router,
            &h.token_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "create_machine",
                    "arguments": {
                        "name": "exec-m1",
                        "os_variant": "ubuntu-24.04-server",
                        "wait": true,
                        "take_clean_snapshot": false
                    }
                }
            }),
        )
        .await;
        assert!(m1["result"].get("isError").is_none(), "{m1}");
        let (_, m2) = call_mcp(
            &h.router,
            &h.token_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "create_machine",
                    "arguments": {
                        "name": "exec-m2",
                        "os_variant": "ubuntu-24.04-server",
                        "wait": true,
                        "take_clean_snapshot": false
                    }
                }
            }),
        )
        .await;
        assert!(m2["result"].get("isError").is_none(), "{m2}");

        let mut hit_429_on_m1 = false;
        for i in 0..125u32 {
            let (_s, body) = call_mcp(
                &h.router,
                &h.token_secret,
                "application/json",
                json!({
                    "jsonrpc": "2.0",
                    "id": 100 + i,
                    "method": "tools/call",
                    "params": {
                        "name": "guest_exec",
                        "arguments": { "machine": "exec-m1", "command": "true" }
                    }
                }),
            )
            .await;
            if body["result"]["isError"] == json!(true)
                && body.to_string().contains("Too many guest command requests")
            {
                hit_429_on_m1 = true;
                break;
            }
        }
        assert!(hit_429_on_m1, "exec-m1 should hit 429 after 120 calls");

        // Machine B with the exact same API token must NOT be rate-limited!
        let (_s, m2_exec) = call_mcp(
            &h.router,
            &h.token_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 500,
                "method": "tools/call",
                "params": {
                    "name": "guest_exec",
                    "arguments": { "machine": "exec-m2", "command": "true" }
                }
            }),
        )
        .await;
        assert!(
            m2_exec["result"].get("isError").is_none(),
            "exec-m2 must not be throttled by exec-m1's guest_exec bucket: {m2_exec}"
        );
    }
}
