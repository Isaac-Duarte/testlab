//! The production app (what `labd` serves) has none of E2E fake mode and rejects forged
//! headers, bad JWTs, Cloudflare Service Token JWTs, and invalid/revoked/expired Bearer tokens.
//! Fake mode lives in `labd::e2e` (feature `e2e`, binary `labd-e2e`); `./ci.sh` also checks the
//! `labd` binary for its markers.

use std::collections::HashMap;

use aws_lc_rs::signature::RsaKeyPair;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lab_core::TokenScope;
use time::OffsetDateTime;

use super::*;
use crate::auth::{CF_ACCESS_JWT_HEADER, CloudflareAccessAuth, CompositeAuth};
use crate::capacity::FixedProbe;
use crate::config::{AuthConfig, CloudflareAccessConfig, Config};
use crate::providers::Registry;
use crate::state::{AppState, Deps};
use crate::test_support::{sign_rs256_jwt as sign_jwt, test_rsa_keypair};

/// What `main` builds: `CompositeAuth` (Bearer API tokens + Cloudflare Access RS256 JWKS).
async fn production_app() -> (axum::Router, AppState, RsaKeyPair, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let (kp, jwk) = test_rsa_keypair();
    let cf_cfg = CloudflareAccessConfig {
        team_domain: "your-team.cloudflareaccess.com".into(),
        aud: vec!["aud-prod-1".into()],
        allowed_emails: vec!["owner@example.com".into()],
    };
    let config = Config {
        data_dir: dir.path().to_owned(),
        auth: AuthConfig {
            cloudflare_access: Some(cf_cfg.clone()),
        },
        ..Config::default()
    };
    let db = crate::db::open(&config.db_path()).await.unwrap();
    let mut providers = Registry::new();
    crate::providers::register(&mut providers, Arc::new(FakeProvider::new()));
    let mut keys = HashMap::new();
    keys.insert("kid-1".to_owned(), jwk);
    let cf = CloudflareAccessAuth::with_static_keys(cf_cfg, keys);
    let auth = Arc::new(CompositeAuth::new(db.clone(), Some(cf)));
    let state = AppState::new(Deps {
        config,
        db,
        providers,
        auth,
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    });
    (crate::app(state.clone()), state, kp, dir)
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
    let (router, state, _kp, _dir) = production_app().await;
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
    let (router, state, kp, _dir) = production_app().await;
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
    let (router, state, _kp, _dir) = production_app().await;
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
