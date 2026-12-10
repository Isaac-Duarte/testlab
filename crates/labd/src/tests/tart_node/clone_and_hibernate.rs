//! End-to-end `labd` HTTP API integration tests for macOS Tart copy-on-write cloning and VM
//! hibernation.

use axum::http::StatusCode;
use lab_core::JobState;
use serde_json::json;

use super::harness::{connect_fake_node, default_mac_capacity, tart_env};
use crate::tests::{ALICE, act, assert_api_error, get, post, wait_job};

async fn create_macos(env: &super::harness::TartTestEnv, name: &str) -> String {
    let (s, created) = post(
        &env.app,
        "/api/machines",
        ALICE,
        json!({
            "name": name,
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
    created["machine"]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn macos_cow_clone_from_stopped_and_offline_snapshot_copies_login() {
    let env = tart_env(1, 16_384).await;
    let _peer = connect_fake_node(&env, default_mac_capacity(1, 0)).await;

    let src_id = create_macos(&env, "tahoe-base").await;

    // Cloning a running macOS VM without a snapshot fails the job cleanly and removes the ghost row.
    let (s, bad_clone) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "tahoe-running-fail", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{bad_clone}");
    let bad_job = wait_job(&env.app, bad_clone["job"]["id"].as_str().unwrap()).await;
    assert_eq!(bad_job.state, JobState::Failed, "{bad_job:?}");
    assert!(
        bad_job
            .error
            .as_ref()
            .is_some_and(|e| e.code == "conflict" && e.message.contains("must be stopped")),
        "expected stopped-before-cloning conflict error, got {bad_job:?}"
    );
    let ghost_id = bad_clone["machine"]["id"].as_str().unwrap();
    let (s, _) = get(&env.app, &format!("/api/machines/{ghost_id}"), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Stop source VM, take an offline APFS snapshot, and clone directly from the stopped VM.
    let stop_job = act(
        &env.app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": false }),
    )
    .await;
    assert_eq!(stop_job.state, JobState::Succeeded, "{stop_job:?}");

    let snap_job = act(
        &env.app,
        &format!("/api/machines/{src_id}/snapshots"),
        ALICE,
        json!({ "name": "clean", "description": "offline APFS clone" }),
    )
    .await;
    assert_eq!(snap_job.state, JobState::Succeeded, "{snap_job:?}");

    let (s, cloned) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "tahoe-copy", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned}");
    let clone_job = wait_job(&env.app, cloned["job"]["id"].as_str().unwrap()).await;
    assert_eq!(clone_job.state, JobState::Succeeded, "{clone_job:?}");
    let clone_id = cloned["machine"]["id"].as_str().unwrap();

    let (_, copy) = get(&env.app, &format!("/api/machines/{clone_id}"), ALICE).await;
    assert_eq!(copy["state"], "stopped");
    assert_eq!(copy["provider"], "tart");
    assert_eq!(copy["forked_from_machine_id"], src_id);

    // Guest credentials (admin / admin) were copied to the cloned macOS VM.
    let (s, login) = get(&env.app, &format!("/api/machines/{clone_id}/login"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{login}");
    assert_eq!(login["username"], "admin");
    assert_eq!(login["password"], "admin");

    // Start the source VM again (taking the single max_vms=1 slot), then clone from its offline
    // APFS snapshot while the source is running!
    let start_job = act(
        &env.app,
        &format!("/api/machines/{src_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(start_job.state, JobState::Succeeded, "{start_job:?}");

    let (s, snap_clone) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "tahoe-from-snap", "snapshot": "clean", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{snap_clone}");
    let snap_clone_job = wait_job(&env.app, snap_clone["job"]["id"].as_str().unwrap()).await;
    assert_eq!(
        snap_clone_job.state,
        JobState::Succeeded,
        "{snap_clone_job:?}"
    );
    let snap_clone_id = snap_clone["machine"]["id"].as_str().unwrap();
    let (_, sc) = get(&env.app, &format!("/api/machines/{snap_clone_id}"), ALICE).await;
    assert_eq!(sc["state"], "stopped");
    assert_eq!(sc["forked_from_snapshot"], "clean");
}

#[tokio::test]
async fn macos_hibernate_resume_discard_and_disabled_node() {
    let env = tart_env(1, 16_384).await;
    let peer = connect_fake_node(&env, default_mac_capacity(1, 0)).await;

    let mac_id = create_macos(&env, "tahoe-hib").await;

    // Hibernate running macOS VM -> state transitions to `hibernated`.
    let hib_job = act(
        &env.app,
        &format!("/api/machines/{mac_id}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(hib_job.state, JobState::Succeeded, "{hib_job:?}");
    let (_, m) = get(&env.app, &format!("/api/machines/{mac_id}"), ALICE).await;
    assert_eq!(m["state"], "hibernated");

    // Hibernating frees the single `max_vms = 1` slot so another macOS VM can run, then stop it.
    let second_id = create_macos(&env, "tahoe-second").await;
    let stop_second = act(
        &env.app,
        &format!("/api/machines/{second_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_second.state, JobState::Succeeded, "{stop_second:?}");

    // Non-force stop on a hibernated macOS VM is rejected with 409 conflict.
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{mac_id}/stop"),
        ALICE,
        json!({ "force": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");

    // Resume via POST /start brings it back to `running`.
    let resume_job = act(
        &env.app,
        &format!("/api/machines/{mac_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(resume_job.state, JobState::Succeeded, "{resume_job:?}");
    let (_, m) = get(&env.app, &format!("/api/machines/{mac_id}"), ALICE).await;
    assert_eq!(m["state"], "running");

    // Hibernate again, then force stop discards saved state -> `stopped`.
    let hib2 = act(
        &env.app,
        &format!("/api/machines/{mac_id}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(hib2.state, JobState::Succeeded, "{hib2:?}");
    let discard_job = act(
        &env.app,
        &format!("/api/machines/{mac_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(discard_job.state, JobState::Succeeded, "{discard_job:?}");
    let (_, m) = get(&env.app, &format!("/api/machines/{mac_id}"), ALICE).await;
    assert_eq!(m["state"], "stopped");

    // When the Mac node disables `suspendable`, hibernate fails with Unsupported.
    peer.state.lock().unwrap().suspendable = false;
    let start_again = act(
        &env.app,
        &format!("/api/machines/{mac_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(start_again.state, JobState::Succeeded, "{start_again:?}");

    let (s, accepted) = post(
        &env.app,
        &format!("/api/machines/{mac_id}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{accepted}");
    let unsup_job = wait_job(&env.app, accepted["id"].as_str().unwrap()).await;
    assert_eq!(unsup_job.state, JobState::Failed, "{unsup_job:?}");
    assert!(
        unsup_job
            .error
            .as_ref()
            .is_some_and(|e| e.code == "unsupported"),
        "expected unsupported error, got {unsup_job:?}"
    );
}
