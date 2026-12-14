//! Tests for the native Streamable HTTP MCP endpoint (`POST /mcp`).

use axum::http::header;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::TokenScope;

use super::*;

async fn mcp_app() -> CompositeTestApp {
    composite_test_app(Arc::new(FakeImages), |c| {
        c.allowed_hosts = vec!["testlab.example.com".into()];
        c.public_origin = Some("https://testlab.example.com".into());
    })
    .await
}

async fn mcp_post_at(
    router: &axum::Router,
    uri: &str,
    token: &str,
    accept: &str,
    extra_hdr: Option<(&str, &str)>,
    payload: Value,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut builder = Request::post(uri)
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, accept);
    if let Some((k, v)) = extra_hdr {
        builder = builder.header(k, v);
    }
    let resp = router
        .clone()
        .oneshot(builder.body(Body::from(payload.to_string())).unwrap())
        .await
        .unwrap();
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

async fn mcp_post(
    router: &axum::Router,
    token: &str,
    accept: &str,
    payload: Value,
) -> (StatusCode, axum::http::HeaderMap, String) {
    mcp_post_at(router, "/mcp", token, accept, None, payload).await
}

async fn mcp_rpc(router: &axum::Router, token: &str, method: &str, params: Value) -> Value {
    let (s, _, body) = mcp_post(
        router,
        token,
        "application/json",
        json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{method}: {body}");
    serde_json::from_str(&body).unwrap()
}

async fn mcp_call_raw(
    router: &axum::Router,
    token: &str,
    tool: &str,
    args: Value,
) -> (Value, String) {
    let (s, _, body) = mcp_post(
        router,
        token,
        "application/json",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{tool}: {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    (v["result"].clone(), body)
}

async fn mcp_call_ok(router: &axum::Router, token: &str, tool: &str, args: Value) -> Value {
    let (res, body) = mcp_call_raw(router, token, tool, args).await;
    assert!(res.get("isError").is_none(), "{tool}: {body}");
    serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap()
}

async fn mcp_call_err(router: &axum::Router, token: &str, tool: &str, args: Value) -> String {
    let (res, body) = mcp_call_raw(router, token, tool, args).await;
    assert_eq!(res["isError"], true, "{tool} expected isError: {body}");
    res["content"][0]["text"].as_str().unwrap().to_owned()
}

async fn mcp_call_sse(
    router: &axum::Router,
    token: &str,
    accept: &str,
    id: i64,
    params: Value,
) -> (axum::http::HeaderMap, Vec<Value>, String) {
    let (s, headers, body) = mcp_post(
        router,
        token,
        accept,
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"),
        "{:?}",
        headers.get(header::CONTENT_TYPE)
    );
    let frames = body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|raw| serde_json::from_str::<Value>(raw).expect("valid JSON SSE frame"))
        .collect();
    (headers, frames, body)
}

async fn mint_token(
    pool: &db::Db,
    user_id: Uuid,
    name: &str,
    scopes: &[TokenScope],
    prefix: Option<&str>,
) -> String {
    db::create_token(pool, user_id, name, scopes, prefix, None)
        .await
        .unwrap()
        .1
}

async fn create_machine_cookie(
    router: &axum::Router,
    pool: &db::Db,
    cookie: &str,
    name: &str,
    os: &str,
    variant: &str,
) -> (String, Uuid) {
    let req = Request::post("/api/machines")
        .header(header::HOST, "testlab.example.com")
        .header(header::ORIGIN, "https://testlab.example.com")
        .header(header::COOKIE, cookie)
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
    let job_id: Uuid = v["job"]["id"].as_str().unwrap().parse().unwrap();
    wait_job_ok(pool, job_id).await;
    (v["machine"]["id"].as_str().unwrap().to_owned(), job_id)
}

fn set_win_ix_output(provider: &FakeProvider, out: String) {
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
        let wrap = json!({
            "timed_out": false,
            "exit_code": 0,
            "stdout_b64": B64.encode(&out),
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
}

#[tokio::test]
async fn mcp_http_auth_methods_and_405() {
    let env = mcp_app().await;
    let router = env.app.router.clone();

    for method in ["GET", "DELETE"] {
        let req = Request::builder()
            .method(method)
            .uri("/mcp")
            .header(header::HOST, "testlab.example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    // Human browser session cookie is rejected on /mcp (Bearer token ONLY).
    let (_alice, cookie) = env.session_cookie(ALICE).await;
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(header::ORIGIN, "https://testlab.example.com")
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Wrong Host / Origin rejected with 403.
    let req = Request::post("/mcp")
        .header(header::HOST, "rebind.evil")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn mcp_http_rpc_scopes_prefix_and_sse_streaming() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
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
    let v = mcp_rpc(
        &router,
        &secret,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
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
    let v = mcp_rpc(&router, &secret, "tools/list", json!({})).await;
    let tools = v["result"]["tools"].as_array().unwrap();
    let expected_read_vm =
        lab_mcp::schema::tool_definitions_for(Some(&[TokenScope::Read, TokenScope::Vm])).len();
    assert_eq!(tools.len(), expected_read_vm);
    for expected in [
        "get_trajectory",
        "rename_machine",
        "attach_media",
        "eject_media",
        "delete_image",
        "list_nodes",
        "hibernate_machine",
        "list_recordings",
        "clone_machine",
        "list_packs",
        "list_runbooks",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "missing {expected}"
        );
    }
    for forbidden in ["guest_exec", "install_pack"] {
        assert!(
            !tools.iter().any(|t| t["name"] == forbidden),
            "unexpected {forbidden}"
        );
    }

    // 4-5. Out-of-scope tool and out-of-prefix machine are refused.
    let err = mcp_call_err(
        &router,
        &secret,
        "guest_exec",
        json!({ "machine": "ai-1", "command": "id" }),
    )
    .await;
    assert!(err.contains("lab:guest"), "{err}");
    mcp_call_err(
        &router,
        &secret,
        "create_machine",
        json!({ "name": "not-prefixed", "os_variant": "ubuntu-24.04-server" }),
    )
    .await;

    // 6. Creating machine inside `ai-` prefix with `Accept: text/event-stream` streams SSE.
    let (headers, frames, _) = mcp_call_sse(
        &router,
        &secret,
        "application/json, text/event-stream",
        5,
        json!({
            "name": "create_machine",
            "arguments": { "name": "ai-box-1", "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false, "wait": true }
        }),
    )
    .await;
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    let rpc = frames.last().expect("SSE data event");
    assert_eq!(rpc["id"], 5);
    assert!(rpc["result"].get("isError").is_none());
    let created: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(created["machine"]["name"], "ai-box-1");
    assert_eq!(created["job"]["state"], "succeeded");
}

#[tokio::test]
async fn mcp_http_guest_unlock_and_send_keys_enforce_scope_and_prefix() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, cookie) = env.session_cookie(ALICE).await;

    let (ai_id, _) = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "ai-win-1",
        "windows",
        "win11-24h2",
    )
    .await;
    let (other_id, _) = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "corp-win-1",
        "windows",
        "win11-24h2",
    )
    .await;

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
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: "EXPLORER=1;LOGONUI=0;DISC=\n".into(),
            stderr: String::new(),
        })
    }));

    // 1. Token without `lab:guest` is denied on both MCP and REST.
    let no_guest = mint_token(
        &state.db,
        alice.id,
        "no-guest",
        &[TokenScope::Read, TokenScope::Vm],
        None,
    )
    .await;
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
        let err = mcp_call_err(&router, &no_guest, tool, args).await;
        assert!(err.contains("lab:guest"), "{tool}: {err}");
    }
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
        let req = Request::post(&path)
            .header(header::HOST, "testlab.example.com")
            .header(header::AUTHORIZATION, format!("Bearer {no_guest}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "path={path}"
        );
    }

    // 2. Prefix-scoped `lab:read + lab:guest` token (`ai-`):
    let guest_secret = mint_token(
        &state.db,
        alice.id,
        "guest-scoped",
        &[TokenScope::Read, TokenScope::Guest],
        Some("ai-"),
    )
    .await;
    let v = mcp_rpc(&router, &guest_secret, "tools/list", json!({})).await;
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in ["guest_unlock", "guest_send_keys", "guest_mouse"] {
        assert!(names.contains(&expected), "missing {expected}");
    }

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
        mcp_call_err(&router, &guest_secret, tool, args).await;
    }

    let (unlock_res, raw_body) = mcp_call_raw(
        &router,
        &guest_secret,
        "guest_unlock",
        json!({ "machine": "ai-win-1" }),
    )
    .await;
    assert!(unlock_res.get("isError").is_none(), "{raw_body}");
    let unlock_json: Value =
        serde_json::from_str(unlock_res["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(unlock_json["unlocked"], true);
    assert_eq!(unlock_json["method"], "already_unlocked");
    assert!(!raw_body.contains("WinPassword99"));

    let keys_json = mcp_call_ok(
        &router,
        &guest_secret,
        "guest_send_keys",
        json!({ "machine": "ai-win-1", "keys": ["Win+R"], "text": "cmd\n" }),
    )
    .await;
    assert_eq!(keys_json["events_sent"], 5);

    *provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(640, 480, &vec![0u8; 640 * 480 * 3]).unwrap());
    let (shot_res, raw) = mcp_call_raw(
        &router,
        &guest_secret,
        "guest_screenshot",
        json!({ "machine": "ai-win-1" }),
    )
    .await;
    assert!(shot_res.get("isError").is_none(), "{raw}");
    let text = shot_res["content"][1]["text"].as_str().unwrap();
    assert!(
        text.contains("640x480 px") && text.contains("guest_mouse"),
        "{text}"
    );

    let mouse_json = mcp_call_ok(
        &router,
        &guest_secret,
        "guest_mouse",
        json!({ "machine": "ai-win-1", "action": "click", "x": 320, "y": 240 }),
    )
    .await;
    assert_eq!(mouse_json["action"], "click");
    assert_eq!(mouse_json["x"], 320);
    assert_eq!(mouse_json["y"], 240);
    assert_eq!(mouse_json["screen_width"], 640);
    assert_eq!(mouse_json["screen_height"], 480);
}

#[tokio::test]
async fn mcp_http_batch_lifecycle_cancel_and_progress_streaming() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, cookie) = env.session_cookie(ALICE).await;

    let (corp_id, corp_job_id) = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "corp-box",
        "linux",
        "ubuntu-24.04-server",
    )
    .await;

    // 1. Read-only token denied for all 4 `lab:vm` tools.
    let ro_secret = mint_token(&state.db, alice.id, "read-only", &[TokenScope::Read], None).await;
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
        let err = mcp_call_err(&router, &ro_secret, tool, args).await;
        assert!(err.contains("lab:vm"), "{tool}: {err}");
    }

    // 2. Prefix-scoped `lab:read + lab:vm` token (`ai-`):
    let vm_secret = mint_token(
        &state.db,
        alice.id,
        "vm-scoped",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;
    mcp_call_err(
        &router,
        &vm_secret,
        "create_machines",
        json!({ "name": "not-prefixed", "count": 2, "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false }),
    )
    .await;

    // 3. Batch create with `_meta.progressToken` streams monotonic `notifications/progress` SSE frames.
    let (headers, frames, body) = mcp_call_sse(
        &router,
        &vm_secret,
        "application/json, text/event-stream",
        22,
        json!({
            "name": "create_machines",
            "arguments": { "name": "ai-batch", "count": 2, "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false, "wait": true },
            "_meta": { "progressToken": "tok-batch-1" }
        }),
    )
    .await;
    assert_eq!(headers.get("x-accel-buffering").unwrap(), "no");
    assert!(
        frames.len() >= 2,
        "expected progress + final response: {body}"
    );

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
    assert!(
        mcp_call_ok(
            &router,
            &vm_secret,
            "set_expiry",
            json!({ "machine": "ai-batch-1", "expires_in_days": 14 })
        )
        .await["expires_at"]
            .is_string()
    );
    assert!(
        mcp_call_ok(
            &router,
            &vm_secret,
            "set_expiry",
            json!({ "machine": "ai-batch-1", "never": true })
        )
        .await["expires_at"]
            .is_null()
    );
    assert_eq!(
        mcp_call_ok(
            &router,
            &vm_secret,
            "keep_running",
            json!({ "machine": "ai-batch-1", "keep_running": true })
        )
        .await["keep_running"],
        true
    );
    for (tool, args) in [
        ("set_expiry", json!({ "machine": corp_id, "never": true })),
        (
            "keep_running",
            json!({ "machine": corp_id, "keep_running": true }),
        ),
    ] {
        mcp_call_err(&router, &vm_secret, tool, args).await;
    }

    // 5. `cancel_job` transitions an in-flight create job to `Cancelled` in PostgreSQL.
    let barrier = FakeBarrier::new();
    *provider.create_gate.lock().expect("lock gate") = Some(barrier.clone());
    let queued = mcp_call_ok(
        &router,
        &vm_secret,
        "create_machine",
        json!({ "name": "ai-cancel-me", "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false, "wait": false }),
    )
    .await;
    let cancel_id = queued["job"]["id"].as_str().expect("job id").to_owned();
    let cancel_uuid: Uuid = cancel_id.parse().expect("cancel uuid");
    barrier.wait_entered(1, Duration::from_secs(5)).await;

    let (res, raw) = mcp_call_raw(
        &router,
        &vm_secret,
        "cancel_job",
        json!({ "job_id": cancel_id }),
    )
    .await;
    assert!(res.get("isError").is_none(), "{raw}");
    let cancelled = wait_job_db(&state.db, cancel_uuid, Duration::from_secs(5)).await;
    assert_eq!(cancelled.state, JobState::Cancelled, "{cancelled:?}");
    *provider.create_gate.lock().expect("lock gate") = None;
    barrier.release();

    mcp_call_err(
        &router,
        &vm_secret,
        "cancel_job",
        json!({ "job_id": corp_job_id }),
    )
    .await;
}

#[tokio::test]
async fn mcp_http_guest_wait_clean_exec_interactive_and_reboot_wait() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, cookie) = env.session_cookie(ALICE).await;

    let _ = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "ai-win",
        "windows",
        "win11-24h2",
    )
    .await;
    let (corp_id, _) = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "corp-lin",
        "linux",
        "ubuntu-24.04-server",
    )
    .await;

    // 1. Read-only prefix-scoped token streams `guest_wait` progress over SSE and blocks `corp-lin`.
    let ro_secret = mint_token(
        &state.db,
        alice.id,
        "ro-ai",
        &[TokenScope::Read],
        Some("ai-"),
    )
    .await;
    provider
        .ping_responses
        .lock()
        .unwrap()
        .extend([false, true]);
    let (_, frames, body) = mcp_call_sse(
        &router,
        &ro_secret,
        "text/event-stream",
        40,
        json!({
            "name": "guest_wait",
            "arguments": { "machine": "ai-win", "timeout_secs": 30 },
            "_meta": { "progressToken": "wait-tok-1" }
        }),
    )
    .await;
    assert!(frames.len() >= 2, "expected progress frames: {body}");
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

    mcp_call_err(
        &router,
        &ro_secret,
        "guest_wait",
        json!({ "machine": corp_id }),
    )
    .await;

    // 2. `restart_machine(wait_for_guest=true)` and `guest_exec(shell="cmd", wait_for_guest=true)`.
    let full_secret = mint_token(
        &state.db,
        alice.id,
        "full-ai",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
    )
    .await;
    provider
        .ping_responses
        .lock()
        .unwrap()
        .extend([true, false]);
    let restarted = mcp_call_ok(
        &router,
        &full_secret,
        "restart_machine",
        json!({ "machine": "ai-win", "wait_for_guest": true }),
    )
    .await;
    assert!(
        restarted["job"]["message"]
            .as_str()
            .unwrap()
            .contains("restarted"),
        "{restarted}"
    );
    assert_eq!(restarted["guest_ready"]["ready"], true);
    assert_eq!(provider.ping_responses.lock().unwrap().len(), 1);

    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        (prog == labd::services::guest::session::CMD_EXE).then(|| lab_core::ExecOutput {
            exit_code: 0,
            stdout: format!("cmd-ok:{}", args.join(" ")),
            stderr: String::new(),
        })
    }));
    let exec_res = mcp_call_ok(
        &router,
        &full_secret,
        "guest_exec",
        json!({ "machine": "ai-win", "command": "quser", "shell": "cmd", "wait_for_guest": true }),
    )
    .await;
    assert_eq!(exec_res["stdout"], "cmd-ok:/d /s /c quser");

    // 3. When `run_reboot` returns without waiting (`!has_agent`), `restart_machine` runs full drop-and-recover wait.
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        (prog == labd::images::golden::POWERSHELL
            && args.iter().any(|a| a.contains("LastBootUpTime")))
        .then(|| lab_core::ExecOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "agent unavailable".into(),
        })
    }));
    {
        let mut q = provider.ping_responses.lock().unwrap();
        q.clear();
        q.extend([true, false, true]);
    }
    let restarted2 = mcp_call_ok(
        &router,
        &full_secret,
        "restart_machine",
        json!({ "machine": "ai-win", "wait_for_guest": true }),
    )
    .await;
    assert_eq!(
        restarted2["job"]["message"].as_str(),
        Some("ai-win is rebooting")
    );
    assert_eq!(restarted2["guest_ready"]["ready"], true);
    assert!(provider.ping_responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mcp_http_ui_tree_clipboard_and_screenshot_grid_crop() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, cookie) = env.session_cookie(ALICE).await;

    let _ = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "ai-desk",
        "windows",
        "win11-24h2",
    )
    .await;
    let (corp_id, _) = create_machine_cookie(
        &router,
        &state.db,
        &cookie,
        "corp-desk",
        "linux",
        "ubuntu-24.04-server",
    )
    .await;

    // 1. Token without `lab:guest` is denied `guest_ui_tree` and `guest_clipboard`.
    let vm_secret = mint_token(
        &state.db,
        alice.id,
        "vm-only",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;
    for (tool, args) in [
        ("guest_ui_tree", json!({ "machine": "ai-desk" })),
        (
            "guest_clipboard",
            json!({ "machine": "ai-desk", "action": "get" }),
        ),
    ] {
        assert!(
            mcp_call_err(&router, &vm_secret, tool, args)
                .await
                .contains("lab:guest")
        );
    }

    // 2. Prefix-scoped `lab:read + lab:guest` token works on `ai-desk` and is refused on `corp-desk`.
    let guest_secret = mint_token(
        &state.db,
        alice.id,
        "guest-ai",
        &[TokenScope::Read, TokenScope::Guest],
        Some("ai-"),
    )
    .await;
    *provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(400, 300, &vec![10u8; 400 * 300 * 3]).unwrap());
    let (shot_res, raw) = mcp_call_raw(
        &router,
        &guest_secret,
        "guest_screenshot",
        json!({ "machine": "ai-desk", "grid": true, "region": { "x": 50, "y": 50, "width": 200, "height": 150 } }),
    )
    .await;
    assert!(shot_res.get("isError").is_none(), "{raw}");
    let img_bytes = B64
        .decode(shot_res["content"][0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        lab_core::mouse::png_dimensions(&img_bytes),
        Some((200, 150))
    );
    let summary = shot_res["content"][1]["text"].as_str().unwrap();
    assert!(
        summary.contains("(50, 50)")
            && summary.contains("200x150")
            && summary.contains("full-screen"),
        "{summary}"
    );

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
    set_win_ix_output(provider, ui_out);
    let (tree_res, raw) = mcp_call_raw(
        &router,
        &guest_secret,
        "guest_ui_tree",
        json!({ "machine": "ai-desk", "max_depth": 2 }),
    )
    .await;
    assert!(tree_res.get("isError").is_none(), "{raw}");
    assert!(
        tree_res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Apply")
    );
    let tree = &tree_res["structuredContent"];
    assert_eq!(tree["elements"][0]["name"], "Apply");
    assert_eq!(tree["elements"][0]["center_x"], 350);
    assert!(tree["epoch"].as_u64().is_some_and(|e| e >= 1), "{tree}");

    set_win_ix_output(
        provider,
        format!(
            "{}{}\n",
            labd::api::guest::CLIPBOARD_B64_PREFIX,
            B64.encode("pasted-via-mcp")
        ),
    );
    provider.sent_keys.lock().unwrap().clear();
    let set_res = mcp_call_ok(
        &router,
        &guest_secret,
        "guest_clipboard",
        json!({ "machine": "ai-desk", "action": "set", "text": "pasted-via-mcp", "paste": true }),
    )
    .await;
    assert_eq!(set_res["pasted"], true);
    assert_eq!(
        provider.sent_keys.lock().unwrap()[0].1,
        vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V]
    );

    for (tool, args) in [
        ("guest_ui_tree", json!({ "machine": corp_id })),
        (
            "guest_clipboard",
            json!({ "machine": corp_id, "action": "get" }),
        ),
    ] {
        mcp_call_err(&router, &guest_secret, tool, args).await;
    }
}

#[tokio::test]
async fn mcp_http_cua_profile_annotations_and_structured_content() {
    let env = mcp_app().await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let provider = &env.app.provider;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let secret = mint_token(
        &state.db,
        alice.id,
        "cua-agent",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
    )
    .await;

    // 1. `?profile=cua` filters tools/list to the focused 20-tool CUA profile and exposes ToolAnnotations.
    let (s, _, body) = mcp_post_at(
        &router,
        "/mcp?profile=cua",
        &secret,
        "application/json",
        None,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    let tools = v["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 20, "CUA profile must expose 20 tools");
    for expected in [
        "guest_act",
        "guest_screenshot",
        "guest_ui_tree",
        "guest_request_human",
        "get_trajectory",
    ] {
        assert!(tools.iter().any(|t| t["name"] == expected));
    }
    for excluded in ["list_nodes", "install_pack"] {
        assert!(!tools.iter().any(|t| t["name"] == excluded));
    }
    for tool in tools {
        let ann = tool
            .get("annotations")
            .unwrap_or_else(|| panic!("missing annotations on {}", tool["name"]));
        assert!(
            ann["title"].is_string()
                && ann["readOnlyHint"].is_boolean()
                && ann["destructiveHint"].is_boolean()
        );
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
    let (s, _, body) = mcp_post_at(
        &router,
        "/mcp",
        &secret,
        "application/json",
        Some(("x-testlab-mcp-profile", "cua")),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 20);

    // 3. Create a running VM and verify `structuredContent` on `guest_screenshot` over `?profile=cua`.
    mcp_call_ok(
        &router,
        &secret,
        "create_machine",
        json!({ "name": "ai-cua-1", "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false, "wait": true }),
    )
    .await;
    *provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(320, 200, &vec![42u8; 320 * 200 * 3]).unwrap());

    let (s, _, body) = mcp_post_at(
        &router,
        "/mcp?profile=cua",
        &secret,
        "application/json",
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "guest_screenshot", "arguments": { "machine": "ai-cua-1", "max_long_edge": 160 } }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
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
    let env = mcp_app().await;
    let state = &env.app.state;
    let router = &env.app.router;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let secret = mint_token(
        &state.db,
        alice.id,
        "mcp-large-body",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        Some("ai-"),
    )
    .await;

    mcp_call_ok(
        router,
        &secret,
        "create_machine",
        json!({ "name": "ai-bigfile", "os_variant": "ubuntu-24.04-server", "take_clean_snapshot": false, "wait": true }),
    )
    .await;

    // 1. A >1 MiB valid JSON-RPC payload (~1.5 MiB base64 in `guest_push_file`) must succeed.
    let b64 = B64.encode(vec![0x5Au8; 1_200_000]);
    assert!(b64.len() > 1024 * 1024);
    let (res, raw) = mcp_call_raw(
        router,
        &secret,
        "guest_push_file",
        json!({ "machine": "ai-bigfile", "path": "/tmp/large.bin", "content_base64": b64 }),
    )
    .await;
    assert!(res.get("isError").is_none(), "{raw}");

    // 2. A payload exceeding 24 MiB must still be rejected with 413 Payload Too Large.
    let req = Request::post("/mcp")
        .header(header::HOST, "testlab.example.com")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .body(Body::from(vec![b' '; 24 * 1024 * 1024 + 64]))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}
