//! Integration tests for 4-tier RBAC, groups & group quotas, private-by-default machines,
//! direct shares (`View` vs `Control`), SSE private-machine isolation, view-only console
//! enforcement, machine tags & owner transfer, node-label scheduling, `storage_backend`,
//! and isolated-network move safety.

use lab_core::{
    BaseImageBootMode, CustomImageInfo, Image, ImageKind, ImageState, OsFamily, StorageBackendKind,
};

use super::*;

const OPS: &str = "ops@example.com";
const VIEWER: &str = "viewer@example.com";
const DAVE: &str = "dave@example.com";

async fn seed_four_tier_users(app: &TestApp) -> (String, String, String, String) {
    let alice_id = user_id(app, ALICE).await;
    let ops_id = user_id(app, OPS).await;
    let bob_id = user_id(app, BOB).await;
    let viewer_id = user_id(app, VIEWER).await;
    assert_eq!(
        patch_ok(
            app,
            &format!("/api/users/{ops_id}"),
            ALICE,
            json!({ "role": "operator" })
        )
        .await["role"],
        "operator"
    );
    assert_eq!(
        patch_ok(
            app,
            &format!("/api/users/{viewer_id}"),
            ALICE,
            json!({ "role": "viewer" })
        )
        .await["role"],
        "viewer"
    );
    (alice_id, ops_id, bob_id, viewer_id)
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
    let cap = get_ok(&app, "/api/host/capacity", OPS).await;
    assert_eq!(
        cap["storage_backend"],
        serde_json::to_value(StorageBackendKind::LocalFs).unwrap()
    );
    assert_eq!(
        patch_ok(
            &app,
            "/api/host",
            OPS,
            json!({ "memory_reserve_mib": 12288 })
        )
        .await["memory_reserved_mib"],
        12288
    );
    get_ok(&app, "/api/host/retention", OPS).await;
    assert_eq!(
        patch_ok(
            &app,
            "/api/host/retention",
            OPS,
            json!({ "job_retention_days": 45 })
        )
        .await["job_retention_days"],
        45
    );
    post_ok(&app, "/api/host/retention/run", OPS, json!({})).await;
    get_ok(&app, "/api/system/health", OPS).await;
    patch_ok(
        &app,
        "/api/host/lifecycle",
        OPS,
        json!({ "idle_stop_hours": 12 }),
    )
    .await;
    get_ok(&app, "/api/webhooks", OPS).await;
    assert_eq!(
        post(
            &app,
            "/api/nodes/join-tokens",
            OPS,
            json!({ "suggested_name": "ops-worker" })
        )
        .await
        .0,
        StatusCode::CREATED
    );
    patch_ok(
        &app,
        "/api/nodes/local",
        OPS,
        json!({ "labels": ["tier:ops"] }),
    )
    .await;

    // Operator CANNOT touch Admin-only routes; Member CANNOT touch Operator/Admin routes.
    for (actor, method, uri, body) in [
        (
            OPS,
            "PATCH",
            format!("/api/users/{bob_id}"),
            Some(json!({ "role": "viewer" })),
        ),
        (
            OPS,
            "POST",
            "/api/groups".into(),
            Some(json!({ "slug": "ops-denied", "name": "Denied" })),
        ),
        (OPS, "GET", "/api/audit".into(), None),
        (
            OPS,
            "PATCH",
            "/api/team/settings".into(),
            Some(json!({ "audit_retention_days": 90 })),
        ),
        (
            BOB,
            "PATCH",
            "/api/host".into(),
            Some(json!({ "memory_reserve_mib": 8192 })),
        ),
        (BOB, "GET", "/api/host/retention".into(), None),
        (BOB, "GET", "/api/system/health".into(), None),
        (BOB, "GET", "/api/webhooks".into(), None),
        (
            BOB,
            "POST",
            "/api/nodes/join-tokens".into(),
            Some(json!({ "suggested_name": "nope" })),
        ),
    ] {
        assert_eq!(
            call(&app, method, &uri, Some(actor), body).await.0,
            StatusCode::FORBIDDEN,
            "{actor} {method} {uri}"
        );
    }

    // Bob creates a private machine; Operator can view + infra-stop it, NOT PATCH/DELETE/transfer.
    let bob_vm = create_ready(&app, BOB, "bob-private").await;
    let bob_vm_id = bob_vm["id"].as_str().unwrap();
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{bob_vm_id}"), OPS).await["can_control"],
        false
    );
    assert_eq!(
        act(
            &app,
            &format!("/api/machines/{bob_vm_id}/stop"),
            OPS,
            json!({ "force": true })
        )
        .await
        .state,
        JobState::Succeeded
    );

    for (method, uri, body) in [
        (
            "PATCH",
            format!("/api/machines/{bob_vm_id}"),
            json!({ "notes": "no" }),
        ),
        (
            "DELETE",
            format!("/api/machines/{bob_vm_id}"),
            json!({ "confirm_name": "bob-private" }),
        ),
        (
            "POST",
            format!("/api/machines/{bob_vm_id}/transfer"),
            json!({ "owner_id": ops_id }),
        ),
    ] {
        assert_eq!(
            call(&app, method, &uri, Some(OPS), Some(body)).await.0,
            StatusCode::FORBIDDEN
        );
    }

    // Restart + share with Everyone so Viewer can view it, then verify Viewer is read-only.
    assert_eq!(
        act(
            &app,
            &format!("/api/machines/{bob_vm_id}/start"),
            BOB,
            json!({})
        )
        .await
        .state,
        JobState::Succeeded
    );
    patch_ok(
        &app,
        &format!("/api/machines/{bob_vm_id}"),
        BOB,
        json!({ "visibility": "everyone" }),
    )
    .await;
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{bob_vm_id}"), VIEWER).await["can_control"],
        false
    );
    get_ok(&app, "/api/users/directory", VIEWER).await;
    get_ok(&app, "/api/groups", VIEWER).await;

    for (method, uri, body) in [
        ("POST", "/api/machines".into(), linux("viewer-vm")),
        (
            "POST",
            "/api/tokens".into(),
            json!({ "name": "viewer-tok", "scopes": ["lab:read"] }),
        ),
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
        assert_eq!(
            call(&app, method, &uri, Some(VIEWER), Some(body)).await.0,
            StatusCode::FORBIDDEN,
            "viewer {method} {uri}"
        );
    }

    let dir = get_ok(&app, "/api/users/directory", BOB).await;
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
    let (_, _, bob_id, _) = seed_four_tier_users(&app).await;
    let carol_id = user_id(&app, CAROL).await;
    let dave_id = user_id(&app, DAVE).await;

    let (s, v) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "Bad Slug!", "name": "QA Team" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "slug");

    let (s, group) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "qa-team", "name": "QA Team", "description": "Quality engineering", "quota": { "max_running": 1, "max_disk_gib": 30 } }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{group}");
    let gid = group["id"].as_str().unwrap().to_owned();
    assert_eq!(group["slug"], "qa-team");
    assert_eq!(group["quota"]["max_running"], 1);

    assert_eq!(
        post(
            &app,
            "/api/groups",
            ALICE,
            json!({ "slug": "qa-team", "name": "QA Dup" })
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let (s, mem) = post(
        &app,
        &format!("/api/groups/{gid}/members"),
        ALICE,
        json!({ "user_id": bob_id, "group_role": "manager" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{mem}");
    assert_eq!(mem["group_role"], "manager");

    let bob_me = get_ok(&app, "/api/me", BOB).await;
    let bob_groups = bob_me["groups"].as_array().unwrap();
    assert_eq!(bob_groups.len(), 1);
    assert_eq!(bob_groups[0]["group_id"], gid.as_str());
    assert_eq!(bob_groups[0]["group_slug"], "qa-team");
    assert_eq!(bob_groups[0]["group_role"], "manager");

    assert_eq!(
        post(
            &app,
            &format!("/api/groups/{gid}/members"),
            BOB,
            json!({ "user_id": carol_id, "group_role": "member" })
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        post(
            &app,
            &format!("/api/groups/{gid}/members"),
            CAROL,
            json!({ "user_id": dave_id, "group_role": "member" })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    assert_eq!(
        post(
            &app,
            &format!("/api/groups/{gid}/members"),
            BOB,
            json!({ "user_id": dave_id, "group_role": "member" })
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        patch_ok(
            &app,
            &format!("/api/groups/{gid}/members/{dave_id}"),
            BOB,
            json!({ "group_role": "manager" })
        )
        .await["group_role"],
        "manager"
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/groups/{gid}/members/{dave_id}"),
            Some(BOB),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    // Disabled user excluded from directory and cannot be added to a group.
    post_ok(
        &app,
        &format!("/api/users/{dave_id}/disable"),
        ALICE,
        json!({ "disabled": true }),
    )
    .await;
    assert!(
        !get_ok(&app, "/api/users/directory", BOB)
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == dave_id.as_str())
    );
    assert_eq!(
        post(
            &app,
            &format!("/api/groups/{gid}/members"),
            ALICE,
            json!({ "user_id": dave_id, "group_role": "member" })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Group quota enforcement: first VM succeeds, second fails with 409 capacity, clearing quota unblocks.
    let mut m1_req = linux("qa-1");
    m1_req["group_id"] = json!(gid);
    m1_req["visibility"] = json!("group");
    let m1 = create_machine_with(&app, BOB, m1_req).await;
    let m1_id = m1["id"].as_str().unwrap();

    let mut m2_req = linux("qa-2");
    m2_req["group_id"] = json!(gid);
    let (s, v) = post(&app, "/api/machines", CAROL, m2_req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "capacity");

    assert!(
        patch_ok(
            &app,
            &format!("/api/groups/{gid}"),
            ALICE,
            json!({ "clear_quota": true })
        )
        .await
        .get("quota")
        .is_none()
    );
    create_machine_with(&app, CAROL, m2_req).await;

    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/groups/{gid}"),
            Some(ALICE),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(
        get_ok(&app, &format!("/api/machines/{m1_id}"), BOB)
            .await
            .get("group_id")
            .is_none()
    );
}

#[tokio::test]
async fn private_by_default_visibility_shares_sse_and_view_only_console() {
    let app = test_app().await;
    let (_, _, bob_id, viewer_id) = seed_four_tier_users(&app).await;
    let carol_id = user_id(&app, CAROL).await;
    let _ = user_id(&app, DAVE).await;

    let vm = create_ready(&app, BOB, "secret-box").await;
    let vm_id = vm["id"].as_str().unwrap().to_owned();
    assert_eq!(vm["visibility"], "private");
    assert_eq!(vm["shared"], false);
    assert_eq!(vm["can_control"], true);

    assert!(
        get_ok(&app, "/api/machines", CAROL)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );
    for uri in [
        format!("/api/machines/{vm_id}"),
        format!("/api/machines/{vm_id}/snapshots"),
        format!("/api/jobs?machine_id={vm_id}"),
    ] {
        assert_eq!(get(&app, &uri, CAROL).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        post(
            &app,
            &format!("/api/machines/{vm_id}/console"),
            CAROL,
            json!({ "width": 800, "height": 600, "dpi": 96 })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // SSE private-machine isolation: Carol receives ONLY the Everyone sentinel, never Bob's private machine.
    let sse_resp = app
        .router
        .clone()
        .oneshot(
            Request::get("/api/events")
                .header(TEST_USER_HEADER, CAROL)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut stream = sse_resp.into_body().into_data_stream();

    patch_ok(
        &app,
        &format!("/api/machines/{vm_id}"),
        BOB,
        json!({ "notes": "top-secret" }),
    )
    .await;
    let mut pub_req = linux("public-sentinel");
    pub_req["visibility"] = json!("everyone");
    let pub_id = create_machine_with(&app, BOB, pub_req).await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut buf = String::new();
    let mut saw_public = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_public {
        let chunk = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("SSE timeout")
            .unwrap()
            .unwrap();
        buf.push_str(std::str::from_utf8(&chunk).unwrap());
        while let Some(end) = buf.find("\n\n") {
            let msg: String = buf.drain(..end + 2).collect();
            for raw in msg.lines().filter_map(|l| l.strip_prefix("data: ")) {
                let ev: Value = serde_json::from_str(raw).unwrap();
                match ev["type"].as_str().unwrap_or("") {
                    "machine" => {
                        let ev_id = ev["data"]["id"].as_str().unwrap_or("");
                        assert_ne!(ev_id, vm_id, "SSE leaked private machine: {ev}");
                        if ev_id == pub_id && ev["data"]["state"] == "running" {
                            saw_public = true;
                        }
                    }
                    "job" => assert_ne!(
                        ev["data"]["machine_id"].as_str().unwrap_or(""),
                        vm_id,
                        "SSE leaked private job: {ev}"
                    ),
                    _ => {}
                }
            }
        }
    }
    drop(stream);

    // Direct shares: Carol `view`, Viewer `control` (Viewer stays view-only!).
    let patched = patch_ok(
        &app,
        &format!("/api/machines/{vm_id}"),
        BOB,
        json!({ "shares": [{ "user_id": carol_id, "access": "view" }, { "user_id": viewer_id, "access": "control" }] }),
    )
    .await;
    assert_eq!(patched["shares"].as_array().unwrap().len(), 2);
    assert_eq!(
        call(
            &app,
            "PATCH",
            &format!("/api/machines/{vm_id}"),
            Some(BOB),
            Some(json!({ "shares": [{ "user_id": bob_id, "access": "view" }] }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    for actor in [CAROL, VIEWER] {
        assert_eq!(
            get_ok(&app, &format!("/api/machines/{vm_id}"), actor).await["can_control"],
            false,
            "{actor}"
        );
        assert_eq!(
            post(
                &app,
                &format!("/api/machines/{vm_id}/console"),
                actor,
                json!({ "width": 800, "height": 600, "dpi": 96, "record": true })
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let opened = post_ok(
            &app,
            &format!("/api/machines/{vm_id}/console"),
            actor,
            json!({ "width": 800, "height": 600, "dpi": 96, "read_only": false }),
        )
        .await;
        assert!(
            app.state
                .consoles
                .redeem(opened["token"].as_str().unwrap())
                .unwrap()
                .read_only
        );
        assert_eq!(
            post(
                &app,
                &format!("/api/machines/{vm_id}/stop"),
                actor,
                json!({ "force": true })
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }

    // Upgrade Carol's share to `control` -> interactive console allowed.
    patch_ok(
        &app,
        &format!("/api/machines/{vm_id}"),
        BOB,
        json!({ "shares": [{ "user_id": carol_id, "access": "control" }] }),
    )
    .await;
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{vm_id}"), CAROL).await["can_control"],
        true
    );
    let opened = post_ok(
        &app,
        &format!("/api/machines/{vm_id}/console"),
        CAROL,
        json!({ "width": 800, "height": 600, "dpi": 96, "read_only": false }),
    )
    .await;
    assert!(
        !app.state
            .consoles
            .redeem(opened["token"].as_str().unwrap())
            .unwrap()
            .read_only
    );

    // Group visibility: visible to group members, hidden from non-member Dave.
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
        assert_eq!(
            post(
                &app,
                &format!("/api/groups/{gid}/members"),
                ALICE,
                json!({ "user_id": uid, "group_role": "member" })
            )
            .await
            .0,
            StatusCode::CREATED
        );
    }
    patch_ok(
        &app,
        &format!("/api/machines/{vm_id}"),
        BOB,
        json!({ "visibility": "group", "group_id": gid, "shares": [] }),
    )
    .await;
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{vm_id}"), CAROL).await["can_control"],
        true
    );
    assert_eq!(
        get(&app, &format!("/api/machines/{vm_id}"), DAVE).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn machine_tags_filtering_and_owner_transfer() {
    let app = test_app().await;
    let (_, _, bob_id, _) = seed_four_tier_users(&app).await;
    let carol_id = user_id(&app, CAROL).await;

    let (s, g) = post(
        &app,
        "/api/groups",
        ALICE,
        json!({ "slug": "platform", "name": "Platform" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let gid = g["id"].as_str().unwrap().to_owned();
    assert_eq!(
        post(
            &app,
            &format!("/api/groups/{gid}/members"),
            ALICE,
            json!({ "user_id": bob_id, "group_role": "member" })
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let mut bad = linux("bad-tags");
    bad["tags"] = json!(["has spaces"]);
    let (s, v) = post(&app, "/api/machines", BOB, bad).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "tags");

    let mut req1 = linux("tagged-1");
    req1["tags"] = json!(["Prod", "db-01"]);
    req1["group_id"] = json!(gid);
    let m1 = create_machine_with(&app, BOB, req1).await;
    let m1_id = m1["id"].as_str().unwrap();
    let _m2 = create_ready(&app, BOB, "untagged-2").await;

    let by_tag = get_ok(&app, "/api/machines?tag=prod", BOB).await;
    let arr = by_tag.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], m1_id);
    assert_eq!(arr[0]["tags"], json!(["prod", "db-01"]));
    assert_eq!(
        get_ok(&app, &format!("/api/machines?group_id={gid}"), BOB)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    patch_ok(
        &app,
        &format!("/api/machines/{m1_id}"),
        BOB,
        json!({ "shares": [{ "user_id": carol_id, "access": "view" }] }),
    )
    .await;
    patch_ok(&app, &format!("/api/users/{carol_id}"), ALICE, json!({ "quota": { "max_vcpus": 8, "max_memory_mib": 16384, "max_disk_gib": 1, "max_running": 3 } })).await;

    assert_eq!(
        post(
            &app,
            &format!("/api/machines/{m1_id}/transfer"),
            BOB,
            json!({ "owner_id": carol_id })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m1_id}/transfer"),
        ALICE,
        json!({ "owner_id": carol_id }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["code"], "capacity");

    let transferred = post_ok(
        &app,
        &format!("/api/machines/{m1_id}/transfer"),
        ALICE,
        json!({ "owner_id": carol_id, "clear_group": true, "override_quota": true }),
    )
    .await;
    assert_eq!(transferred["owner_id"], carol_id.as_str());
    assert_eq!(transferred["owner_login"], CAROL);
    assert!(transferred.get("group_id").is_none());
    assert!(transferred["shares"].as_array().unwrap().is_empty());

    let audit = get_ok(&app, "/api/audit", ALICE).await;
    assert!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["action"] == "machine.transfer" && a["target_id"] == m1_id)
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
    let (alice_id, _, _, _) = seed_four_tier_users(&env.app).await;

    patch_ok(
        &env.app,
        "/api/nodes/node-a",
        OPS,
        json!({ "labels": ["gpu=rtx4090", "tier:fast"] }),
    )
    .await;
    patch_ok(
        &env.app,
        "/api/nodes/node-b",
        OPS,
        json!({ "labels": ["tier:standard"] }),
    )
    .await;

    let mut gpu_req = linux("gpu-vm");
    gpu_req["node_labels"] = json!(["GPU=RTX4090"]);
    assert_eq!(
        create_machine_with(&env.app, BOB, gpu_req).await["node_id"],
        "node-a"
    );

    let mut miss_req = linux("missing-label-vm");
    miss_req["node_labels"] = json!(["fpga=xilinx"]);
    let (s, err) = post(&env.app, "/api/machines", BOB, miss_req).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("fpga=xilinx"),
        "{err}"
    );

    let img_id = Uuid::new_v4();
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
                    created_by: alice_id.parse().unwrap(),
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

    let patched_img = patch_ok(
        &env.app,
        &format!("/api/images/{img_id}"),
        OPS,
        json!({ "required_node_labels": ["gpu=rtx4090", "tier:fast"] }),
    )
    .await;
    assert_eq!(
        patched_img["required_node_labels"],
        json!(["gpu=rtx4090", "tier:fast"])
    );

    let mut from_img = linux("from-gpu-img");
    from_img["base_image_id"] = json!(img_id);
    assert_eq!(
        create_machine_with(&env.app, BOB, from_img).await["node_id"],
        "node-a"
    );

    let mut bad_pin = linux("bad-pin-vm");
    bad_pin["base_image_id"] = json!(img_id);
    bad_pin["node_id"] = json!("node-b");
    let (s, pin_err) = post(&env.app, "/api/machines", BOB, bad_pin).await;
    assert_eq!(s, StatusCode::CONFLICT, "{pin_err}");
    assert!(
        pin_err["message"].as_str().unwrap().contains("gpu=rtx4090"),
        "{pin_err}"
    );

    let mut iso_ids = Vec::new();
    for name in ["iso-peer-1", "iso-peer-2"] {
        let mut req = linux(name);
        req["node_id"] = json!("node-a");
        let id = create_machine_with(&env.app, ALICE, req).await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (s, v) = call(
            &env.app,
            "PUT",
            &format!("/api/machines/{id}/network"),
            Some(ALICE),
            Some(json!({ "mode": "isolated", "isolated_group": "labnet" })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        iso_ids.push(id);
    }

    let (s, move_err) = post(
        &env.app,
        &format!("/api/machines/{}/move", iso_ids[0]),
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

    let job = act(
        &env.app,
        &format!("/api/machines/{}/move", iso_ids[0]),
        OPS,
        json!({ "target_node_id": "node-b", "force_break_isolated": true }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded);
}
