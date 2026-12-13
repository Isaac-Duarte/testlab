//! ADR-0002 #1 (quotas) and #2 (visibility and sharing): who sees, uses and manages what.

use super::*;

/// Make sure the three test users exist: Alice (first, so admin), Bob and Carol (members).
async fn users(app: &TestApp) {
    for u in [ALICE, BOB, CAROL] {
        get(app, "/api/me", u).await;
    }
}

async fn user_id(app: &TestApp, login: &str) -> String {
    let (_, me) = get(app, "/api/me", login).await;
    me["id"].as_str().unwrap().to_owned()
}

async fn set_quota(app: &TestApp, login: &str, vcpus: u32, mem: u64, disk: u64, running: u32) {
    let id = user_id(app, login).await;
    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/users/{id}"),
        Some(ALICE),
        Some(json!({"quota": {"max_vcpus": vcpus, "max_memory_mib": mem, "max_disk_gib": disk, "max_running": running}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

async fn share(app: &TestApp, id: &str, owner: &str, shared: bool) {
    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(owner),
        Some(json!({ "shared": shared })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// POST that must be refused with 403 and a hint.
async fn forbidden(app: &TestApp, method: &str, uri: &str, user: &str, body: Value) -> Value {
    let (s, v) = call(app, method, uri, Some(user), Some(body)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{user} {method} {uri}: {v}");
    assert_api_error(&v, "forbidden");
    assert!(v["hint"].as_str().is_some_and(|h| !h.is_empty()), "{v}");
    v
}

/// POST of a job-starting action that must be accepted and succeed.
async fn allowed(app: &TestApp, uri: &str, user: &str, body: Value) {
    let job = act(app, uri, user, body).await;
    assert_eq!(job.state, JobState::Succeeded, "{user} {uri}: {job:?}");
}

#[tokio::test]
async fn private_machines_hidden_until_shared() {
    let app = test_app().await;
    users(&app).await;
    let carols = create_ready(&app, CAROL, "carol-box").await;
    let cid = carols["id"].as_str().unwrap();
    create_ready(&app, BOB, "bob-box").await;

    // Private by default: Bob sees only his own machine, not Carol's private machine or its jobs.
    for uri in ["/api/machines", "/api/machines?all=true"] {
        let (_, list) = get(&app, uri, BOB).await;
        let names: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, vec!["bob-box"], "{uri}");
    }
    let (s, _) = get(&app, &format!("/api/machines/{cid}"), BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&app, &format!("/api/machines/{cid}/snapshots"), BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&app, &format!("/api/jobs?machine_id={cid}"), BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, carol_jobs) = get(&app, &format!("/api/jobs?machine_id={cid}"), CAROL).await;
    let job_id = carol_jobs[0]["id"].as_str().unwrap();
    let (_, all_jobs) = get(&app, "/api/jobs", BOB).await;
    assert!(
        !all_jobs
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["machine_id"] == cid)
    );
    let (s, _) = get(&app, &format!("/api/jobs/{job_id}"), BOB).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = get(&app, &format!("/api/jobs/{job_id}/log"), BOB).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Once Carol shares her machine with Everyone, Bob can see it, its snapshots, and its jobs.
    share(&app, cid, CAROL, true).await;
    let (_, list) = get(&app, "/api/machines", BOB).await;
    let mut names: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["bob-box", "carol-box"]);
    let (s, m) = get(&app, &format!("/api/machines/{cid}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(m["shared"], true);
    let (s, _) = get(&app, &format!("/api/machines/{cid}/snapshots"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    let (s, jobs) = get(&app, &format!("/api/jobs?machine_id={cid}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(jobs.as_array().unwrap().len(), 1);
    let (s, _) = get(&app, &format!("/api/jobs/{job_id}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get(&app, &format!("/api/jobs/{job_id}/log"), BOB).await;
    assert_eq!(s, StatusCode::OK);

    // Admin-only things stay admin-only.
    let (s, _) = get(&app, "/api/audit", BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

/// owner/member/admin × shared/unshared × every action.
#[tokio::test]
async fn sharing_permission_matrix() {
    let app = test_app().await;
    users(&app).await;
    for shared in [false, true] {
        let name = if shared { "m-shared" } else { "m-private" };
        let m = create_ready(&app, BOB, name).await;
        let id = m["id"].as_str().unwrap().to_owned();
        let base = format!("/api/machines/{id}");
        share(&app, &id, BOB, shared).await;
        allowed(
            &app,
            &format!("{base}/snapshots"),
            BOB,
            json!({"name": "base"}),
        )
        .await;

        for (actor, tag) in [(BOB, "owner"), (CAROL, "member"), (ALICE, "admin")] {
            let may_use = actor != CAROL || shared;
            let may_manage = actor != CAROL;
            let ctx = format!("{tag}, shared={shared}");

            // Seeing: owner/admin always; other members only when shared.
            let expected_get = if may_use {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            };
            for uri in [base.clone(), format!("{base}/snapshots")] {
                let (s, _) = get(&app, &uri, actor).await;
                assert_eq!(s, expected_get, "{ctx}: GET {uri}");
            }

            // Using: console, restart, stop, start, take a snapshot.
            let console_uri = format!("{base}/console");
            let size = json!({"width": 800, "height": 600, "dpi": 96});
            let snap = format!("by-{tag}");
            if may_use {
                let (s, v) = post(&app, &console_uri, actor, size).await;
                assert_eq!(s, StatusCode::OK, "{ctx}: console {v}");
                allowed(&app, &format!("{base}/reboot"), actor, json!({})).await;
                allowed(&app, &format!("{base}/stop"), actor, json!({"force": true})).await;
                allowed(&app, &format!("{base}/start"), actor, json!({})).await;
                allowed(
                    &app,
                    &format!("{base}/snapshots"),
                    actor,
                    json!({"name": snap}),
                )
                .await;
            } else {
                forbidden(&app, "POST", &console_uri, actor, size).await;
                for action in ["reboot", "stop", "start"] {
                    forbidden(&app, "POST", &format!("{base}/{action}"), actor, json!({})).await;
                }
                forbidden(
                    &app,
                    "POST",
                    &format!("{base}/snapshots"),
                    actor,
                    json!({"name": snap}),
                )
                .await;
            }

            // Managing: rename/notes, sharing, going back, deleting a snapshot, deleting.
            if may_manage {
                let (s, v) = call(
                    &app,
                    "PATCH",
                    &base,
                    Some(actor),
                    Some(json!({"notes": tag})),
                )
                .await;
                assert_eq!(s, StatusCode::OK, "{ctx}: notes {v}");
                share(&app, &id, actor, shared).await;
                allowed(
                    &app,
                    &format!("{base}/snapshots/base/revert"),
                    actor,
                    json!({}),
                )
                .await;
                let (s, v) = call(
                    &app,
                    "DELETE",
                    &format!("{base}/snapshots/{snap}"),
                    Some(actor),
                    None,
                )
                .await;
                assert_eq!(s, StatusCode::ACCEPTED, "{ctx}: delete snapshot {v}");
                assert_eq!(
                    wait_job(&app, v["id"].as_str().unwrap()).await.state,
                    JobState::Succeeded
                );
            } else {
                forbidden(&app, "PATCH", &base, actor, json!({"notes": "x"})).await;
                let v = forbidden(&app, "PATCH", &base, actor, json!({"shared": !shared})).await;
                if shared {
                    assert!(
                        v["hint"].as_str().unwrap().contains("is shared"),
                        "{ctx}: {v}"
                    );
                }
                forbidden(
                    &app,
                    "POST",
                    &format!("{base}/snapshots/base/revert"),
                    actor,
                    json!({}),
                )
                .await;
                // Their own snapshot on a shared machine, or the owner's: both stay.
                let victim = if may_use { snap.clone() } else { "base".into() };
                forbidden(
                    &app,
                    "DELETE",
                    &format!("{base}/snapshots/{victim}"),
                    actor,
                    Value::Null,
                )
                .await;
                let v =
                    forbidden(&app, "DELETE", &base, actor, json!({"confirm_name": name})).await;
                if shared {
                    assert!(v["message"].as_str().unwrap().contains(BOB), "{ctx}: {v}");
                }
            }
        }
        // Sharing didn't change underneath, and the admin and owner can delete it.
        let (_, after) = get(&app, &base, BOB).await;
        assert_eq!(after["shared"], shared);
        let deleter = if shared { BOB } else { ALICE };
        allowed_delete(&app, &base, deleter, name).await;
    }
    // A member's own snapshot taken on a shared machine is recorded as theirs.
    let (_, audit) = get(&app, "/api/audit?limit=1000", ALICE).await;
    assert!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "snapshot.create"
                && a["user_login"] == CAROL
                && a["detail"]["name"] == "m-shared")
    );
}

async fn allowed_delete(app: &TestApp, base: &str, user: &str, name: &str) {
    let (s, v) = call(
        app,
        "DELETE",
        base,
        Some(user),
        Some(json!({"confirm_name": name})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(
        wait_job(app, v["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
}

#[tokio::test]
async fn member_cannot_cancel_jobs_on_a_shared_machine_they_did_not_start() {
    let app = test_app().await;
    users(&app).await;
    let m = create_ready(&app, BOB, "shared-slow").await;
    let id = m["id"].as_str().unwrap();
    share(&app, id, BOB, true).await;
    app.provider
        .ignore_shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (s, job) = post(&app, &format!("/api/machines/{id}/stop"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let jid = job["id"].as_str().unwrap();
    forbidden(
        &app,
        "POST",
        &format!("/api/jobs/{jid}/cancel"),
        CAROL,
        json!({}),
    )
    .await;
    let (s, _) = post(&app, &format!("/api/jobs/{jid}/cancel"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    wait_job(&app, jid).await;
}

#[tokio::test]
async fn cpu_and_ram_quotas_count_running_machines_only() {
    let app = test_app().await;
    users(&app).await;
    // Room for one small Linux machine (2 GiB, 2 vCPU) running at a time.
    set_quota(&app, BOB, 16, 3072, 400, 3).await;
    let one = create_ready(&app, BOB, "one").await;
    let (s, v) = post(&app, "/api/machines", BOB, linux("two")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains("your quota") && msg.contains("memory running"),
        "{v}"
    );
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("Stop one of your running machines"),
        "{v}"
    );

    // Stopped machines don't count against CPU/RAM.
    let one_id = one["id"].as_str().unwrap();
    allowed(
        &app,
        &format!("/api/machines/{one_id}/stop"),
        BOB,
        json!({"force": true}),
    )
    .await;
    create_ready(&app, BOB, "two").await;
    // ...but starting it again would go over.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{one_id}/start"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("memory"), "{v}");

    // vCPUs work the same way.
    set_quota(&app, BOB, 3, 32768, 400, 3).await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{one_id}/start"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("4 vCPUs running of 3"),
        "{v}"
    );
}

#[tokio::test]
async fn disk_quota_counts_every_machine() {
    let app = test_app().await;
    users(&app).await;
    // Small Linux = 24 GiB disk: two fit in 50, three don't, running or not.
    set_quota(&app, BOB, 16, 32768, 50, 3).await;
    for n in ["d1", "d2"] {
        let m = create_ready(&app, BOB, n).await;
        let id = m["id"].as_str().unwrap();
        allowed(
            &app,
            &format!("/api/machines/{id}/stop"),
            BOB,
            json!({"force": true}),
        )
        .await;
    }
    let (s, v) = post(&app, "/api/machines", BOB, linux("d3")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    let msg = v["message"].as_str().unwrap();
    assert!(msg.contains("72 GiB of 50 GiB disk"), "{v}");
    assert!(msg.contains("every machine counts"), "{v}");
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("ask an admin to raise your quota"),
        "{v}"
    );
}

#[tokio::test]
async fn running_machine_limit() {
    let app = test_app().await;
    users(&app).await;
    set_quota(&app, BOB, 16, 32768, 400, 1).await;
    let a = create_ready(&app, BOB, "a").await;
    let (s, v) = post(&app, "/api/machines", BOB, linux("b")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("you already have 1 running machine(s), the limit is 1"),
        "{v}"
    );
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("Stop one of your running machines")
    );
    let _ = a;
}

#[tokio::test]
async fn admins_are_exempt_from_quotas() {
    let app = test_app().await;
    users(&app).await;
    // An admin's own machines: no quota at all.
    set_quota(&app, ALICE, 1, 512, 8, 0).await;
    let a1 = create_ready(&app, ALICE, "admin-1").await;
    create_ready(&app, ALICE, "admin-2").await;
    let id = a1["id"].as_str().unwrap();
    allowed(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({"force": true}),
    )
    .await;
    allowed(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;

    // An admin starting a member's machine isn't held to the member's quota either...
    set_quota(&app, BOB, 16, 32768, 400, 1).await;
    let b1 = create_ready(&app, BOB, "b1").await;
    let b1_id = b1["id"].as_str().unwrap();
    allowed(
        &app,
        &format!("/api/machines/{b1_id}/stop"),
        BOB,
        json!({"force": true}),
    )
    .await;
    create_ready(&app, BOB, "b2").await;
    let (s, _) = post(
        &app,
        &format!("/api/machines/{b1_id}/start"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    allowed(
        &app,
        &format!("/api/machines/{b1_id}/start"),
        ALICE,
        json!({}),
    )
    .await;

    // ...but RAM admission control still applies to admins.
    app.probe.set_available(16_384 + 1024);
    let (s, v) = post(&app, "/api/machines", ALICE, linux("too-big")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("can't fit"), "{v}");
}

#[tokio::test]
async fn shared_machine_counts_against_its_owners_quota() {
    let app = test_app().await;
    users(&app).await;
    set_quota(&app, BOB, 16, 32768, 400, 1).await;
    let m = create_ready(&app, BOB, "team-box").await;
    let id = m["id"].as_str().unwrap();
    share(&app, id, BOB, true).await;
    allowed(
        &app,
        &format!("/api/machines/{id}/stop"),
        CAROL,
        json!({"force": true}),
    )
    .await;
    create_ready(&app, BOB, "bobs-other").await;
    // Carol may use it, but starting it would put Bob over his limit.
    let (s, v) = post(&app, &format!("/api/machines/{id}/start"), CAROL, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains(BOB), "{v}");
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains(&format!("Ask {BOB} to stop")),
        "{v}"
    );
}

#[tokio::test]
async fn rename_machine_validation_rbac_transient_and_audit() {
    let app = test_app().await;
    users(&app).await;

    let bob_a = create_ready(&app, BOB, "bob-alpha").await;
    let bob_b = create_ready(&app, BOB, "bob-beta").await;
    let id_a = bob_a["id"].as_str().unwrap();
    let backend_ref_a = bob_a["backend_ref"].as_str().unwrap().to_owned();
    let _ = bob_b;

    // 1. Non-owner (even when machine is shared) cannot rename -> 403.
    share(&app, id_a, BOB, true).await;
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(CAROL),
        Some(json!({ "name": "carol-stole-it" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 2. Owner happy-path rename keeps backend_ref unchanged and audits previous_name without null fields.
    let (s, updated) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(BOB),
        Some(json!({ "name": "  bob-renamed  " })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "bob-renamed");
    assert_eq!(updated["backend_ref"], backend_ref_a);

    let (s, audit_page) = get(&app, &format!("/api/machines/{id_a}/audit"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{audit_page}");
    let items = audit_page["items"].as_array().unwrap();
    let rename_entry = items
        .iter()
        .find(|e| e["action"] == "machine.update" && e["detail"]["previous_name"].is_string())
        .expect("machine.update audit entry with previous_name");
    assert_eq!(rename_entry["detail"]["previous_name"], "bob-alpha");
    assert_eq!(rename_entry["detail"]["name"], "bob-renamed");
    assert!(
        rename_entry["detail"].get("notes").is_none(),
        "omitted notes must not serialize as null: {}",
        rename_entry["detail"]
    );
    assert!(
        rename_entry["detail"].get("shared").is_none(),
        "omitted shared must not serialize as null: {}",
        rename_entry["detail"]
    );

    // 3. Case-only rename on the same machine succeeds.
    let (s, cased) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(BOB),
        Some(json!({ "name": "Bob-Renamed" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{cased}");
    assert_eq!(cased["name"], "Bob-Renamed");

    // 4. Case-insensitive duplicate against another machine of the same owner -> 400 on field "name".
    let (s, dup) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(BOB),
        Some(json!({ "name": "BOB-BETA" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{dup}");
    assert_eq!(dup["field"], "name");

    // 5. Invalid machine name -> 400.
    let (s, bad) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(BOB),
        Some(json!({ "name": "-bad name!" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");

    // 6. Admin can rename another owner's machine.
    let (s, by_admin) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(ALICE),
        Some(json!({ "name": "bob-by-admin" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{by_admin}");
    assert_eq!(by_admin["name"], "bob-by-admin");

    // 7. Transient state (`creating`) rejects rename with 409 Conflict.
    let id_a_uuid: Uuid = id_a.parse().unwrap();
    labd::db::set_machine_state(&app.state.db, id_a_uuid, &MachineState::Creating, None)
        .await
        .unwrap();
    let (s, conflict) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id_a}"),
        Some(BOB),
        Some(json!({ "name": "bob-while-creating" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{conflict}");
}
