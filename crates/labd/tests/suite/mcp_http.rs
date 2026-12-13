//! Tests for the native Streamable HTTP MCP endpoint (`POST /mcp`).

use aws_lc_rs::signature::RsaKeyPair;
use axum::http::header;
use lab_core::TokenScope;

use super::*;
use labd::auth::CF_ACCESS_JWT_HEADER;
use labd::config::CloudflareAccessConfig;

fn sign_human_jwt(kp: &RsaKeyPair, email: &str) -> String {
    sign_cf_jwt(kp, "your-team.cloudflareaccess.com", "aud-web", email)
}

async fn mcp_app_with_provider() -> CompositeTestApp {
    composite_test_app(Arc::new(FakeImages), |c| {
        c.allowed_hosts = vec!["testlab.example.com".into()];
        c.public_origin = Some("https://testlab.example.com".into());
        c.auth.cloudflare_access = Some(CloudflareAccessConfig {
            team_domain: "your-team.cloudflareaccess.com".into(),
            aud: vec!["aud-web".into()],
            allowed_emails: vec![ALICE.into()],
        });
    })
    .await
}

async fn mcp_app() -> CompositeTestApp {
    mcp_app_with_provider().await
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
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let kp = env.rsa_keypair;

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
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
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

    // 3. tools/list only advertises lab:read + lab:vm tools (no guest/packs tools)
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
    let expected_read_vm =
        lab_mcp::schema::tool_definitions_for(Some(&[TokenScope::Read, TokenScope::Vm])).len();
    assert_eq!(tools.len(), expected_read_vm);
    assert!(tools.iter().any(|t| t["name"] == "get_trajectory"));
    assert!(tools.iter().any(|t| t["name"] == "rename_machine"));
    assert!(tools.iter().any(|t| t["name"] == "attach_media"));
    assert!(tools.iter().any(|t| t["name"] == "eject_media"));
    assert!(tools.iter().any(|t| t["name"] == "delete_image"));
    assert!(tools.iter().any(|t| t["name"] == "list_nodes"));
    assert!(tools.iter().any(|t| t["name"] == "hibernate_machine"));
    assert!(tools.iter().any(|t| t["name"] == "list_recordings"));
    assert!(tools.iter().any(|t| t["name"] == "clone_machine"));
    assert!(tools.iter().any(|t| t["name"] == "list_packs"));
    assert!(tools.iter().any(|t| t["name"] == "list_runbooks"));
    assert!(!tools.iter().any(|t| t["name"] == "guest_exec"));
    assert!(!tools.iter().any(|t| t["name"] == "install_pack"));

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

    let env = mcp_app_with_provider().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let kp = env.rsa_keypair;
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
        let job_id: uuid::Uuid = v["job"]["id"]
            .as_str()
            .expect("job id")
            .parse()
            .expect("uuid");
        wait_job_ok(&state.db, job_id).await;
        ids.push(v["machine"]["id"].as_str().expect("machine id").to_owned());
    }
    let (ai_id, other_id) = (ids[0].clone(), ids[1].clone());

    for mid in [&ai_id, &other_id] {
        labd::images::store::insert_guest(
            &state.db,
            &state.secrets,
            &labd::images::store::GuestRecord {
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

    let alice = labd::db::get_user_by_login(&state.db, ALICE)
        .await
        .unwrap()
        .unwrap();

    // 1. Token without `lab:guest` (only `lab:read` + `lab:vm`) is denied on both MCP and REST.
    let (_tok_no_guest, no_guest_secret) = labd::db::create_token(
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
    let (_tok_guest, guest_secret) = labd::db::create_token(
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
    *provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(640, 480, &vec![0u8; 640 * 480 * 3]).unwrap());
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

#[tokio::test]
async fn mcp_http_batch_lifecycle_cancel_and_progress_streaming() {
    let env = mcp_app_with_provider().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let kp = env.rsa_keypair;
    let jwt = sign_human_jwt(&kp, ALICE);

    // Create one machine outside the `ai-` prefix as Alice via Cloudflare Access JWT.
    let req = Request::post("/api/machines")
        .header(header::HOST, "testlab.example.com")
        .header(CF_ACCESS_JWT_HEADER, &jwt)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "name": "corp-box",
                "os": "linux",
                "os_variant": "ubuntu-24.04-server",
                "size": "small",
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
    let corp_id = v["machine"]["id"].as_str().unwrap().to_owned();
    let corp_job_id: uuid::Uuid = v["job"]["id"]
        .as_str()
        .expect("job id")
        .parse()
        .expect("uuid");
    wait_job_ok(&state.db, corp_job_id).await;

    let alice = labd::db::get_user_by_login(&state.db, ALICE)
        .await
        .unwrap()
        .unwrap();

    // 1. Read-only token (`lab:read`) is denied for all 4 new `lab:vm` tools.
    let (_ro_tok, ro_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "read-only",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    for (tool, args) in [
        (
            "create_machines",
            json!({ "name": "ai-x", "count": 2, "os_variant": "ubuntu-24.04-server" }),
        ),
        (
            "set_expiry",
            json!({ "machine": corp_id, "expires_in_days": 7 }),
        ),
        (
            "keep_running",
            json!({ "machine": corp_id, "keep_running": true }),
        ),
        ("cancel_job", json!({ "job_id": corp_job_id })),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &ro_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true, "{tool} must require lab:vm");
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("lab:vm")
        );
    }

    // 2. Prefix-scoped `lab:read + lab:vm` token (`ai-`):
    let (_vm_tok, vm_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "vm-scoped",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    // Batch create outside `ai-` prefix is refused.
    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "create_machines",
                "arguments": {
                    "name": "not-prefixed",
                    "count": 2,
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // 3. Batch create inside `ai-` prefix with `_meta.progressToken` streams real
    //    `notifications/progress` SSE frames BEFORE the final JSON-RPC response!
    let (s, headers, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json, text/event-stream",
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "create_machines",
                "arguments": {
                    "name": "ai-batch",
                    "count": 2,
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false,
                    "wait": true
                },
                "_meta": { "progressToken": "tok-batch-1" }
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

    let frames: Vec<Value> = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|raw| serde_json::from_str::<Value>(raw).expect("valid JSON SSE frame"))
        .collect();
    assert!(
        frames.len() >= 2,
        "expected progress notification(s) + final response, got {}: {body}",
        frames.len()
    );

    // Every frame before the last must be a `notifications/progress` with our token and monotonic progress.
    let mut prev_progress = 0.0_f64;
    for notif in &frames[..frames.len() - 1] {
        assert_eq!(notif["jsonrpc"], "2.0");
        assert_eq!(notif["method"], "notifications/progress");
        assert_eq!(notif["params"]["progressToken"], "tok-batch-1");
        let p = notif["params"]["progress"].as_f64().unwrap();
        assert!(
            p > prev_progress,
            "progress must increase: {p} <= {prev_progress}"
        );
        prev_progress = p;
        assert!(
            notif["params"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );
    }

    // Final frame is the JSON-RPC 2.0 response for id 22.
    let final_rpc = frames.last().unwrap();
    assert_eq!(final_rpc["id"], 22);
    assert!(final_rpc["result"].get("isError").is_none(), "{final_rpc}");
    let batch_json: Value =
        serde_json::from_str(final_rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(batch_json["count"], 2);
    assert_eq!(batch_json["all_succeeded"], true);
    assert_eq!(batch_json["machines"][0]["machine"]["name"], "ai-batch-1");
    assert_eq!(batch_json["machines"][1]["machine"]["name"], "ai-batch-2");

    // 4. `set_expiry` & `keep_running`: succeed on `ai-batch-1`, refused on `corp-box`.
    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {
                "name": "set_expiry",
                "arguments": { "machine": "ai-batch-1", "expires_in_days": 14 }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let updated: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(updated["expires_at"].is_string());

    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "tools/call",
            "params": {
                "name": "set_expiry",
                "arguments": { "machine": "ai-batch-1", "never": true }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let updated: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(updated["expires_at"].is_null());

    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 25,
            "method": "tools/call",
            "params": {
                "name": "keep_running",
                "arguments": { "machine": "ai-batch-1", "keep_running": true }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let updated: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(updated["keep_running"], true);

    // Targeting `corp-box` outside `ai-` prefix is refused for set_expiry & keep_running.
    for (tool, args) in [
        ("set_expiry", json!({ "machine": corp_id, "never": true })),
        (
            "keep_running",
            json!({ "machine": corp_id, "keep_running": true }),
        ),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &vm_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 26,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true, "{tool} must enforce prefix");
    }

    // 5. `cancel_job`: start a create job blocked on a deterministic barrier inside `ai-`,
    //    cancel it via MCP, and verify the job transitions to `JobState::Cancelled` in PostgreSQL.
    let barrier = FakeBarrier::new();
    *provider.create_gate.lock().expect("lock gate") = Some(barrier.clone());
    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 27,
            "method": "tools/call",
            "params": {
                "name": "create_machine",
                "arguments": {
                    "name": "ai-cancel-me",
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false,
                    "wait": false
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).expect("parse json");
    let queued: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("queued json");
    let cancel_id = queued["job"]["id"].as_str().expect("job id").to_owned();
    let cancel_uuid: Uuid = cancel_id.parse().expect("cancel uuid");
    barrier.wait_entered(1, Duration::from_secs(5)).await;

    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 28,
            "method": "tools/call",
            "params": {
                "name": "cancel_job",
                "arguments": { "job_id": cancel_id }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).expect("parse json");
    assert!(v["result"].get("isError").is_none(), "{body}");
    let cancelled = wait_job_db(&state.db, cancel_uuid, Duration::from_secs(5)).await;
    assert_eq!(
        cancelled.state,
        JobState::Cancelled,
        "cancel_job must transition job to Cancelled in DB: {cancelled:?}"
    );
    *provider.create_gate.lock().expect("lock gate") = None;
    barrier.release();

    // Cancelling a job belonging to `corp-box` (outside `ai-`) is refused.
    let (s, _, body) = mcp_post(
        &router,
        &vm_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 29,
            "method": "tools/call",
            "params": {
                "name": "cancel_job",
                "arguments": { "job_id": corp_job_id }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
}

#[tokio::test]
async fn mcp_http_guest_wait_clean_exec_interactive_and_reboot_wait() {
    let env = mcp_app_with_provider().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let kp = env.rsa_keypair;
    let jwt = sign_human_jwt(&kp, ALICE);

    // Create one Windows machine inside `ai-` and one Linux machine outside `ai-`.
    let mut created_ids = Vec::new();
    for (name, os, variant) in [
        ("ai-win", "windows", "win11-24h2"),
        ("corp-lin", "linux", "ubuntu-24.04-server"),
    ] {
        let req = Request::post("/api/machines")
            .header(header::HOST, "testlab.example.com")
            .header(CF_ACCESS_JWT_HEADER, &jwt)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "name": name,
                    "os": os,
                    "os_variant": variant,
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
        let jid: uuid::Uuid = v["job"]["id"]
            .as_str()
            .expect("job id")
            .parse()
            .expect("uuid");
        wait_job_ok(&state.db, jid).await;
        created_ids.push(v["machine"]["id"].as_str().expect("machine id").to_owned());
    }
    let corp_id = &created_ids[1];

    let alice = labd::db::get_user_by_login(&state.db, ALICE)
        .await
        .unwrap()
        .unwrap();

    // 1. Read-only (`lab:read`) prefix-scoped token CAN call `guest_wait` on `ai-win`,
    //    streams `notifications/progress` over SSE, and is refused on `corp-lin`.
    let (_ro_tok, ro_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "ro-ai",
        &[TokenScope::Read],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();
    {
        let mut q = provider.ping_responses.lock().unwrap();
        q.extend([false, true]);
    }
    let (s, hdrs, body) = mcp_post(
        &router,
        &ro_secret,
        "text/event-stream",
        json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "tools/call",
            "params": {
                "name": "guest_wait",
                "arguments": { "machine": "ai-win", "timeout_secs": 30 },
                "_meta": { "progressToken": "wait-tok-1" }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let ct = hdrs[header::CONTENT_TYPE].to_str().unwrap();
    assert!(ct.starts_with("text/event-stream"), "{ct}");
    let frames: Vec<Value> = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert!(
        frames.len() >= 2,
        "expected progress frames before final result: {body}"
    );
    assert_eq!(frames[0]["method"], "notifications/progress");
    assert_eq!(frames[0]["params"]["progressToken"], "wait-tok-1");
    let final_frame = frames.last().unwrap();
    assert_eq!(final_frame["id"], 40);
    let wait_res: Value = serde_json::from_str(
        final_frame["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wait_res["ready"], true);

    // Prefix enforcement blocks `corp-lin`.
    let (s, _, body) = mcp_post(
        &router,
        &ro_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": {
                "name": "guest_wait",
                "arguments": { "machine": corp_id }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // 2. Full `lab:read + lab:vm + lab:guest` token: `restart_machine(wait_for_guest=true)`
    //    and `guest_exec(shell="cmd", wait_for_guest=true)`.
    let (_full_tok, full_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "full-ai",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    {
        let mut q = provider.ping_responses.lock().unwrap();
        // `FakeProvider` answers `uptime` by default, so `run_reboot` already waits for the
        // new boot (`"ai-win restarted (...)"`). `restart_machine(wait_for_guest=true)` must
        // NOT double-wait for reboot drop detection, so only the first `true` is consumed.
        q.extend([true, false]);
    }
    let (s, _, body) = mcp_post(
        &router,
        &full_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": "restart_machine",
                "arguments": { "machine": "ai-win", "wait_for_guest": true }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let restarted: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(
        restarted["job"]["message"]
            .as_str()
            .unwrap()
            .contains("restarted"),
        "expected reboot job to wait for new boot: {restarted}"
    );
    assert_eq!(restarted["guest_ready"]["ready"], true);
    assert_eq!(
        provider.ping_responses.lock().unwrap().len(),
        1,
        "already-waited reboot job must skip wait_for_reboot drop detection"
    );

    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        if prog == labd::services::guest::session::CMD_EXE {
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: format!("cmd-ok:{}", args.join(" ")),
                stderr: String::new(),
            });
        }
        None
    }));
    let (s, _, body) = mcp_post(
        &router,
        &full_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "tools/call",
            "params": {
                "name": "guest_exec",
                "arguments": {
                    "machine": "ai-win",
                    "command": "quser",
                    "shell": "cmd",
                    "wait_for_guest": true
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let exec_res: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(exec_res["stdout"], "cmd-ok:/d /s /c quser");

    // 3. When `run_reboot` returns without waiting (`!has_agent`, finishing with `"<name> is rebooting"`),
    //    `restart_machine(wait_for_guest=true)` still performs full drop-and-recover wait_for_reboot.
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        if prog == labd::images::golden::POWERSHELL
            && args.iter().any(|a| a.contains("LastBootUpTime"))
        {
            return Some(lab_core::ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "agent unavailable".into(),
            });
        }
        None
    }));
    {
        let mut q = provider.ping_responses.lock().unwrap();
        q.clear();
        q.extend([true, false, true]);
    }
    let (s, _, body) = mcp_post(
        &router,
        &full_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 44,
            "method": "tools/call",
            "params": {
                "name": "restart_machine",
                "arguments": { "machine": "ai-win", "wait_for_guest": true }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let restarted2: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        restarted2["job"]["message"].as_str(),
        Some("ai-win is rebooting")
    );
    assert_eq!(restarted2["guest_ready"]["ready"], true);
    assert!(
        provider.ping_responses.lock().unwrap().is_empty(),
        "unwaited reboot job must run full drop-and-recover wait_for_reboot sequence"
    );
}

#[tokio::test]
async fn mcp_http_ui_tree_clipboard_and_screenshot_grid_crop() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;

    let env = mcp_app_with_provider().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let kp = env.rsa_keypair;
    let jwt = sign_human_jwt(&kp, ALICE);

    let mut created_ids = Vec::new();
    for (name, os, variant) in [
        ("ai-desk", "windows", "win11-24h2"),
        ("corp-desk", "linux", "ubuntu-24.04-server"),
    ] {
        let req = Request::post("/api/machines")
            .header(header::HOST, "testlab.example.com")
            .header(CF_ACCESS_JWT_HEADER, &jwt)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "name": name,
                    "os": os,
                    "os_variant": variant,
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
        let jid: uuid::Uuid = v["job"]["id"]
            .as_str()
            .expect("job id")
            .parse()
            .expect("uuid");
        wait_job_ok(&state.db, jid).await;
        created_ids.push(v["machine"]["id"].as_str().expect("machine id").to_owned());
    }
    let corp_id = &created_ids[1];

    let alice = labd::db::get_user_by_login(&state.db, ALICE)
        .await
        .unwrap()
        .unwrap();

    // 1. Token without `lab:guest` is denied `guest_ui_tree` and `guest_clipboard`.
    let (_vm_tok, vm_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "vm-only",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();
    for (tool, args) in [
        ("guest_ui_tree", json!({ "machine": "ai-desk" })),
        (
            "guest_clipboard",
            json!({ "machine": "ai-desk", "action": "get" }),
        ),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &vm_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 50,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("lab:guest")
        );
    }

    // 2. Prefix-scoped `lab:read + lab:guest` token works on `ai-desk` and is refused on `corp-desk`.
    let (_guest_tok, guest_secret) = labd::db::create_token(
        &state.db,
        alice.id,
        "guest-ai",
        &[TokenScope::Read, TokenScope::Guest],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    // Screenshot with grid=true and region crop.
    *provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(400, 300, &vec![10u8; 400 * 300 * 3]).unwrap());
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 51,
            "method": "tools/call",
            "params": {
                "name": "guest_screenshot",
                "arguments": {
                    "machine": "ai-desk",
                    "grid": true,
                    "region": { "x": 50, "y": 50, "width": 200, "height": 150 }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let img_b64 = v["result"]["content"][0]["data"].as_str().unwrap();
    let img_bytes = B64.decode(img_b64).unwrap();
    assert_eq!(
        lab_core::mouse::png_dimensions(&img_bytes),
        Some((200, 150))
    );
    let summary = v["result"]["content"][1]["text"].as_str().unwrap();
    assert!(summary.contains("(50, 50)"), "{summary}");
    assert!(summary.contains("200x150"), "{summary}");
    assert!(summary.contains("full-screen"), "{summary}");

    // UI tree + clipboard over MCP.
    let ui_out = format!(
        "{}{}\n",
        labd::api::guest::UITREE_JSON_PREFIX,
        json!({
            "windows": [{
                "title": "Settings", "class_name": "ApplicationFrameWindow", "process_name": "SystemSettings",
                "x": 0, "y": 0, "width": 800, "height": 600, "center_x": 400, "center_y": 300, "active": true
            }],
            "elements": [{
                "name": "Apply", "control_type": "Button", "automation_id": "applyBtn",
                "x": 300, "y": 500, "width": 100, "height": 32, "center_x": 350, "center_y": 516, "enabled": true
            }],
            "truncated": false
        })
    );
    let clip_out = format!(
        "{}{}\n",
        labd::api::guest::CLIPBOARD_B64_PREFIX,
        B64.encode("pasted-via-mcp")
    );
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
        let wrap = json!({
            "timed_out": false,
            "exit_code": 0,
            "stdout_b64": B64.encode(&ui_out),
            "stderr_b64": "",
        });
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: format!(
                "{}{wrap}\n",
                labd::services::guest::session::WIN_IX_RESULT_PREFIX
            ),
            stderr: String::new(),
        })
    }));

    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 52,
            "method": "tools/call",
            "params": {
                "name": "guest_ui_tree",
                "arguments": { "machine": "ai-desk", "max_depth": 2 }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let yaml_text = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(yaml_text.contains("Apply"), "{yaml_text}");
    let tree = &v["result"]["structuredContent"];
    assert_eq!(tree["elements"][0]["name"], "Apply");
    assert_eq!(tree["elements"][0]["center_x"], 350);
    assert!(tree["epoch"].as_u64().is_some_and(|e| e >= 1), "{tree}");

    *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
        let wrap = json!({
            "timed_out": false,
            "exit_code": 0,
            "stdout_b64": B64.encode(&clip_out),
            "stderr_b64": "",
        });
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: format!(
                "{}{wrap}\n",
                labd::services::guest::session::WIN_IX_RESULT_PREFIX
            ),
            stderr: String::new(),
        })
    }));

    provider.sent_keys.lock().unwrap().clear();
    let (s, _, body) = mcp_post(
        &router,
        &guest_secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 53,
            "method": "tools/call",
            "params": {
                "name": "guest_clipboard",
                "arguments": { "machine": "ai-desk", "action": "set", "text": "pasted-via-mcp", "paste": true }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{body}");
    let set_res: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(set_res["pasted"], true);
    assert_eq!(
        provider.sent_keys.lock().unwrap()[0].1,
        vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V]
    );

    // Prefix isolation blocks `corp-desk` for both new tools.
    for (tool, args) in [
        ("guest_ui_tree", json!({ "machine": corp_id })),
        (
            "guest_clipboard",
            json!({ "machine": corp_id, "action": "get" }),
        ),
    ] {
        let (s, _, body) = mcp_post(
            &router,
            &guest_secret,
            "application/json",
            json!({
                "jsonrpc": "2.0",
                "id": 54,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true, "{tool} must enforce prefix");
    }
}

#[tokio::test]
async fn mcp_http_cua_profile_annotations_and_structured_content() {
    let env = mcp_app_with_provider().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();

    let (_, secret) = db::create_token(
        &state.db,
        alice.id,
        "cua-agent",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    // 1. `?profile=cua` filters tools/list to the focused 20-tool CUA profile and exposes ToolAnnotations.
    let req = Request::post("/mcp?profile=cua")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    let tools = v["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20, "CUA profile must expose 20 tools");
    assert!(tools.iter().any(|t| t["name"] == "guest_act"));
    assert!(tools.iter().any(|t| t["name"] == "guest_screenshot"));
    assert!(tools.iter().any(|t| t["name"] == "guest_ui_tree"));
    assert!(tools.iter().any(|t| t["name"] == "guest_request_human"));
    assert!(tools.iter().any(|t| t["name"] == "get_trajectory"));
    assert!(!tools.iter().any(|t| t["name"] == "list_nodes"));
    assert!(!tools.iter().any(|t| t["name"] == "install_pack"));

    // Verify truthful MCP 2025-06-18 ToolAnnotations on every returned tool.
    for tool in tools {
        let ann = tool
            .get("annotations")
            .unwrap_or_else(|| panic!("missing annotations on {}", tool["name"]));
        assert!(ann["title"].is_string(), "{}", tool["name"]);
        assert!(ann["readOnlyHint"].is_boolean(), "{}", tool["name"]);
        assert!(ann["destructiveHint"].is_boolean(), "{}", tool["name"]);
    }
    let shot_tool = tools
        .iter()
        .find(|t| t["name"] == "guest_screenshot")
        .unwrap();
    assert_eq!(shot_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(shot_tool["annotations"]["destructiveHint"], false);
    let mouse_tool = tools.iter().find(|t| t["name"] == "guest_mouse").unwrap();
    assert_eq!(mouse_tool["annotations"]["readOnlyHint"], false);
    assert_eq!(mouse_tool["annotations"]["destructiveHint"], false);

    // 2. `x-testlab-mcp-profile: cua` header selects the same CUA profile.
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header("x-testlab-mcp-profile", "cua")
        .body(Body::from(
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 20);

    // 3. Create a running VM and verify `structuredContent` on `guest_screenshot` over `?profile=cua`.
    let (s, _, body) = mcp_post(
        &router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "create_machine",
                "arguments": {
                    "name": "ai-cua-1",
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false,
                    "wait": true
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");

    let test_png = lab_core::png::encode_rgb8_png(320, 200, &vec![42u8; 320 * 200 * 3]).unwrap();
    *provider.screenshot_bytes.lock().unwrap() = Some(test_png);

    let req = Request::post("/mcp?profile=cua")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(Body::from(
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "guest_screenshot",
                    "arguments": { "machine": "ai-cua-1", "max_long_edge": 160 }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{v}");
    let sc = &v["result"]["structuredContent"];
    assert_eq!(sc["width"], 160, "{sc}");
    assert_eq!(sc["height"], 100, "{sc}");
    assert_eq!(sc["full_width"], 320, "{sc}");
    assert_eq!(sc["full_height"], 200, "{sc}");
    assert_eq!(sc["format"], "png", "{sc}");
}

#[tokio::test]
async fn mcp_http_accepts_over_1mib_payload_and_rejects_over_24mib() {
    use base64::Engine as _;

    let env = mcp_app().await;
    let state = &env.app.state;
    let router = &env.app.router;

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice")
        .await
        .expect("seed alice");
    let (_, secret) = db::create_token(
        &state.db,
        alice.id,
        "mcp-large-body",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
        None,
    )
    .await
    .expect("create token");

    // Create a running machine so we can exercise a >1 MiB `guest_push_file` JSON-RPC request.
    let (s, _, body) = mcp_post(
        router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_machine",
                "arguments": {
                    "name": "ai-bigfile",
                    "os_variant": "ubuntu-24.04-server",
                    "take_clean_snapshot": false,
                    "wait": true
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");

    // 1. A >1 MiB valid JSON-RPC payload (~1.5 MiB base64 in `guest_push_file`) must succeed
    //    (previously rejected with 413 under the 1 MiB limit).
    let raw_bytes = vec![0x5Au8; 1_200_000];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
    assert!(b64.len() > 1024 * 1024);
    let (s, _, body) = mcp_post(
        router,
        &secret,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "guest_push_file",
                "arguments": {
                    "machine": "ai-bigfile",
                    "path": "/tmp/large.bin",
                    "content_base64": b64
                }
            }
        }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "1.5 MiB MCP payload must succeed: {body}"
    );
    let v: Value = serde_json::from_str(&body).unwrap();
    assert!(v["result"].get("isError").is_none(), "{v}");

    // 2. A payload exceeding 24 MiB must still be rejected with 413 Payload Too Large.
    let oversized = vec![b' '; 24 * 1024 * 1024 + 64];
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(Body::from(oversized))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}
