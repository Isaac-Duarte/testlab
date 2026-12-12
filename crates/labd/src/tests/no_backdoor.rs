//! The production app (what `labd` serves) has none of E2E fake mode and rejects forged
//! headers, bad JWTs, Cloudflare Service Token JWTs, and invalid/revoked/expired Bearer tokens.
//! Fake mode lives in `labd::e2e` (feature `e2e`, binary `labd-e2e`); `./ci.sh` also checks the
//! `labd` binary for its markers.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lab_core::TokenScope;
use time::OffsetDateTime;

use super::*;
use crate::auth::CF_ACCESS_JWT_HEADER;
use crate::config::CloudflareAccessConfig;
use crate::test_support::{sign_rs256_jwt as sign_jwt, test_rsa_keypair};

/// What `main` builds: `CompositeAuth` (Bearer API tokens + Cloudflare Access RS256 JWKS).
async fn production_app() -> CompositeTestApp {
    composite_test_app(Arc::new(FakeImages), |c| {
        c.auth.cloudflare_access = Some(CloudflareAccessConfig {
            team_domain: "your-team.cloudflareaccess.com".into(),
            aud: vec!["aud-prod-1".into()],
            allowed_emails: vec!["owner@example.com".into()],
        });
    })
    .await
}

async fn send_from(
    router: &axum::Router,
    mut req: Request<Body>,
    peer_octet: u8,
) -> (StatusCode, String, String) {
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [10, 0, 0, peer_octet],
            40000,
        ))));
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, ctype, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn production_app_ignores_e2e_and_forged_headers() {
    let env = production_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    for (idx, (name, value)) in [
        ("x-testlab-test-user", "owner@example.com"),
        ("cookie", "testlab_test_user=owner@example.com"),
        ("x-test-user", "owner@example.com"),
        // Never trust unsigned Cloudflare email header!
        ("cf-access-authenticated-user-email", "owner@example.com"),
        // Tailscale headers are completely ignored.
        ("tailscale-user-login", "owner@example.com"),
    ]
    .into_iter()
    .enumerate()
    {
        let req = Request::get("/api/me")
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        let (s, _, body) = send_from(&router, req, (idx + 1) as u8).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{name} was accepted: {body}");
        assert!(!body.contains("owner@example.com"), "{name}: {body}");
    }
    assert!(db::list_users(&state.db).await.unwrap().is_empty());
}

#[tokio::test]
async fn production_app_rejects_bad_jwts_and_service_tokens() {
    let env = production_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let kp = env.rsa_keypair;
    let now = OffsetDateTime::now_utc().unix_timestamp();

    // 1. Cloudflare Service Token JWT (sub: "", no email, only common_name) must be rejected.
    let svc_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "",
            "common_name": "svc-client-id.access",
        }),
    );
    let (s, _, _) = send_from(
        &router,
        Request::get("/api/me")
            .header(CF_ACCESS_JWT_HEADER, &svc_jwt)
            .body(Body::empty())
            .unwrap(),
        10,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // 2. Valid JWT signed by wrong key / wrong aud / expired / alg=none -> 401.
    let (other_kp, _) = test_rsa_keypair();
    let wrong_key_jwt = sign_jwt(
        &other_kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "u1",
            "email": "owner@example.com",
        }),
    );
    let wrong_aud_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["wrong-aud"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "u1",
            "email": "owner@example.com",
        }),
    );
    let expired_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now - 120,
            "iat": now - 300,
            "type": "app",
            "sub": "u1",
            "email": "owner@example.com",
        }),
    );
    let none_jwt = format!(
        "{}.{}.",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"none","kid":"kid-1"}"#),
        URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "iss": "https://your-team.cloudflareaccess.com",
                "aud": ["aud-prod-1"],
                "exp": now + 300,
                "iat": now - 10,
                "type": "app",
                "sub": "u1",
                "email": "owner@example.com",
            }))
            .unwrap()
        )
    );
    for (idx, bad) in [wrong_key_jwt, wrong_aud_jwt, expired_jwt, none_jwt]
        .into_iter()
        .enumerate()
    {
        let (s, _, _) = send_from(
            &router,
            Request::get("/api/me")
                .header(CF_ACCESS_JWT_HEADER, bad)
                .body(Body::empty())
                .unwrap(),
            (20 + idx) as u8,
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    // 3. Valid JWT for an email NOT in allowed_emails -> 403 Forbidden (no open signup).
    let unlisted_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "stranger-1",
            "email": "stranger@example.com",
        }),
    );
    let (s, _, _) = send_from(
        &router,
        Request::get("/api/me")
            .header(CF_ACCESS_JWT_HEADER, unlisted_jwt)
            .body(Body::empty())
            .unwrap(),
        30,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert!(db::list_users(&state.db).await.unwrap().is_empty());

    // 4. Valid JWT for allowlisted owner succeeds and provisions Admin.
    let valid_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "owner-sub",
            "email": "owner@example.com",
        }),
    );
    let (s, _, body) = send_from(
        &router,
        Request::get("/api/me")
            .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
            .body(Body::empty())
            .unwrap(),
        31,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("owner@example.com"));

    // 5. Invalid Bearer token MUST NOT fall back to a valid Cloudflare Access JWT on the same request.
    let (s, _, _) = send_from(
        &router,
        Request::get("/api/me")
            .header("authorization", "Bearer lab_00000000_invalid")
            .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
            .body(Body::empty())
            .unwrap(),
        32,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // 6. Revoked and expired Bearer tokens are rejected immediately.
    let owner = db::get_user_by_login(&state.db, "owner@example.com")
        .await
        .unwrap()
        .unwrap();
    let (tok, secret) = db::create_token(
        &state.db,
        owner.id,
        "revoked-tok",
        &[TokenScope::Read],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    db::revoke_token(&state.db, tok.id).await.unwrap();
    let (s, _, _) = send_from(
        &router,
        Request::get("/api/me")
            .header("authorization", format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap(),
        33,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (_exp_tok, exp_secret) = db::create_token(
        &state.db,
        owner.id,
        "expired-tok",
        &[TokenScope::Read],
        None,
        Some(db::now() - time::Duration::seconds(10)),
    )
    .await
    .unwrap();
    let (s, _, _) = send_from(
        &router,
        Request::get("/api/me")
            .header("authorization", format!("Bearer {exp_secret}"))
            .body(Body::empty())
            .unwrap(),
        34,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn production_app_has_no_test_reset_route() {
    let env = production_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    db::upsert_user(&state.db, "someone@example.com", "Someone")
        .await
        .unwrap();
    for path in ["/__test/reset", "/api/__test/reset"] {
        let req = Request::post(path)
            .header("content-type", "application/json")
            .header("x-testlab-test-user", "admin@example.com")
            .body(Body::from(r#"{"fixture":"default"}"#))
            .unwrap();
        let (s, ctype, body) = send_from(&router, req, 40).await;
        assert!(
            !ctype.contains("json") || !s.is_success(),
            "{path}: {s} {ctype} {body}"
        );
        assert!(!body.contains("TESTLAB-E2E-FAKE-MODE"), "{path}: {body}");
    }
    assert_eq!(db::list_users(&state.db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn track_a_csp_headers_cswsh_origin_www_authenticate_concurrency_and_ssrf() {
    use axum::http::header;

    let env = composite_test_app(Arc::new(FakeImages), |c| {
        c.allowed_hosts = vec!["testlab.example.com".into()];
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.cloudflare_access = Some(CloudflareAccessConfig {
            team_domain: "your-team.cloudflareaccess.com".into(),
            aud: vec!["aud-prod-1".into()],
            allowed_emails: vec!["owner@example.com".into()],
        });
    })
    .await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let kp = env.rsa_keypair;

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let valid_jwt = sign_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "kid-1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-prod-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "user-uuid-1",
            "email": "owner@example.com"
        }),
    );

    // Helper to send a request to production_app and return full response headers.
    let send = |mut req: Request<Body>| {
        let r = router.clone();
        async move {
            req.headers_mut().insert(
                "cf-connecting-ip",
                axum::http::HeaderValue::from_static("198.51.100.77"),
            );
            req.headers_mut().insert(
                header::HOST,
                axum::http::HeaderValue::from_static("testlab.example.com"),
            );
            r.oneshot(req).await.unwrap()
        }
    };

    // 1. Profile 1 (API/MCP): strict API CSP, Cache-Control: no-store, global security headers.
    let resp = send(
        Request::get("/api/me")
            .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_SECURITY_POLICY],
        crate::hardening::API_CSP
    );
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        resp.headers()["permissions-policy"],
        crate::hardening::PERMISSIONS_POLICY
    );
    assert_eq!(resp.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(
        resp.headers()["cross-origin-resource-policy"],
        "same-origin"
    );

    // /mcp 401 emits WWW-Authenticate: Bearer + Cache-Control: no-store + API CSP.
    let resp = send(
        Request::post("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        resp.headers()[header::CONTENT_SECURITY_POLICY],
        crate::hardening::API_CSP
    );

    // 2. Profile 2 (SPA): hashed script-src (no unsafe-inline in script-src), wss: only for https origin.
    let resp = send(Request::get("/").body(Body::empty()).unwrap()).await;
    let spa_csp = resp.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    let script_dir = spa_csp
        .split(';')
        .find(|d| d.trim().starts_with("script-src "))
        .unwrap();
    assert!(!script_dir.contains("unsafe-inline"), "{spa_csp}");
    assert!(script_dir.contains("'sha256-"), "{spa_csp}");
    assert!(spa_csp.contains("connect-src 'self' wss:;"), "{spa_csp}");

    // 3. Profile 3 (Docs): Starlight CSP with wasm-unsafe-eval.
    let resp = send(Request::get("/docs/").body(Body::empty()).unwrap()).await;
    assert_eq!(
        resp.headers()[header::CONTENT_SECURITY_POLICY],
        crate::hardening::DOCS_CSP
    );

    // 4. WebSocket CSWSH defense: missing or mismatched Origin on `/api/console/ws` -> 403.
    let resp = send(
        Request::get("/api/console/ws?token=abc")
            .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "missing Origin on /api/console/ws must be blocked"
    );

    let resp = send(
        Request::get("/api/console/ws?token=abc")
            .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 5. Bounded concurrency caps return 503 when saturated.
    {
        let _held = state
            .http_concurrency
            .clone()
            .acquire_many_owned(crate::state::MAX_HTTP_IN_FLIGHT as u32)
            .await
            .unwrap();
        let resp = send(Request::get("/api/health").body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    {
        let _held = state
            .sse_concurrency
            .clone()
            .acquire_many_owned(crate::state::MAX_SSE_STREAMS as u32)
            .await
            .unwrap();
        let resp = send(
            Request::get("/api/events")
                .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    {
        let _held = state
            .ws_concurrency
            .clone()
            .acquire_many_owned(crate::state::MAX_CONSOLE_WS as u32)
            .await
            .unwrap();
        let resp = send(
            Request::get("/api/console/ws?token=abc")
                .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
                .header(header::ORIGIN, "https://testlab.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    // 6. SSRF defense: pack creation rejects http:// and private/metadata artifact URLs with 400.
    for bad_url in [
        "http://downloads.example.com/tool.msi",
        "https://127.0.0.1/tool.msi",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/tool.msi",
        "https://localhost/tool.msi",
    ] {
        let resp = send(
            Request::post("/api/packs")
                .header(CF_ACCESS_JWT_HEADER, &valid_jwt)
                .header(header::ORIGIN, "https://testlab.example.com")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "manifest": {
                            "schema_version": 1,
                            "slug": "ssrf-test",
                            "name": "SSRF Test",
                            "os": {
                                "windows": {
                                    "mode": "automatic",
                                    "shell": "powershell",
                                    "artifact": {
                                        "default_source": "download",
                                        "default_url": bad_url,
                                        "fallback_filename": "tool.msi",
                                        "magic_check": "msi"
                                    },
                                    "install": { "script": "exit 0" }
                                }
                            }
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "bad artifact url {bad_url} must be rejected"
        );
    }
}
