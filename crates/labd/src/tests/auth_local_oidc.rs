//! Comprehensive PostgreSQL-backed integration tests for Wave 2A (`auth-local-oidc`):
//! - First-boot bootstrap token (`#token=...` fragment, single-use)
//! - Invite-only signup (no open signup, no-echo error parsing, revoke unused invite)
//! - Argon2id password login, secure `__Host-lab_session` vs opt-in `lab_session` LAN cookies
//! - RFC 6238 TOTP 2FA enrollment, verification, replay rejection, recovery codes, lockout,
//!   and pre-2FA challenge rejection on `/api/machines` & `/api/me`
//! - Active revocation teardown for `/api/events` SSE streams and `/api/console/ws` tunnels
//! - User offboarding (`disabled_at` blocking login, sessions & API tokens) & admin role demotion
//! - Strict credential boundaries (`LocalSession` rejected on `POST /mcp`, Bearer-over-cookie precedence)
//! - Direct-exposure perimeter hardening (`trusted_proxies` rightmost-untrusted XFF, `CF-Connecting-IP`
//!   ignored outside Cloudflare mode, `Origin` validation when `public_origin` is unset)
//! - Phase 5 Generic OIDC + PKCE S256 flow against a local mock OIDC server
//! - `labd init --dry-run` & live init, `labd user reset-password` & `labd user reset-totp`

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::routing::{get as axum_get, post as axum_post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lab_core::TokenScope;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::*;
use crate::auth::CompositeAuth;
use crate::auth_local::{LocalAuthState, TOTP_PERIOD_SECS, totp_code_for_step};
use crate::capacity::FixedProbe;
use crate::config::{AuthConfig, Config, LocalAuthConfig, OidcConfig};
use crate::providers::{NodeHandle, NodeRegistry};
use crate::ratelimit::{parse_trusted_proxies, resolve_client_ip};
use crate::state::{AppState, Deps};

struct LocalAuthHarness {
    router: Router,
    state: AppState,
    _dir: tempfile::TempDir,
    _test_db: db::TestDb,
}

async fn local_auth_app(tweak: impl FnOnce(&mut Config)) -> LocalAuthHarness {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        auth: AuthConfig {
            local: LocalAuthConfig::default(),
            cloudflare_access: None,
            oidc: None,
        },
        ..Config::default()
    };
    tweak(&mut config);
    let db = test_db.pool.clone();
    db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider,
        config.memory_reserve_mib,
    )));
    let auth = Arc::new(CompositeAuth::with_options(
        db.clone(),
        None,
        config.auth.local.enabled || config.auth.oidc.is_some(),
        config.auth.local.allow_insecure_lan_cookie,
    ));
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth,
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());
    LocalAuthHarness {
        router,
        state,
        _dir: dir,
        _test_db: test_db,
    }
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, headers, body)
}

fn extract_set_cookie_pair(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::SET_COOKIE) {
        let s = val.to_str().ok()?;
        if let Some(first) = s.split(';').next()
            && first.starts_with(&format!("{name}="))
        {
            return Some(first.to_owned());
        }
    }
    None
}

async fn bootstrap_admin(h: &LocalAuthHarness, email: &str, password: &str) -> (String, Value) {
    let token = h.state.local_auth.issue_bootstrap_token();
    let req = Request::post("/api/auth/bootstrap")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "token": token,
                "email": email,
                "display_name": "Alice Admin",
                "password": password,
            })
            .to_string(),
        ))
        .unwrap();
    let (status, headers, body) = send(&h.router, req).await;
    assert_eq!(status, StatusCode::OK, "bootstrap failed: {body}");
    let cookie_name = if h.state.config.auth.local.allow_insecure_lan_cookie {
        "lab_session"
    } else {
        "__Host-lab_session"
    };
    let cookie = extract_set_cookie_pair(&headers, cookie_name).expect("session Set-Cookie");
    (cookie, body)
}

#[tokio::test]
async fn bootstrap_invite_only_login_and_no_echo() {
    let h = local_auth_app(|c| {
        c.public_origin = Some("https://testlab.example.com".into());
    })
    .await;

    // 1. Fresh DB reports bootstrap_required = true.
    let (s, _, st) = send(
        &h.router,
        Request::get("/api/auth/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["bootstrap_required"], true);
    assert_eq!(st["local_enabled"], true);

    // Bootstrap URL uses #token=... fragment, never a path segment or query string.
    let raw_tok = h.state.local_auth.issue_bootstrap_token();
    let url = LocalAuthState::format_bootstrap_url(
        h.state.config.public_origin.as_deref(),
        "127.0.0.1:7610",
        &raw_tok,
    );
    assert!(
        url.ends_with(&format!("/bootstrap#token={raw_tok}")),
        "{url}"
    );
    assert!(!url.contains('?'));

    // Wrong bootstrap token rejected.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/bootstrap")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "token": "wrong", "email": ALICE, "password": "correct-horse-battery" })
                    .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Valid bootstrap succeeds, sets __Host-lab_session (HttpOnly, Secure, Path=/, SameSite=Lax).
    let (s, headers, boot_body) = send(
        &h.router,
        Request::post("/api/auth/bootstrap")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "token": raw_tok,
                    "email": ALICE,
                    "display_name": "Alice",
                    "password": "correct-horse-battery",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{boot_body}");
    assert_eq!(boot_body["user"]["role"], "admin");
    let raw_set_cookie = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(
        raw_set_cookie.starts_with("__Host-lab_session="),
        "{raw_set_cookie}"
    );
    assert!(raw_set_cookie.contains("HttpOnly"), "{raw_set_cookie}");
    assert!(raw_set_cookie.contains("Secure"), "{raw_set_cookie}");
    assert!(raw_set_cookie.contains("SameSite=Lax"), "{raw_set_cookie}");
    let admin_cookie = extract_set_cookie_pair(&headers, "__Host-lab_session").unwrap();

    // Replay of bootstrap token is rejected (409 Conflict since users table is non-empty).
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/bootstrap")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "token": raw_tok,
                    "email": BOB,
                    "password": "another-strong-pass",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Status now reports bootstrap_required = false.
    let (_, _, st2) = send(
        &h.router,
        Request::get("/api/auth/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st2["bootstrap_required"], false);

    // No open signup: invalid invite token returns 401.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/invites/accept")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "token": "nonexistent", "password": "strong-password-123" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // No-echo JSON parsing: malformed body must not echo secret password values.
    let secret_pw = "SuperSecretLeakTestPassword123!";
    let (s, _, err_body) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                "{{\"email\": 12345, \"password\": \"{secret_pw}\"}}"
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        !err_body.to_string().contains(secret_pw),
        "400 error must never echo credentials: {err_body}"
    );

    // Admin creates a single-use invite for Bob; URL uses #token=... fragment.
    let (s, _, inv) = send(
        &h.router,
        Request::post("/api/auth/invites")
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, "https://testlab.example.com")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "role": "member" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{inv}");
    let inv_token = inv["token"].as_str().unwrap().to_owned();
    let inv_url = inv["invite_url"].as_str().unwrap();
    assert!(
        inv_url.ends_with(&format!("/invite#token={inv_token}")),
        "{inv_url}"
    );

    // Bob accepts invite via POST JSON body and gets a session cookie.
    let (s, bob_hdrs, bob_resp) = send(
        &h.router,
        Request::post("/api/auth/invites/accept")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "token": inv_token,
                    "display_name": "Bob Member",
                    "password": "bobs-secure-passphrase",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{bob_resp}");
    assert_eq!(bob_resp["user"]["login"], BOB);
    assert_eq!(bob_resp["user"]["role"], "member");
    let bob_cookie = extract_set_cookie_pair(&bob_hdrs, "__Host-lab_session").unwrap();

    // Invite token is strictly single-use.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/invites/accept")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "token": inv_token, "password": "bobs-secure-passphrase" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Bob's session cookie works on GET /api/me.
    let (s, _, me) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::COOKIE, &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["login"], BOB);

    // Argon2id login rejects wrong password and succeeds on right password.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "password": "wrong-password-123" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, login_hdrs, login_body) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "password": "bobs-secure-passphrase" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{login_body}");
    assert!(extract_set_cookie_pair(&login_hdrs, "__Host-lab_session").is_some());
}

#[tokio::test]
async fn totp_enrollment_replay_recovery_lockout_and_pre_2fa_isolation() {
    let h = local_auth_app(|_| {}).await;
    let (admin_cookie, _) = bootstrap_admin(&h, ALICE, "alice-very-strong-pass").await;

    // 1. Enroll TOTP.
    let (s, _, setup) = send(
        &h.router,
        Request::post("/api/auth/totp/setup")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{setup}");
    let secret_b32 = setup["secret_base32"].as_str().unwrap().to_owned();
    let otpauth = setup["otpauth_uri"].as_str().unwrap();
    assert!(otpauth.starts_with("otpauth://totp/Testlab:"), "{otpauth}");
    let secret_bytes = data_encoding::BASE32_NOPAD
        .decode(secret_b32.as_bytes())
        .unwrap();

    // Confirm using current_step - 1 so `current_step` and `current_step + 1` remain available
    // for immediate login verification & replay tests without sleeping!
    let now_step = OffsetDateTime::now_utc()
        .unix_timestamp()
        .div_euclid(TOTP_PERIOD_SECS);
    let enroll_code = totp_code_for_step(&secret_bytes, now_step - 1);
    let (s, _, confirmed) = send(
        &h.router,
        Request::post("/api/auth/totp/confirm")
            .header(header::COOKIE, &admin_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "code": enroll_code }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{confirmed}");
    let recovery_codes: Vec<String> = confirmed["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(recovery_codes.len(), 10);

    // Verify secret is sealed in Postgres with SecretBox (never plaintext Base32).
    let rec = db::get_user_auth_record_by_login(&h.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let sealed = rec.totp_secret_sealed.as_deref().unwrap();
    assert!(sealed.starts_with("v1:"));
    assert!(!sealed.contains(&secret_b32));

    // 2. Password login now returns a pre-2FA challenge token and sets NO session cookie.
    let (s, hdrs, login_resp) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": ALICE, "password": "alice-very-strong-pass" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{login_resp}");
    assert_eq!(login_resp["totp_required"], true);
    assert!(login_resp["user"].is_null());
    assert!(hdrs.get(header::SET_COOKIE).is_none());
    let challenge = login_resp["challenge_token"].as_str().unwrap().to_owned();

    // 3. Pre-2FA challenge token CANNOT satisfy `/api/machines` or `/api/me` (neither cookie nor Bearer).
    for uri in ["/api/machines", "/api/me"] {
        let (s1, _, _) = send(
            &h.router,
            Request::get(uri)
                .header(header::COOKIE, format!("__Host-lab_session={challenge}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s1, StatusCode::UNAUTHORIZED, "cookie challenge on {uri}");
        let (s2, _, _) = send(
            &h.router,
            Request::get(uri)
                .header(header::AUTHORIZATION, format!("Bearer {challenge}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(s2, StatusCode::UNAUTHORIZED, "bearer challenge on {uri}");
    }

    // 4. Replaying the enrollment TOTP code (`now_step - 1`) is rejected by `totp_last_step`.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/totp/verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "challenge_token": challenge, "code": enroll_code }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "replayed TOTP step must fail");

    // 5. Newer valid step (`now_step`) succeeds and issues a real session cookie.
    let fresh_code = totp_code_for_step(&secret_bytes, now_step);
    let (s, verify_hdrs, verify_body) = send(
        &h.router,
        Request::post("/api/auth/totp/verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "challenge_token": challenge, "code": fresh_code }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{verify_body}");
    assert_eq!(verify_body["totp_required"], false);
    assert!(extract_set_cookie_pair(&verify_hdrs, "__Host-lab_session").is_some());

    // 6. Start a second login; replaying `fresh_code` fails, while a single-use recovery code succeeds once.
    let (_, _, login2) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": ALICE, "password": "alice-very-strong-pass" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    let ch2 = login2["challenge_token"].as_str().unwrap().to_owned();
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/totp/verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "challenge_token": ch2, "code": fresh_code }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "same TOTP step cannot be reused"
    );

    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/totp/verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "challenge_token": ch2, "code": recovery_codes[0] }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "recovery code must succeed once");

    // 7. Reusing the same recovery code fails, and brute-forcing triggers per-account 429 lockout.
    let (_, _, login3) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": ALICE, "password": "alice-very-strong-pass" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    let ch3 = login3["challenge_token"].as_str().unwrap().to_owned();
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/totp/verify")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "challenge_token": ch3, "code": recovery_codes[0] }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "used recovery code must fail");

    let mut locked = false;
    for _ in 0..6 {
        let (s, hdrs, _) = send(
            &h.router,
            Request::post("/api/auth/totp/verify")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "challenge_token": ch3, "code": "000000" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
        if s == StatusCode::TOO_MANY_REQUESTS {
            assert!(hdrs.contains_key(header::RETRY_AFTER));
            locked = true;
            break;
        }
    }
    assert!(locked, "per-account TOTP lockout must return 429");
}

#[tokio::test]
async fn revocation_tears_down_sse_and_console_and_disable_blocks_tokens() {
    // Minimal fake guacd that completes handshake and stays open until labd closes it.
    let guacd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let guacd_addr = guacd_listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = guacd_listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"4.args,8.hostname;").await;
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"5.ready,7.$conn01;").await;
            let mut hold = [0u8; 256];
            while let Ok(n) = s.read(&mut hold).await {
                if n == 0 {
                    break;
                }
            }
        }
    });

    let h = local_auth_app(|c| {
        c.guacd_addr = guacd_addr;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;

    let (admin_cookie, _) = bootstrap_admin(&h, ALICE, "alice-admin-pass-123").await;

    // Invite Bob as admin so we can also test disable + API token revocation + console/SSE teardown.
    let (_, _, inv) = send(
        &h.router,
        Request::post("/api/auth/invites")
            .header(header::COOKIE, &admin_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "role": "admin" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    let (_, bob_hdrs, bob_resp) = send(
        &h.router,
        Request::post("/api/auth/invites/accept")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "token": inv["token"].as_str().unwrap(),
                    "password": "bob-secret-pass-1234",
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    let bob_cookie = extract_set_cookie_pair(&bob_hdrs, "lab_session").unwrap();
    let bob_id = bob_resp["user"]["id"].as_str().unwrap().to_owned();
    let bob_uuid: Uuid = bob_id.parse().unwrap();

    // Mint an API token for Bob.
    let (_, bob_api_secret) = db::create_token(
        &h.state.db,
        bob_uuid,
        "bob-cli",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    // Verify LocalSession cookie is REJECTED on POST /mcp (401), while Bearer works.
    let (s, hdrs, _) = send(
        &h.router,
        Request::post("/mcp")
            .header(header::COOKIE, &bob_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "LocalSession must be rejected on /mcp"
    );
    assert_eq!(hdrs.get(header::WWW_AUTHENTICATE).unwrap(), "Bearer");

    // Verify Bearer-over-cookie precedence: invalid Bearer + valid cookie -> 401 (NEVER falls back).
    let (s, _, _) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::AUTHORIZATION, "Bearer lab_00000000_invalid")
            .header(header::COOKIE, &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "invalid Bearer must never fall back to session cookie"
    );

    // Open an SSE stream for Bob.
    let sse_resp = h
        .router
        .clone()
        .oneshot(
            Request::get("/api/events")
                .header(header::COOKIE, &bob_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_body = sse_resp.into_body().into_data_stream();

    // Serve labd on loopback so we can open a real /api/console/ws WebSocket tunnel for Bob.
    let srv_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let srv_addr = srv_listener.local_addr().unwrap();
    let srv_router = h.router.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(
            srv_listener,
            srv_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    // Create a running machine owned by Bob and open a console ticket.
    let (s, _, created) = send(
        &h.router,
        Request::post("/api/machines")
            .header(header::COOKIE, &bob_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(linux("bob-vm").to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job_id: Uuid = created["job"]["id"].as_str().unwrap().parse().unwrap();
    for _ in 0..200 {
        let j = db::get_job(&h.state.db, job_id).await.unwrap().unwrap();
        if j.state == JobState::Succeeded {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let machine_id = created["machine"]["id"].as_str().unwrap();

    let (s, _, ticket) = send(
        &h.router,
        Request::post(format!("/api/machines/{machine_id}/console"))
            .header(header::COOKIE, &bob_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"width": 1024, "height": 768, "dpi": 96}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ticket}");
    let ws_token = ticket["token"].as_str().unwrap();

    let mut ws_req = format!("ws://{srv_addr}/api/console/ws?token={ws_token}")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    ws_req.headers_mut().insert(
        header::ORIGIN,
        format!("http://{srv_addr}").parse().unwrap(),
    );
    ws_req
        .headers_mut()
        .insert(header::COOKIE, bob_cookie.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

    // Give tunnel a moment to register with guacd.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Now Alice disables Bob -> MUST immediately tear down Bob's SSE stream AND console WS,
    // AND invalidate Bob's session cookie, login, and API token!
    let (s, _, dis) = send(
        &h.router,
        Request::post(format!("/api/users/{bob_id}/disable"))
            .header(header::COOKIE, &admin_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"disabled": true}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{dis}");
    assert!(dis["disabled_at"].is_string());

    // Active SSE stream must end promptly.
    let sse_ended = tokio::time::timeout(Duration::from_secs(2), async {
        while sse_body.next().await.is_some() {}
    })
    .await;
    assert!(
        sse_ended.is_ok(),
        "revoked SSE stream must terminate immediately"
    );

    // Active console WebSocket must close promptly.
    let ws_closed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = ws.next().await {
            if matches!(frame, tokio_tungstenite::tungstenite::Message::Close(_)) {
                return true;
            }
        }
        true
    })
    .await;
    assert!(
        ws_closed.is_ok(),
        "revoked console WebSocket must close immediately"
    );

    // Disabled Bob cannot use his cookie, his API token, or password login.
    let (s, _, _) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::COOKIE, &bob_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, _, _) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::AUTHORIZATION, format!("Bearer {bob_api_secret}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "password": "bob-secret-pass-1234" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Re-enable Bob -> login works again; then demote Bob -> active session is revoked.
    let (s, _, _) = send(
        &h.router,
        Request::post(format!("/api/users/{bob_id}/enable"))
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, bob_hdrs2, _) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": BOB, "password": "bob-secret-pass-1234" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let bob_cookie2 = extract_set_cookie_pair(&bob_hdrs2, "lab_session").unwrap();

    let (s, _, _) = send(
        &h.router,
        Request::patch(format!("/api/users/{bob_id}"))
            .header(header::COOKIE, &admin_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"role": "member"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, _, _) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::COOKIE, &bob_cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::UNAUTHORIZED,
        "admin role demotion must immediately revoke sessions"
    );

    srv_task.abort();
}

#[tokio::test]
async fn perimeter_trusted_proxies_xff_cf_gating_and_origin_fallback() {
    // 1. Rightmost-untrusted XFF & CF-Connecting-IP gating.
    let proxies = parse_trusted_proxies(&[
        "127.0.0.0/8".into(),
        "::1/128".into(),
        "172.16.0.0/12".into(),
    ])
    .unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("1.1.1.1, 203.0.113.50, 172.18.0.2"),
    );
    headers.insert(
        "cf-connecting-ip",
        HeaderValue::from_static("198.51.100.88"),
    );

    // Trusted Docker bridge peer in LOCAL mode: ignores CF-Connecting-IP and picks rightmost untrusted XFF.
    let docker_peer: SocketAddr = "172.18.0.5:44321".parse().unwrap();
    assert_eq!(
        resolve_client_ip(Some(docker_peer), &headers, &proxies, false),
        "203.0.113.50"
    );
    // In CLOUDFLARE mode from a trusted proxy: honors CF-Connecting-IP.
    assert_eq!(
        resolve_client_ip(Some(docker_peer), &headers, &proxies, true),
        "198.51.100.88"
    );
    // From an UNTRUSTED peer: ignores both XFF and CF-Connecting-IP even in Cloudflare mode.
    let untrusted_peer: SocketAddr = "198.51.100.7:12345".parse().unwrap();
    assert_eq!(
        resolve_client_ip(Some(untrusted_peer), &headers, &proxies, true),
        "198.51.100.7"
    );

    // 2. Origin validation when `public_origin` is UNSET (derived from Host + scheme).
    let h = local_auth_app(|c| {
        c.public_origin = None;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;
    let (admin_cookie, _) = bootstrap_admin(&h, ALICE, "alice-origin-pass-123").await;

    // Missing Origin on /api/console/ws with Host header -> 403 even with public_origin = None.
    let (s, _, _) = send(
        &h.router,
        Request::get("/api/console/ws?token=abc")
            .header(header::HOST, "lab.internal:7610")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Wrong Origin on /api/console/ws -> 403.
    let (s, _, _) = send(
        &h.router,
        Request::get("/api/console/ws?token=abc")
            .header(header::HOST, "lab.internal:7610")
            .header(header::ORIGIN, "http://evil.internal")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Trusted proxy X-Forwarded-Proto: https rejects http:// Origin downgrade!
    let mut downgrade_req = Request::get("/api/console/ws?token=abc")
        .header(header::HOST, "lab.example.com")
        .header("x-forwarded-proto", "https")
        .header(header::ORIGIN, "http://lab.example.com")
        .header(header::COOKIE, &admin_cookie)
        .body(Body::empty())
        .unwrap();
    downgrade_req
        .extensions_mut()
        .insert(ConnectInfo(docker_peer));
    let (s, _, _) = send(&h.router, downgrade_req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Cookie-backed mutation with Host header and missing Origin -> 403.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/logout")
            .header(header::HOST, "lab.internal:7610")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Cookie-backed mutation with matching Origin + Sec-Fetch-Site: same-site -> 403.
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/logout")
            .header(header::HOST, "lab.internal:7610")
            .header(header::ORIGIN, "http://lab.internal:7610")
            .header("sec-fetch-site", "same-site")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Cookie-backed mutation with matching Origin + Sec-Fetch-Site: same-origin -> 204!
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/logout")
            .header(header::HOST, "lab.internal:7610")
            .header(header::ORIGIN, "http://lab.internal:7610")
            .header("sec-fetch-site", "same-origin")
            .header(header::COOKIE, &admin_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn oidc_pkce_flow_against_local_mock_provider() {
    use std::sync::Mutex;

    let (kp, jwk) = test_rsa_keypair();
    let kp = Arc::new(kp);
    let expected_challenge: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));

    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let issuer = format!("http://{mock_addr}");

    let iss_meta = issuer.clone();
    let jwks_json = json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "oidc-k1",
            "n": URL_SAFE_NO_PAD.encode(&jwk.n),
            "e": URL_SAFE_NO_PAD.encode(&jwk.e),
        }]
    });
    let iss_tok = issuer.clone();
    let kp_tok = kp.clone();
    let challenge_tok = expected_challenge.clone();

    let mock_idp = Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum_get(move || {
                let iss = iss_meta.clone();
                async move {
                    axum::Json(json!({
                        "issuer": iss,
                        "authorization_endpoint": format!("{iss}/authorize"),
                        "token_endpoint": format!("{iss}/token"),
                        "jwks_uri": format!("{iss}/jwks"),
                        "response_types_supported": ["code"],
                        "subject_types_supported": ["public"],
                        "id_token_signing_alg_values_supported": ["RS256"],
                    }))
                }
            }),
        )
        .route(
            "/jwks",
            axum_get(move || {
                let doc = jwks_json.clone();
                async move { axum::Json(doc) }
            }),
        )
        .route(
            "/token",
            axum_post(move |body: String| {
                let iss = iss_tok.clone();
                let kp = kp_tok.clone();
                let state_box = challenge_tok.clone();
                async move {
                    let params: std::collections::HashMap<String, String> = body
                        .split('&')
                        .filter_map(|pair| {
                            let (k, v) = pair.split_once('=')?;
                            let k = percent_encoding::percent_decode_str(k)
                                .decode_utf8()
                                .ok()?
                                .into_owned();
                            let v = percent_encoding::percent_decode_str(v)
                                .decode_utf8()
                                .ok()?
                                .into_owned();
                            Some((k, v))
                        })
                        .collect();
                    assert_eq!(
                        params.get("grant_type").map(String::as_str),
                        Some("authorization_code")
                    );
                    assert_eq!(
                        params.get("code").map(String::as_str),
                        Some("mock-auth-code")
                    );
                    let verifier = params.get("code_verifier").expect("PKCE code_verifier");
                    let (want_challenge, want_nonce) = state_box.lock().unwrap().clone().unwrap();
                    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                    assert_eq!(computed, want_challenge, "PKCE S256 verifier mismatch");

                    let now = OffsetDateTime::now_utc().unix_timestamp();
                    let id_token = sign_rs256_jwt(
                        &kp,
                        &json!({ "alg": "RS256", "kid": "oidc-k1", "typ": "JWT" }),
                        &json!({
                            "iss": iss,
                            "sub": "oidc-sub-42",
                            "aud": "testlab-client",
                            "exp": now + 300,
                            "iat": now - 5,
                            "nonce": want_nonce,
                            "email": "oidc.user@example.com",
                            "email_verified": true,
                            "name": "OIDC User",
                        }),
                    );
                    axum::Json(json!({
                        "access_token": "mock-access-token",
                        "token_type": "Bearer",
                        "expires_in": 300,
                        "id_token": id_token,
                    }))
                }
            }),
        );

    let mock_task = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_idp).await;
    });

    let h = local_auth_app(|c| {
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.oidc = Some(OidcConfig {
            issuer_url: issuer.clone(),
            client_id: "testlab-client".into(),
            client_secret: Some("testlab-secret".into()),
            redirect_url: Some("https://testlab.example.com/api/auth/oidc/callback".into()),
            provider_name: Some("MockSSO".into()),
            allowed_domains: vec!["example.com".into()],
            ..OidcConfig::default()
        });
    })
    .await;

    // 1. /api/auth/status advertises OIDC.
    let (s, _, st) = send(
        &h.router,
        Request::get("/api/auth/status")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["oidc_enabled"], true);
    assert_eq!(st["oidc_provider_name"], "MockSSO");

    // 2. GET /api/auth/oidc/login returns 307/302 redirect with PKCE S256 + state + nonce + binding cookie.
    let (s, login_hdrs, _) = send(
        &h.router,
        Request::get("/api/auth/oidc/login")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(s.is_redirection(), "expected redirect, got {s}");
    let loc = login_hdrs.get(header::LOCATION).unwrap().to_str().unwrap();
    let parsed_url = reqwest::Url::parse(loc).unwrap();
    let qp: std::collections::HashMap<String, String> =
        parsed_url.query_pairs().into_owned().collect();
    assert_eq!(
        qp.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let code_challenge = qp["code_challenge"].clone();
    let state_param = qp["state"].clone();
    let nonce_param = qp["nonce"].clone();
    *expected_challenge.lock().unwrap() = Some((code_challenge, nonce_param));
    let oidc_cookie = extract_set_cookie_pair(&login_hdrs, "__Host-lab_oidc").unwrap();

    // 3. Callback WITHOUT binding cookie fails (login CSRF protection).
    let (s, _, _) = send(
        &h.router,
        Request::get(format!(
            "/api/auth/oidc/callback?code=mock-auth-code&state={state_param}"
        ))
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // 4. Valid callback verifies PKCE + ID token + nonce, creates user + session, redirects to `/`.
    let (s, cb_hdrs, _) = send(
        &h.router,
        Request::get(format!(
            "/api/auth/oidc/callback?code=mock-auth-code&state={state_param}"
        ))
        .header(header::COOKIE, &oidc_cookie)
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert!(
        s.is_redirection(),
        "expected redirect after OIDC callback, got {s}"
    );
    assert_eq!(cb_hdrs.get(header::LOCATION).unwrap(), "/");
    let session_cookie = extract_set_cookie_pair(&cb_hdrs, "__Host-lab_session").unwrap();

    // 5. Session cookie authenticates GET /api/me with mapped OIDC user.
    let (s, _, me) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::COOKIE, &session_cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{me}");
    assert_eq!(me["login"], "oidc.user@example.com");
    assert_eq!(me["display_name"], "OIDC User");
    assert_eq!(me["role"], "admin");

    // 6. Replaying the same OIDC state fails.
    let (s, _, _) = send(
        &h.router,
        Request::get(format!(
            "/api/auth/oidc/callback?code=mock-auth-code&state={state_param}"
        ))
        .header(header::COOKIE, &oidc_cookie)
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    mock_task.abort();
}

#[tokio::test]
async fn labd_init_dry_run_and_host_user_recovery_cli() {
    // 1. `labd init --dry-run` writes nothing and outputs valid TOML + loopback lab-node hint.
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("labd.toml");
    let key_path = tmp.path().join("key");
    let opts = crate::init::InitOptions {
        topology: crate::init::InitTopology::AllInOne,
        config_path: cfg_path.clone(),
        key_file: key_path.clone(),
        data_dir: tmp.path().join("data"),
        database_url: db::DEFAULT_DATABASE_URL.into(),
        listen: "127.0.0.1:7610".parse().unwrap(),
        public_origin: Some("https://testlab.example.com".into()),
        exposure: crate::init::ExposureMode::Caddy,
        dry_run: true,
        force: false,
        non_interactive: true,
    };
    let mut buf = Vec::new();
    let res = crate::init::run_init(opts.clone(), &mut buf).unwrap();
    assert!(!res.wrote_config);
    assert!(!cfg_path.exists());
    assert!(!key_path.exists());
    let printed = String::from_utf8(buf).unwrap();
    assert!(
        printed.contains("lab-node join http://127.0.0.1:7610"),
        "{printed}"
    );

    // Live init writes labd.toml and mode-0600 key file.
    let mut live_opts = opts;
    live_opts.dry_run = false;
    let mut live_buf = Vec::new();
    let res2 = crate::init::run_init(live_opts, &mut live_buf).unwrap();
    assert!(res2.wrote_config);
    assert!(cfg_path.is_file());
    assert!(key_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 2. `labd user reset-password` & `labd user reset-totp` against PostgreSQL.
    let h = local_auth_app(|_| {}).await;
    let (cookie, _) = bootstrap_admin(&h, ALICE, "old-password-12345").await;
    let rec = db::get_user_auth_record_by_login(&h.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let sealed =
        crate::auth_local::seal_totp_secret(&h.state.secrets, rec.user.id, "JBSWY3DPEHPK3PXP")
            .unwrap();
    db::set_user_totp_secret(&h.state.db, rec.user.id, &sealed, 1)
        .await
        .unwrap();

    // Host CLI reset-totp clears TOTP and revokes sessions.
    let mut out = Vec::new();
    crate::init::reset_user_totp(&h.state.db, ALICE, &mut out)
        .await
        .unwrap();
    let after_totp = db::get_user_auth_record_by_login(&h.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    assert!(after_totp.totp_secret_sealed.is_none());
    let (s, _, _) = send(
        &h.router,
        Request::get("/api/me")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Host CLI reset-password (direct) sets new password cleanly.
    let mut out2 = Vec::new();
    crate::init::reset_user_password(
        &h.state.db,
        ALICE,
        Some(zeroize::Zeroizing::new("brand-new-password-99".into())),
        false,
        Some("https://testlab.example.com"),
        &mut out2,
    )
    .await
    .unwrap();
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "email": ALICE, "password": "brand-new-password-99" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Host CLI reset-password --link issues a #token=... fragment reset link that works once.
    let mut out3 = Vec::new();
    let reset_tok = crate::init::reset_user_password(
        &h.state.db,
        ALICE,
        None,
        true,
        Some("https://testlab.example.com"),
        &mut out3,
    )
    .await
    .unwrap()
    .expect("reset token");
    let link_text = String::from_utf8(out3).unwrap();
    assert!(
        link_text.contains(&format!(
            "https://testlab.example.com/reset-password#token={reset_tok}"
        )),
        "{link_text}"
    );
    let (s, _, _) = send(
        &h.router,
        Request::post("/api/auth/password-reset/confirm")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "token": reset_tok, "new_password": "reset-via-link-pass-99" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

async fn run_oidc_login_flow(
    router: &Router,
    expected_nonce: &std::sync::Mutex<Option<String>>,
) -> (StatusCode, HeaderMap, Value) {
    let (s, login_hdrs, _) = send(
        router,
        Request::get("/api/auth/oidc/login")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(s.is_redirection(), "expected redirect, got {s}");
    let loc = login_hdrs.get(header::LOCATION).unwrap().to_str().unwrap();
    let parsed = reqwest::Url::parse(loc).unwrap();
    let qp: std::collections::HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    *expected_nonce.lock().unwrap() = Some(qp["nonce"].clone());
    let oidc_cookie = extract_set_cookie_pair(&login_hdrs, "__Host-lab_oidc").unwrap();
    send(
        router,
        Request::get(format!(
            "/api/auth/oidc/callback?code=mock-code&state={}",
            qp["state"]
        ))
        .header(header::COOKIE, &oidc_cookie)
        .body(Body::empty())
        .unwrap(),
    )
    .await
}

#[tokio::test]
async fn oidc_omitted_email_verified_fails_closed_and_unknown_kid_refreshes_jwks() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (kp1, jwk1) = test_rsa_keypair();
    let (kp2, jwk2) = test_rsa_keypair();
    let kp1 = Arc::new(kp1);
    let kp2 = Arc::new(kp2);
    let n1 = URL_SAFE_NO_PAD.encode(&jwk1.n);
    let e1 = URL_SAFE_NO_PAD.encode(&jwk1.e);
    let n2 = URL_SAFE_NO_PAD.encode(&jwk2.n);
    let e2 = URL_SAFE_NO_PAD.encode(&jwk2.e);
    let use_key2 = Arc::new(AtomicBool::new(false));
    let omit_verified = Arc::new(AtomicBool::new(false));

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let issuer = format!("http://{mock_addr}");
    let expected_nonce: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));

    let mock_idp = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get({
                let iss = issuer.clone();
                move || {
                    let iss = iss.clone();
                    async move {
                        axum::Json(json!({
                            "issuer": iss,
                            "authorization_endpoint": format!("{iss}/authorize"),
                            "token_endpoint": format!("{iss}/token"),
                            "jwks_uri": format!("{iss}/jwks.json"),
                            "response_types_supported": ["code"],
                            "subject_types_supported": ["public"],
                            "id_token_signing_alg_values_supported": ["RS256"],
                        }))
                    }
                }
            }),
        )
        .route(
            "/jwks.json",
            axum::routing::get({
                let n1 = n1.clone();
                let e1 = e1.clone();
                let n2 = n2.clone();
                let e2 = e2.clone();
                let use_key2 = use_key2.clone();
                move || {
                    let n1 = n1.clone();
                    let e1 = e1.clone();
                    let n2 = n2.clone();
                    let e2 = e2.clone();
                    let use_key2 = use_key2.clone();
                    async move {
                        let (kid, n, e) = if use_key2.load(Ordering::SeqCst) {
                            ("oidc-k2", n2, e2)
                        } else {
                            ("oidc-k1", n1, e1)
                        };
                        axum::Json(json!({
                            "keys": [{
                                "kty": "RSA",
                                "use": "sig",
                                "alg": "RS256",
                                "kid": kid,
                                "n": n,
                                "e": e,
                            }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/token",
            axum::routing::post({
                let kp1 = kp1.clone();
                let kp2 = kp2.clone();
                let use_key2 = use_key2.clone();
                let omit_verified = omit_verified.clone();
                let iss = issuer.clone();
                let nonce_box = expected_nonce.clone();
                move || {
                    let kp1 = kp1.clone();
                    let kp2 = kp2.clone();
                    let use_key2 = use_key2.clone();
                    let omit_verified = omit_verified.clone();
                    let iss = iss.clone();
                    let nonce_box = nonce_box.clone();
                    async move {
                        let want_nonce = nonce_box.lock().unwrap().clone().unwrap();
                        let now = OffsetDateTime::now_utc().unix_timestamp();
                        let (kid, kp) = if use_key2.load(Ordering::SeqCst) {
                            ("oidc-k2", &kp2)
                        } else {
                            ("oidc-k1", &kp1)
                        };
                        let mut claims = json!({
                            "iss": iss,
                            "sub": "oidc-sub-rot",
                            "aud": "testlab-client",
                            "exp": now + 300,
                            "iat": now - 5,
                            "nonce": want_nonce,
                            "email": "rot.user@example.com",
                            "name": "Rot User",
                        });
                        if !omit_verified.load(Ordering::SeqCst) {
                            claims["email_verified"] = json!(true);
                        }
                        let id_token = sign_rs256_jwt(
                            kp,
                            &json!({ "alg": "RS256", "kid": kid, "typ": "JWT" }),
                            &claims,
                        );
                        axum::Json(json!({
                            "access_token": "mock-access-token",
                            "token_type": "Bearer",
                            "expires_in": 300,
                            "id_token": id_token,
                        }))
                    }
                }
            }),
        );

    let mock_task = tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_idp).await;
    });

    let h = local_auth_app(|c| {
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.oidc = Some(OidcConfig {
            issuer_url: issuer.clone(),
            client_id: "testlab-client".into(),
            client_secret: Some("testlab-secret".into()),
            redirect_url: Some("https://testlab.example.com/api/auth/oidc/callback".into()),
            allowed_domains: vec!["example.com".into()],
            require_verified_email: true,
            ..OidcConfig::default()
        });
    })
    .await;

    // 1. Warm discovery/JWKS cache with k1 + email_verified=true.
    let (s, _, _) = run_oidc_login_flow(&h.router, &expected_nonce).await;
    assert!(s.is_redirection(), "initial k1 login should succeed: {s}");

    // 2. Omitted email_verified claim must fail closed with 403 Forbidden.
    omit_verified.store(true, Ordering::SeqCst);
    let (s, _, body) = run_oidc_login_flow(&h.router, &expected_nonce).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "omitted email_verified must 403: {body}"
    );

    // 3. Rotate IdP signing key to unknown kid `oidc-k2` -> labd refreshes JWKS and succeeds!
    omit_verified.store(false, Ordering::SeqCst);
    use_key2.store(true, Ordering::SeqCst);
    let (s, _, body) = run_oidc_login_flow(&h.router, &expected_nonce).await;
    assert!(
        s.is_redirection(),
        "unknown kid must trigger JWKS refresh and succeed, got {s}: {body}"
    );

    mock_task.abort();
}

#[tokio::test]
async fn change_password_totp_disable_rate_limits_and_transactional_totp_and_last_admin() {
    let h = local_auth_app(|_| {}).await;
    let (alice_cookie, _) = bootstrap_admin(&h, ALICE, "correct-horse-battery-1").await;

    // 1. Rate-limit change_password after 5 wrong current_password attempts.
    for _ in 0..5 {
        let (s, _, _) = send(
            &h.router,
            Request::post("/api/auth/password")
                .header(header::COOKIE, &alice_cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "current_password": "wrong-password-1234",
                        "new_password": "new-valid-password-99"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    let (s, hdrs, _) = send(
        &h.router,
        Request::post("/api/auth/password")
            .header(header::COOKIE, &alice_cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "current_password": "correct-horse-battery-1",
                    "new_password": "new-valid-password-99"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(hdrs.contains_key(header::RETRY_AFTER));

    // 2. Transactional totp_confirm prevents double-enable overwrite, and totp_disable is rate-limited.
    let h2 = local_auth_app(|_| {}).await;
    let (cookie2, _) = bootstrap_admin(&h2, ALICE, "correct-horse-battery-2").await;
    let (s, _, setup) = send(
        &h2.router,
        Request::post("/api/auth/totp/setup")
            .header(header::COOKIE, &cookie2)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{setup}");
    let secret = setup["secret_base32"].as_str().unwrap().to_owned();
    let secret_bytes = data_encoding::BASE32_NOPAD
        .decode(secret.as_bytes())
        .unwrap();
    let now_step = OffsetDateTime::now_utc()
        .unix_timestamp()
        .div_euclid(TOTP_PERIOD_SECS);
    let code = totp_code_for_step(&secret_bytes, now_step);

    // First confirm succeeds.
    let (s, _, conf) = send(
        &h2.router,
        Request::post("/api/auth/totp/confirm")
            .header(header::COOKIE, &cookie2)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "code": code }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{conf}");

    // Directly testing transactional DB guard: second enable_user_totp_tx returns Conflict.
    let alice_rec = db::get_user_auth_record_by_login(&h2.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let dup = db::enable_user_totp_tx(
        &h2.state.db,
        alice_rec.user.id,
        "sealed-duplicate",
        now_step + 1,
        &["hash1".into()],
    )
    .await;
    assert!(
        matches!(dup, Err(lab_core::LabError::Conflict { .. })),
        "concurrent second TOTP enable must return Conflict, got {dup:?}"
    );

    // Rate-limit totp_disable after 5 wrong 2FA codes.
    for _ in 0..5 {
        let (s, _, _) = send(
            &h2.router,
            Request::post("/api/auth/totp/disable")
                .header(header::COOKIE, &cookie2)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "password": "correct-horse-battery-2",
                        "code": "000000"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    let (s, hdrs, _) = send(
        &h2.router,
        Request::post("/api/auth/totp/disable")
            .header(header::COOKIE, &cookie2)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "password": "correct-horse-battery-2",
                    "code": "000000"
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(hdrs.contains_key(header::RETRY_AFTER));

    // 3. Concurrent demotion & disable of the last 2 active admins always preserves >= 1 active admin.
    let (bob, _) = db::upsert_user(&h2.state.db, "bob@example.com", "Bob")
        .await
        .unwrap();
    db::update_user(&h2.state.db, bob.id, &lab_core::Role::Admin, &bob.quota)
        .await
        .unwrap();
    assert_eq!(db::count_active_admins(&h2.state.db).await.unwrap(), 2);

    let (r1, r2) = tokio::join!(
        db::update_user_checked(
            &h2.state.db,
            alice_rec.user.id,
            &lab_core::Role::Member,
            &alice_rec.user.quota
        ),
        db::set_user_disabled_checked(&h2.state.db, bob.id, true),
    );
    let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
    assert_eq!(
        ok_count, 1,
        "concurrent demote+disable of last 2 admins must allow exactly one (got r1={r1:?}, r2={r2:?})"
    );
    assert_eq!(
        db::count_active_admins(&h2.state.db).await.unwrap(),
        1,
        "Testlab must always retain at least one active admin"
    );
}
