//! WP-23: hardening. Each test here failed before its fix.

use super::*;

async fn users(app: &TestApp) {
    for u in [ALICE, BOB] {
        get(app, "/api/me", u).await;
    }
}

async fn user_id(app: &TestApp, login: &str) -> String {
    let (_, me) = get(app, "/api/me", login).await;
    me["id"].as_str().unwrap().to_owned()
}

async fn set_running_quota(app: &TestApp, login: &str, running: u32) {
    let id = user_id(app, login).await;
    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/users/{id}"),
        Some(ALICE),
        Some(json!({"quota": {"max_vcpus": 64, "max_memory_mib": 262144, "max_disk_gib": 4000, "max_running": running}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

fn with_clean(name: &str) -> Value {
    let mut v = linux(name);
    v["take_clean_snapshot"] = json!(true);
    v
}

// ---------- 1. the clean snapshot can't be deleted through the API ----------

#[tokio::test]
async fn clean_snapshot_cannot_be_deleted_by_anyone() {
    let app = test_app().await;
    users(&app).await;
    let (s, v) = post(&app, "/api/machines", BOB, with_clean("box")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let id = v["machine"]["id"].as_str().unwrap();
    // Neither the owner nor an admin.
    for who in [BOB, ALICE] {
        let (s, v) = call(
            &app,
            "DELETE",
            &format!("/api/machines/{id}/snapshots/clean"),
            Some(who),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{who}: {v}");
        assert_api_error(&v, "invalid");
        assert!(
            v["message"].as_str().unwrap().contains("Reset to clean"),
            "{v}"
        );
    }
    let backend = get(&app, &format!("/api/machines/{id}"), BOB).await.1["backend_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        app.provider
            .vm(&backend)
            .unwrap()
            .snapshots
            .iter()
            .any(|s| s.name == "clean")
    );
    // Other snapshots still can be.
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        json!({ "name": "extra", "description": "" }),
    )
    .await;
    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id}/snapshots/extra"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

// ---------- 2. going back to a running snapshot is a start ----------

#[tokio::test]
async fn revert_that_starts_a_stopped_machine_checks_ram_and_quota() {
    let app = test_app().await;
    users(&app).await;
    let m = create_ready(&app, BOB, "box").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let backend = m["backend_ref"].as_str().unwrap().to_owned();
    let snap = |name: &str| json!({ "name": name, "description": "" });
    // "warm" while running, "cold" while stopped.
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        snap("warm"),
    )
    .await;
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({"force": true}),
    )
    .await;
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        snap("cold"),
    )
    .await;

    // Not enough RAM: refused like Start, and nothing changes.
    app.probe.set_available(16_384 + 1024);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    assert!(
        v["hint"].as_str().unwrap().contains("Free at least 1 GiB"),
        "{v}"
    );
    assert_eq!(
        app.provider.vm(&backend).unwrap().state,
        MachineState::Stopped
    );
    // A snapshot of the stopped machine doesn't start it: no RAM needed.
    let job = act(
        &app,
        &format!("/api/machines/{id}/snapshots/cold/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        app.provider.vm(&backend).unwrap().state,
        MachineState::Stopped
    );

    // Over the running-machines quota: refused with the usual words.
    app.probe.set_available(98_304);
    set_running_quota(&app, BOB, 1).await;
    create_ready(&app, BOB, "other").await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("you already have 1 running machine(s), the limit is 1"),
        "{v}"
    );
    // An admin is exempt from quotas (RAM admission still applies, and there's room).
    let job = act(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, after) = get(&app, &format!("/api/machines/{id}"), BOB).await;
    assert_eq!(after["state"], "running");
}
