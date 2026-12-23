//! Integration tests for physical USB Wi-Fi adapter passthrough: discovery, exclusive per-node
//! leases, live hot-plug/hot-unplug, creation-time scheduling/admission, move guard, archive
//! release, and audit logging.

use lab_core::HostWifiAdapter;

use super::*;

fn sample_dongle(id: &str, label: &str, dev: u16) -> HostWifiAdapter {
    HostWifiAdapter {
        id: id.to_owned(),
        vendor_id: "35bc".to_owned(),
        product_id: "0108".to_owned(),
        label: label.to_owned(),
        interface_name: Some("wlan1".to_owned()),
        bus: 1,
        device: dev,
        speed_mbps: Some(480),
        attached_domain: None,
    }
}

#[tokio::test]
async fn wifi_adapters_attach_conflict_detach_and_audit() {
    let app = test_app().await;
    seed_users(&app).await;

    // 1. With no USB dongles plugged in, inventory reports unavailable clearly.
    let empty = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(empty["available"], false);
    assert_eq!(empty["total_count"], 0);
    assert_eq!(empty["available_count"], 0);
    assert!(
        empty["reason"]
            .as_str()
            .unwrap()
            .contains("No physical USB Wi-Fi")
    );

    // 2. Plug in a Realtek USB Wi-Fi dongle on port 1-9.
    app.provider.set_wifi_adapters(vec![sample_dongle(
        "1-9",
        "Realtek 802.11ax WLAN Adapter",
        11,
    )]);

    let opts = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(opts["available"], true);
    assert_eq!(opts["total_count"], 1);
    assert_eq!(opts["available_count"], 1);
    assert_eq!(opts["adapters"][0]["adapter"]["id"], "1-9");
    assert_eq!(opts["adapters"][0]["available"], true);

    // 3. Create two running VMs and hot-plug the dongle onto the first one.
    let vm1 = create_windows_ready(&app, ALICE, "win-wifi-1").await;
    let vm2 = create_ready(&app, ALICE, "linux-wifi-2").await;
    let id1 = vm1["id"].as_str().unwrap();
    let id2 = vm2["id"].as_str().unwrap();

    let (s, attached) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id1}/wifi"),
        Some(ALICE),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{attached}");
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["wifi"]["adapter_id"], "1-9");
    assert_eq!(attached["wifi"]["vendor_id"], "35bc");
    assert_eq!(attached["wifi"]["product_id"], "0108");
    assert_eq!(attached["wifi"]["active"], true);

    // Machine DTO carries persisted wifi attachment.
    let m1 = get_ok(&app, &format!("/api/machines/{id1}"), ALICE).await;
    assert_eq!(m1["wifi"]["adapter_id"], "1-9");

    // Cluster inventory shows the dongle leased to win-wifi-1 and 0 free.
    let leased = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(leased["available"], false);
    assert_eq!(leased["available_count"], 0);
    assert_eq!(leased["adapters"][0]["in_use_by_machine_id"], id1);
    assert_eq!(
        leased["adapters"][0]["in_use_by_machine_name"],
        "win-wifi-1"
    );

    // 4. Attempting to attach the same dongle (or auto-pick) on vm2 is rejected with 409 Conflict.
    let (s, err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");
    assert!(err["message"].as_str().unwrap().contains("win-wifi-1"));

    let (s, err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");

    // 5. Detach from vm1 (hot-unplug) and confirm vm2 can immediately claim it.
    let (s, detached) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id1}/wifi"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{detached}");
    assert_eq!(detached["attached"], false);
    assert!(detached["wifi"].is_null());

    let (s, attached2) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{attached2}");
    assert_eq!(attached2["attached"], true);
    assert_eq!(attached2["wifi"]["adapter_id"], "1-9");

    // Audit trail recorded attach and detach events.
    let actions = audit_actions(&app).await;
    assert!(actions.contains(&"machine.wifi_attach".to_owned()));
    assert!(actions.contains(&"machine.wifi_detach".to_owned()));
}

#[tokio::test]
async fn create_machine_with_wifi_reserves_dongle_and_rejects_when_exhausted() {
    let app = test_app().await;
    seed_users(&app).await;

    app.provider.set_wifi_adapters(vec![sample_dongle(
        "1-9",
        "Realtek 802.11ax WLAN Adapter",
        11,
    )]);

    // First creation with wifi: true reserves and attaches the dongle.
    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-create-wifi",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
            "take_clean_snapshot": false,
            "wifi": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap();
    let job = wait_job(&app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let m = get_ok(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["wifi"]["adapter_id"], "1-9");
    assert_eq!(m["wifi"]["active"], true);

    // Second creation with wifi: true is rejected with 409 Capacity because 0 dongles remain.
    let (s, err) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-create-wifi-2",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
            "take_clean_snapshot": false,
            "wifi": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
}

#[tokio::test]
async fn create_with_wifi_and_clean_snapshot_succeeds_and_guards_live_snapshot_and_hibernate() {
    let app = test_app().await;
    seed_users(&app).await;

    app.provider.set_wifi_adapters(vec![sample_dongle(
        "1-9",
        "Realtek 802.11ax WLAN Adapter",
        11,
    )]);

    // Creating with both `wifi: true` and `take_clean_snapshot: true` takes the clean snapshot
    // first and hot-plugs USB Wi-Fi afterwards.
    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "linux-wifi-clean",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": true,
            "wifi": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let id = created["machine"]["id"].as_str().unwrap();
    let job = wait_job(&app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let m = get_ok(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["wifi"]["adapter_id"], "1-9");
    assert_eq!(m["wifi"]["active"], true);

    // Live snapshot while running with USB Wi-Fi attached is rejected with 409 Conflict.
    let (s, err) = post(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        ALICE,
        json!({ "name": "live-with-wifi" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");

    // Hibernating while USB Wi-Fi is attached is rejected with 409 Conflict.
    let (s, err) = post(
        &app,
        &format!("/api/machines/{id}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");

    // Stopping the machine allows a cold snapshot even while USB Wi-Fi is leased.
    let (s, stop_job) = post(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{stop_job}");
    let stop_done = wait_job(&app, stop_job["id"].as_str().unwrap()).await;
    assert_eq!(stop_done.state, JobState::Succeeded, "{stop_done:?}");

    let (s, snap_job) = post(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        ALICE,
        json!({ "name": "cold-with-wifi" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{snap_job}");
    let snap_done = wait_job(&app, snap_job["id"].as_str().unwrap()).await;
    assert_eq!(snap_done.state, JobState::Succeeded, "{snap_done:?}");
}

#[tokio::test]
async fn wifi_swap_guard_rpc_rollback_error_detach_and_archive_release() {
    let app = test_app().await;
    seed_users(&app).await;

    app.provider.set_wifi_adapters(vec![
        sample_dongle("1-9", "Realtek Adapter A", 11),
        sample_dongle("1-10", "Realtek Adapter B", 12),
    ]);

    let vm = create_ready(&app, ALICE, "linux-wifi-ops").await;
    let id = vm["id"].as_str().unwrap();
    let uid: Uuid = id.parse().unwrap();

    // 1. RPC failure rolls back the Postgres lease so the adapter remains available.
    *app.provider.fail_next.lock().unwrap() = Some("simulated USB error".into());
    let (s, err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{err}");
    let m_after_fail = get_ok(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert!(m_after_fail["wifi"].is_null());
    let opts = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(opts["available_count"], 2);

    // 2. Attach adapter 1-9 cleanly, then confirm swapping directly to 1-10 is rejected (409).
    let (s, attached) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{attached}");
    assert_eq!(attached["wifi"]["adapter_id"], "1-9");

    let (s, swap_err) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-10" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{swap_err}");
    assert_api_error(&swap_err, "conflict");

    // 3. Archiving the machine detaches Wi-Fi and returns 1-9 to the free pool.
    let (s, arch_job) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{arch_job}");
    let arch_done = wait_job(&app, arch_job["id"].as_str().unwrap()).await;
    assert_eq!(arch_done.state, JobState::Succeeded, "{arch_done:?}");
    let opts_after_arch = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(opts_after_arch["available_count"], 2);

    // 4. Error-state machine with missing backend domain can still detach to release its lease.
    let vm2 = create_ready(&app, ALICE, "linux-wifi-err").await;
    let id2 = vm2["id"].as_str().unwrap();
    let uid2: Uuid = id2.parse().unwrap();
    let backend_ref2 = vm2["backend_ref"].as_str().unwrap();

    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Simulate broken creation / missing backend domain in Error state.
    app.provider.delete(backend_ref2).await.unwrap();
    db::set_machine_state(&app.state.db, uid2, &MachineState::Error, None)
        .await
        .unwrap();

    // Attaching in Error state is rejected, but detaching succeeds and frees the lease.
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        Some(json!({ "adapter_id": "1-9" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    let (s, detached) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id2}/wifi"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{detached}");
    assert_eq!(detached["attached"], false);

    let opts_final = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(opts_final["available_count"], 2);
    let _ = uid;
}

#[tokio::test]
async fn wifi_redacts_private_holders_and_node_attached_domains_for_members() {
    let app = test_app().await;
    seed_users(&app).await;

    let mut dongle = sample_dongle("1-9", "Realtek 802.11ax WLAN Adapter", 11);
    dongle.attached_domain = Some("tl-alice-secret-box-1234".to_owned());
    app.provider.set_wifi_adapters(vec![dongle]);

    // Alice (admin) creates a private machine and attaches Wi-Fi.
    let vm = create_machine_with(
        &app,
        ALICE,
        json!({
            "name": "secret-box",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "visibility": "private",
            "take_clean_snapshot": false,
            "wifi": true
        }),
    )
    .await;
    let id = vm["id"].as_str().unwrap();

    // Alice sees full lease metadata on /api/wifi-adapters.
    let alice_opts = get_ok(&app, "/api/wifi-adapters", ALICE).await;
    assert_eq!(alice_opts["adapters"][0]["in_use_by_machine_id"], id);
    assert_eq!(
        alice_opts["adapters"][0]["in_use_by_machine_name"],
        "secret-box"
    );

    // Bob (regular member) sees available=false, but NO machine id, NO machine name, and NO
    // attached_domain on /api/wifi-adapters or /api/nodes.
    let bob_opts = get_ok(&app, "/api/wifi-adapters", BOB).await;
    assert_eq!(bob_opts["available"], false);
    assert!(bob_opts["adapters"][0]["in_use_by_machine_id"].is_null());
    assert!(bob_opts["adapters"][0]["in_use_by_machine_name"].is_null());
    assert!(bob_opts["adapters"][0]["adapter"]["attached_domain"].is_null());

    let bob_nodes = get_ok(&app, "/api/nodes", BOB).await;
    for node in bob_nodes.as_array().unwrap() {
        if let Some(adapters) = node["capacity"]["wifi_adapters"].as_array() {
            for adapter in adapters {
                assert!(
                    adapter["attached_domain"].is_null(),
                    "non-admin must not see attached_domain on /api/nodes: {adapter}"
                );
            }
        }
    }
}

#[tokio::test]
async fn wifi_blocks_cross_node_move_and_rejects_macos_create() {
    let app = test_app().await;
    seed_users(&app).await;

    // Register a second KVM node so cross-node move validation reaches the Wi-Fi guard.
    let node2_provider = Arc::new(labd::fake::FakeProvider::new());
    app.state
        .nodes
        .register(Arc::new(labd::providers::NodeHandle::local(
            "node-2",
            "Node 2",
            node2_provider,
            0,
        )));

    app.provider.set_wifi_adapters(vec![sample_dongle(
        "1-9",
        "Realtek 802.11ax WLAN Adapter",
        11,
    )]);

    let vm = create_machine_with(
        &app,
        ALICE,
        json!({
            "name": "linux-move-wifi",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "node_id": "local",
            "take_clean_snapshot": false,
            "wifi": true
        }),
    )
    .await;
    let id = vm["id"].as_str().unwrap();

    // Moving a machine with USB Wi-Fi attached is rejected with 409 Conflict.
    let (s, err) = post(
        &app,
        &format!("/api/machines/{id}/move"),
        ALICE,
        json!({ "target_node_id": "node-2" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");

    // Creating a macOS machine with wifi: true is rejected as unsupported.
    let (s, err) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "mac-no-wifi",
            "os": "mac_os",
            "os_variant": "macos-26",
            "size": "small",
            "wifi": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert_api_error(&err, "unsupported");
}
