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

// ---------- 3. the catalog's minimum sizes ----------

#[tokio::test]
async fn catalog_minimum_sizes_are_enforced_and_listed() {
    let app = test_app().await;
    users(&app).await;
    let tiny = json!({ "name": "tiny-win", "os": "windows", "os_variant": "win11-24h2", "size": "custom",
        "resources": { "vcpus": 1, "memory_mib": 512, "disk_gib": 8 }, "take_clean_snapshot": false });
    let (s, v) = post(&app, "/api/machines", BOB, tiny).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(
        v["message"],
        "Windows 11 needs at least 2 vCPUs, 4 GiB of memory and 64 GiB of disk (asked for 1 vCPU, 512 MiB and 8 GiB)"
    );
    assert!(v["hint"].as_str().unwrap().contains("bigger size"), "{v}");
    // A preset that meets it, and one exactly at the minimum, are fine.
    let at_min = json!({ "name": "min-win", "os": "windows", "os_variant": "win11-24h2", "size": "custom",
        "resources": { "vcpus": 2, "memory_mib": 4096, "disk_gib": 64 }, "take_clean_snapshot": false });
    let (s, v) = post(&app, "/api/machines", BOB, at_min).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    // Presets are checked too: Ubuntu Desktop wants 4 GiB, Small Linux has 2.
    let mut small_desktop = linux("desk");
    small_desktop["os_variant"] = json!("ubuntu-24.04-desktop");
    let (s, v) = post(&app, "/api/machines", BOB, small_desktop).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // The catalog tells the wizard.
    let (_, cat) = get(&app, "/api/catalog", BOB).await;
    let win = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "win11-24h2")
        .unwrap();
    assert_eq!(
        win["min"],
        json!({ "vcpus": 2, "memory_mib": 4096, "disk_gib": 64 })
    );
}
