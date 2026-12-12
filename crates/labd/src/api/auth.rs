//! HTTP handlers for built-in invite-only `local` human auth, TOTP 2FA, invites, password
//! resets, user offboarding, and Phase 5 generic OIDC + PKCE login/callback.
//!
//! Secret-bearing JSON bodies (passwords, TOTP codes, bootstrap/invite/reset tokens) are parsed
//! strictly via [`parse_body_no_echo`] so validation errors never echo credentials back to callers.

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use lab_core::{
    AcceptInviteRequest, ApiError, AuthSessionInfo, AuthStatusResponse, BootstrapRequest,
    ChangePasswordRequest, CreateInviteRequest, CreateInviteResponse, InvitePurpose, LabError,
    LoginRequest, LoginResponse, ResetPasswordRequest, Role, SetUserDisabledRequest,
    TotpConfirmRequest, TotpConfirmResponse, TotpDisableRequest, TotpSetupResponse,
    TotpVerifyRequest, UserInvite, UserSecurityStatus,
};
use serde::Deserialize;
use time::{Duration, OffsetDateTime};
use utoipa::IntoParams;
use uuid::Uuid;

use crate::api::packs::parse_body_no_echo;
use crate::auth::CurrentUser;
use crate::auth_local::{
    self, build_clear_session_cookie, build_otpauth_uri, build_session_set_cookie,
    generate_recovery_codes, generate_totp_secret_base32, hash_password, hash_recovery_code,
    normalize_email, open_totp_secret, seal_totp_secret, validate_password, verify_password,
    verify_totp_code,
};
use crate::db;
use crate::error::{ApiJson, ApiPath, ApiQuery, AppResult};
use crate::ratelimit::resolve_client_ip;
use crate::state::AppState;

/// Default invite/password-reset lifetime in hours (72h = 3 days).
const DEFAULT_INVITE_HOURS: u32 = 72;
/// Maximum allowed invite lifetime in hours (30 days).
const MAX_INVITE_HOURS: u32 = 720;

/// Pre-computed dummy Argon2id hash verified on unknown emails to narrow timing differences.
const DUMMY_ARGON2_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn rate_limited_response(retry_after_secs: u64, message: &str) -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(ApiError {
            code: "rate_limited".into(),
            message: message.into(),
            hint: Some(format!("Try again in {retry_after_secs} seconds.")),
            field: None,
        }),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

fn require_local_auth_enabled(st: &AppState) -> Result<(), LabError> {
    if !st.config.auth.local.enabled {
        return Err(LabError::forbidden(
            "Local password authentication is disabled on this server",
            Some("Sign in with your configured identity provider instead."),
        ));
    }
    Ok(())
}

fn session_ttl(st: &AppState) -> Duration {
    Duration::hours(st.config.auth.local.session_ttl_hours as i64)
}

fn client_ip(st: &AppState, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    resolve_client_ip(
        peer,
        headers,
        &st.trusted_proxies,
        st.config.auth.cloudflare_access.is_some(),
    )
}

fn format_invite_fragment_url(
    public_origin: Option<&str>,
    purpose: InvitePurpose,
    raw_token: &str,
) -> String {
    let route = match purpose {
        InvitePurpose::Invite => "/invite",
        InvitePurpose::PasswordReset => "/reset-password",
    };
    match public_origin {
        Some(origin) => format!("{}{route}#token={raw_token}", origin.trim_end_matches('/')),
        None => format!("{route}#token={raw_token}"),
    }
}

async fn finish_session_login(st: &AppState, user: lab_core::User) -> AppResult<Response> {
    let ttl = session_ttl(st);
    let (_session, raw_token) = db::create_session(&st.db, user.id, ttl).await?;
    let set_cookie = build_session_set_cookie(
        &raw_token,
        ttl.whole_seconds(),
        st.config.auth.local.allow_insecure_lan_cookie,
    )?;
    let mut resp = (
        StatusCode::OK,
        ApiJson(LoginResponse {
            user: Some(user),
            totp_required: false,
            challenge_token: None,
        }),
    )
        .into_response();
    resp.headers_mut().append(header::SET_COOKIE, set_cookie);
    Ok(resp)
}

// ===========================================================================
// Public auth endpoints (mounted outside `require_user`)
// ===========================================================================

/// Report configured authentication methods and whether first-boot admin bootstrap is needed.
#[utoipa::path(get, path = "/api/auth/status", tag = "auth",
    responses((status = 200, body = AuthStatusResponse)))]
pub async fn auth_status(State(st): State<AppState>) -> AppResult<ApiJson<AuthStatusResponse>> {
    let mut modes = Vec::new();
    if st.config.dev_user.is_some() {
        modes.push("dev".into());
    }
    if st.config.auth.local.enabled {
        modes.push("local".into());
    }
    if st.oidc.is_some() {
        modes.push("oidc".into());
    }
    if st.config.auth.cloudflare_access.is_some() {
        modes.push("cloudflare_access".into());
    }
    let user_count = db::count_users(&st.db).await?;
    Ok(ApiJson(AuthStatusResponse {
        modes,
        local_enabled: st.config.auth.local.enabled,
        oidc_enabled: st.oidc.is_some(),
        oidc_provider_name: st.oidc.as_ref().map(|o| o.provider_name().to_owned()),
        cloudflare_access_enabled: st.config.auth.cloudflare_access.is_some(),
        bootstrap_required: st.config.auth.local.enabled && user_count == 0,
        allow_insecure_lan_cookie: st.config.auth.local.allow_insecure_lan_cookie,
    }))
}

/// Exchange the one-time startup bootstrap token (delivered via `#token=...` fragment) to create
/// the initial local admin account and sign in.
#[utoipa::path(post, path = "/api/auth/bootstrap", tag = "auth",
    request_body = BootstrapRequest,
    responses(
        (status = 200, body = LoginResponse),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
        (status = 409, body = ApiError),
    ))]
pub async fn bootstrap(
    State(st): State<AppState>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    require_local_auth_enabled(&st)?;
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = client_ip(&st, peer, &headers);
    if let Some(retry) = st.ratelimit.login_ip.is_limited(&ip) {
        return Ok(rate_limited_response(
            retry,
            "Too many authentication attempts",
        ));
    }

    let req: BootstrapRequest = parse_body_no_echo(&body)?;
    let email = normalize_email(&req.email)?;
    validate_password(&req.password)?;

    if db::count_users(&st.db).await? > 0 {
        return Err(LabError::conflict(
            "Bootstrap has already been completed",
            Some("Sign in with an existing account or ask an admin for an invite link."),
        )
        .into());
    }
    if !st.local_auth.consume_bootstrap_token(&req.token) {
        let _ = st.ratelimit.login_ip.check(&ip);
        return Err(
            LabError::unauthenticated("Invalid, expired, or already-used bootstrap token").into(),
        );
    }

    let pw_hash = hash_password(req.password).await?;
    let display_name = req.display_name.unwrap_or_default();
    let user =
        db::create_local_user(&st.db, &email, &display_name, Role::Admin, &pw_hash, true).await?;
    db::audit(
        &st.db,
        Some(&user),
        "auth.bootstrap",
        "user",
        Some(user.id.to_string()),
        serde_json::json!({ "login": user.login }),
    )
    .await?;
    if let Err(e) = crate::reconciler::reconcile_once(&st).await {
        tracing::warn!(error = %e, "initial reconcile after bootstrap failed");
    }
    finish_session_login(&st, user).await
}

/// Sign in with email and password. If TOTP 2FA is enabled on the account, returns a short-lived
/// pre-2FA `challenge_token` (no session cookie is set until `/api/auth/totp/verify` succeeds).
#[utoipa::path(post, path = "/api/auth/login", tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, body = LoginResponse),
        (status = 401, body = ApiError),
        (status = 429, body = ApiError),
    ))]
pub async fn login(
    State(st): State<AppState>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    require_local_auth_enabled(&st)?;
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = client_ip(&st, peer, &headers);
    if let Some(retry) = st.ratelimit.login_ip.is_limited(&ip) {
        return Ok(rate_limited_response(
            retry,
            "Too many login attempts from this address",
        ));
    }

    let req: LoginRequest = parse_body_no_echo(&body)?;
    let email = req.email.trim().to_lowercase();
    if email.is_empty() || req.password.is_empty() {
        return Err(LabError::unauthenticated("Invalid email or password").into());
    }
    if let Some(retry) = st.ratelimit.login_account.is_limited(&email) {
        return Ok(rate_limited_response(
            retry,
            "Too many failed login attempts for this account",
        ));
    }

    let record = db::get_user_auth_record_by_login(&st.db, &email).await?;
    let Some(record) = record else {
        let _ = verify_password(req.password, DUMMY_ARGON2_HASH.to_owned()).await;
        let _ = st.ratelimit.login_ip.check(&ip);
        let _ = st.ratelimit.login_account.check(&email);
        return Err(LabError::unauthenticated("Invalid email or password").into());
    };

    let Some(pw_hash) = record.password_hash else {
        let _ = verify_password(req.password, DUMMY_ARGON2_HASH.to_owned()).await;
        let _ = st.ratelimit.login_ip.check(&ip);
        let _ = st.ratelimit.login_account.check(&email);
        return Err(LabError::unauthenticated("Invalid email or password").into());
    };

    if !verify_password(req.password, pw_hash).await? {
        let _ = st.ratelimit.login_ip.check(&ip);
        let _ = st.ratelimit.login_account.check(&email);
        return Err(LabError::unauthenticated("Invalid email or password").into());
    }

    // Only disclose disabled status after verifying the password so unauthenticated callers
    // cannot enumerate disabled accounts.
    if record.disabled_at.is_some() {
        return Err(LabError::forbidden(
            "This account has been disabled",
            Some("Contact your Testlab administrator."),
        )
        .into());
    }

    st.ratelimit.login_account.reset(&email);

    // If TOTP 2FA is enabled, issue a separate pre-2FA challenge token (NO session cookie yet).
    if record.totp_secret_sealed.is_some() {
        let challenge = st.local_auth.issue_pre_auth_challenge(record.user.id);
        return Ok((
            StatusCode::OK,
            ApiJson(LoginResponse {
                user: None,
                totp_required: true,
                challenge_token: Some(challenge),
            }),
        )
            .into_response());
    }

    db::audit(
        &st.db,
        Some(&record.user),
        "auth.login",
        "user",
        Some(record.user.id.to_string()),
        serde_json::json!({ "method": "password" }),
    )
    .await?;
    finish_session_login(&st, record.user).await
}

/// Complete a 2FA login using a pre-2FA `challenge_token` and either a 6-digit RFC 6238 TOTP code
/// (with replay protection via `users.totp_last_step`) or a single-use recovery code.
#[utoipa::path(post, path = "/api/auth/totp/verify", tag = "auth",
    request_body = TotpVerifyRequest,
    responses(
        (status = 200, body = LoginResponse),
        (status = 401, body = ApiError),
        (status = 429, body = ApiError),
    ))]
pub async fn verify_totp(
    State(st): State<AppState>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    require_local_auth_enabled(&st)?;
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = client_ip(&st, peer, &headers);
    if let Some(retry) = st.ratelimit.totp_ip.is_limited(&ip) {
        return Ok(rate_limited_response(
            retry,
            "Too many 2FA verification attempts from this address",
        ));
    }

    let req: TotpVerifyRequest = parse_body_no_echo(&body)?;
    let Some(user_id) = st
        .local_auth
        .lookup_pre_auth_challenge(&req.challenge_token)
    else {
        let _ = st.ratelimit.totp_ip.check(&ip);
        return Err(LabError::unauthenticated(
            "Your sign-in challenge expired or is invalid; sign in again.",
        )
        .into());
    };

    let acct_key = user_id.to_string();
    if let Some(retry) = st.ratelimit.totp_account.is_limited(&acct_key) {
        // Lockout invalidates the active challenge so the attacker must restart later.
        let _ = st
            .local_auth
            .consume_pre_auth_challenge(&req.challenge_token);
        return Ok(rate_limited_response(
            retry,
            "Too many failed 2FA attempts; this account is temporarily locked",
        ));
    }

    let Some(record) = db::get_user_auth_record(&st.db, user_id).await? else {
        return Err(LabError::unauthenticated("Invalid sign-in challenge").into());
    };
    if record.disabled_at.is_some() {
        let _ = st
            .local_auth
            .consume_pre_auth_challenge(&req.challenge_token);
        return Err(LabError::forbidden(
            "This account has been disabled",
            Some("Contact your Testlab administrator."),
        )
        .into());
    }
    let Some(sealed_secret) = record.totp_secret_sealed.as_deref() else {
        return Err(LabError::unauthenticated("2FA is not enabled for this account").into());
    };

    let secret_b32 = open_totp_secret(&st.secrets, user_id, sealed_secret)?;
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();

    let mut method = "totp";
    let ok = if let Some(step) = verify_totp_code(&secret_b32, &req.code, now_unix) {
        // Replay protection: atomically reject any TOTP step <= totp_last_step.
        db::advance_totp_last_step(&st.db, user_id, step).await?
    } else {
        let rec_hash = hash_recovery_code(&req.code);
        let used = db::consume_recovery_code(&st.db, user_id, &rec_hash).await?;
        if used {
            method = "recovery_code";
        }
        used
    };

    if !ok {
        let _ = st.ratelimit.totp_ip.check(&ip);
        if let Err(retry) = st.ratelimit.totp_account.check(&acct_key) {
            let _ = st
                .local_auth
                .consume_pre_auth_challenge(&req.challenge_token);
            return Ok(rate_limited_response(
                retry,
                "Too many failed 2FA attempts; this account is temporarily locked",
            ));
        }
        return Err(LabError::unauthenticated("Invalid or already-used 2FA code").into());
    }

    // Consume challenge token atomically (single-use).
    if st
        .local_auth
        .consume_pre_auth_challenge(&req.challenge_token)
        .is_none()
    {
        return Err(LabError::unauthenticated(
            "Sign-in challenge was already used; sign in again.",
        )
        .into());
    }
    st.ratelimit.totp_account.reset(&acct_key);

    db::audit(
        &st.db,
        Some(&record.user),
        "auth.login",
        "user",
        Some(record.user.id.to_string()),
        serde_json::json!({ "method": method }),
    )
    .await?;
    finish_session_login(&st, record.user).await
}

/// Accept a single-use admin invite token via POST JSON body, create the account, and sign in.
#[utoipa::path(post, path = "/api/auth/invites/accept", tag = "auth",
    request_body = AcceptInviteRequest,
    responses(
        (status = 200, body = LoginResponse),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
        (status = 409, body = ApiError),
    ))]
pub async fn accept_invite(
    State(st): State<AppState>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    require_local_auth_enabled(&st)?;
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = client_ip(&st, peer, &headers);
    if let Some(retry) = st.ratelimit.login_ip.is_limited(&ip) {
        return Ok(rate_limited_response(
            retry,
            "Too many invite attempts from this address",
        ));
    }

    let req: AcceptInviteRequest = parse_body_no_echo(&body)?;
    validate_password(&req.password)?;

    let Some(invite) = db::consume_invite(&st.db, &req.token, InvitePurpose::Invite).await? else {
        let _ = st.ratelimit.login_ip.check(&ip);
        return Err(
            LabError::unauthenticated("Invalid, expired, or already-used invite token").into(),
        );
    };

    let pw_hash = hash_password(req.password).await?;
    let display = req.display_name.unwrap_or_default();
    let user = db::create_local_user(
        &st.db,
        &invite.email,
        &display,
        invite.role,
        &pw_hash,
        false,
    )
    .await?;

    db::audit(
        &st.db,
        Some(&user),
        "auth.invite_accept",
        "user",
        Some(user.id.to_string()),
        serde_json::json!({ "login": user.login, "invite_id": invite.id, "role": user.role }),
    )
    .await?;
    finish_session_login(&st, user).await
}

/// Redeem a single-use password-reset token via POST JSON body, update the password, and revoke
/// all existing sessions (including active SSE streams and console tunnels).
#[utoipa::path(post, path = "/api/auth/password-reset/confirm", tag = "auth",
    request_body = ResetPasswordRequest,
    responses(
        (status = 204, description = "Password reset complete"),
        (status = 400, body = ApiError),
        (status = 401, body = ApiError),
    ))]
pub async fn confirm_password_reset(
    State(st): State<AppState>,
    extensions: axum::http::Extensions,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    require_local_auth_enabled(&st)?;
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = client_ip(&st, peer, &headers);
    if let Some(retry) = st.ratelimit.login_ip.is_limited(&ip) {
        return Ok(rate_limited_response(
            retry,
            "Too many password reset attempts from this address",
        ));
    }

    let req: ResetPasswordRequest = parse_body_no_echo(&body)?;
    validate_password(&req.new_password)?;

    let Some(invite) = db::consume_invite(&st.db, &req.token, InvitePurpose::PasswordReset).await?
    else {
        let _ = st.ratelimit.login_ip.check(&ip);
        return Err(LabError::unauthenticated(
            "Invalid, expired, or already-used password reset token",
        )
        .into());
    };

    let Some(record) = db::get_user_auth_record_by_login(&st.db, &invite.email).await? else {
        return Err(LabError::not_found("That account").into());
    };
    if record.disabled_at.is_some() {
        return Err(LabError::forbidden(
            "This account has been disabled",
            Some("Contact your Testlab administrator."),
        )
        .into());
    }

    let pw_hash = hash_password(req.new_password).await?;
    db::set_user_password_hash(&st.db, record.user.id, &pw_hash).await?;
    db::revoke_sessions_for_user(&st.db, record.user.id).await?;
    st.session_revocations.revoke_user(record.user.id);
    st.ratelimit.login_account.reset(&record.user.login);

    db::audit(
        &st.db,
        Some(&record.user),
        "auth.password_reset",
        "user",
        Some(record.user.id.to_string()),
        serde_json::json!({ "login": record.user.login, "invite_id": invite.id }),
    )
    .await?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

// ===========================================================================
// Phase 5 OIDC + PKCE endpoints (mounted outside `require_user`)
// ===========================================================================

/// Redirect browser to the configured OIDC provider with PKCE S256, `state`, and `nonce`.
#[utoipa::path(get, path = "/api/auth/oidc/login", tag = "auth",
    responses(
        (status = 302, description = "Redirect to OIDC identity provider"),
        (status = 404, body = ApiError, description = "OIDC is not configured"),
    ))]
pub async fn oidc_login(State(st): State<AppState>) -> AppResult<Response> {
    let Some(oidc) = st.oidc.as_ref() else {
        return Err(LabError::not_found("OIDC authentication").into());
    };
    let (auth_url, set_cookie) = oidc.begin_login().await?;
    let mut resp = Redirect::temporary(&auth_url).into_response();
    resp.headers_mut().append(header::SET_COOKIE, set_cookie);
    Ok(resp)
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OidcCallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// Complete OIDC Authorization Code + PKCE callback, verify ID token, establish a DB-backed
/// session cookie, and redirect to `/`.
#[utoipa::path(get, path = "/api/auth/oidc/callback", tag = "auth",
    params(OidcCallbackQuery),
    responses(
        (status = 302, description = "Authenticated; session cookie set and redirecting to /"),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError),
    ))]
pub async fn oidc_callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    ApiQuery(q): ApiQuery<OidcCallbackQuery>,
) -> AppResult<Response> {
    let Some(oidc) = st.oidc.as_ref() else {
        return Err(LabError::not_found("OIDC authentication").into());
    };
    if let Some(err) = q.error.as_deref() {
        tracing::warn!(oidc_error = err, "OIDC provider returned error on callback");
        return Err(LabError::unauthenticated("OIDC sign-in was cancelled or denied").into());
    }
    let (Some(code), Some(state)) = (q.code.as_deref(), q.state.as_deref()) else {
        return Err(LabError::invalid(
            "Missing OIDC callback parameters",
            Some("Start sign-in again from the login page."),
        )
        .into());
    };

    let resolved = oidc.complete_callback(&headers, code, state).await?;

    let user = if oidc.auto_provision() {
        let (u, created) = db::upsert_user(
            &st.db,
            &resolved.identity.login,
            &resolved.identity.display_name,
        )
        .await?;
        if created && u.role == Role::Admin {
            tracing::info!(login = %u.login, "first OIDC user signed in; made admin");
            if let Err(e) = crate::reconciler::reconcile_once(&st).await {
                tracing::warn!(error = %e, "initial reconcile after OIDC admin failed");
            }
        }
        u
    } else {
        db::get_user_by_login(&st.db, &resolved.identity.login)
            .await?
            .ok_or_else(|| {
                LabError::forbidden(
                    "Your account is not provisioned on this Testlab instance",
                    Some("Ask an administrator to invite or provision your account."),
                )
            })?
    };

    if db::is_user_disabled(&st.db, user.id).await? {
        return Err(LabError::forbidden(
            "This account has been disabled",
            Some("Contact your Testlab administrator."),
        )
        .into());
    }

    let ttl = session_ttl(&st);
    let (_session, raw_token) = db::create_session(&st.db, user.id, ttl).await?;
    let set_session = build_session_set_cookie(
        &raw_token,
        ttl.whole_seconds(),
        st.config.auth.local.allow_insecure_lan_cookie,
    )?;
    let clear_oidc = oidc.clear_binding_cookie()?;

    db::audit(
        &st.db,
        Some(&user),
        "auth.oidc_login",
        "user",
        Some(user.id.to_string()),
        serde_json::json!({
            "login": user.login,
            "provider": oidc.provider_name(),
            "subject": resolved.subject,
        }),
    )
    .await?;

    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut().append(header::SET_COOKIE, set_session);
    resp.headers_mut().append(header::SET_COOKIE, clear_oidc);
    Ok(resp)
}

// ===========================================================================
// Protected human-session endpoints (mounted inside `require_user`)
// ===========================================================================

/// Sign out of the current browser session, immediately terminating its active SSE/console streams.
#[utoipa::path(post, path = "/api/auth/logout", tag = "auth",
    responses((status = 204, description = "Signed out")))]
pub async fn logout(State(st): State<AppState>, user: CurrentUser) -> AppResult<Response> {
    user.require_human_session()?;
    if let Some(sid) = user.session_id() {
        db::revoke_session(&st.db, sid).await?;
        st.session_revocations.revoke_session(sid);
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "auth.logout",
        "user",
        Some(user.0.id.to_string()),
        user.audit_detail(serde_json::json!({ "login": user.0.login })),
    )
    .await?;
    let clear = build_clear_session_cookie(st.config.auth.local.allow_insecure_lan_cookie)?;
    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp.headers_mut().append(header::SET_COOKIE, clear);
    Ok(resp)
}

/// List active browser sessions for the signed-in user.
#[utoipa::path(get, path = "/api/auth/sessions", tag = "auth",
    responses((status = 200, body = Vec<AuthSessionInfo>)))]
pub async fn list_sessions(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<AuthSessionInfo>>> {
    user.require_human_session()?;
    let current_sid = user.session_id();
    let sessions = db::list_active_sessions_for_user(&st.db, user.0.id).await?;
    Ok(ApiJson(
        sessions
            .into_iter()
            .map(|s| AuthSessionInfo {
                id: s.id,
                created_at: s.created_at,
                expires_at: s.expires_at,
                last_seen_at: s.last_seen_at,
                current: current_sid == Some(s.id),
            })
            .collect(),
    ))
}

/// Revoke a specific session (own session, or any user's session for admins) and immediately tear
/// down its open SSE/console connections.
#[utoipa::path(delete, path = "/api/auth/sessions/{id}", tag = "auth",
    params(("id" = Uuid, Path, description = "Session id")),
    responses((status = 204), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn revoke_session(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    let Some(session) = db::get_session(&st.db, id).await? else {
        return Err(LabError::not_found("That session").into());
    };
    if session.user_id != user.0.id && !user.is_admin() {
        return Err(LabError::forbidden("You can only revoke your own sessions", None).into());
    }
    db::revoke_session(&st.db, id).await?;
    st.session_revocations.revoke_session(id);
    db::audit(
        &st.db,
        Some(&user.0),
        "auth.session_revoke",
        "user",
        Some(session.user_id.to_string()),
        user.audit_detail(serde_json::json!({ "session_id": id })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Security status (password configured, TOTP enabled, remaining recovery codes) for the current user.
#[utoipa::path(get, path = "/api/auth/me/security", tag = "auth",
    responses((status = 200, body = UserSecurityStatus)))]
pub async fn me_security(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<UserSecurityStatus>> {
    user.require_human_session()?;
    let record = db::get_user_auth_record(&st.db, user.0.id)
        .await?
        .ok_or_else(|| LabError::not_found("Your user record"))?;
    let remaining = db::count_remaining_recovery_codes(&st.db, user.0.id).await?;
    Ok(ApiJson(UserSecurityStatus {
        user_id: user.0.id,
        has_password: record.password_hash.is_some(),
        totp_enabled: record.totp_secret_sealed.is_some(),
        recovery_codes_remaining: remaining,
        disabled_at: record.disabled_at,
    }))
}

/// Change the current user's password and revoke all other sessions (actively closing their
/// SSE streams and console tunnels).
#[utoipa::path(post, path = "/api/auth/password", tag = "auth",
    request_body = ChangePasswordRequest,
    responses((status = 204), (status = 400, body = ApiError), (status = 401, body = ApiError)))]
pub async fn change_password(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<Response> {
    user.require_human_session()?;
    require_local_auth_enabled(&st)?;
    let account_key = user.0.login.trim().to_lowercase();
    if let Some(retry) = st.ratelimit.login_account.is_limited(&account_key) {
        return Ok(rate_limited_response(
            retry,
            "Too many failed password attempts for this account",
        ));
    }
    let req: ChangePasswordRequest = parse_body_no_echo(&body)?;
    validate_password(&req.new_password)?;

    let record = db::get_user_auth_record(&st.db, user.0.id)
        .await?
        .ok_or_else(|| LabError::not_found("Your user record"))?;
    let Some(existing_hash) = record.password_hash else {
        return Err(LabError::invalid(
            "This account does not have a local password set",
            Some("Ask an admin to issue a password reset link."),
        )
        .into());
    };
    if !verify_password(req.current_password, existing_hash).await? {
        let _ = st.ratelimit.login_account.check(&account_key);
        return Err(LabError::unauthenticated("Current password is incorrect").into());
    }

    let new_hash = hash_password(req.new_password).await?;
    db::set_user_password_hash(&st.db, user.0.id, &new_hash).await?;
    let keep = user.session_id();
    db::revoke_other_sessions_for_user(&st.db, user.0.id, keep).await?;
    st.session_revocations
        .revoke_other_sessions(user.0.id, keep);

    db::audit(
        &st.db,
        Some(&user.0),
        "auth.password_change",
        "user",
        Some(user.0.id.to_string()),
        user.audit_detail(serde_json::json!({ "login": user.0.login })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Start TOTP 2FA enrollment: returns a fresh Base32 secret and `otpauth://` URI for client-side
/// QR rendering. Not active until confirmed via `POST /api/auth/totp/confirm`.
#[utoipa::path(post, path = "/api/auth/totp/setup", tag = "auth",
    responses((status = 200, body = TotpSetupResponse), (status = 409, body = ApiError)))]
pub async fn totp_setup(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<TotpSetupResponse>> {
    user.require_human_session()?;
    require_local_auth_enabled(&st)?;
    let record = db::get_user_auth_record(&st.db, user.0.id)
        .await?
        .ok_or_else(|| LabError::not_found("Your user record"))?;
    if record.totp_secret_sealed.is_some() {
        return Err(LabError::conflict(
            "TOTP 2FA is already enabled on this account",
            Some("Disable your existing authenticator before enrolling a new one."),
        )
        .into());
    }
    let secret = generate_totp_secret_base32();
    let otpauth_uri = build_otpauth_uri(&st.config.auth.local.totp_issuer, &user.0.login, &secret);
    st.local_auth.set_pending_totp(user.0.id, secret.clone());
    Ok(ApiJson(TotpSetupResponse {
        secret_base32: secret,
        otpauth_uri,
    }))
}

/// Confirm TOTP 2FA enrollment by submitting a live 6-digit code. Seals the secret into
/// `users.totp_secret_sealed`, generates 10 single-use recovery codes, and revokes other sessions.
#[utoipa::path(post, path = "/api/auth/totp/confirm", tag = "auth",
    request_body = TotpConfirmRequest,
    responses((status = 200, body = TotpConfirmResponse), (status = 400, body = ApiError)))]
pub async fn totp_confirm(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<ApiJson<TotpConfirmResponse>> {
    user.require_human_session()?;
    require_local_auth_enabled(&st)?;
    let req: TotpConfirmRequest = parse_body_no_echo(&body)?;
    let Some(secret_b32) = st.local_auth.get_pending_totp(user.0.id) else {
        return Err(LabError::invalid(
            "No pending TOTP enrollment found",
            Some("Call POST /api/auth/totp/setup first."),
        )
        .into());
    };
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    let Some(step) = verify_totp_code(&secret_b32, &req.code, now_unix) else {
        return Err(LabError::invalid(
            "That 6-digit authenticator code did not match",
            Some("Check your device clock and try the current code."),
        )
        .into());
    };

    let sealed = seal_totp_secret(&st.secrets, user.0.id, &secret_b32)?;
    let (recovery_codes, recovery_hashes) = generate_recovery_codes();
    db::enable_user_totp_tx(&st.db, user.0.id, &sealed, step, &recovery_hashes).await?;
    st.local_auth.clear_pending_totp(user.0.id);

    let keep = user.session_id();
    db::revoke_other_sessions_for_user(&st.db, user.0.id, keep).await?;
    st.session_revocations
        .revoke_other_sessions(user.0.id, keep);

    db::audit(
        &st.db,
        Some(&user.0),
        "auth.totp_enable",
        "user",
        Some(user.0.id.to_string()),
        user.audit_detail(serde_json::json!({ "login": user.0.login })),
    )
    .await?;
    Ok(ApiJson(TotpConfirmResponse { recovery_codes }))
}

/// Disable TOTP 2FA on the current account (requires current password and a valid TOTP or
/// recovery code). Revokes all other sessions.
#[utoipa::path(post, path = "/api/auth/totp/disable", tag = "auth",
    request_body = TotpDisableRequest,
    responses((status = 204), (status = 400, body = ApiError), (status = 401, body = ApiError)))]
pub async fn totp_disable(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<Response> {
    user.require_human_session()?;
    require_local_auth_enabled(&st)?;
    let account_key = user.0.login.trim().to_lowercase();
    if let Some(retry) = st.ratelimit.login_account.is_limited(&account_key) {
        return Ok(rate_limited_response(
            retry,
            "Too many failed password attempts for this account",
        ));
    }
    if let Some(retry) = st.ratelimit.totp_account.is_limited(&account_key) {
        return Ok(rate_limited_response(
            retry,
            "Too many failed 2FA attempts for this account",
        ));
    }
    let req: TotpDisableRequest = parse_body_no_echo(&body)?;
    let record = db::get_user_auth_record(&st.db, user.0.id)
        .await?
        .ok_or_else(|| LabError::not_found("Your user record"))?;
    let Some(pw_hash) = record.password_hash else {
        return Err(LabError::invalid("No local password is set on this account", None).into());
    };
    let Some(sealed_secret) = record.totp_secret_sealed.as_deref() else {
        return Err(LabError::invalid("TOTP 2FA is not enabled on this account", None).into());
    };
    if !verify_password(req.password, pw_hash).await? {
        let _ = st.ratelimit.login_account.check(&account_key);
        return Err(LabError::unauthenticated("Password is incorrect").into());
    }
    let secret_b32 = open_totp_secret(&st.secrets, user.0.id, sealed_secret)?;
    let now_unix = OffsetDateTime::now_utc().unix_timestamp();
    let totp_ok = if let Some(step) = verify_totp_code(&secret_b32, &req.code, now_unix) {
        db::advance_totp_last_step(&st.db, user.0.id, step).await?
    } else {
        let rec_hash = hash_recovery_code(&req.code);
        db::consume_recovery_code(&st.db, user.0.id, &rec_hash).await?
    };
    if !totp_ok {
        let _ = st.ratelimit.totp_account.check(&account_key);
        return Err(LabError::unauthenticated("Invalid or already-used 2FA code").into());
    }

    db::clear_user_totp(&st.db, user.0.id).await?;
    let keep = user.session_id();
    db::revoke_other_sessions_for_user(&st.db, user.0.id, keep).await?;
    st.session_revocations
        .revoke_other_sessions(user.0.id, keep);

    db::audit(
        &st.db,
        Some(&user.0),
        "auth.totp_disable",
        "user",
        Some(user.0.id.to_string()),
        user.audit_detail(serde_json::json!({ "login": user.0.login })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ===========================================================================
// Admin invite & user offboarding endpoints (human admin only)
// ===========================================================================

/// Admins: list all invite and password-reset records (never exposes raw tokens).
#[utoipa::path(get, path = "/api/auth/invites", tag = "admin",
    responses((status = 200, body = Vec<UserInvite>), (status = 403, body = ApiError)))]
pub async fn list_invites(
    State(st): State<AppState>,
    user: CurrentUser,
) -> AppResult<ApiJson<Vec<UserInvite>>> {
    user.require_human_session()?;
    user.require_admin()?;
    Ok(ApiJson(db::list_invites(&st.db).await?))
}

/// Admins: create a single-use invite or password-reset token (returned once as `#token=...`).
#[utoipa::path(post, path = "/api/auth/invites", tag = "admin",
    request_body = CreateInviteRequest,
    responses(
        (status = 201, body = CreateInviteResponse),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError),
        (status = 409, body = ApiError),
    ))]
pub async fn create_invite(
    State(st): State<AppState>,
    user: CurrentUser,
    body: Bytes,
) -> AppResult<(StatusCode, ApiJson<CreateInviteResponse>)> {
    user.require_human_session()?;
    user.require_admin()?;
    let req: CreateInviteRequest = parse_body_no_echo(&body)?;
    let email = normalize_email(&req.email)?;
    let hours = req.expires_in_hours.unwrap_or(DEFAULT_INVITE_HOURS);
    if !(1..=MAX_INVITE_HOURS).contains(&hours) {
        return Err(LabError::invalid(
            format!("expires_in_hours must be between 1 and {MAX_INVITE_HOURS}"),
            None,
        )
        .into());
    }
    match req.purpose {
        InvitePurpose::Invite => {
            if db::get_user_by_login(&st.db, &email).await?.is_some() {
                return Err(LabError::conflict(
                    format!("A user with email {email} already exists"),
                    Some(
                        "Issue a password_reset link instead if they need to reset their password.",
                    ),
                )
                .into());
            }
        }
        InvitePurpose::PasswordReset => {
            if db::get_user_by_login(&st.db, &email).await?.is_none() {
                return Err(LabError::not_found("That user").into());
            }
        }
    }

    let expires_at = db::now() + Duration::hours(i64::from(hours));
    let (invite, raw_token) =
        db::create_invite(&st.db, &email, req.role, req.purpose, user.0.id, expires_at).await?;
    let invite_url = format_invite_fragment_url(
        st.config.public_origin.as_deref(),
        invite.purpose,
        &raw_token,
    );

    db::audit(
        &st.db,
        Some(&user.0),
        "auth.invite_create",
        "user",
        Some(invite.id.to_string()),
        user.audit_detail(serde_json::json!({
            "email": invite.email,
            "role": invite.role,
            "purpose": invite.purpose,
        })),
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        ApiJson(CreateInviteResponse {
            invite,
            token: raw_token,
            invite_url,
        }),
    ))
}

/// Admins: revoke an unused invite or password-reset token.
#[utoipa::path(delete, path = "/api/auth/invites/{id}", tag = "admin",
    params(("id" = Uuid, Path, description = "Invite id")),
    responses((status = 204), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn revoke_invite(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_admin()?;
    if !db::revoke_invite(&st.db, id).await? {
        return Err(LabError::not_found("That unused invite").into());
    }
    db::audit(
        &st.db,
        Some(&user.0),
        "auth.invite_revoke",
        "user",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({ "invite_id": id })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Admins: disable or re-enable a user account. Disabling immediately blocks login, revokes all
/// browser sessions and API tokens, and tears down open SSE streams and console tunnels.
#[utoipa::path(post, path = "/api/users/{id}/disable", tag = "admin",
    params(("id" = Uuid, Path, description = "User id")),
    request_body = SetUserDisabledRequest,
    responses((status = 200, body = UserSecurityStatus), (status = 400, body = ApiError), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn set_user_disabled(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
    body: Bytes,
) -> AppResult<ApiJson<UserSecurityStatus>> {
    user.require_human_session()?;
    user.require_admin()?;
    let disabled = if body.is_empty() {
        true
    } else {
        let req: SetUserDisabledRequest = parse_body_no_echo(&body)?;
        req.disabled
    };
    apply_user_disabled(&st, &user, id, disabled).await
}

/// Admins: re-enable a previously disabled user account.
#[utoipa::path(post, path = "/api/users/{id}/enable", tag = "admin",
    params(("id" = Uuid, Path, description = "User id")),
    responses((status = 200, body = UserSecurityStatus), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn enable_user(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<ApiJson<UserSecurityStatus>> {
    user.require_human_session()?;
    user.require_admin()?;
    apply_user_disabled(&st, &user, id, false).await
}

async fn apply_user_disabled(
    st: &AppState,
    actor: &CurrentUser,
    target_id: Uuid,
    disabled: bool,
) -> AppResult<ApiJson<UserSecurityStatus>> {
    let record = db::get_user_auth_record(&st.db, target_id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    let disabled_at = db::set_user_disabled_checked(&st.db, target_id, disabled).await?;
    if disabled {
        let sessions_revoked = db::revoke_sessions_for_user(&st.db, target_id).await?;
        let tokens_revoked = db::revoke_all_api_tokens_for_user(&st.db, target_id).await?;
        st.session_revocations.revoke_user(target_id);
        db::audit(
            &st.db,
            Some(&actor.0),
            "user.disable",
            "user",
            Some(target_id.to_string()),
            actor.audit_detail(serde_json::json!({
                "login": record.user.login,
                "sessions_revoked": sessions_revoked,
                "tokens_revoked": tokens_revoked,
            })),
        )
        .await?;
    } else {
        db::audit(
            &st.db,
            Some(&actor.0),
            "user.enable",
            "user",
            Some(target_id.to_string()),
            actor.audit_detail(serde_json::json!({ "login": record.user.login })),
        )
        .await?;
    }

    let remaining = db::count_remaining_recovery_codes(&st.db, target_id).await?;
    Ok(ApiJson(UserSecurityStatus {
        user_id: target_id,
        has_password: record.password_hash.is_some(),
        totp_enabled: record.totp_secret_sealed.is_some(),
        recovery_codes_remaining: remaining,
        disabled_at,
    }))
}

/// Admins: clear a user's TOTP 2FA secret and recovery codes, and revoke all their sessions.
#[utoipa::path(post, path = "/api/users/{id}/reset-totp", tag = "admin",
    params(("id" = Uuid, Path, description = "User id")),
    responses((status = 204), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn admin_reset_totp(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<StatusCode> {
    user.require_human_session()?;
    user.require_admin()?;
    let target = db::get_user(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    db::clear_user_totp(&st.db, id).await?;
    db::revoke_sessions_for_user(&st.db, id).await?;
    st.session_revocations.revoke_user(id);
    st.ratelimit.totp_account.reset(&id.to_string());
    db::audit(
        &st.db,
        Some(&user.0),
        "user.reset_totp",
        "user",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({ "login": target.login })),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Admins: issue a single-use password-reset link for a user and immediately revoke all their
/// existing sessions.
#[utoipa::path(post, path = "/api/users/{id}/reset-password", tag = "admin",
    params(("id" = Uuid, Path, description = "User id")),
    responses((status = 201, body = CreateInviteResponse), (status = 403, body = ApiError), (status = 404, body = ApiError)))]
pub async fn admin_reset_password(
    State(st): State<AppState>,
    user: CurrentUser,
    ApiPath(id): ApiPath<Uuid>,
) -> AppResult<(StatusCode, ApiJson<CreateInviteResponse>)> {
    user.require_human_session()?;
    user.require_admin()?;
    let target = db::get_user(&st.db, id)
        .await?
        .ok_or_else(|| LabError::not_found("That user"))?;
    let expires_at = db::now() + Duration::hours(i64::from(DEFAULT_INVITE_HOURS));
    let (invite, raw_token) = db::create_invite(
        &st.db,
        &target.login,
        target.role,
        InvitePurpose::PasswordReset,
        user.0.id,
        expires_at,
    )
    .await?;
    db::revoke_sessions_for_user(&st.db, id).await?;
    st.session_revocations.revoke_user(id);
    let invite_url = format_invite_fragment_url(
        st.config.public_origin.as_deref(),
        InvitePurpose::PasswordReset,
        &raw_token,
    );
    db::audit(
        &st.db,
        Some(&user.0),
        "user.reset_password",
        "user",
        Some(id.to_string()),
        user.audit_detail(serde_json::json!({ "login": target.login, "invite_id": invite.id })),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        ApiJson(CreateInviteResponse {
            invite,
            token: raw_token,
            invite_url,
        }),
    ))
}

/// Suppress unused-import warning when `auth_local` helper re-exports evolve.
const _: fn() -> &'static str = || auth_local::SECURE_SESSION_COOKIE_NAME;
