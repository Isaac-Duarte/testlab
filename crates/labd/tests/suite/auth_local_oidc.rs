//! Comprehensive PostgreSQL-backed integration tests for Wave 2A (`auth-local-oidc`):
//! - First-boot bootstrap token (`#token=...` fragment, single-use)
//! - Invite-only signup (no open signup, no-echo error parsing, revoke unused invite)
//! - Argon2id password login, secure `__Host-lab_session` vs opt-in `lab_session` LAN cookies
//! - RFC 6238 TOTP 2FA enrollment, verification, replay rejection, recovery codes, lockout,
//!   and pre-2FA challenge rejection on `/api/machines` & `/api/me`
//! - Active revocation teardown for `/api/events` SSE streams and `/api/console/ws` tunnels
//! - User offboarding (`disabled_at` blocking login, sessions & API tokens) & admin role demotion
//! - Strict credential boundaries (`LocalSession` rejected on `POST /mcp`, Bearer-over-cookie precedence)
//! - Direct-exposure perimeter hardening (`trusted_proxies` rightmost-untrusted XFF, spoofed
//!   `CF-Connecting-IP` always ignored, `Origin` validation when `public_origin` is unset)
//! - Phase 5 Generic OIDC + PKCE S256 flow against a local mock OIDC server
//! - `labd init --dry-run` & live init, `labd user reset-password` & `labd user reset-totp`

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::routing::{get as axum_get, post as axum_post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lab_core::TokenScope;
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::*;
use labd::AppState;
use labd::auth_local::{LocalAuthState, TOTP_PERIOD_SECS, totp_code_for_step};
use labd::config::{Config, LocalAuthConfig, OidcConfig};
use labd::ratelimit::{parse_trusted_proxies, resolve_client_ip};

struct LocalAuthHarness {
    router: Router,
    state: AppState,
    _env: CompositeTestApp,
}

impl LocalAuthHarness {
    async fn req(
        &self,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(c) = cookie {
            b = b.header(header::COOKIE, c);
        }
        let req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .unwrap();
        send_raw(&self.router, req).await
    }

    async fn get(&self, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
        self.req("GET", uri, cookie, None).await
    }

    async fn post(
        &self,
        uri: &str,
        cookie: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        self.req("POST", uri, cookie, Some(body)).await
    }

    async fn bootstrap_admin(&self, email: &str, password: &str) -> (String, Value) {
        let token = self.state.local_auth.issue_bootstrap_token();
        let (status, headers, body) = self
            .post(
                "/api/auth/bootstrap",
                None,
                json!({ "token": token, "email": email, "display_name": "Alice Admin", "password": password }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "bootstrap failed: {body}");
        let name = if self.state.config.auth.local.allow_insecure_lan_cookie {
            "lab_session"
        } else {
            "__Host-lab_session"
        };
        (
            extract_set_cookie_pair(&headers, name).expect("session Set-Cookie"),
            body,
        )
    }

    async fn enroll_totp(&self, cookie: &str) -> (Vec<u8>, i64, String, Vec<String>, Value) {
        let (s, _, setup) = self
            .req("POST", "/api/auth/totp/setup", Some(cookie), None)
            .await;
        assert_eq!(s, StatusCode::OK, "{setup}");
        let secret_b32 = setup["secret_base32"].as_str().unwrap().to_owned();
        let secret_bytes = data_encoding::BASE32_NOPAD
            .decode(secret_b32.as_bytes())
            .unwrap();
        let now_step = OffsetDateTime::now_utc()
            .unix_timestamp()
            .div_euclid(TOTP_PERIOD_SECS);
        let enroll_code = totp_code_for_step(&secret_bytes, now_step);
        let (s, _, confirmed) = self
            .post(
                "/api/auth/totp/confirm",
                Some(cookie),
                json!({ "code": enroll_code }),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{confirmed}");
        let recovery_codes = confirmed["recovery_codes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        (secret_bytes, now_step, enroll_code, recovery_codes, setup)
    }
}

async fn local_auth_app(tweak: impl FnOnce(&mut Config)) -> LocalAuthHarness {
    let env = composite_test_app(Arc::new(FakeImages), |c| {
        c.auth.local = LocalAuthConfig::default();
        c.auth.oidc = None;
        tweak(c);
    })
    .await;
    LocalAuthHarness {
        router: env.app.router.clone(),
        state: env.app.state.clone(),
        _env: env,
    }
}

fn extract_set_cookie_pair(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::SET_COOKIE).iter().find_map(|val| {
        let first = val.to_str().ok()?.split(';').next()?;
        first
            .starts_with(&format!("{name}="))
            .then(|| first.to_owned())
    })
}

type ExpectedOidc = Arc<std::sync::Mutex<Option<(Option<String>, String)>>>;

struct MockOidc {
    issuer: String,
    expected: ExpectedOidc,
    use_key2: Arc<AtomicBool>,
    omit_verified: Arc<AtomicBool>,
    _guard: AbortOnDrop,
}

async fn start_mock_oidc(
    email: &'static str,
    name: &'static str,
    sub: &'static str,
    check_pkce: bool,
) -> MockOidc {
    let (kp1, jwk1) = test_rsa_keypair();
    let (kp2, jwk2) = test_rsa_keypair();
    let (kp1, kp2) = (Arc::new(kp1), Arc::new(kp2));
    let (n1, e1) = (
        URL_SAFE_NO_PAD.encode(&jwk1.n),
        URL_SAFE_NO_PAD.encode(&jwk1.e),
    );
    let (n2, e2) = (
        URL_SAFE_NO_PAD.encode(&jwk2.n),
        URL_SAFE_NO_PAD.encode(&jwk2.e),
    );
    let use_key2 = Arc::new(AtomicBool::new(false));
    let omit_verified = Arc::new(AtomicBool::new(false));
    let expected: ExpectedOidc = Arc::new(std::sync::Mutex::new(None));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());

    let mock_idp = Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum_get({
                let iss = issuer.clone();
                move || {
                    let iss = iss.clone();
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
                }
            }),
        )
        .route(
            "/jwks",
            axum_get({
                let use_key2 = Arc::clone(&use_key2);
                move || {
                    let (kid, n, e) = if use_key2.load(Ordering::SeqCst) {
                        ("oidc-k2", n2.clone(), e2.clone())
                    } else {
                        ("oidc-k1", n1.clone(), e1.clone())
                    };
                    async move {
                        axum::Json(json!({ "keys": [{ "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid, "n": n, "e": e }] }))
                    }
                }
            }),
        )
        .route(
            "/token",
            axum_post({
                let (iss, use_key2, omit_verified, expected) = (
                    issuer.clone(),
                    Arc::clone(&use_key2),
                    Arc::clone(&omit_verified),
                    Arc::clone(&expected),
                );
                move |body: String| {
                    let (iss, kp1, kp2, use_key2, omit_verified, expected) = (
                        iss.clone(),
                        Arc::clone(&kp1),
                        Arc::clone(&kp2),
                        Arc::clone(&use_key2),
                        Arc::clone(&omit_verified),
                        Arc::clone(&expected),
                    );
                    async move {
                        let (want_challenge, want_nonce) = expected.lock().unwrap().clone().unwrap();
                        if check_pkce {
                            let params: std::collections::HashMap<String, String> = body
                                .split('&')
                                .filter_map(|p| {
                                    let (k, v) = p.split_once('=')?;
                                    Some((
                                        percent_encoding::percent_decode_str(k).decode_utf8().ok()?.into_owned(),
                                        percent_encoding::percent_decode_str(v).decode_utf8().ok()?.into_owned(),
                                    ))
                                })
                                .collect();
                            assert_eq!(params.get("grant_type").map(String::as_str), Some("authorization_code"));
                            assert_eq!(params.get("code").map(String::as_str), Some("mock-auth-code"));
                            let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(params["code_verifier"].as_bytes()));
                            assert_eq!(computed, want_challenge.unwrap(), "PKCE S256 verifier mismatch");
                        }
                        let now = OffsetDateTime::now_utc().unix_timestamp();
                        let (kid, kp) = if use_key2.load(Ordering::SeqCst) { ("oidc-k2", &kp2) } else { ("oidc-k1", &kp1) };
                        let mut claims = json!({
                            "iss": iss, "sub": sub, "aud": "testlab-client",
                            "exp": now + 300, "iat": now - 5, "nonce": want_nonce,
                            "email": email, "name": name,
                        });
                        if !omit_verified.load(Ordering::SeqCst) {
                            claims["email_verified"] = json!(true);
                        }
                        let id_token = sign_rs256_jwt(kp, &json!({ "alg": "RS256", "kid": kid, "typ": "JWT" }), &claims);
                        axum::Json(json!({ "access_token": "mock-access-token", "token_type": "Bearer", "expires_in": 300, "id_token": id_token }))
                    }
                }
            }),
        );

    let guard = AbortOnDrop(tokio::spawn(async move {
        let _ = axum::serve(listener, mock_idp).await;
    }));
    MockOidc {
        issuer,
        expected,
        use_key2,
        omit_verified,
        _guard: guard,
    }
}

#[tokio::test]
async fn bootstrap_invite_only_login_and_no_echo() {
    let h = local_auth_app(|c| c.public_origin = Some("https://testlab.example.com".into())).await;

    let (s, _, st) = h.get("/api/auth/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["bootstrap_required"], true);
    assert_eq!(st["local_enabled"], true);

    let raw_tok = h.state.local_auth.issue_bootstrap_token();
    let url = LocalAuthState::format_bootstrap_url(
        h.state.config.public_origin.as_deref(),
        "127.0.0.1:7610",
        &raw_tok,
    );
    assert!(
        url.ends_with(&format!("/bootstrap#token={raw_tok}")) && !url.contains('?'),
        "{url}"
    );

    assert_eq!(
        h.post(
            "/api/auth/bootstrap",
            None,
            json!({ "token": "wrong", "email": ALICE, "password": "correct-horse-battery" })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    let (s, headers, boot_body) = h
        .post("/api/auth/bootstrap", None, json!({ "token": raw_tok, "email": ALICE, "display_name": "Alice", "password": "correct-horse-battery" }))
        .await;
    assert_eq!(s, StatusCode::OK, "{boot_body}");
    assert_eq!(boot_body["user"]["role"], "admin");
    let raw_set_cookie = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(
        raw_set_cookie.starts_with("__Host-lab_session=")
            && raw_set_cookie.contains("HttpOnly")
            && raw_set_cookie.contains("Secure")
            && raw_set_cookie.contains("SameSite=Lax")
    );
    let admin_cookie = extract_set_cookie_pair(&headers, "__Host-lab_session").unwrap();

    assert_eq!(
        h.post(
            "/api/auth/bootstrap",
            None,
            json!({ "token": raw_tok, "email": BOB, "password": "another-strong-pass" })
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        h.get("/api/auth/status", None).await.2["bootstrap_required"],
        false
    );
    assert_eq!(
        h.post(
            "/api/auth/invites/accept",
            None,
            json!({ "token": "nonexistent", "password": "strong-password-123" })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // No-echo JSON parsing: malformed body must not echo secret password values.
    let secret_pw = "SuperSecretLeakTestPassword123!";
    let (s, _, err_body) = send_raw(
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
    assert!(!err_body.to_string().contains(secret_pw), "{err_body}");

    // Admin creates a single-use invite for Bob; URL uses #token=... fragment.
    let (s, _, inv) = send_raw(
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
    assert!(
        inv["invite_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/invite#token={inv_token}"))
    );

    let (s, bob_hdrs, bob_resp) = h
        .post("/api/auth/invites/accept", None, json!({ "token": inv_token, "display_name": "Bob Member", "password": "bobs-secure-passphrase" }))
        .await;
    assert_eq!(s, StatusCode::OK, "{bob_resp}");
    assert_eq!(bob_resp["user"]["login"], BOB);
    assert_eq!(bob_resp["user"]["role"], "member");
    let bob_cookie = extract_set_cookie_pair(&bob_hdrs, "__Host-lab_session").unwrap();

    assert_eq!(
        h.post(
            "/api/auth/invites/accept",
            None,
            json!({ "token": inv_token, "password": "bobs-secure-passphrase" })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (s, _, me) = h.get("/api/me", Some(&bob_cookie)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["login"], BOB);

    assert_eq!(
        h.post(
            "/api/auth/login",
            None,
            json!({ "email": BOB, "password": "wrong-password-123" })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (s, login_hdrs, _) = h
        .post(
            "/api/auth/login",
            None,
            json!({ "email": BOB, "password": "bobs-secure-passphrase" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(extract_set_cookie_pair(&login_hdrs, "__Host-lab_session").is_some());
}

#[tokio::test]
async fn totp_enrollment_replay_recovery_lockout_and_pre_2fa_isolation() {
    let h = local_auth_app(|_| {}).await;
    let (admin_cookie, _) = h.bootstrap_admin(ALICE, "alice-very-strong-pass").await;

    let (secret_bytes, now_step, enroll_code, recovery_codes, setup) =
        h.enroll_totp(&admin_cookie).await;
    assert!(
        setup["otpauth_uri"]
            .as_str()
            .unwrap()
            .starts_with("otpauth://totp/Testlab:")
    );
    assert_eq!(recovery_codes.len(), 10);

    let rec = db::get_user_auth_record_by_login(&h.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let sealed = rec.totp_secret_sealed.as_deref().unwrap();
    assert!(
        sealed.starts_with("v1:") && !sealed.contains(setup["secret_base32"].as_str().unwrap())
    );

    let (s, hdrs, login_resp) = h
        .post(
            "/api/auth/login",
            None,
            json!({ "email": ALICE, "password": "alice-very-strong-pass" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{login_resp}");
    assert_eq!(login_resp["totp_required"], true);
    assert!(login_resp["user"].is_null() && hdrs.get(header::SET_COOKIE).is_none());
    let challenge = login_resp["challenge_token"].as_str().unwrap().to_owned();

    // Pre-2FA challenge token cannot satisfy /api/machines or /api/me (cookie or Bearer).
    for uri in ["/api/machines", "/api/me"] {
        assert_eq!(
            h.get(uri, Some(&format!("__Host-lab_session={challenge}")))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let req = Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {challenge}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send_raw(&h.router, req).await.0, StatusCode::UNAUTHORIZED);
    }

    assert_eq!(
        h.post(
            "/api/auth/totp/verify",
            None,
            json!({ "challenge_token": challenge, "code": enroll_code })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    let fresh_code = totp_code_for_step(&secret_bytes, now_step + 1);
    let (s, verify_hdrs, verify_body) = h
        .post(
            "/api/auth/totp/verify",
            None,
            json!({ "challenge_token": challenge, "code": fresh_code }),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{verify_body}");
    assert_eq!(verify_body["totp_required"], false);
    assert!(extract_set_cookie_pair(&verify_hdrs, "__Host-lab_session").is_some());

    let ch2 = h
        .post(
            "/api/auth/login",
            None,
            json!({ "email": ALICE, "password": "alice-very-strong-pass" }),
        )
        .await
        .2["challenge_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.post(
            "/api/auth/totp/verify",
            None,
            json!({ "challenge_token": ch2, "code": fresh_code })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.post(
            "/api/auth/totp/verify",
            None,
            json!({ "challenge_token": ch2, "code": recovery_codes[0] })
        )
        .await
        .0,
        StatusCode::OK
    );

    let ch3 = h
        .post(
            "/api/auth/login",
            None,
            json!({ "email": ALICE, "password": "alice-very-strong-pass" }),
        )
        .await
        .2["challenge_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        h.post(
            "/api/auth/totp/verify",
            None,
            json!({ "challenge_token": ch3, "code": recovery_codes[0] })
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    let mut locked = false;
    for _ in 0..6 {
        let (s, hdrs, _) = h
            .post(
                "/api/auth/totp/verify",
                None,
                json!({ "challenge_token": ch3, "code": "000000" }),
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
    let guacd_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind guacd");
    let guacd_addr = guacd_listener.local_addr().unwrap().to_string();
    let _guacd_guard = AbortOnDrop(tokio::spawn(async move {
        if let Ok((mut s, _)) = guacd_listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"4.args,8.hostname;").await;
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"5.ready,7.$conn01;").await;
            while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
        }
    }));

    let h = local_auth_app(|c| {
        c.guacd_addr = guacd_addr;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;
    let (admin_cookie, _) = h.bootstrap_admin(ALICE, "alice-admin-pass-123").await;

    let inv = h
        .post(
            "/api/auth/invites",
            Some(&admin_cookie),
            json!({ "email": BOB, "role": "admin" }),
        )
        .await
        .2;
    let (_, bob_hdrs, bob_resp) = h
        .post(
            "/api/auth/invites/accept",
            None,
            json!({ "token": inv["token"], "password": "bob-secret-pass-1234" }),
        )
        .await;
    let bob_cookie = extract_set_cookie_pair(&bob_hdrs, "lab_session").unwrap();
    let bob_id = bob_resp["user"]["id"].as_str().unwrap().to_owned();
    let (_, bob_api_secret) = db::create_token(
        &h.state.db,
        bob_id.parse().unwrap(),
        "bob-cli",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    // LocalSession rejected on /mcp (401 + WWW-Authenticate: Bearer); invalid Bearer never falls back to cookie.
    let (s, hdrs, _) = h
        .post(
            "/mcp",
            Some(&bob_cookie),
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(hdrs[header::WWW_AUTHENTICATE], "Bearer");

    let req = Request::get("/api/me")
        .header(header::AUTHORIZATION, "Bearer lab_00000000_invalid")
        .header(header::COOKIE, &bob_cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send_raw(&h.router, req).await.0, StatusCode::UNAUTHORIZED);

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

    let (srv_addr, _srv_guard) = serve_router(h.router.clone()).await;

    let (s, _, created) = h
        .post("/api/machines", Some(&bob_cookie), linux("bob-vm"))
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    wait_job_ok(
        &h.state.db,
        created["job"]["id"].as_str().unwrap().parse().unwrap(),
    )
    .await;
    let machine_id = created["machine"]["id"].as_str().unwrap();

    let (s, _, ticket) = h
        .post(
            &format!("/api/machines/{machine_id}/console"),
            Some(&bob_cookie),
            json!({"width": 1024, "height": 768, "dpi": 96}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{ticket}");
    let mut ws_req = format!(
        "ws://{srv_addr}/api/console/ws?token={}",
        ticket["token"].as_str().unwrap()
    )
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

    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let tokio_tungstenite::tungstenite::Message::Text(txt) = frame
                && txt.contains("5.ready")
            {
                return;
            }
        }
        panic!("console WS ended before ready");
    })
    .await
    .expect("console WS ready timeout");

    // Disable Bob -> tears down SSE + WS, invalidates cookie, Bearer token, and login.
    let (s, _, dis) = h
        .post(
            &format!("/api/users/{bob_id}/disable"),
            Some(&admin_cookie),
            json!({"disabled": true}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{dis}");
    assert!(dis["disabled_at"].is_string());

    assert!(
        tokio::time::timeout(Duration::from_secs(2), async {
            while sse_body.next().await.is_some() {}
        })
        .await
        .is_ok()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(frame)) = ws.next().await {
                if matches!(frame, tokio_tungstenite::tungstenite::Message::Close(_)) {
                    break;
                }
            }
        })
        .await
        .is_ok()
    );

    assert_eq!(
        h.get("/api/me", Some(&bob_cookie)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        bearer_call(&h.router, "GET", "/api/me", &bob_api_secret, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.post(
            "/api/auth/login",
            None,
            json!({ "email": BOB, "password": "bob-secret-pass-1234" })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Re-enable -> login works; demote -> active session revoked immediately.
    assert_eq!(
        h.req(
            "POST",
            &format!("/api/users/{bob_id}/enable"),
            Some(&admin_cookie),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    let (s, bob_hdrs2, _) = h
        .post(
            "/api/auth/login",
            None,
            json!({ "email": BOB, "password": "bob-secret-pass-1234" }),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let bob_cookie2 = extract_set_cookie_pair(&bob_hdrs2, "lab_session").unwrap();
    assert_eq!(
        h.req(
            "PATCH",
            &format!("/api/users/{bob_id}"),
            Some(&admin_cookie),
            Some(json!({"role": "member"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        h.get("/api/me", Some(&bob_cookie2)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn perimeter_trusted_proxies_xff_and_origin_fallback() {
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

    let docker_peer: SocketAddr = "172.18.0.5:44321".parse().unwrap();
    assert_eq!(
        resolve_client_ip(Some(docker_peer), &headers, &proxies),
        "203.0.113.50"
    );
    assert_eq!(
        resolve_client_ip(
            Some("198.51.100.7:12345".parse().unwrap()),
            &headers,
            &proxies
        ),
        "198.51.100.7"
    );

    let h = local_auth_app(|c| {
        c.public_origin = None;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;
    let (admin_cookie, _) = h.bootstrap_admin(ALICE, "alice-origin-pass-123").await;

    let cases = [
        (
            "GET",
            "/api/console/ws?token=abc",
            "lab.internal:7610",
            None,
            None,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "GET",
            "/api/console/ws?token=abc",
            "lab.internal:7610",
            Some("http://evil.internal"),
            None,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "GET",
            "/api/console/ws?token=abc",
            "lab.example.com",
            Some("http://lab.example.com"),
            None,
            Some(docker_peer),
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/api/auth/logout",
            "lab.internal:7610",
            None,
            None,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/api/auth/logout",
            "lab.internal:7610",
            Some("http://lab.internal:7610"),
            Some("same-site"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "POST",
            "/api/auth/logout",
            "lab.internal:7610",
            Some("http://lab.internal:7610"),
            Some("same-origin"),
            None,
            StatusCode::NO_CONTENT,
        ),
    ];
    for (method, uri, host, origin, sfs, peer, expected) in cases {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host)
            .header(header::COOKIE, &admin_cookie);
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        if let Some(s) = sfs {
            b = b.header("sec-fetch-site", s);
        }
        if peer.is_some() {
            b = b.header("x-forwarded-proto", "https");
        }
        let mut req = b.body(Body::empty()).unwrap();
        if let Some(p) = peer {
            req.extensions_mut().insert(ConnectInfo(p));
        }
        assert_eq!(
            send_raw(&h.router, req).await.0,
            expected,
            "{method} {uri} origin={origin:?} sfs={sfs:?}"
        );
    }
}

#[tokio::test]
async fn oidc_pkce_flow_against_local_mock_provider() {
    let mock = start_mock_oidc("oidc.user@example.com", "OIDC User", "oidc-sub-42", true).await;
    let h = local_auth_app(|c| {
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.oidc = Some(OidcConfig {
            issuer_url: mock.issuer.clone(),
            client_id: "testlab-client".into(),
            client_secret: Some("testlab-secret".into()),
            redirect_url: Some("https://testlab.example.com/api/auth/oidc/callback".into()),
            provider_name: Some("MockSSO".into()),
            allowed_domains: vec!["example.com".into()],
            ..OidcConfig::default()
        });
    })
    .await;

    let (s, _, st) = h.get("/api/auth/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["oidc_enabled"], true);
    assert_eq!(st["oidc_provider_name"], "MockSSO");

    let (s, login_hdrs, _) = h.get("/api/auth/oidc/login", None).await;
    assert!(s.is_redirection());
    let qp: std::collections::HashMap<String, String> =
        reqwest::Url::parse(login_hdrs[header::LOCATION].to_str().unwrap())
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
    assert_eq!(
        qp.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    *mock.expected.lock().unwrap() =
        Some((Some(qp["code_challenge"].clone()), qp["nonce"].clone()));
    let oidc_cookie = extract_set_cookie_pair(&login_hdrs, "__Host-lab_oidc").unwrap();
    let cb_uri = format!(
        "/api/auth/oidc/callback?code=mock-auth-code&state={}",
        qp["state"]
    );

    assert_eq!(h.get(&cb_uri, None).await.0, StatusCode::UNAUTHORIZED);
    let (s, cb_hdrs, _) = h.get(&cb_uri, Some(&oidc_cookie)).await;
    assert!(s.is_redirection() && cb_hdrs[header::LOCATION] == "/");
    let session_cookie = extract_set_cookie_pair(&cb_hdrs, "__Host-lab_session").unwrap();

    let (s, _, me) = h.get("/api/me", Some(&session_cookie)).await;
    assert_eq!(s, StatusCode::OK, "{me}");
    assert_eq!(me["login"], "oidc.user@example.com");
    assert_eq!(me["display_name"], "OIDC User");
    assert_eq!(me["role"], "admin");

    assert_eq!(
        h.get(&cb_uri, Some(&oidc_cookie)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn labd_init_dry_run_and_host_user_recovery_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("labd.toml");
    let key_path = tmp.path().join("key");
    let opts = labd::init::InitOptions {
        topology: labd::init::InitTopology::AllInOne,
        config_path: cfg_path.clone(),
        key_file: key_path.clone(),
        data_dir: tmp.path().join("data"),
        database_url: db::DEFAULT_DATABASE_URL.into(),
        listen: "127.0.0.1:7610".parse().unwrap(),
        public_origin: Some("https://testlab.example.com".into()),
        exposure: labd::init::ExposureMode::Caddy,
        dry_run: true,
        force: false,
        non_interactive: true,
    };
    let mut buf = Vec::new();
    let res = labd::init::run_init(opts.clone(), &mut buf).unwrap();
    assert!(!res.wrote_config && !cfg_path.exists() && !key_path.exists());
    assert!(
        String::from_utf8(buf)
            .unwrap()
            .contains("lab-node join http://127.0.0.1:7610")
    );

    let mut live_opts = opts;
    live_opts.dry_run = false;
    assert!(
        labd::init::run_init(live_opts, &mut Vec::new())
            .unwrap()
            .wrote_config
    );
    assert!(cfg_path.is_file() && key_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let h = local_auth_app(|_| {}).await;
    let (cookie, _) = h.bootstrap_admin(ALICE, "old-password-12345").await;
    let rec = db::get_user_auth_record_by_login(&h.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let sealed =
        labd::auth_local::seal_totp_secret(&h.state.secrets, rec.user.id, "JBSWY3DPEHPK3PXP")
            .unwrap();
    db::set_user_totp_secret(&h.state.db, rec.user.id, &sealed, 1)
        .await
        .unwrap();

    labd::init::reset_user_totp(&h.state.db, ALICE, &mut Vec::new())
        .await
        .unwrap();
    assert!(
        db::get_user_auth_record_by_login(&h.state.db, ALICE)
            .await
            .unwrap()
            .unwrap()
            .totp_secret_sealed
            .is_none()
    );
    assert_eq!(
        h.get("/api/me", Some(&cookie)).await.0,
        StatusCode::UNAUTHORIZED
    );

    labd::init::reset_user_password(
        &h.state.db,
        ALICE,
        Some(zeroize::Zeroizing::new("brand-new-password-99".into())),
        false,
        Some("https://testlab.example.com"),
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        h.post(
            "/api/auth/login",
            None,
            json!({ "email": ALICE, "password": "brand-new-password-99" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let mut out3 = Vec::new();
    let reset_tok = labd::init::reset_user_password(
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
    assert!(String::from_utf8(out3).unwrap().contains(&format!(
        "https://testlab.example.com/reset-password#token={reset_tok}"
    )));
    assert_eq!(
        h.post(
            "/api/auth/password-reset/confirm",
            None,
            json!({ "token": reset_tok, "new_password": "reset-via-link-pass-99" })
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn oidc_omitted_email_verified_fails_closed_and_unknown_kid_refreshes_jwks() {
    let mock = start_mock_oidc("rot.user@example.com", "Rot User", "oidc-sub-rot", false).await;
    let h = local_auth_app(|c| {
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.oidc = Some(OidcConfig {
            issuer_url: mock.issuer.clone(),
            client_id: "testlab-client".into(),
            client_secret: Some("testlab-secret".into()),
            redirect_url: Some("https://testlab.example.com/api/auth/oidc/callback".into()),
            allowed_domains: vec!["example.com".into()],
            require_verified_email: true,
            ..OidcConfig::default()
        });
    })
    .await;

    let run_flow = || async {
        let (s, hdrs, _) = h.get("/api/auth/oidc/login", None).await;
        assert!(s.is_redirection());
        let qp: std::collections::HashMap<String, String> =
            reqwest::Url::parse(hdrs[header::LOCATION].to_str().unwrap())
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect();
        *mock.expected.lock().unwrap() = Some((None, qp["nonce"].clone()));
        let cookie = extract_set_cookie_pair(&hdrs, "__Host-lab_oidc").unwrap();
        h.get(
            &format!(
                "/api/auth/oidc/callback?code=mock-code&state={}",
                qp["state"]
            ),
            Some(&cookie),
        )
        .await
    };

    assert!(run_flow().await.0.is_redirection());
    mock.omit_verified.store(true, Ordering::SeqCst);
    assert_eq!(run_flow().await.0, StatusCode::FORBIDDEN);
    mock.omit_verified.store(false, Ordering::SeqCst);
    mock.use_key2.store(true, Ordering::SeqCst);
    assert!(run_flow().await.0.is_redirection());
}

#[tokio::test]
async fn change_password_totp_disable_rate_limits_and_transactional_totp_and_last_admin() {
    let h = local_auth_app(|_| {}).await;
    let (alice_cookie, _) = h.bootstrap_admin(ALICE, "correct-horse-battery-1").await;

    for _ in 0..5 {
        assert_eq!(h.post("/api/auth/password", Some(&alice_cookie), json!({ "current_password": "wrong-password-1234", "new_password": "new-valid-password-99" })).await.0, StatusCode::UNAUTHORIZED);
    }
    let (s, hdrs, _) = h.post("/api/auth/password", Some(&alice_cookie), json!({ "current_password": "correct-horse-battery-1", "new_password": "new-valid-password-99" })).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(hdrs.contains_key(header::RETRY_AFTER));

    let h2 = local_auth_app(|_| {}).await;
    let (cookie2, _) = h2.bootstrap_admin(ALICE, "correct-horse-battery-2").await;
    let (_, now_step, _, _, _) = h2.enroll_totp(&cookie2).await;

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
        "{dup:?}"
    );

    for _ in 0..5 {
        assert_eq!(
            h2.post(
                "/api/auth/totp/disable",
                Some(&cookie2),
                json!({ "password": "correct-horse-battery-2", "code": "000000" })
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    let (s, hdrs, _) = h2
        .post(
            "/api/auth/totp/disable",
            Some(&cookie2),
            json!({ "password": "correct-horse-battery-2", "code": "000000" }),
        )
        .await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert!(hdrs.contains_key(header::RETRY_AFTER));

    // Concurrent demotion & disable of the last 2 active admins always preserves >= 1 active admin.
    let (bob, _) = db::upsert_user(&h2.state.db, BOB, "Bob").await.unwrap();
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
    assert_eq!(
        usize::from(r1.is_ok()) + usize::from(r2.is_ok()),
        1,
        "r1={r1:?}, r2={r2:?}"
    );
    assert_eq!(db::count_active_admins(&h2.state.db).await.unwrap(), 1);
}
