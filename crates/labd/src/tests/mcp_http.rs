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

async fn mcp_app_with_provider() -> (
    axum::Router,
    AppState,
    Arc<FakeProvider>,
    RsaKeyPair,
    tempfile::TempDir,
) {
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
    crate::providers::register(&mut providers, provider.clone());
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
    (crate::app(state.clone()), state, provider, kp, dir)
}

async fn mcp_app() -> (axum::Router, AppState, RsaKeyPair, tempfile::TempDir) {
    let (router, state, _provider, kp, dir) = mcp_app_with_provider().await;
    (router, state, kp, dir)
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

    // 3. tools/list only advertises lab:read + lab:vm tools (22 of 33; no guest/agent tools)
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

#[tokio::test]
async fn mcp_http_guest_unlock_and_send_keys_enforce_scope_and_prefix() {
    use lab_core::ExecOutput;

    let (router, state, provider, kp, _dir) = mcp_app_with_provider().await;
    let jwt = sign_human_jwt(&kp, ALICE);

    let mut ids = Vec::new();
    for name in ["ai-win-1", "corp-win-1"] {
        let req = Request::post("/api/machines")
            .header(header::HOST, "testlab.example.com")
            .header(CF_ACCESS_JWT_HEADER, &jwt)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "name": name,
                    "os": "windows",
                    "os_variant": "win11-24h2",
                    "size": "medium",
                    "take_clean_snapshot": false
                })
                .to_string(),
            ))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let job_id: uuid::Uuid = v["job"]["id"].as_str().unwrap().parse().unwrap();
        for _ in 0..100 {
            let job = crate::db::get_job(&state.db, job_id)
                .await
                .unwrap()
                .unwrap();
            if job.state == JobState::Succeeded {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        ids.push(v["machine"]["id"].as_str().unwrap().to_owned());
    }
    let (ai_id, other_id) = (ids[0].clone(), ids[1].clone());

    for mid in [&ai_id, &other_id] {
        crate::images::store::insert_guest(
            &state.db,
            &state.secrets,
            &crate::images::store::GuestRecord {
                machine_id: mid.parse().unwrap(),
                image_id: None,
                hostname: "win-host".into(),
                username: "labadmin".into(),
                password: "WinPassword99".into(),
                seed_path: None,
            },
        )
        .await
        .unwrap();
    }
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|_prog, _args| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: "EXPLORER=1;LOGONUI=0;DISC=\n".into(),
            stderr: String::new(),
        })
    }));

    let alice = crate::db::get_user_by_login(&state.db, ALICE)
        .await
        .unwrap()
        .unwrap();

    // 1. Token without `lab:guest` (only `lab:read` + `lab:vm`) is denied on both MCP and REST.
    let (_tok_no_guest, no_guest_secret) = crate::db::create_token(
        &state.db,
        alice.id,
        "no-guest",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    for (tool, args) in [
        ("guest_unlock", json!({ "machine": "ai-win-1" })),
        (
            "guest_send_keys",
            json!({ "machine": "ai-win-1", "keys": ["Enter"] }),
        ),
        (
            "guest_mouse",
            json!({ "machine": "ai-win-1", "action": "click", "x": 0, "y": 0 }),
        ),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &no_guest_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["result"]["isError"], true,
            "{tool} must require lab:guest"
        );
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("lab:guest")
        );
    }

    // Direct REST routes also reject token lacking `lab:guest` with 403.
    for (path, payload) in [
        (format!("/api/machines/{ai_id}/unlock"), json!({})),
        (
            format!("/api/machines/{ai_id}/keys"),
            json!({ "keys": ["Enter"] }),
        ),
        (
            format!("/api/machines/{ai_id}/mouse"),
            json!({ "action": "click", "x": 0, "y": 0 }),
        ),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(&path)
            .header(header::HOST, "testlab.example.com")
            .header(header::AUTHORIZATION, format!("Bearer {no_guest_secret}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "path={path}");
    }

    // 2. Token with `lab:read` + `lab:guest` + `machine_prefix: Some("ai-")`:
    let (_tok_guest, guest_secret) = crate::db::create_token(
        &state.db,
        alice.id,
        "guest-scoped",
        &[TokenScope::Read, TokenScope::Guest],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    // tools/list includes both new guest tools.
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"guest_unlock"));
    assert!(names.contains(&"guest_send_keys"));
    assert!(names.contains(&"guest_mouse"));

    // Targeting machine outside `ai-` prefix fails for all guest tools.
    for (tool, args) in [
        ("guest_unlock", json!({ "machine": other_id })),
        (
            "guest_send_keys",
            json!({ "machine": other_id, "keys": ["Enter"] }),
        ),
        (
            "guest_mouse",
            json!({ "machine": other_id, "action": "click", "x": 0, "y": 0 }),
        ),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &guest_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true, "{tool} must enforce prefix");
    }

    // Targeting `ai-win-1` succeeds for both `guest_unlock` and `guest_send_keys`!
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "guest_unlock", "arguments": { "machine": "ai-win-1" } }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let unlock_json: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(unlock_json["unlocked"], true);
    assert_eq!(unlock_json["method"], "already_unlocked");
    assert!(!body.contains("WinPassword99"));

    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "guest_send_keys",
                "arguments": { "machine": "ai-win-1", "keys": ["Win+R"], "text": "cmd\n" }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let keys_json: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(keys_json["events_sent"], 5);

    // guest_screenshot reports native pixel dimensions for guest_mouse.
    *provider.screenshot_bytes.lock().unwrap() = Some(
        lab_libvirt::screenshot::encode_rgb8_png(640, 480, &vec![0u8; 640 * 480 * 3]).unwrap(),
    );
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": { "name": "guest_screenshot", "arguments": { "machine": "ai-win-1" } }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let text = v["result"]["content"][1]["text"].as_str().unwrap();
    assert!(text.contains("640x480 px"), "{text}");
    assert!(text.contains("guest_mouse"), "{text}");

    // guest_mouse succeeds on `ai-win-1` and returns resolved framebuffer dimensions.
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "guest_mouse",
                "arguments": { "machine": "ai-win-1", "action": "click", "x": 320, "y": 240 }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let mouse_json: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(mouse_json["action"], "click");
    assert_eq!(mouse_json["x"], 320);
    assert_eq!(mouse_json["y"], 240);
    assert_eq!(mouse_json["screen_width"], 640);
    assert_eq!(mouse_json["screen_height"], 480);
}
