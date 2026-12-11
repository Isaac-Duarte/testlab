//! Full `macos-26` machine lifecycle, guest operations, offline reconciler preservation,
//! and Mac-node admission control (slots, RAM reserve, disk floor, Linux host isolation).

use axum::http::StatusCode;
use lab_core::{JobState, MachineState, ProviderKind};
use serde_json::json;
use uuid::Uuid;

use super::harness::{connect_fake_node, default_mac_capacity, tart_env};
use crate::db;
use crate::reconciler;
use crate::tests::{ALICE, act, assert_api_error, call, get, post, wait_job};

#[tokio::test]
async fn macos_create_lifecycle_guest_ops_and_offline_reconcile() {
    let env = tart_env(1, 16_384).await;
    let peer = connect_fake_node(&env, default_mac_capacity(1, 0)).await;

    // Non-normal network_condition is rejected on macOS create with 422 unsupported.
    let (s, err) = post(
        &env.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "mac-offline",
            "os": "mac_os",
            "os_variant": "macos-26",
            "size": "small",
            "network_condition": { "mode": "offline" },
        }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert_api_error(&err, "unsupported");

    // Create macos-26 with default take_clean_snapshot=true: live snapshot returns Unsupported
    // and is cleanly skipped while the create job succeeds.
    let (s, created) = post(
        &env.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "tahoe-1",
            "os": "mac_os",
            "os_variant": "macos-26",
            "size": "small",
            "take_clean_snapshot": true,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["machine"]["provider"], "tart");
    assert_eq!(created["machine"]["resources"]["vcpus"], 4);
    assert_eq!(created["machine"]["resources"]["memory_mib"], 8192);
    assert_eq!(created["machine"]["resources"]["disk_gib"], 50);

    let job_id = created["job"]["id"].as_str().unwrap();
    let job = wait_job(&env.app, job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.message, "Machine created and started");

    let machine_id = created["machine"]["id"].as_str().unwrap();
    let backend_ref = created["machine"]["backend_ref"].as_str().unwrap();
    let (_, m) = get(&env.app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(m["state"], "running");
    assert_eq!(m["ip_address"], "192.168.64.5");

    // Base OCI ref was passed to Tart create, and best-effort scutil ran.
    {
        let s = peer.state.lock().unwrap();
        let (_, _, base_img) = s.vms.get(backend_ref).expect("VM created on node");
        assert_eq!(
            base_img.as_deref(),
            Some("ghcr.io/cirruslabs/macos-tahoe-base:latest")
        );
        assert!(
            s.exec_log
                .iter()
                .any(|(_, prog, args)| prog == "/usr/bin/sudo"
                    && args.first().map(String::as_str) == Some("scutil")),
            "expected best-effort scutil call: {:?}",
            s.exec_log
        );
    }

    // Machine login returns admin / admin.
    let (s, login) = get(
        &env.app,
        &format!("/api/machines/{machine_id}/login"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{login}");
    assert_eq!(login["username"], "admin");
    assert_eq!(login["password"], "admin");

    // PUT /api/machines/{id}/network rejects non-normal conditions on Tart with 422.
    let (s, err) = call(
        &env.app,
        "PUT",
        &format!("/api/machines/{machine_id}/network"),
        Some(ALICE),
        Some(json!({ "mode": "offline" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert_api_error(&err, "unsupported");

    // Interactive exec on macOS runs directly via provider.exec (no Linux loginctl wrapper).
    let (s, exec_resp) = post(
        &env.app,
        &format!("/api/machines/{machine_id}/exec"),
        ALICE,
        json!({ "command": "whoami", "shell": "sh", "interactive": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{exec_resp}");
    assert_eq!(exec_resp["exit_code"], 0);
    {
        let s = peer.state.lock().unwrap();
        let last = s.exec_log.last().unwrap();
        assert_eq!(last.1, "/bin/sh");
        assert_eq!(last.2, vec!["-lc", "whoami"]);
    }

    // Clipboard set + get uses pbcopy / pbpaste.
    let (s, clip_set) = post(
        &env.app,
        &format!("/api/machines/{machine_id}/clipboard"),
        ALICE,
        json!({ "action": "set", "text": "hello tahoe" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{clip_set}");
    let (s, clip_get) = post(
        &env.app,
        &format!("/api/machines/{machine_id}/clipboard"),
        ALICE,
        json!({ "action": "get" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{clip_get}");
    assert_eq!(clip_get["text"], "hello tahoe");

    // UI tree on macOS returns 422 unsupported.
    let (s, ui_err) = post(
        &env.app,
        &format!("/api/machines/{machine_id}/ui-tree"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{ui_err}");
    assert_api_error(&ui_err, "unsupported");

    // Disconnect Mac node: reconciler must preserve the macOS machine (never mark it unknown).
    peer.disconnect(&env.session).await;
    let r = reconciler::reconcile_once(&env.app.state).await.unwrap();
    assert_eq!(r.missing, 0);
    let (_, after) = get(&env.app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(after["state"], "running");
}

#[tokio::test]
async fn tart_admission_slots_ram_disk_and_linux_isolation() {
    // Configure max_vms = 1 and reserve = 16 GiB.
    let env = tart_env(1, 16_384).await;
    let peer = connect_fake_node(&env, default_mac_capacity(2, 0)).await;

    // Create 1 macOS VM (uses the 1 allowed slot).
    let (s, created) = post(
        &env.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "mac-one",
            "os": "mac_os",
            "os_variant": "macos-26",
            "size": "small",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job = wait_job(&env.app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let mac1_id = created["machine"]["id"].as_str().unwrap().to_owned();

    // Second macOS VM rejected by max_vms=1 slot cap.
    let (s, err) = post(
        &env.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "mac-two",
            "os": "mac_os",
            "os_variant": "macos-26",
            "size": "small",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
    assert!(err["message"].as_str().unwrap().contains("at most 1"));

    // Resizing the single running macOS VM in-place (restart: true) keeps its own slot when
    // the Mac node has enough RAM for the delta (4 GiB), and rejects when it doesn't.
    let mut tight_ram = default_mac_capacity(1, 1);
    tight_ram.memory_available_mib = 16_384 + 2_048; // only 2 GiB above 16 GiB reserve
    peer.send_heartbeat(tight_ram).await;
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{mac1_id}/resize"),
        ALICE,
        json!({ "memory_mib": 12_288, "restart": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
    assert!(
        err["message"].as_str().unwrap().contains("MacBook Pro")
            || err["message"].as_str().unwrap().contains("can't fit"),
        "{err}"
    );

    // Restore plenty of Mac RAM: in-place resize+restart succeeds even at max_vms=1.
    peer.send_heartbeat(default_mac_capacity(1, 1)).await;
    let resize_job = act(
        &env.app,
        &format!("/api/machines/{mac1_id}/resize"),
        ALICE,
        json!({ "memory_mib": 12_288, "restart": true }),
    )
    .await;
    assert_eq!(resize_job.state, JobState::Succeeded, "{resize_job:?}");
    let (_, resized) = get(&env.app, &format!("/api/machines/{mac1_id}"), ALICE).await;
    assert_eq!(resized["resources"]["memory_mib"], 12_288);
    assert_eq!(resized["state"], "running");

    // Stop mac-one so slot is free, then verify Mac RAM and disk checks.
    let stop_job = act(
        &env.app,
        &format!("/api/machines/{mac1_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_job.state, JobState::Succeeded);

    // Mac RAM below reserve + 12 GiB -> 409 capacity on start.
    let mut low_ram = default_mac_capacity(1, 0);
    low_ram.memory_available_mib = 16_384 + 4_096; // only 4 GiB usable above 16 GiB reserve
    peer.send_heartbeat(low_ram).await;
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{mac1_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
    assert!(
        err["message"].as_str().unwrap().contains("MacBook Pro")
            || err["message"].as_str().unwrap().contains("can't fit"),
        "{err}"
    );

    // Mac disk < 20 GiB -> 409 capacity on start.
    let mut low_disk = default_mac_capacity(1, 0);
    low_disk.disk_free_gib = 12;
    peer.send_heartbeat(low_disk).await;
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{mac1_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
    assert!(err["message"].as_str().unwrap().contains("disk space"));

    // A pending/starting Tart VM's RAM does NOT count against Linux host admission.
    let mac1_uuid: Uuid = mac1_id.parse().unwrap();
    db::set_machine_state(&env.app.state.db, mac1_uuid, &MachineState::Starting, None)
        .await
        .unwrap();
    // Linux host has exactly 2 GiB above its 16 GiB reserve; if the 12 GiB Starting Tart VM
    // were wrongly counted against Linux host RAM, Linux admission would fail.
    env.app.probe.set_available(16_384 + 2_048);
    crate::services::machines::admission::admit_for(
        &env.app.state,
        ProviderKind::Libvirt,
        2_048,
        1,
        None,
    )
    .await
    .expect("Tart pending RAM must not block Linux host admission");

    // Reset mac-one to Stopped and disconnect Mac node -> starting fails cleanly as offline (502).
    db::set_machine_state(&env.app.state.db, mac1_uuid, &MachineState::Stopped, None)
        .await
        .unwrap();
    peer.disconnect(&env.session).await;
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{mac1_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{err}");
    assert_api_error(&err, "backend");
    assert!(err["message"].as_str().unwrap().contains("offline"));
}
