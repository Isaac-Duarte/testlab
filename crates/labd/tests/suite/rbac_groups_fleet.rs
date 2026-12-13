//! Integration tests for 4-tier RBAC, groups & group quotas, private-by-default machines,
//! direct shares (`View` vs `Control`), SSE private-machine isolation, view-only console
//! enforcement, machine tags & owner transfer, node-label scheduling, `storage_backend`,
//! and isolated-network move safety.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use lab_core::{
    BaseImageBootMode, CustomImageInfo, Image, ImageKind, ImageState, JobState, OsFamily,
    StorageBackendKind,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const OPS: &str = "ops@example.com";
const VIEWER: &str = "viewer@example.com";
const DAVE: &str = "dave@example.com";

async fn seed_four_tier_users(app: &TestApp) -> (String, String, String, String) {
    let (_, alice) = get(app, "/api/me", ALICE).await;
    let (_, ops) = get(app, "/api/me", OPS).await;
    let (_, bob) = get(app, "/api/me", BOB).await;
    let (_, viewer) = get(app, "/api/me", VIEWER).await;

    let ops_id = ops["id"].as_str().unwrap().to_owned();
    let bob_id = bob["id"].as_str().unwrap().to_owned();
    let viewer_id = viewer["id"].as_str().unwrap().to_owned();

    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/users/{ops_id}"),
        Some(ALICE),
        Some(json!({ "role": "operator" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["role"], "operator");

    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/users/{viewer_id}"),
        Some(ALICE),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["role"], "viewer");

    (
        alice["id"].as_str().unwrap().to_owned(),
        ops_id,
        bob_id,
        viewer_id,
    )
}

#[tokio::test]
async fn four_tier_rbac_boundaries() {
    let app = test_app().await;
    let (alice_id, ops_id, bob_id, viewer_id) = seed_four_tier_users(&app).await;

    // Last-admin protection holds across every non-admin role.
    for role in ["operator", "member", "viewer"] {
        let (s, v) = call(
            &app,
            "PATCH",
            &format!("/api/users/{alice_id}"),
            Some(ALICE),
            Some(json!({ "role": role })),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "demote last admin to {role}: {v}"
        );
    }

    // Operator CAN manage infrastructure routes.
    let (s, cap) = get(&app, "/api/host/capacity", OPS).await;
    assert_eq!(s, StatusCode::OK, "{cap}");
    assert_eq!(
        cap["storage_backend"],
        serde_json::to_value(StorageBackendKind::LocalFs).unwrap()
    );

    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host",
        Some(OPS),
        Some(json!({ "memory_reserve_mib": 12288 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "operator PATCH /api/host: {v}");
    assert_eq!(v["memory_reserved_mib"], 12288);

    let (s, v) = get(&app, "/api/host/retention", OPS).await;
    assert_eq!(s, StatusCode::OK, "operator GET retention: {v}");
    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host/retention",
        Some(OPS),
        Some(json!({ "job_retention_days": 45 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "operator PATCH retention: {v}");
    assert_eq!(v["job_retention_days"], 45);

    let (s, v) = post(&app, "/api/host/retention/run", OPS, json!({})).await;
    assert_eq!(s, StatusCode::OK, "operator POST retention/run: {v}");

    let (s, v) = get(&app, "/api/system/health", OPS).await;
    assert_eq!(s, StatusCode::OK, "operator system health: {v}");

    let (s, v) = call(
        &app,
        "PATCH",
        "/api/host/lifecycle",
        Some(OPS),
        Some(json!({ "idle_stop_hours": 12 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "operator lifecycle: {v}");

    let (s, v) = get(&app, "/api/webhooks", OPS).await;
    assert_eq!(s, StatusCode::OK, "operator webhooks: {v}");

    let (s, v) = post(
        &app,
        "/api/nodes/join-tokens",
        OPS,
        json!({ "suggested_name": "ops-worker" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "operator join token: {v}");

    let (s, v) = call(
        &app,
        "PATCH",
        "/api/nodes/local",
        Some(OPS),
        Some(json!({ "labels": ["tier:ops"] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "operator PATCH node: {v}");

    // Operator CANNOT touch Admin-only routes (users, groups CRUD, audit, team settings).
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{bob_id}"),
        Some(OPS),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = post(
        &app,
        "/api/groups",
        OPS,
        json!({ "slug": "ops-denied", "name": "Denied" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = get(&app, "/api/audit", OPS).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = call(
        &app,
        "PATCH",
        "/api/team/settings",
        Some(OPS),
        Some(json!({ "audit_retention_days": 90 })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Member CANNOT access Operator/Admin infra routes.
    for (method, uri, body) in [
        (
            "PATCH",
            "/api/host",
            Some(json!({ "memory_reserve_mib": 8192 })),
        ),
        ("GET", "/api/host/retention", None),
        ("GET", "/api/system/health", None),
        ("GET", "/api/webhooks", None),
        (
            "POST",
            "/api/nodes/join-tokens",
            Some(json!({ "suggested_name": "nope" })),
        ),
    ] {
        let (s, _) = call(&app, method, uri, Some(BOB), body).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "member {method} {uri}");
    }

    // Bob creates a private machine; Operator can view + infra-stop/hibernate it, NOT delete or PATCH.
    let bob_vm = create_ready(&app, BOB, "bob-private").await;
    let bob_vm_id = bob_vm["id"].as_str().unwrap();

    let (s, ops_view) = get(&app, &format!("/api/machines/{bob_vm_id}"), OPS).await;
    assert_eq!(s, StatusCode::OK, "{ops_view}");
    assert_eq!(ops_view["can_control"], false);

    // Operator infra-op: stop Bob's private machine.
    let stop_job = act(
        &app,
        &format!("/api/machines/{bob_vm_id}/stop"),
        OPS,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_job.state, JobState::Succeeded);

    // Operator cannot PATCH or DELETE Bob's private machine or transfer ownership.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{bob_vm_id}"),
        Some(OPS),
        Some(json!({ "notes": "no" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{bob_vm_id}"),
        Some(OPS),
        Some(json!({ "confirm_name": "bob-private" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = post(
        &app,
        &format!("/api/machines/{bob_vm_id}/transfer"),
        OPS,
        json!({ "owner_id": ops_id }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Restart Bob's machine and share with Everyone so Viewer can view it, then verify Viewer is read-only.
    let start_job = act(
        &app,
        &format!("/api/machines/{bob_vm_id}/start"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(start_job.state, JobState::Succeeded);
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{bob_vm_id}"),
        Some(BOB),
        Some(json!({ "visibility": "everyone" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Viewer CAN read machines, directory, groups, and individual machine detail (with can_control=false).
    let (s, v_vm) = get(&app, &format!("/api/machines/{bob_vm_id}"), VIEWER).await;
    assert_eq!(s, StatusCode::OK, "{v_vm}");
    assert_eq!(v_vm["can_control"], false);
    let (s, _) = get(&app, "/api/users/directory", VIEWER).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get(&app, "/api/groups", VIEWER).await;
    assert_eq!(s, StatusCode::OK);

    // Viewer CANNOT mutate anything (create VM, tokens, start/stop/reboot/snapshot/clone/network).
    let (s, _) = post(&app, "/api/machines", VIEWER, linux("viewer-vm")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        "/api/tokens",
        VIEWER,
        json!({ "name": "viewer-tok", "scopes": ["lab:read"] }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    for (method, uri, body) in [
        (
            "POST",
            format!("/api/machines/{bob_vm_id}/stop"),
            json!({ "force": true }),
        ),
        (
            "POST",
            format!("/api/machines/{bob_vm_id}/reboot"),
            json!({}),
        ),
        (
            "POST",
            format!("/api/machines/{bob_vm_id}/snapshots"),
            json!({ "name": "s1" }),
        ),
        (
            "POST",
            format!("/api/machines/{bob_vm_id}/clone"),
            json!({ "name": "v-clone" }),
        ),
        (
            "PUT",
            format!("/api/machines/{bob_vm_id}/network"),
            json!({ "mode": "offline" }),
        ),
    ] {
        let (s, v) = call(&app, method, &uri, Some(VIEWER), Some(body)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "viewer {method} {uri}: {v}");
    }

    // Verify viewer_id is active in directory.
    let (s, dir) = get(&app, "/api/users/directory", BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        dir.as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == viewer_id.as_str())
    );
}

#[tokio::test]
async fn groups_crud_manager_and_group_quotas() {
    let app = test_app().await;
    let (_alice_id, _ops_id, bob_id, _viewer_id) = seed_four_tier_users(&app).await;
    let (_, carol) = get(&app, "/api/me", CAROL).await;
    let carol_id = carol["id"].as_str().unwrap().to_owned();
    let (_, dave) = get(&app, "/api/me", DAVE).await;
    let dave_id = dave["id"].as_str().unwrap().to_owned();

    // Invalid group slug rejected with 400 on field `slug`.
    let (s, v) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "Bad Slug!", "name": "QA Team" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "slug");

    // Admin creates group with quota cap: max 1 running VM, max 30 GiB disk.
    let (s, group) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({
            "slug": "qa-team",
            "name": "QA Team",
            "description": "Quality engineering",
            "quota": { "max_running": 1, "max_disk_gib": 30 }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{group}");
    let gid = group["id"].as_str().unwrap().to_owned();
    assert_eq!(group["slug"], "qa-team");
    assert_eq!(group["quota"]["max_running"], 1);

    // Duplicate slug returns 409 Conflict.
    let (s, _) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "qa-team", "name": "QA Dup" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Admin adds Bob as group manager.
    let (s, mem) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        ALICE,
        json!({ "user_id": bob_id, "group_role": "manager" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{mem}");
    assert_eq!(mem["group_role"], "manager");

    // GET /api/me hydrates Bob's group membership.
    let (s, bob_me) = get(&app, "/api/me", BOB).await;
    assert_eq!(s, StatusCode::OK);
    let bob_groups = bob_me["groups"].as_array().unwrap();
    assert_eq!(bob_groups.len(), 1);
    assert_eq!(bob_groups[0]["group_id"], gid.as_str());
    assert_eq!(bob_groups[0]["group_slug"], "qa-team");
    assert_eq!(bob_groups[0]["group_role"], "manager");

    // Group Manager Bob CAN add Carol as member, update role, and remove Dave.
    let (s, _) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        BOB,
        json!({ "user_id": carol_id, "group_role": "member" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);

    // Regular group member Carol CANNOT add Dave (403).
    let (s, _) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        CAROL,
        json!({ "user_id": dave_id, "group_role": "member" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Group Manager Bob adds Dave, promotes to manager, then removes Dave.
    let (s, _) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        BOB,
        json!({ "user_id": dave_id, "group_role": "member" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, updated_mem) = call(
        &app,
        "PATCH",
        &format!("/api/groups/{gid}/members/{dave_id}"),
        Some(BOB),
        Some(json!({ "group_role": "manager" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{updated_mem}");
    assert_eq!(updated_mem["group_role"], "manager");
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/groups/{gid}/members/{dave_id}"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Disabled user is excluded from /api/users/directory and cannot be added to a group.
    let (s, _) = post(
        &app,
        &format!("/api/users/{dave_id}/disable"),
        ALICE,
        json!({ "disabled": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, dir) = get(&app, "/api/users/directory", BOB).await;
    assert!(
        !dir.as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == dave_id.as_str()),
        "disabled user must be excluded from directory"
    );
    let (s, _) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        ALICE,
        json!({ "user_id": dave_id, "group_role": "member" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Group quota enforcement: first small Linux VM (20 GiB disk, 1 running) in group succeeds.
    let mut m1_req = linux("qa-1");
    m1_req["group_id"] = json!(gid);
    m1_req["visibility"] = json!("group");
    let (s, c1) = post(&app, "/api/machines", BOB, m1_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{c1}");
    let m1_id = c1["machine"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&app, c1["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    // Second VM in the same group exceeds group's max_disk_gib (30 GiB) / max_running (1) -> 409.
    let mut m2_req = linux("qa-2");
    m2_req["group_id"] = json!(gid);
    let (s, v) = post(&app, "/api/machines", CAROL, m2_req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "capacity");

    // Admin clears group quota -> second VM succeeds.
    let (s, g_cleared) = call(
        &app,
        "PATCH",
        &format!("/api/groups/{gid}"),
        Some(ALICE),
        Some(json!({ "clear_quota": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{g_cleared}");
    assert!(g_cleared.get("quota").is_none());

    let (s, c2) = post(&app, "/api/machines", CAROL, m2_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{c2}");
    assert_eq!(
        wait_job(&app, c2["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    // Deleting the group clears group_id on machines without deleting the machines.
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/groups/{gid}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, m1_after) = get(&app, &format!("/api/machines/{m1_id}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert!(m1_after.get("group_id").is_none());
}

#[tokio::test]
async fn private_by_default_visibility_shares_sse_and_view_only_console() {
    let app = test_app().await;
    let (_alice_id, _ops_id, bob_id, viewer_id) = seed_four_tier_users(&app).await;
    let (_, carol) = get(&app, "/api/me", CAROL).await;
    let carol_id = carol["id"].as_str().unwrap().to_owned();
    let (_, _dave) = get(&app, "/api/me", DAVE).await;

    // 1. Bob creates a machine without visibility -> defaults to Private, shared=false.
    let vm = create_ready(&app, BOB, "secret-box").await;
    let vm_id = vm["id"].as_str().unwrap().to_owned();
    assert_eq!(vm["visibility"], "private");
    assert_eq!(vm["shared"], false);
    assert_eq!(vm["can_control"], true);

    // Carol cannot see Bob's private machine in list, detail, snapshots, jobs, or console.
    let (_, list) = get(&app, "/api/machines", CAROL).await;
    assert!(list.as_array().unwrap().is_empty(), "carol list: {list}");
    let (s, _) = get(&app, &format!("/api/machines/{vm_id}"), CAROL).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&app, &format!("/api/machines/{vm_id}/snapshots"), CAROL).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = get(&app, &format!("/api/jobs?machine_id={vm_id}"), CAROL).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        &format!("/api/machines/{vm_id}/console"),
        CAROL,
        json!({ "width": 800, "height": 600, "dpi": 96 }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // 2. SSE private-machine isolation: Carol opens /api/events; Bob mutates his private machine,
    //    then creates an Everyone machine. Carol receives ONLY the Everyone machine event.
    let sse_req = Request::get("/api/events")
        .header(TEST_USER_HEADER, CAROL)
        .body(Body::empty())
        .unwrap();
    let sse_resp = app.router.clone().oneshot(sse_req).await.unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut stream = sse_resp.into_body().into_data_stream();

    // Private mutation that MUST NOT leak to Carol's SSE stream.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{vm_id}"),
        Some(BOB),
        Some(json!({ "notes": "top-secret" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Public machine whose SSE event MUST reach Carol (acts as synchronization barrier).
    let mut pub_req = linux("public-sentinel");
    pub_req["visibility"] = json!("everyone");
    let (s, pub_created) = post(&app, "/api/machines", BOB, pub_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{pub_created}");
    let pub_id = pub_created["machine"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&app, pub_created["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    let mut buf = String::new();
    let mut saw_public = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_public {
        let chunk = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("timed out waiting for public SSE event")
            .unwrap()
            .unwrap();
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
        while let Some(end) = buf.find("\n\n") {
            let msg: String = buf.drain(..end + 2).collect();
            for line in msg.lines() {
                let Some(raw) = line.strip_prefix("data: ") else {
                    continue;
                };
                let ev: Value = serde_json::from_str(raw).unwrap();
                match ev["type"].as_str().unwrap_or("") {
                    "machine" => {
                        let ev_id = ev["data"]["id"].as_str().unwrap_or("");
                        assert_ne!(
                            ev_id, vm_id,
                            "SSE leaked private machine update to unauthorized member: {ev}"
                        );
                        if ev_id == pub_id && ev["data"]["state"] == "running" {
                            saw_public = true;
                        }
                    }
                    "job" => {
                        assert_ne!(
                            ev["data"]["machine_id"].as_str().unwrap_or(""),
                            vm_id,
                            "SSE leaked private machine job to unauthorized member: {ev}"
                        );
                    }
                    _ => {}
                }
            }
        }
    }
    drop(stream);

    // 3. Direct shares: Carol gets `view`, Viewer gets `control` (Viewer must STILL be view-only!).
    let (s, patched) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{vm_id}"),
        Some(BOB),
        Some(json!({
            "shares": [
                { "user_id": carol_id, "access": "view" },
                { "user_id": viewer_id, "access": "control" }
            ]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["shares"].as_array().unwrap().len(), 2);

    // Sharing with the owner themselves is rejected.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{vm_id}"),
        Some(BOB),
        Some(json!({ "shares": [{ "user_id": bob_id, "access": "view" }] })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Both Carol (View share) and Viewer (Control share, Viewer role) get can_control=false,
    // forced read-only console, 403 on record=true, and 403 on stop.
    for actor in [CAROL, VIEWER] {
        let (s, view_m) = get(&app, &format!("/api/machines/{vm_id}"), actor).await;
        assert_eq!(s, StatusCode::OK, "{actor}: {view_m}");
        assert_eq!(view_m["can_control"], false, "{actor}");

        // Requesting record: true must be rejected for view-only callers.
        let (s, _) = post(
            &app,
            &format!("/api/machines/{vm_id}/console"),
            actor,
            json!({ "width": 800, "height": 600, "dpi": 96, "record": true }),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{actor} record=true");

        // Opening console with read_only: false MUST succeed and store a read_only ticket!
        let (s, opened) = post(
            &app,
            &format!("/api/machines/{vm_id}/console"),
            actor,
            json!({ "width": 800, "height": 600, "dpi": 96, "read_only": false }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{actor} open console: {opened}");
        let token = opened["token"].as_str().unwrap();
        let ticket = app
            .state
            .consoles
            .redeem(token)
            .expect("console ticket exists");
        assert!(
            ticket.read_only,
            "{actor} console ticket MUST be forced read_only server-side"
        );

        let (s, _) = post(
            &app,
            &format!("/api/machines/{vm_id}/stop"),
            actor,
            json!({ "force": true }),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{actor} stop");
    }

    // 4. Upgrade Carol's share to `control` -> Carol gets can_control=true and interactive console.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{vm_id}"),
        Some(BOB),
        Some(json!({ "shares": [{ "user_id": carol_id, "access": "control" }] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, carol_m) = get(&app, &format!("/api/machines/{vm_id}"), CAROL).await;
    assert_eq!(carol_m["can_control"], true);
    let (s, opened) = post(
        &app,
        &format!("/api/machines/{vm_id}/console"),
        CAROL,
        json!({ "width": 800, "height": 600, "dpi": 96, "read_only": false }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{opened}");
    let token = opened["token"].as_str().unwrap();
    let ticket = app.state.consoles.redeem(token).expect("ticket");
    assert!(!ticket.read_only);

    // 5. Group visibility: visible to group members only, hidden from non-member Dave.
    let (s, g) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "sec-lab", "name": "Sec Lab" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let gid = g["id"].as_str().unwrap();
    for uid in [&bob_id, &carol_id] {
        let (s, _) = post(
            &app,
            &format!("/api/groups/{gid}/members"),
            ALICE,
            json!({ "user_id": uid, "group_role": "member" }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
    }
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{vm_id}"),
        Some(BOB),
        Some(json!({ "visibility": "group", "group_id": gid, "shares": [] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, cm) = get(&app, &format!("/api/machines/{vm_id}"), CAROL).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(cm["can_control"], true);
    let (s, _) = get(&app, &format!("/api/machines/{vm_id}"), DAVE).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn machine_tags_filtering_and_owner_transfer() {
    let app = test_app().await;
    let (_alice_id, _ops_id, bob_id, _viewer_id) = seed_four_tier_users(&app).await;
    let (_, carol) = get(&app, "/api/me", CAROL).await;
    let carol_id = carol["id"].as_str().unwrap().to_owned();

    let (s, g) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "platform", "name": "Platform" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let gid = g["id"].as_str().unwrap().to_owned();
    let (s, _) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        ALICE,
        json!({ "user_id": bob_id, "group_role": "member" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);

    // Invalid tag rejected on create.
    let mut bad = linux("bad-tags");
    bad["tags"] = json!(["has spaces"]);
    let (s, v) = post(&app, "/api/machines", BOB, bad).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "tags");

    // Create two machines with tags and group, verify ?tag= and ?group_id= filters.
    let mut req1 = linux("tagged-1");
    req1["tags"] = json!(["Prod", "db-01"]);
    req1["group_id"] = json!(gid);
    let (s, c1) = post(&app, "/api/machines", BOB, req1).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{c1}");
    let m1_id = c1["machine"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&app, c1["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let _m2 = create_ready(&app, BOB, "untagged-2").await;

    let (s, by_tag) = get(&app, "/api/machines?tag=prod", BOB).await;
    assert_eq!(s, StatusCode::OK);
    let arr = by_tag.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], m1_id.as_str());
    assert_eq!(arr[0]["tags"], json!(["prod", "db-01"]));

    let (s, by_group) = get(&app, &format!("/api/machines?group_id={gid}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_group.as_array().unwrap().len(), 1);

    // Direct-share m1 with Carol, then set Carol's disk quota to 1 GiB so transfer tests quota check.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{m1_id}"),
        Some(BOB),
        Some(json!({ "shares": [{ "user_id": carol_id, "access": "view" }] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{carol_id}"),
        Some(ALICE),
        Some(json!({
            "quota": {
                "max_vcpus": 8,
                "max_memory_mib": 16384,
                "max_disk_gib": 1,
                "max_running": 3
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Non-admin (owner Bob) cannot transfer.
    let (s, _) = post(
        &app,
        &format!("/api/machines/{m1_id}/transfer"),
        BOB,
        json!({ "owner_id": carol_id }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Transfer without override_quota fails with 409 Capacity.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m1_id}/transfer"),
        ALICE,
        json!({ "owner_id": carol_id }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "capacity");

    // Transfer with override_quota=true and clear_group=true succeeds and removes Carol's stale share.
    let (s, transferred) = post(
        &app,
        &format!("/api/machines/{m1_id}/transfer"),
        ALICE,
        json!({
            "owner_id": carol_id,
            "clear_group": true,
            "override_quota": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{transferred}");
    assert_eq!(transferred["owner_id"], carol_id.as_str());
    assert_eq!(transferred["owner_login"], CAROL);
    assert!(transferred.get("group_id").is_none());
    assert!(transferred["shares"].as_array().unwrap().is_empty());

    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "machine.transfer" && a["target_id"] == m1_id.as_str())
    );
}

#[tokio::test]
async fn node_label_scheduling_images_and_isolated_move_safety() {
    let env = two_node_env(
        Some(node_capacity("alpha", 65_536, 40_000, 500, vec![])),
        Some(node_capacity("beta", 65_536, 60_000, 500, vec![])),
        false,
    )
    .await;
    let (_alice_id, _ops_id, _bob_id, _viewer_id) = seed_four_tier_users(&env.app).await;

    // Label node-a with gpu=rtx4090 & tier:fast, node-b with tier:standard.
    let (s, v) = call(
        &env.app,
        "PATCH",
        "/api/nodes/node-a",
        Some(OPS),
        Some(json!({ "labels": ["gpu=rtx4090", "tier:fast"] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(
        &env.app,
        "PATCH",
        "/api/nodes/node-b",
        Some(OPS),
        Some(json!({ "labels": ["tier:standard"] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 1. Machine node_labels picks node-a even though node-b has more free RAM.
    let mut gpu_req = linux("gpu-vm");
    gpu_req["node_labels"] = json!(["GPU=RTX4090"]);
    let (s, created) = post(&env.app, "/api/machines", BOB, gpu_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["machine"]["node_id"], "node-a");
    assert_eq!(
        wait_job(&env.app, created["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    // 2. Unsatisfiable node_labels returns 409 naming the missing label.
    let mut miss_req = linux("missing-label-vm");
    miss_req["node_labels"] = json!(["fpga=xilinx"]);
    let (s, err) = post(&env.app, "/api/machines", BOB, miss_req).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("fpga=xilinx"),
        "{err}"
    );

    // 3. Custom image with required_node_labels automatically schedules onto node-a and rejects node-b.
    let img_id = Uuid::new_v4();
    let alice_uid: Uuid = get(&env.app, "/api/me", ALICE).await.1["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    labd::images::store::insert_image(
        &env.app.state.db,
        &labd::images::store::ImageRecord {
            image: Image {
                id: img_id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "GPU Base".into(),
                path: "/tmp/gpu-base.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(2 << 30),
                sha256: Some("b".repeat(64)),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: Some(CustomImageInfo {
                    description: "CUDA preinstalled".into(),
                    os: OsFamily::Linux,
                    created_by: alice_uid,
                    created_by_login: ALICE.into(),
                    source_machine_id: Uuid::new_v4(),
                    source_machine_name: "src".into(),
                    disk_gib: 20,
                    boot_mode: BaseImageBootMode::Generalized,
                    hardware: None,
                }),
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec!["gpu=rtx4090".into()],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    // Operator can PATCH required_node_labels on an image.
    let (s, patched_img) = call(
        &env.app,
        "PATCH",
        &format!("/api/images/{img_id}"),
        Some(OPS),
        Some(json!({ "required_node_labels": ["gpu=rtx4090", "tier:fast"] })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched_img}");
    assert_eq!(
        patched_img["required_node_labels"],
        json!(["gpu=rtx4090", "tier:fast"])
    );

    let mut from_img = linux("from-gpu-img");
    from_img["base_image_id"] = json!(img_id);
    let (s, created_img_vm) = post(&env.app, "/api/machines", BOB, from_img.clone()).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created_img_vm}");
    assert_eq!(created_img_vm["machine"]["node_id"], "node-a");
    assert_eq!(
        wait_job(&env.app, created_img_vm["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    // Explicitly pinning the GPU image onto node-b (lacking gpu=rtx4090) fails with 409.
    let mut bad_pin = linux("bad-pin-vm");
    bad_pin["base_image_id"] = json!(img_id);
    bad_pin["node_id"] = json!("node-b");
    let (s, pin_err) = post(&env.app, "/api/machines", BOB, bad_pin).await;
    assert_eq!(s, StatusCode::CONFLICT, "{pin_err}");
    assert!(
        pin_err["message"].as_str().unwrap().contains("gpu=rtx4090"),
        "{pin_err}"
    );

    // 4. Isolated network move safety: two VMs on node-a sharing isolated group "labnet".
    let mut iso1_req = linux("iso-peer-1");
    iso1_req["node_id"] = json!("node-a");
    let (s, c_iso1) = post(&env.app, "/api/machines", ALICE, iso1_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{c_iso1}");
    let iso1_id = c_iso1["machine"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&env.app, c_iso1["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    let mut iso2_req = linux("iso-peer-2");
    iso2_req["node_id"] = json!("node-a");
    let (s, c_iso2) = post(&env.app, "/api/machines", ALICE, iso2_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{c_iso2}");
    let iso2_id = c_iso2["machine"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&env.app, c_iso2["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );

    for mid in [&iso1_id, &iso2_id] {
        let (s, v) = call(
            &env.app,
            "PUT",
            &format!("/api/machines/{mid}/network"),
            Some(ALICE),
            Some(json!({ "mode": "isolated", "isolated_group": "labnet" })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }

    // Moving iso-peer-1 to node-b WITHOUT force_break_isolated returns 409 naming iso-peer-2.
    let (s, move_err) = post(
        &env.app,
        &format!("/api/machines/{iso1_id}/move"),
        OPS,
        json!({ "target_node_id": "node-b" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{move_err}");
    assert!(
        move_err["message"].as_str().unwrap().contains("iso-peer-2"),
        "{move_err}"
    );
    assert!(
        move_err["hint"]
            .as_str()
            .unwrap()
            .contains("force_break_isolated"),
        "{move_err}"
    );

    // Moving with force_break_isolated=true bypasses the isolated peer check and accepts the move.
    let (s, move_job) = post(
        &env.app,
        &format!("/api/machines/{iso1_id}/move"),
        OPS,
        json!({ "target_node_id": "node-b", "force_break_isolated": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{move_job}");
    assert_eq!(
        wait_job(&env.app, move_job["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
}
