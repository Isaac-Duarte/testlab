//! Integration tests for virtual thermal sensors: REST API, PostgreSQL persistence,
//! hardware attach/detach lifecycle, live sensor mutation, presets, and MCP tools.

use super::*;

#[tokio::test]
async fn thermal_presets_and_create_with_thermal_and_live_updates() {
    let app = test_app().await;
    seed_users(&app).await;

    // 1. Discover built-in presets.
    let presets = get_ok(&app, "/api/thermal-presets", ALICE).await;
    assert_eq!(presets["available"], true);
    let list = presets["presets"].as_array().unwrap();
    assert!(list.iter().any(|p| p["id"] == "normal"));
    assert!(list.iter().any(|p| p["id"] == "overheat"));

    // 2. Create a Windows VM with initial thermal preset "warm".
    let (status, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-thermal",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
            "take_clean_snapshot": false,
            "thermal": { "enabled": true, "preset": "warm" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap().to_owned();
    let job_id = created["job"]["id"].as_str().unwrap();
    wait_job(&app, job_id).await;

    // 3. Inspect thermal state: hardware attached, warm preset active.
    let state = get_ok(&app, &format!("/api/machines/{id}/thermal"), ALICE).await;
    assert_eq!(state["hardware_attached"], true);
    assert_eq!(state["config"]["enabled"], true);
    let sensors = state["config"]["sensors"].as_array().unwrap();
    assert_eq!(sensors.len(), 3);
    assert_eq!(sensors[0]["id"], "cpu");
    assert_eq!(sensors[0]["temperature_c"], 72.0);

    // 4. Live-update a single sensor while running (PATCH).
    let (s, patched) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/thermal"),
        Some(ALICE),
        Some(json!({
            "sensors": [
                { "id": "cpu", "temperature_c": 98.5, "warning_c": 85.0, "critical_c": 95.0 },
                { "id": "exhaust", "fault": true }
            ]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["config"]["sensors"][0]["temperature_c"], 98.5);
    assert_eq!(patched["config"]["sensors"][0]["warning_c"], 85.0);
    assert_eq!(patched["config"]["sensors"][2]["fault"], true);

    // 5. Switch preset live while running.
    let (s, cold) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/thermal"),
        Some(ALICE),
        Some(json!({ "preset": "cold" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{cold}");
    assert_eq!(cold["config"]["sensors"][0]["temperature_c"], 5.0);
    assert_eq!(cold["config"]["sensors"][1]["temperature_c"], -10.0);
    assert_eq!(cold["config"]["sensors"][2]["fault"], false);

    // 6. Disabling thermal hardware while running is rejected (409 Conflict).
    let (s, err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/thermal"),
        Some(ALICE),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    // 7. Stop the machine, then disable thermal hardware cleanly.
    let (s, stop_job) = post(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{stop_job}");
    wait_job(&app, stop_job["id"].as_str().unwrap()).await;

    let (s, disabled) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/thermal"),
        Some(ALICE),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["hardware_attached"], false);
    assert_eq!(disabled["config"]["enabled"], false);
}

#[tokio::test]
async fn thermal_attach_requires_stopped_machine_then_allows_live_mcp_updates() {
    let comp = composite_test_app(Arc::new(FakeImages), |c| {
        c.allowed_hosts = vec!["testlab.example.com".into()];
        c.public_origin = Some("https://testlab.example.com".into());
    })
    .await;
    let (alice, _) = db::upsert_user(&comp.app.state.db, ALICE, "Alice")
        .await
        .unwrap();
    let (_, bearer) = db::create_token(
        &comp.app.state.db,
        alice.id,
        "thermal-agent",
        &[lab_core::TokenScope::Read, lab_core::TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    let api_call = |method: &'static str, uri: String, body: Option<Value>| {
        let router = comp.app.router.clone();
        let auth = format!("Bearer {bearer}");
        async move {
            let b = Request::builder()
                .method(method)
                .uri(&uri)
                .header("host", "testlab.example.com")
                .header("authorization", auth);
            let req = match body {
                Some(v) => b
                    .header("content-type", "application/json")
                    .body(Body::from(v.to_string()))
                    .unwrap(),
                None => b.body(Body::empty()).unwrap(),
            };
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, val)
        }
    };

    // Create a Linux VM without thermal sensors enabled initially.
    let (s, created) = api_call(
        "POST",
        "/api/machines".into(),
        Some(json!({
            "name": "lin-thermal",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap().to_owned();
    wait_job(&comp.app, created["job"]["id"].as_str().unwrap()).await;

    // Enabling on a running VM without BMC attached returns 409 Conflict with hint.
    let (s, conflict) = api_call(
        "PUT",
        format!("/api/machines/{id}/thermal"),
        Some(json!({ "enabled": true, "preset": "normal" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{conflict}");

    // Stop VM, attach thermal hardware, start VM again.
    let (s, stop_job) = api_call(
        "POST",
        format!("/api/machines/{id}/stop"),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&comp.app, stop_job["id"].as_str().unwrap()).await;

    let (s, enabled) = api_call(
        "PUT",
        format!("/api/machines/{id}/thermal"),
        Some(json!({ "enabled": true, "preset": "normal" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{enabled}");
    assert_eq!(enabled["hardware_attached"], true);

    let (s, start_job) =
        api_call("POST", format!("/api/machines/{id}/start"), Some(json!({}))).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&comp.app, start_job["id"].as_str().unwrap()).await;

    // Drive the thermal MCP tools over /mcp using the Bearer API token.
    let mcp_call = |tool: &'static str, args: Value| {
        let router = comp.app.router.clone();
        let auth = format!("Bearer {bearer}");
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        });
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "testlab.example.com")
                .header("authorization", auth)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            assert_eq!(
                status,
                StatusCode::OK,
                "MCP {tool} failed: {}",
                String::from_utf8_lossy(&bytes)
            );
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_ne!(v["result"]["isError"], true, "{v}");
            let text = v["result"]["content"][0]["text"].as_str().unwrap();
            serde_json::from_str::<Value>(text).unwrap()
        }
    };

    let presets = mcp_call("get_thermal_presets", json!({})).await;
    assert_eq!(presets["available"], true);

    let updated = mcp_call(
        "update_thermal_sensor",
        json!({
            "machine": "lin-thermal",
            "sensor": "cpu",
            "temperature_c": 104.0,
            "warning_c": 82.0,
            "critical_c": 96.0
        }),
    )
    .await;
    assert_eq!(updated["config"]["sensors"][0]["temperature_c"], 104.0);

    let inspected = mcp_call("get_thermal_sensors", json!({ "machine": "lin-thermal" })).await;
    assert_eq!(inspected["hardware_attached"], true);
    assert_eq!(inspected["config"]["sensors"][0]["temperature_c"], 104.0);
}
