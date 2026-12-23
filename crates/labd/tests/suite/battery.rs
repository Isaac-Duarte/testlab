//! Integration tests for virtual ACPI battery emulation: REST API, PostgreSQL persistence,
//! hardware cold-attach/detach lifecycle, live PATCH updates, presets, reconnect sync,
//! validation errors, and scoped Bearer token auth parity.

use super::*;

#[tokio::test]
async fn battery_presets_create_live_patch_audit_and_detach() {
    let app = test_app().await;
    seed_users(&app).await;

    // 1. Discover built-in presets and bounds.
    let presets = get_ok(&app, "/api/battery-presets", ALICE).await;
    assert_eq!(presets["available"], true);
    let list = presets["presets"].as_array().unwrap();
    assert_eq!(list.len(), 8);
    for id in [
        "healthy_ac",
        "discharging",
        "charging",
        "low",
        "critical",
        "degraded",
        "worn_out",
        "missing",
    ] {
        assert!(
            list.iter().any(|p| p["id"] == id),
            "expected preset '{id}' in {list:?}"
        );
    }
    assert_eq!(presets["limits"]["max_charge_percent"], 100.0);
    assert_eq!(presets["limits"]["max_health_percent"], 150.0);

    // 2. Create a Windows VM with initial battery preset "discharging" + override.
    let (status, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-battery",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
            "take_clean_snapshot": false,
            "battery": {
                "enabled": true,
                "preset": "discharging",
                "charge_percent": 68.5
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap().to_owned();
    let job_id = created["job"]["id"].as_str().unwrap();
    wait_job(&app, job_id).await;

    // Machine DTO carries persisted battery config and hardware.battery = true.
    let machine = get_ok(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(machine["hardware"]["battery"], true);
    assert_eq!(machine["battery"]["enabled"], true);
    assert_eq!(machine["battery"]["charge_percent"], 68.5);
    assert_eq!(machine["battery"]["ac_online"], false);
    assert_eq!(machine["battery"]["state"], "discharging");

    // 3. Inspect battery endpoint: hardware attached, derived health & remaining capacity.
    let state = get_ok(&app, &format!("/api/machines/{id}/battery"), ALICE).await;
    assert_eq!(state["hardware_attached"], true);
    assert_eq!(state["config"]["enabled"], true);
    assert_eq!(state["config"]["charge_percent"], 68.5);
    assert_eq!(state["health_percent"], 96.0);
    assert_eq!(state["remaining_capacity_mwh"], 39_456);

    // 4. Live PATCH: charge %, AC online/offline, health/wear %, cycle count, voltage.
    let (s, patched) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({
            "ac_online": true,
            "state": "charging",
            "charge_percent": 42.0,
            "rate_mw": 30_000,
            "health_percent": 58.0,
            "cycle_count": 920,
            "voltage_mv": 11_900
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["hardware_attached"], true);
    assert_eq!(patched["config"]["ac_online"], true);
    assert_eq!(patched["config"]["state"], "charging");
    assert_eq!(patched["config"]["charge_percent"], 42.0);
    assert_eq!(patched["config"]["rate_mw"], 30_000);
    assert_eq!(patched["config"]["full_charge_capacity_mwh"], 34_800);
    assert_eq!(patched["config"]["cycle_count"], 920);
    assert_eq!(patched["config"]["voltage_mv"], 11_900);
    assert_eq!(patched["health_percent"], 58.0);
    assert_eq!(patched["remaining_capacity_mwh"], 14_616);

    // 5. Live PATCH: remove battery pack (present=false), then re-insert (present=true).
    let (s, removed) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({ "present": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{removed}");
    assert_eq!(removed["config"]["present"], false);
    assert_eq!(removed["config"]["charge_percent"], 0.0);
    assert_eq!(removed["config"]["voltage_mv"], 0);
    assert_eq!(removed["config"]["state"], "not_charging");
    assert_eq!(removed["remaining_capacity_mwh"], 0);

    let (s, reinserted) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({ "present": true, "charge_percent": 80.0, "ac_online": false, "state": "discharging" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{reinserted}");
    assert_eq!(reinserted["config"]["present"], true);
    assert_eq!(reinserted["config"]["charge_percent"], 80.0);
    assert_eq!(reinserted["config"]["ac_online"], false);
    assert_eq!(
        reinserted["config"]["voltage_mv"],
        reinserted["config"]["design_voltage_mv"]
    );

    // 6. Live PATCH: switch to built-in preset "worn_out".
    let (s, worn) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({ "preset": "worn_out" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{worn}");
    assert_eq!(worn["health_percent"], 38.0);
    assert_eq!(worn["config"]["cycle_count"], 1_450);
    assert_eq!(worn["config"]["voltage_mv"], 10_250);

    // Verify reconnect sync pushes persisted config to the worker provider.
    app.provider.clear_calls();
    let local_node = app.state.nodes.get("local").unwrap();
    labd::api::nodes::on_node_connected(&app.state, &local_node).await;
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("apply_battery:")),
        "expected on_node_connected to re-sync battery state, calls={:?}",
        app.provider.calls()
    );

    // 7. Disabling virtual battery hardware while running is rejected (409 Conflict).
    let (s, err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    // 8. Stop the machine, then disable/detach battery hardware cleanly.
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
        &format!("/api/machines/{id}/battery"),
        Some(ALICE),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["hardware_attached"], false);
    assert_eq!(disabled["config"]["enabled"], false);

    // Persisted machine record clears `battery` and `hardware.battery`.
    let machine_after = get_ok(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert!(machine_after["battery"].is_null(), "{machine_after}");
    assert!(
        machine_after["hardware"]["battery"].is_null(),
        "{machine_after}"
    );

    // Audit log recorded both `machine.battery_patch` and `machine.battery_set` with `enabled`.
    let audit = get_ok(&app, &format!("/api/machines/{id}/audit"), ALICE).await;
    let entries = audit["items"].as_array().unwrap();
    let patch_entry = entries
        .iter()
        .find(|e| e["action"] == "machine.battery_patch")
        .unwrap_or_else(|| panic!("expected machine.battery_patch in audit log: {entries:?}"));
    assert_eq!(patch_entry["detail"]["enabled"], true);
    let set_entry = entries
        .iter()
        .find(|e| e["action"] == "machine.battery_set")
        .unwrap_or_else(|| panic!("expected machine.battery_set in audit log: {entries:?}"));
    assert_eq!(set_entry["detail"]["enabled"], false);
}

#[tokio::test]
async fn battery_cold_attach_conflict_validation_and_bearer_auth_parity() {
    let comp = composite_test_app(Arc::new(FakeImages), |c| {
        c.allowed_hosts = vec!["testlab.example.com".into()];
        c.public_origin = Some("https://testlab.example.com".into());
    })
    .await;
    let (alice, _) = db::upsert_user(&comp.app.state.db, ALICE, "Alice")
        .await
        .unwrap();
    let (_, read_bearer) = db::create_token(
        &comp.app.state.db,
        alice.id,
        "battery-read",
        &[lab_core::TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, vm_bearer) = db::create_token(
        &comp.app.state.db,
        alice.id,
        "battery-vm",
        &[lab_core::TokenScope::Read, lab_core::TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, guest_bearer) = db::create_token(
        &comp.app.state.db,
        alice.id,
        "battery-guest",
        &[lab_core::TokenScope::Guest],
        None,
        None,
    )
    .await
    .unwrap();

    let api_call = |token: &str, method: &'static str, uri: String, body: Option<Value>| {
        let router = comp.app.router.clone();
        let auth = format!("Bearer {token}");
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

    // Auth parity: `lab:read` can read presets, `lab:guest` gets 403.
    let (s, presets) = api_call(&read_bearer, "GET", "/api/battery-presets".into(), None).await;
    assert_eq!(s, StatusCode::OK, "{presets}");
    assert_eq!(presets["available"], true);

    let (s, _) = api_call(&guest_bearer, "GET", "/api/battery-presets".into(), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Create a Linux VM without virtual battery enabled initially.
    let (s, created) = api_call(
        &vm_bearer,
        "POST",
        "/api/machines".into(),
        Some(json!({
            "name": "lin-battery",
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

    // Auth parity on machine battery routes:
    // - `lab:read` allowed on GET, rejected (403) on PUT and PATCH.
    // - `lab:guest` rejected (403) on GET, PUT, and PATCH.
    let (s, initial) = api_call(
        &read_bearer,
        "GET",
        format!("/api/machines/{id}/battery"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{initial}");
    assert_eq!(initial["hardware_attached"], false);
    assert_eq!(initial["config"]["enabled"], false);

    let (s, _) = api_call(
        &read_bearer,
        "PUT",
        format!("/api/machines/{id}/battery"),
        Some(json!({ "enabled": true, "preset": "healthy_ac" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = api_call(
        &read_bearer,
        "PATCH",
        format!("/api/machines/{id}/battery"),
        Some(json!({ "charge_percent": 50.0 })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = api_call(
        &guest_bearer,
        "GET",
        format!("/api/machines/{id}/battery"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // PATCH when battery is disabled returns 400 Bad Request.
    let (s, err) = api_call(
        &vm_bearer,
        "PATCH",
        format!("/api/machines/{id}/battery"),
        Some(json!({ "charge_percent": 50.0 })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{err}");

    // Enabling on a running VM without battery hardware attached returns 409 Conflict.
    let (s, conflict) = api_call(
        &vm_bearer,
        "PUT",
        format!("/api/machines/{id}/battery"),
        Some(json!({ "enabled": true, "preset": "healthy_ac" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{conflict}");

    // Stop VM, attach battery hardware, then start VM again.
    let (s, stop_job) = api_call(
        &vm_bearer,
        "POST",
        format!("/api/machines/{id}/stop"),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&comp.app, stop_job["id"].as_str().unwrap()).await;

    let (s, enabled) = api_call(
        &vm_bearer,
        "PUT",
        format!("/api/machines/{id}/battery"),
        Some(json!({ "enabled": true, "preset": "degraded" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{enabled}");
    assert_eq!(enabled["hardware_attached"], true);
    assert_eq!(enabled["health_percent"], 58.0);

    // Start VM: `start_machine` syncs persisted battery state BEFORE `provider.start`.
    comp.app.provider.clear_calls();
    let (s, start_job) = api_call(
        &vm_bearer,
        "POST",
        format!("/api/machines/{id}/start"),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&comp.app, start_job["id"].as_str().unwrap()).await;
    let start_calls = comp.app.provider.calls();
    let apply_idx = start_calls
        .iter()
        .position(|c| c.starts_with("apply_battery:"))
        .unwrap_or_else(|| panic!("expected apply_battery during start, calls={start_calls:?}"));
    let start_idx = start_calls
        .iter()
        .position(|c| c.starts_with("start:"))
        .unwrap_or_else(|| panic!("expected start call, calls={start_calls:?}"));
    assert!(
        apply_idx < start_idx,
        "expected apply_battery before start on cold boot, calls={start_calls:?}"
    );

    // Validation errors on PUT and PATCH:
    for (method, payload) in [
        ("PUT", json!({ "enabled": true, "preset": "nonexistent" })),
        ("PUT", json!({ "enabled": false, "preset": "low" })),
        (
            "PUT",
            json!({ "enabled": true, "full_charge_capacity_mwh": 40_000, "health_percent": 75.0 }),
        ),
        ("PATCH", json!({})),
        ("PATCH", json!({ "charge_percent": 150.0 })),
        ("PATCH", json!({ "warning_percent": 5, "low_percent": 10 })),
        ("PATCH", json!({ "health_percent": 200.0 })),
        ("PATCH", json!({ "cycle_count": 200_000 })),
        ("PATCH", json!({ "voltage_mv": 100 })),
    ] {
        let (s, err) = api_call(
            &vm_bearer,
            method,
            format!("/api/machines/{id}/battery"),
            Some(payload.clone()),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "expected 400 for {method} {payload}, got {s}: {err}"
        );
    }

    // Creating a macOS machine with battery emulation enabled is rejected (422 Unsupported).
    let (s, mac_err) = api_call(
        &vm_bearer,
        "POST",
        "/api/machines".into(),
        Some(json!({
            "name": "mac-battery",
            "os": "mac_os",
            "os_variant": "macos-15-sequoia",
            "size": "small",
            "take_clean_snapshot": false,
            "battery": { "enabled": true }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{mac_err}");
}

#[tokio::test]
async fn battery_clone_reattaches_before_boot_and_reconnect_skips_stopped() {
    let app = test_app().await;
    seed_users(&app).await;

    // 1. Create a source VM with degraded battery profile and stop it so we can clone cleanly.
    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "bat-source",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false,
            "battery": { "enabled": true, "preset": "degraded" }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let src_id = created["machine"]["id"].as_str().unwrap().to_owned();
    wait_job(&app, created["job"]["id"].as_str().unwrap()).await;

    let (s, stop_job) = post(
        &app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{stop_job}");
    wait_job(&app, stop_job["id"].as_str().unwrap()).await;

    // 2. Clone with `start: false`: battery must be re-attached while stopped even without booting.
    let (s, cloned_stopped) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "bat-clone-stopped", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned_stopped}");
    let stopped_id = cloned_stopped["machine"]["id"].as_str().unwrap().to_owned();
    wait_job(&app, cloned_stopped["job"]["id"].as_str().unwrap()).await;

    let stopped_bat = get_ok(&app, &format!("/api/machines/{stopped_id}/battery"), ALICE).await;
    assert_eq!(stopped_bat["hardware_attached"], true);
    assert_eq!(stopped_bat["config"]["enabled"], true);
    assert_eq!(stopped_bat["health_percent"], 58.0);
    assert_eq!(stopped_bat["config"]["cycle_count"], 920);

    // Node reconnect must skip stopped VMs (both source and stopped clone are stopped).
    app.provider.clear_calls();
    let local_node = app.state.nodes.get("local").unwrap();
    labd::api::nodes::on_node_connected(&app.state, &local_node).await;
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("apply_battery:")),
        "stopped VMs must not sync battery on node reconnect, calls={:?}",
        app.provider.calls()
    );

    // Starting the stopped clone succeeds and supports live PATCH updates.
    let (s, start_job) = post(
        &app,
        &format!("/api/machines/{stopped_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{start_job}");
    wait_job(&app, start_job["id"].as_str().unwrap()).await;

    let (s, patched_stopped) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{stopped_id}/battery"),
        Some(ALICE),
        Some(json!({ "charge_percent": 31.0 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched_stopped}");
    assert_eq!(patched_stopped["config"]["charge_percent"], 31.0);

    // 3. Clone with `start: true`: `apply_battery` must run while stopped BEFORE `provider.start`
    //    (otherwise `FakeProvider` — mirroring real KVM — rejects with 409 Conflict).
    app.provider.clear_calls();
    let (s, cloned_running) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "bat-clone-running", "start": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned_running}");
    let running_id = cloned_running["machine"]["id"].as_str().unwrap().to_owned();
    let running_ref = cloned_running["machine"]["backend_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_job(&app, cloned_running["job"]["id"].as_str().unwrap()).await;

    let calls = app.provider.calls();
    let apply_pos = calls
        .iter()
        .position(|c| c == &format!("apply_battery:{running_ref}"))
        .unwrap_or_else(|| panic!("expected apply_battery:{running_ref} in {calls:?}"));
    let start_pos = calls
        .iter()
        .position(|c| c == &format!("start:{running_ref}"))
        .unwrap_or_else(|| panic!("expected start:{running_ref} in {calls:?}"));
    assert!(
        apply_pos < start_pos,
        "expected apply_battery before start for started clone, calls={calls:?}"
    );

    let running_bat = get_ok(&app, &format!("/api/machines/{running_id}/battery"), ALICE).await;
    assert_eq!(running_bat["hardware_attached"], true);
    assert_eq!(running_bat["config"]["enabled"], true);
    assert_eq!(running_bat["health_percent"], 58.0);

    let (s, patched_running) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{running_id}/battery"),
        Some(ALICE),
        Some(json!({ "charge_percent": 19.0, "ac_online": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched_running}");
    assert_eq!(patched_running["config"]["charge_percent"], 19.0);
}
