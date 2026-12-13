//! Server-side clean snapshot, job steps and logs, create options, machine and
//! snapshot metadata, host reserve, settings, audit details.

use std::sync::atomic::Ordering;

use super::*;
use labd::fake::FAKE_SNAPSHOT_BYTES;

fn with_clean(name: &str) -> Value {
    json!({ "name": name, "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small" })
}

/// Create (with the request's own options) and wait; returns (machine, job).
async fn create_with(app: &TestApp, user: &str, body: Value) -> (Value, Job) {
    let (s, v) = post(app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(app, v["job"]["id"].as_str().unwrap()).await;
    let (_, m) = get(
        app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        user,
    )
    .await;
    (m, job)
}

async fn log_of(app: &TestApp, job: &Job, user: &str) -> Vec<String> {
    let (s, v) = get(app, &format!("/api/jobs/{}/log", job.id), user).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v.as_array()
        .unwrap()
        .iter()
        .map(|l| {
            assert!(l["at"].is_string());
            l["message"].as_str().unwrap().to_owned()
        })
        .collect()
}

#[tokio::test]
async fn create_takes_the_clean_snapshot_server_side_with_steps() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    // Default: take_clean_snapshot = true.
    let (s, created) = post(&app, "/api/machines", BOB, with_clean("fresh")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    // The plan is known as soon as the job exists.
    assert_eq!(created["job"]["step_count"], 4);
    assert_eq!(
        created["job"]["steps"],
        json!([
            "Copying the image",
            "Starting the machine",
            "Waiting for the first boot to finish",
            "Taking the clean snapshot"
        ])
    );
    let job = wait_job(&app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.step_index, Some(3));
    assert_eq!(job.step_count, Some(4));
    assert_eq!(job.step_label.as_deref(), Some("Taking the clean snapshot"));
    assert_eq!(job.message, "Machine ready, clean snapshot taken");
    assert_eq!(job.progress, Some(1.0));

    let id = created["machine"]["id"].as_str().unwrap();
    let (_, m) = get(&app, &format!("/api/machines/{id}"), BOB).await;
    assert_eq!(m["state"], "running");
    let (_, snaps) = get(&app, &format!("/api/machines/{id}/snapshots"), BOB).await;
    assert_eq!(snaps.as_array().unwrap().len(), 1, "{snaps}");
    assert_eq!(snaps[0]["name"], "clean");
    assert_eq!(snaps[0]["created_by"], BOB);
    assert_eq!(snaps[0]["size_bytes"], FAKE_SNAPSHOT_BYTES);
    assert!(
        snaps[0]["description"]
            .as_str()
            .unwrap()
            .contains("Right after setup")
    );

    // The log tells the story, readable by owner/admin (and hidden from unauthorized members).
    let (s, _) = get(&app, &format!("/api/jobs/{}/log", job.id), CAROL).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let log = log_of(&app, &job, BOB).await;
    for want in [
        "Waiting to create fresh",
        "Copying the image",
        "Starting the machine",
        "Waiting for the first boot to finish",
        "Taking the clean snapshot",
        "Machine ready, clean snapshot taken",
        "Done",
    ] {
        assert!(log.iter().any(|l| l == want), "missing {want:?} in {log:?}");
    }
    assert!(
        log.iter()
            .any(|l| l.starts_with("It's up: network address 192.168.122.")),
        "{log:?}"
    );
    // limit keeps the newest lines.
    let (_, tail) = get(&app, &format!("/api/jobs/{}/log?limit=1", job.id), BOB).await;
    assert_eq!(tail, json!([{ "at": tail[0]["at"], "message": "Done" }]));

    // Audited as the user's own snapshot, with the machine name.
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let entry = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "snapshot.create")
        .unwrap();
    assert_eq!(entry["user_login"], BOB);
    assert_eq!(entry["detail"]["name"], "fresh");
    assert_eq!(entry["detail"]["snapshot"], "clean");
    assert_eq!(entry["detail"]["automatic"], true);
}

#[tokio::test]
async fn create_without_clean_snapshot_and_windows_step_label() {
    let app = test_app().await;
    let (m, job) = create_with(&app, ALICE, linux("bare")).await;
    assert_eq!(
        job.steps,
        vec![
            "Copying the image",
            "Starting the machine",
            "Waiting for the first boot to finish",
        ]
    );
    assert_eq!(job.step_index, Some(2));
    assert_eq!(job.message, "Machine created and started");
    let (_, snaps) = get(
        &app,
        &format!("/api/machines/{}/snapshots", m["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert!(snaps.as_array().unwrap().is_empty());

    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
            "take_clean_snapshot": false
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(
        v["job"]["steps"],
        json!([
            "Copying the image",
            "Starting the machine",
            "Waiting for Windows to finish setting up",
        ])
    );
    wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
}

#[tokio::test]
async fn clean_snapshot_waits_for_ready_then_takes_it_anyway() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 0).await;
    app.provider.no_ip.store(true, Ordering::SeqCst);
    let (m, job) = create_with(&app, ALICE, with_clean("slowboot")).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let log = log_of(&app, &job, ALICE).await;
    assert!(
        log.iter()
            .any(|l| l.contains("taking the clean snapshot anyway")),
        "{log:?}"
    );
    let (_, snaps) = get(
        &app,
        &format!("/api/machines/{}/snapshots", m["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(snaps[0]["name"], "clean");
}

#[tokio::test]
async fn cancel_during_ip_wait_does_not_log_timeout_or_take_snapshot() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 900).await;
    app.provider.no_ip.store(true, Ordering::SeqCst);
    let (s, created) = post(&app, "/api/machines", ALICE, with_clean("stuck-ip")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job_id = created["job"]["id"].as_str().unwrap();
    let machine_id = created["machine"]["id"].as_str().unwrap();
    let backend_ref = created["machine"]["backend_ref"].as_str().unwrap();

    // Wait deterministically until `wait_ready` has polled `ip_address` at least once.
    let mut entered_wait = false;
    for _ in 0..200 {
        if app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("ip_address:{backend_ref}"))
        {
            entered_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        entered_wait,
        "create job never reached IP wait: {:?}",
        app.provider.calls()
    );

    let (s, v) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");

    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");
    assert_eq!(job.error, None, "{job:?}");

    let log = log_of(&app, &job, ALICE).await;
    assert!(
        log.iter().any(|l| l == "Cancelled"),
        "expected Cancelled log line: {log:?}"
    );
    assert!(
        !log.iter().any(|l| l.contains("network address within")),
        "cancelled create must not log an IP timeout: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|l| l.contains("taking the clean snapshot anyway")),
        "cancelled create must not log snapshot fallback: {log:?}"
    );
    assert!(
        !log.iter().any(|l| l == "Taking the clean snapshot"),
        "cancelled create must not advance to snapshot step: {log:?}"
    );
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("snapshot:{backend_ref}")),
        "cancelled create must not take a snapshot: {:?}",
        app.provider.calls()
    );

    // Cancelling a create job automatically cleans up both the partly initialized backend VM and
    // its DB row across reconciliation, freeing the machine name for immediate reuse.
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (s, _) = get(&app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(
        app.provider.state(backend_ref).await.is_err(),
        "cancelled create must delete the backend VM"
    );

    // Re-creating a machine with the exact same name succeeds immediately.
    app.provider.no_ip.store(false, Ordering::SeqCst);
    let (s, recreated) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "stuck-ip",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "medium",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{recreated}");
    let recreated_job = wait_job(&app, recreated["job"]["id"].as_str().unwrap()).await;
    assert_eq!(
        recreated_job.state,
        JobState::Succeeded,
        "{recreated_job:?}"
    );
}

#[tokio::test]
async fn cancel_during_desktop_wait_does_not_log_timeout_or_take_snapshot() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 900).await;
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(|_vm, program, args| {
        if program == "/bin/sh"
            && args.first().map(String::as_str) == Some("-c")
            && args.get(1).map(String::as_str) == Some(labd::guest::DESKTOP_READY_CMD)
        {
            return Some(lab_core::ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));

    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "stuck-desk",
            "os": "linux",
            "os_variant": "ubuntu-24.04-desktop",
            "size": "medium",
            "take_clean_snapshot": true,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job_id = created["job"]["id"].as_str().unwrap();
    let backend_ref = created["machine"]["backend_ref"].as_str().unwrap();

    // Wait until `wait_desktop_ready` has probed the desktop session at least once.
    let mut entered_desktop_wait = false;
    for _ in 0..200 {
        if app
            .provider
            .execs
            .lock()
            .unwrap()
            .iter()
            .any(|(vm, prog, args)| {
                vm == backend_ref
                    && prog == "/bin/sh"
                    && args.get(1).map(String::as_str) == Some(labd::guest::DESKTOP_READY_CMD)
            })
        {
            entered_desktop_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        entered_desktop_wait,
        "create job never reached desktop wait: {:?}",
        app.provider.execs.lock().unwrap()
    );

    let (s, v) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");

    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");
    assert_eq!(job.error, None, "{job:?}");

    let log = log_of(&app, &job, ALICE).await;
    assert!(
        log.iter().any(|l| l == "Cancelled"),
        "expected Cancelled log line: {log:?}"
    );
    assert!(
        !log.iter().any(|l| l.contains("within the wait limit")),
        "cancelled desktop wait must not log timeout: {log:?}"
    );
    assert!(
        !log.iter()
            .any(|l| l.contains("taking the clean snapshot anyway")),
        "cancelled desktop wait must not log snapshot fallback: {log:?}"
    );
    assert!(
        !log.iter().any(|l| l == "Taking the clean snapshot"),
        "cancelled desktop wait must not advance to snapshot step: {log:?}"
    );
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("snapshot:{backend_ref}")),
        "cancelled desktop wait must not take a snapshot: {:?}",
        app.provider.calls()
    );
}

#[tokio::test]
async fn failed_clean_snapshot_keeps_the_machine() {
    let app = test_app().await;
    *app.provider.fail_method.lock().unwrap() =
        Some(("snapshot".into(), "snapshot store is full".into()));
    let (m, job) = create_with(&app, ALICE, with_clean("nosnap")).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        job.message.contains("clean snapshot failed"),
        "{}",
        job.message
    );
    assert!(job.message.contains("Snapshots tab"), "{}", job.message);
    assert_eq!(m["state"], "running");
}

#[tokio::test]
async fn network_and_expiry_options() {
    let app = test_app().await;
    let mut body = linux("on-lab");
    body["network"] = json!("lab");
    let (s, v) = post(&app, "/api/machines", ALICE, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["expires_at"], Value::Null);
    wait_job(&app, v["job"]["id"].as_str().unwrap()).await;

    let mut body = linux("on-office");
    body["network"] = json!("office");
    let (s, v) = post(&app, "/api/machines", ALICE, body).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    // Reads as a sentence (not "... is not supported for this machine type").
    assert_eq!(
        v["message"],
        "There's no \"office\" network; machines can only use the \"lab\" network for now"
    );
    assert!(v["hint"].as_str().unwrap().contains("\"lab\""), "{v}");

    let mut body = linux("expiring");
    body["expires_in_days"] = json!(7);
    let (s, v) = post(&app, "/api/machines", ALICE, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let exp = time::OffsetDateTime::parse(
        v["machine"]["expires_at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let days = (exp - db::now()).whole_hours();
    assert!((7 * 24 - 1..=7 * 24).contains(&days), "{days}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    let (_, m) = get(
        &app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(m["expires_at"], v["machine"]["expires_at"]);
    // Stored, not acted on.
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(m["state"], "running");

    for bad in [0, 366] {
        let mut body = linux("bad-expiry");
        body["expires_in_days"] = json!(bad);
        let (s, v) = post(&app, "/api/machines", ALICE, body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["hint"].as_str().unwrap().contains("1 to 365"), "{v}");
    }
}

#[tokio::test]
async fn machine_state_changed_at_and_disk_used() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "meta").await;
    let id = m["id"].as_str().unwrap();
    let ts = |v: &Value| {
        time::OffsetDateTime::parse(
            v.as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    };
    assert!(ts(&m["state_changed_at"]) >= ts(&m["created_at"]));
    assert_eq!(m["disk_used_gib"], Value::Null);

    let before = ts(&m["state_changed_at"]);
    tokio::time::sleep(Duration::from_millis(5)).await;
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({"force": true}),
    )
    .await;
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "stopped");
    let stopped_at = ts(&m["state_changed_at"]);
    assert!(stopped_at > before);

    // A reconcile pass with no state change keeps state_changed_at, and fills disk use:
    // the fake says a tenth of the 24 GiB disk.
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(ts(&m["state_changed_at"]), stopped_at);
    assert_eq!(m["disk_used_gib"], 2.4);
}

#[tokio::test]
async fn snapshot_metadata_and_audit_names() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, BOB, "snapmeta").await;
    let id = m["id"].as_str().unwrap();
    let base = format!("/api/machines/{id}/snapshots");
    act(&app, &base, BOB, json!({"name": "s1"})).await;
    // Taken outside Testlab: no creator.
    lab_core::SnapshotProvider::snapshot(
        &*app.provider,
        m["backend_ref"].as_str().unwrap(),
        "by-hand",
        "",
    )
    .await
    .unwrap();
    let (_, list) = get(&app, &base, BOB).await;
    let by = |n: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == n)
            .unwrap()
            .clone()
    };
    assert_eq!(by("s1")["created_by"], BOB);
    assert_eq!(by("s1")["size_bytes"], FAKE_SNAPSHOT_BYTES);
    assert_eq!(by("by-hand")["created_by"], Value::Null);

    act(&app, &format!("{base}/s1/revert"), BOB, json!({})).await;
    let (s, j) = call(&app, "DELETE", &format!("{base}/s1"), Some(BOB), None).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&app, j["id"].as_str().unwrap()).await;
    assert!(
        db::snapshot_meta_map(&app.state.db, id.parse().unwrap())
            .await
            .unwrap()
            .is_empty()
    );

    let (_, audit) = get(&app, &format!("/api/audit?target_id={id}"), ALICE).await;
    for action in ["snapshot.create", "snapshot.revert", "snapshot.delete"] {
        let e = audit
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == action)
            .unwrap_or_else(|| panic!("no {action} in {audit}"));
        assert_eq!(e["detail"]["name"], "snapmeta");
        assert_eq!(e["detail"]["snapshot"], "s1");
    }
}

#[tokio::test]
async fn host_reserve_is_admin_settable_and_used_for_admission() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let (_, cap) = get(&app, "/api/host/capacity", BOB).await;
    assert_eq!(cap["hostname"], "labhost");
    assert_eq!(
        cap["memory_reserved_mib"], 16384,
        "the config value at first"
    );

    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host",
        Some(BOB),
        Some(json!({"memory_reserve_mib": 1})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host",
        Some(ALICE),
        Some(json!({"memory_reserve_mib": 999_999_999})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("MiB"), "{v}");

    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host",
        Some(ALICE),
        Some(json!({"memory_reserve_mib": 97_000})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["memory_reserved_mib"], 97_000);
    let (_, cap) = get(&app, "/api/host/capacity", BOB).await;
    assert_eq!(cap["memory_reserved_mib"], 97_000);
    // 96 GiB available - 97 000 MiB reserved: no room for a 2 GiB machine.
    let (s, v) = post(&app, "/api/machines", BOB, linux("squeezed")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("reserved"), "{v}");
    // Empty body changes nothing.
    let (s, v) = call(&app, "PATCH", "/api/host", Some(ALICE), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["memory_reserved_mib"], 97_000);

    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let e = &audit[0];
    assert_eq!(e["action"], "host.update");
    assert_eq!(e["detail"]["memory_reserve_mib"]["before"], 16384);
    assert_eq!(e["detail"]["memory_reserve_mib"]["after"], 97_000);
}

#[tokio::test]
async fn settings_read_by_all_written_by_admins() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    for key in ["team_contact"] {
        let (s, v) = get(&app, &format!("/api/settings/{key}"), BOB).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({ "key": key, "value": "", "updated_at": null, "updated_by": null })
        );
    }
    let uri = "/api/settings/team_contact";
    let (s, v) = call(&app, "PUT", uri, Some(BOB), Some(json!({"value": "hi"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let text = "Ask in **#testlab** on Slack.";
    let (s, v) = call(
        &app,
        "PUT",
        uri,
        Some(ALICE),
        Some(json!({ "value": text })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["value"], text);
    assert_eq!(v["updated_by"], ALICE);
    assert!(v["updated_at"].is_string());
    let (_, read) = get(&app, uri, BOB).await;
    assert_eq!(read, v);

    // Unknown keys and labd's internal settings aren't reachable.
    for key in ["nope", "default_quota", "memory_reserve_mib"] {
        let (s, v) = get(&app, &format!("/api/settings/{key}"), ALICE).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{key}: {v}");
        assert!(v["hint"].as_str().unwrap().contains("team_contact"), "{v}");
    }
    let long = "x".repeat(20_001);
    let (s, v) = call(
        &app,
        "PUT",
        uri,
        Some(ALICE),
        Some(json!({ "value": long })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "setting.update");
    assert_eq!(audit[0]["target_id"], "team_contact");
    assert_eq!(audit[0]["detail"]["before"], "");
    assert_eq!(audit[0]["detail"]["after"], text);
}

#[tokio::test]
async fn job_log_access_and_cap() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (s, v) = get(&app, &format!("/api/jobs/{}/log", Uuid::new_v4()), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let m = create_ready(&app, BOB, "logs").await;
    let (_, jobs) = get(
        &app,
        &format!("/api/jobs?machine_id={}", m["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    let id: Uuid = jobs[0]["id"].as_str().unwrap().parse().unwrap();
    for i in 0..(db::JOB_LOG_CAP + 20) {
        db::append_job_log(&app.state.db, id, db::now(), &format!("line {i}"))
            .await
            .unwrap();
    }
    let (_, all) = get(&app, &format!("/api/jobs/{id}/log?limit=1000"), BOB).await;
    let all = all.as_array().unwrap();
    assert_eq!(all.len() as i64, db::JOB_LOG_CAP);
    assert_eq!(
        all.last().unwrap()["message"],
        format!("line {}", db::JOB_LOG_CAP + 19)
    );
    let (_, default) = get(&app, &format!("/api/jobs/{id}/log"), BOB).await;
    assert_eq!(default.as_array().unwrap().len(), 200);
}

#[tokio::test]
async fn cancel_queued_create_deletes_machine_row() {
    // Limit job_workers to 1 so the second create stays Queued while the first is blocked.
    let app = test_app_custom(Arc::new(FakeImages), |c| c.job_workers = 1).await;
    get(&app, "/api/me", ALICE).await;

    let barrier = labd::fake::FakeBarrier::new();
    *app.provider.create_gate.lock().unwrap() = Some(barrier.clone());

    let (s1, v1) = post(&app, "/api/machines", ALICE, linux("first-holder")).await;
    assert_eq!(s1, StatusCode::ACCEPTED, "{v1}");
    barrier.wait_entered(1, Duration::from_secs(5)).await;

    // Second create is guaranteed to remain Queued waiting for the single worker permit.
    let (s2, v2) = post(&app, "/api/machines", ALICE, linux("queued-victim")).await;
    assert_eq!(s2, StatusCode::ACCEPTED, "{v2}");
    let queued_job_id = v2["job"]["id"].as_str().unwrap();
    let queued_machine_id = v2["machine"]["id"].as_str().unwrap();
    let (_, j_before) = get(&app, &format!("/api/jobs/{queued_job_id}"), ALICE).await;
    assert_eq!(j_before["state"], "queued", "{j_before}");

    let (sc, vc) = post(
        &app,
        &format!("/api/jobs/{queued_job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(sc, StatusCode::ACCEPTED, "{vc}");
    let cancelled = wait_job(&app, queued_job_id).await;
    assert_eq!(cancelled.state, JobState::Cancelled, "{cancelled:?}");

    // Even though work() never ran, on_cancel deleted the placeholder machine row cleanly.
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (sg, _) = get(&app, &format!("/api/machines/{queued_machine_id}"), ALICE).await;
    assert_eq!(sg, StatusCode::NOT_FOUND);

    // Release the first job so the test tears down cleanly.
    *app.provider.create_gate.lock().unwrap() = None;
    barrier.release();
    let j1 = wait_job(&app, v1["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j1.state, JobState::Succeeded, "{j1:?}");
}

#[tokio::test]
async fn cancel_create_when_node_offline_preserves_error_for_reconnect_safety() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 900).await;
    get(&app, "/api/me", ALICE).await;
    app.provider.no_ip.store(true, Ordering::SeqCst);

    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "offline-cancel",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "medium",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job_id = created["job"]["id"].as_str().unwrap();
    let machine_id = created["machine"]["id"].as_str().unwrap();
    let backend_ref = created["machine"]["backend_ref"].as_str().unwrap();

    // Wait until the create job has created + started the VM and entered IP wait.
    let mut entered_wait = false;
    for _ in 0..200 {
        if app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("ip_address:{backend_ref}"))
        {
            entered_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered_wait, "create job never reached IP wait");

    // Simulate compute node going offline right before the user cancels.
    let local_node = app.state.nodes.get(db::LOCAL_NODE_ID).unwrap();
    local_node.set_local_online(false);

    let (sc, vc) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(sc, StatusCode::ACCEPTED, "{vc}");
    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");

    // §3.2 safety: DB row MUST stay in `error` + `setup_incomplete = true` under the owner so
    // reconnecting the node never re-adopts the backend VM under first_admin.
    let (sm, m) = get(&app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(sm, StatusCode::OK, "{m}");
    assert_eq!(m["state"], "error", "{m}");
    local_node.set_local_online(true);
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (_, m_after) = get(&app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(
        m_after["state"], "error",
        "setup_incomplete machine must stay error across reconnect reconcile: {m_after}"
    );
}

#[tokio::test]
async fn cancel_clone_deletes_child_without_touching_source() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 900).await;
    get(&app, "/api/me", ALICE).await;
    let src = create_ready(&app, ALICE, "clone-src").await;
    let src_id = src["id"].as_str().unwrap();
    let src_uuid: Uuid = src_id.parse().unwrap();
    let src_ref = src["backend_ref"].as_str().unwrap();

    // Seed a guest login on the source so `run_clone` copies it to the child and enters `wait_up`.
    labd::images::store::insert_guest(
        &app.state.db,
        &app.state.secrets,
        &labd::images::store::GuestRecord {
            machine_id: src_uuid,
            image_id: None,
            username: "lab".into(),
            password: "secret".into(),
            hostname: "clone-src".into(),
            seed_path: None,
        },
    )
    .await
    .unwrap();

    // Hold the child in `wait_up` after cloning + starting it.
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(|_vm, _prog, _args| {
        Some(lab_core::ExecOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
        })
    }));
    let (s, cloned) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "clone-child", "start": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned}");
    let job_id = cloned["job"]["id"].as_str().unwrap();
    let child_id = cloned["machine"]["id"].as_str().unwrap();
    let child_ref = cloned["machine"]["backend_ref"].as_str().unwrap();

    let mut entered_wait = false;
    for _ in 0..200 {
        if app
            .provider
            .execs
            .lock()
            .unwrap()
            .iter()
            .any(|(vm, _, _)| vm == child_ref)
        {
            entered_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered_wait, "clone job never reached child guest wait");

    let (sc, vc) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(sc, StatusCode::ACCEPTED, "{vc}");
    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");

    reconciler::reconcile_once(&app.state).await.unwrap();
    // Child row and backend VM are completely gone.
    let (sg, _) = get(&app, &format!("/api/machines/{child_id}"), ALICE).await;
    assert_eq!(sg, StatusCode::NOT_FOUND);
    assert!(app.provider.state(child_ref).await.is_err());

    // Source machine is completely untouched.
    let (ss, src_after) = get(&app, &format!("/api/machines/{src_id}"), ALICE).await;
    assert_eq!(ss, StatusCode::OK, "{src_after}");
    assert_eq!(src_after["name"], "clone-src");
    assert!(app.provider.state(src_ref).await.is_ok());
}

#[tokio::test]
async fn reconciler_fence_and_guest_self_heal_prevent_stale_paused_and_stopped_desync() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "desync-vm").await;
    let id_str = m["id"].as_str().unwrap();
    let mid: Uuid = id_str.parse().unwrap();
    let backend_ref = m["backend_ref"].as_str().unwrap();

    // 1. Self-healing live check in `load_running_guest`: simulate a stale `Paused` DB row while
    //    the hypervisor is actually `Running` (e.g. post-snapshot cache lag). `guest_exec` MUST
    //    succeed AND heal DB state back to `running`.
    db::set_machine_state(&app.state.db, mid, &MachineState::Paused, None)
        .await
        .unwrap();
    let (s, exec_resp) = post(
        &app,
        &format!("/api/machines/{id_str}/exec"),
        ALICE,
        json!({ "command": "echo ok" }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "load_running_guest must self-heal stale Paused DB state when live VM is Running: {exec_resp}"
    );
    let (_, healed) = get(&app, &format!("/api/machines/{id_str}"), ALICE).await;
    assert_eq!(healed["state"], "running", "{healed}");

    // 2. MachineFence in JobManager: a fence captured before a job finishes detects the
    //    transition epoch change even after `machine_busy` returns to `false`.
    let fence_before = app.state.jobs.snapshot_machine_fence();
    assert!(!fence_before.is_stale(&app.state.jobs, mid));
    let (s, snap_job) = post(
        &app,
        &format!("/api/machines/{id_str}/snapshots"),
        ALICE,
        json!({ "name": "after-heal", "description": "fence check" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{snap_job}");
    let done = wait_job(&app, snap_job["id"].as_str().unwrap()).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert!(!app.state.jobs.machine_busy(mid));
    assert!(
        fence_before.is_stale(&app.state.jobs, mid),
        "fence captured before a job ran must detect its epoch change after completion"
    );

    // 3. Deleted-machine job still exposes `machine_name` and `machine_imported` (#8 backend).
    let (sd, del_job) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id_str}"),
        Some(ALICE),
        Some(json!({ "confirm_name": "desync-vm" })),
    )
    .await;
    assert_eq!(sd, StatusCode::ACCEPTED, "{del_job}");
    let del_id = del_job["id"].as_str().unwrap();
    let del_done = wait_job(&app, del_id).await;
    assert_eq!(del_done.state, JobState::Succeeded, "{del_done:?}");
    assert!(app.provider.state(backend_ref).await.is_err());

    let (sj, job_json) = get(&app, &format!("/api/jobs/{del_id}"), ALICE).await;
    assert_eq!(sj, StatusCode::OK, "{job_json}");
    assert_eq!(job_json["machine_name"], "desync-vm", "{job_json}");
    assert_eq!(job_json["machine_imported"], false, "{job_json}");
}
