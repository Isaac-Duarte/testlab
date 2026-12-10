//! Tests for the native Streamable HTTP MCP endpoint (`POST /mcp`).

use std::collections::HashMap;

use aws_lc_rs::signature::RsaKeyPair;
use axum::http::header;
use lab_core::TokenScope;
use time::OffsetDateTime;

use super::*;
use crate::auth::{CF_ACCESS_JWT_HEADER, CloudflareAccessAuth, CompositeAuth};
use crate::capacity::FixedProbe;
use crate::config::{AuthConfig, CloudflareAccessConfig, Config};
use crate::providers::Registry;
use crate::state::{AppState, Deps};
use crate::test_support::{sign_rs256_jwt, test_rsa_keypair as make_cf_keys};

fn sign_human_jwt(kp: &RsaKeyPair, email: &str) -> String {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    sign_rs256_jwt(
        kp,
        &json!({ "alg": "RS256", "kid": "k1" }),
        &json!({
            "iss": "https://your-team.cloudflareaccess.com",
            "aud": ["aud-web"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "human-1",
            "email": email,
        }),
    )
}

async fn mcp_app() -> (axum::Router, AppState, RsaKeyPair, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let (kp, jwk) = make_cf_keys();
    let cf_cfg = CloudflareAccessConfig {
        team_domain: "your-team.cloudflareaccess.com".into(),
        aud: vec!["aud-web".into()],
        allowed_emails: vec![ALICE.into()],
    };
    let config = Config {
        data_dir: dir.path().to_owned(),
        allowed_hosts: vec!["testlab.example.com".into()],
        public_origin: Some("https://testlab.example.com".into()),
        auth: AuthConfig {
            cloudflare_access: Some(cf_cfg.clone()),
        },
        ..Config::default()
    };
    let db = db::open(&config.db_path()).await.unwrap();
    let provider = Arc::new(FakeProvider::new());
    let mut providers = Registry::new();
    crate::providers::register(&mut providers, provider);
    let mut keys = HashMap::new();
    keys.insert("k1".to_owned(), jwk);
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
    crate::lifecycle::init(&state).await.unwrap();
    (crate::app(state.clone()), state, kp, dir)
}

async fn mcp_post(
    router: &axum::Router,
    token: &str,
    accept: &str,
    payload: Value,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, accept)
        .body(Body::from(payload.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn mcp_http_auth_methods_and_405() {
    let (router, _state, kp, _dir) = mcp_app().await;

    // GET and DELETE /mcp -> 405 Method Not Allowed.
    for method in ["GET", "DELETE"] {
        let req = Request::builder()
            .method(method)
            .uri("/mcp")
            .header(header::HOST, "testlab.example.com")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    // Cloudflare Access browser JWT is rejected on /mcp (Bearer token ONLY).
    let jwt = sign_human_jwt(&kp, ALICE);
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(CF_ACCESS_JWT_HEADER, jwt)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong Host / Origin rejected with 403.
    let req = Request::post("/mcp")
        .header(header::HOST, "rebind.evil")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn mcp_http_rpc_scopes_prefix_and_sse_streaming() {
    let (router, state, _kp, _dir) = mcp_app().await;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();

    // Mint a scoped, prefixed token (`lab:read` + `lab:vm`, prefix `ai-`, no `lab:guest`).
    let (_, secret) = db::create_token(
        &state.db,
        alice.id,
        "claude-code",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    // 1. initialize
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(v["result"]["serverInfo"]["name"], "labd");

    // 2. notifications/initialized -> 202 Accepted (empty body)
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert!(body.is_empty());

    // 3. tools/list only advertises lab:read + lab:vm tools (22 of 30; no guest/agent tools)
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    let tools = v["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 22);
    assert!(!tools.iter().any(|t| t["name"] == "guest_exec"));
    assert!(!tools.iter().any(|t| t["name"] == "install_agent"));

    // 4. Calling out-of-scope tool (`guest_exec`) is refused with isError: true
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "guest_exec", "arguments": { "machine": "ai-1", "command": "id" } }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("lab:guest")
    );

    // 5. Creating machine outside `ai-` prefix is refused.
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "create_machine",
                "arguments": { "name": "not-prefixed", "os_variant": "ubuntu-24.04-server" }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // 6. Creating machine inside `ai-` prefix with `Accept: text/event-stream` streams SSE
    //    with `X-Accel-Buffering: no`, `Cache-Control: no-cache`, and final `data: <json>`.
    let (s, headers, body) = mcp_post(
        &router,
        &secret,
        "application/json, text/event-stream",
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "create_machine",
                "arguments": {
                    "name": "ai-box-1",
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false,
                    "wait": true
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    let data_line = body
        .lines()
        .find_map(|l| l.strip_prefix("data: "))
        .expect("SSE data event");
    let rpc: Value = serde_json::from_str(data_line).unwrap();
    assert_eq!(rpc["id"], 5);
    assert!(rpc["result"].get("isError").is_none());
    let payload_text = rpc["result"]["content"][0]["text"].as_str().unwrap();
    let created: Value = serde_json::from_str(payload_text).unwrap();
    assert_eq!(created["machine"]["name"], "ai-box-1");
    assert_eq!(created["job"]["state"], "succeeded");
}
