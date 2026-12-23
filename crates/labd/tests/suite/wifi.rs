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
