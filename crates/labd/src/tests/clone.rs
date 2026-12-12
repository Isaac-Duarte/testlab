//! Integration tests for copy-on-write machine & snapshot forking (`POST /api/machines/{id}/clone`).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use lab_core::{JobKind, JobState, TokenScope};
use serde_json::json;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{ALICE, BOB, CAROL, act, assert_api_error, call, create_ready, get, post, wait_job};
use crate::db;
use crate::images::store::{GuestRecord, get_guest, insert_guest};
use crate::test_support::*;

#[tokio::test]
async fn clone_current_state_and_snapshot_sets_provenance_and_audits() {
    let app = test_app().await;
    let src = create_ready(&app, ALICE, "parent-vm").await;
    let src_id = src["id"].as_str().unwrap();
    let src_uuid: Uuid = src_id.parse().unwrap();

    // Seed guest login on parent to verify fork inherits guest credentials cleanly.
    insert_guest(
        &app.state.db,
        &app.state.secrets,
        &GuestRecord {
            machine_id: src_uuid,
            image_id: None,
            hostname: "parent-vm".into(),
            username: "labadmin".into(),
            password: "pw-parent".into(),
            seed_path: Some("/tmp/parent-seed.iso".into()),
        },
    )
    .await
    .unwrap();

    // Clone current state (default start=false -> Stopped).
    let (s, resp) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({
            "name": "child-stopped",
            "notes": "forked for repro"
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let job_id = resp["job"]["id"].as_str().unwrap();
    let child_id = resp["machine"]["id"].as_str().unwrap();
    assert_eq!(resp["machine"]["forked_from_machine_id"], src_id);
    assert_eq!(resp["machine"]["forked_from_machine_name"], "parent-vm");
    assert!(resp["machine"]["forked_from_snapshot"].is_null());

    let j = wait_job(&app, job_id).await;
    assert_eq!(j.kind, JobKind::Clone);
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.steps, vec!["Cloning disk"]);

    let (_, child) = get(&app, &format!("/api/machines/{child_id}"), ALICE).await;
    assert_eq!(child["state"], "stopped");
    assert_eq!(child["notes"], "forked for repro");
    assert_eq!(child["forked_from_machine_id"], src_id);
    assert_eq!(child["forked_from_machine_name"], "parent-vm");
    assert!(child["forked_from_snapshot"].is_null());

    // Guest login copied with seed_path cleared so parent seed ISO is never shared.
    let child_guest = get_guest(&app.state.db, &app.state.secrets, child_id.parse().unwrap())
        .await
        .unwrap()
        .expect("guest credentials copied");
    assert_eq!(child_guest.username, "labadmin");
    assert_eq!(child_guest.password, "pw-parent");
    assert_eq!(child_guest.seed_path, None);

    // Take a "clean" snapshot on parent before forking from it.
    let snap_j = act(
        &app,
        &format!("/api/machines/{src_id}/snapshots"),
        ALICE,
        json!({ "name": "clean", "description": "baseline" }),
    )
    .await;
    assert_eq!(snap_j.state, JobState::Succeeded, "{snap_j:?}");

    // Fork from the "clean" snapshot with start=true -> Running.
    let (s, resp) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({
            "name": "child-from-clean",
            "snapshot": "clean",
            "start": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let snap_child_id = resp["machine"]["id"].as_str().unwrap();
    let j = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.kind, JobKind::Clone);
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.steps, vec!["Cloning disk", "Starting machine"]);

    let (_, snap_child) = get(&app, &format!("/api/machines/{snap_child_id}"), ALICE).await;
    assert_eq!(snap_child["state"], "running");
    assert_eq!(snap_child["forked_from_machine_id"], src_id);
    assert_eq!(snap_child["forked_from_machine_name"], "parent-vm");
    assert_eq!(snap_child["forked_from_snapshot"], "clean");

    // Audit log recorded machine.clone with provenance detail.
    let (_, audit) = get(
        &app,
        &format!("/api/audit?target_id={snap_child_id}"),
        ALICE,
    )
    .await;
    let entry = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.clone")
        .expect("machine.clone audit entry");
    assert_eq!(entry["detail"]["source_machine_id"], src_id);
    assert_eq!(entry["detail"]["snapshot"], "clean");
    assert_eq!(entry["detail"]["start"], true);

    // Deleting the parent must leave both children completely intact.
    let del_job = call(
        &app,
        "DELETE",
        &format!("/api/machines/{src_id}"),
        Some(ALICE),
        Some(json!({ "confirm_name": "parent-vm" })),
    )
    .await;
    assert_eq!(del_job.0, StatusCode::ACCEPTED);
    let dj = wait_job(&app, del_job.1["id"].as_str().unwrap()).await;
    assert_eq!(dj.state, JobState::Succeeded, "{dj:?}");

    let (s, still_there) = get(&app, &format!("/api/machines/{snap_child_id}"), ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(still_there["forked_from_machine_name"], "parent-vm");
    assert!(
        app.provider
            .vm(still_there["backend_ref"].as_str().unwrap())
            .is_some()
    );
}

#[tokio::test]
async fn clone_rbac_allows_owner_admin_and_shared_members() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", BOB).await; // member
    get(&app, "/api/me", CAROL).await; // member

    let m = create_ready(&app, BOB, "bob-priv").await;
    let id = m["id"].as_str().unwrap();

    // Carol cannot fork Bob's private machine.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/clone"),
        CAROL,
        json!({ "name": "carol-fork" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    // Bob shares the machine -> Carol can fork it and owns the fork!
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, resp) = post(
        &app,
        &format!("/api/machines/{id}/clone"),
        CAROL,
        json!({ "name": "carol-fork" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let j = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(resp["machine"]["owner_login"], CAROL);
    assert_eq!(resp["machine"]["shared"], false);
}

#[tokio::test]
async fn clone_enforces_token_scope_and_machine_prefix_on_new_name() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = crate::config::Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..crate::config::Config::default()
    };
    let db_pool = test_db.pool.clone();
    db::ensure_local_node(
        &db_pool,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let provider = std::sync::Arc::new(crate::fake::FakeProvider::new());
    let nodes = std::sync::Arc::new(crate::providers::NodeRegistry::new());
    nodes.register(std::sync::Arc::new(crate::providers::NodeHandle::local(
        db::LOCAL_NODE_ID,
        "Local host",
        provider,
        config.memory_reserve_mib,
    )));
    let auth = std::sync::Arc::new(crate::auth::CompositeAuth::new(db_pool.clone(), None));
    let state = crate::state::AppState::try_new(crate::state::Deps {
        config,
        db: db_pool,
        nodes,
        auth,
        probe: std::sync::Arc::new(crate::capacity::FixedProbe::new(roomy_host())),
        images: std::sync::Arc::new(crate::images::FakeImages),
        secrets: std::sync::Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let bearer_router = crate::app(state.clone());

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let alice_id = alice.id;

    let (_, read_secret) = db::create_token(
        &state.db,
        alice_id,
        "read-only",
        &[TokenScope::Read],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();
    let (_, vm_secret) = db::create_token(
        &state.db,
        alice_id,
        "vm-prefixed",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    let bearer_post = |secret: &str, path: &str, body: serde_json::Value| {
        let router = bearer_router.clone();
        let auth = format!("Bearer {secret}");
        let path = path.to_owned();
        async move {
            let req = Request::builder()
                .method("POST")
                .uri(&path)
                .header("authorization", auth)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, v)
        }
    };

    // Create a source machine inside the `ai-` prefix and wait until ready.
    let (s, created) = bearer_post(
        &vm_secret,
        "/api/machines",
        json!({
            "name": "ai-base",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let src_id = created["machine"]["id"].as_str().unwrap().to_owned();
    let create_job_id: Uuid = created["job"]["id"].as_str().unwrap().parse().unwrap();
    for _ in 0..200 {
        let j = db::get_job(&state.db, create_job_id)
            .await
            .unwrap()
            .unwrap();
        if matches!(
            j.state,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled
        ) {
            assert_eq!(j.state, JobState::Succeeded, "{j:?}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Read-only token is refused (lacks lab:vm).
    let (s, v) = bearer_post(
        &read_secret,
        &format!("/api/machines/{src_id}/clone"),
        json!({ "name": "ai-fork-1" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    // Prefixed lab:vm token cannot create a fork outside its machine_prefix.
    let (s, v) = bearer_post(
        &vm_secret,
        &format!("/api/machines/{src_id}/clone"),
        json!({ "name": "escaped-name" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    // Prefixed lab:vm token succeeds when both source and target match the prefix.
    let (s, resp) = bearer_post(
        &vm_secret,
        &format!("/api/machines/{src_id}/clone"),
        json!({ "name": "ai-fork-1" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let clone_job_id: Uuid = resp["job"]["id"].as_str().unwrap().parse().unwrap();
    for _ in 0..200 {
        let j = db::get_job(&state.db, clone_job_id).await.unwrap().unwrap();
        if matches!(
            j.state,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled
        ) {
            assert_eq!(j.state, JobState::Succeeded, "{j:?}");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn clone_enforces_disk_quota_always_and_ram_running_quota_only_when_starting() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    let (_, bob) = get(&app, "/api/me", BOB).await;
    let bob_id = bob["id"].as_str().unwrap();

    // Tight quota: max 1 running machine, 50 GiB disk total (small Linux VM = 25 GiB).
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{bob_id}"),
        Some(ALICE),
        Some(json!({
            "quota": {
                "max_vcpus": 4,
                "max_memory_mib": 4096,
                "max_disk_gib": 50,
                "max_running": 1
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let m = create_ready(&app, BOB, "bob-one").await;
    let id = m["id"].as_str().unwrap();

    // start=true fails max_running quota (already has 1 running).
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/clone"),
        BOB,
        json!({ "name": "bob-two", "start": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");

    // start=false succeeds (25 + 25 = 50 <= 50 GiB disk quota, doesn't count against max_running).
    let (s, resp) = post(
        &app,
        &format!("/api/machines/{id}/clone"),
        BOB,
        json!({ "name": "bob-two", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let j = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    // Third clone exceeds disk quota (75 > 50 GiB) even with start=false.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/clone"),
        BOB,
        json!({ "name": "bob-three", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
}

#[tokio::test]
async fn clone_missing_snapshot_and_provider_failure_cleanup() {
    let app = test_app().await;
    let src = create_ready(&app, ALICE, "fail-src").await;
    let src_id = src["id"].as_str().unwrap();

    // Missing snapshot fails fast with 404.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "bad-snap-fork", "snapshot": "does-not-exist" }),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_api_error(&v, "not_found");

    // Simulate backend clone failure: job fails and placeholder child DB row is removed.
    *app.provider.fail_method.lock().unwrap() =
        Some(("clone_machine".into(), "disk full during clone".into()));
    let (s, resp) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "doomed-fork" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let child_id = resp["machine"]["id"].as_str().unwrap();
    let j = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");

    let (s, _) = get(&app, &format!("/api/machines/{child_id}"), ALICE).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "placeholder child row must be removed on clone error"
    );

    // Also test host RAM admission when start=true.
    let _ = act(
        &app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": false }),
    )
    .await;
    app.probe.set_available(16_384); // zero usable RAM beyond 16384 MiB reserve
    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "ram-tight-start", "start": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
}

#[tokio::test]
async fn mcp_clone_machine_enforces_prefix_and_forks_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = crate::config::Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..crate::config::Config::default()
    };
    let db_pool = test_db.pool.clone();
    db::ensure_local_node(
        &db_pool,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let provider = std::sync::Arc::new(crate::fake::FakeProvider::new());
    let nodes = std::sync::Arc::new(crate::providers::NodeRegistry::new());
    nodes.register(std::sync::Arc::new(crate::providers::NodeHandle::local(
        db::LOCAL_NODE_ID,
        "Local host",
        provider,
        config.memory_reserve_mib,
    )));
    let auth = std::sync::Arc::new(crate::auth::CompositeAuth::new(db_pool.clone(), None));
    let state = crate::state::AppState::try_new(crate::state::Deps {
        config,
        db: db_pool,
        nodes,
        auth,
        probe: std::sync::Arc::new(crate::capacity::FixedProbe::new(roomy_host())),
        images: std::sync::Arc::new(crate::images::FakeImages),
        secrets: std::sync::Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (_, secret) = db::create_token(
        &state.db,
        alice.id,
        "mcp-clone",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    let mcp_call = |body: serde_json::Value| {
        let router = router.clone();
        let auth = format!("Bearer {secret}");
        async move {
            let req = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("authorization", auth)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, v)
        }
    };

    // Create ai-parent via MCP.
    let (s, v) = mcp_call(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "create_machine",
            "arguments": {
                "name": "ai-parent",
                "os_variant": "ubuntu-24.04-server",
                "size": "small",
                "take_clean_snapshot": true,
                "wait": true
            }
        }
    }))
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_ne!(v["result"]["isError"], true, "{v}");

    // Out-of-prefix fork target name is refused by MCP prefix guardrail.
    let (s, v) = mcp_call(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "clone_machine",
            "arguments": {
                "machine": "ai-parent",
                "name": "escaped-fork",
                "wait": true
            }
        }
    }))
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["result"]["isError"], true, "{v}");

    // In-prefix snapshot fork succeeds and returns the forked machine + succeeded job.
    let (s, v) = mcp_call(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "clone_machine",
            "arguments": {
                "machine": "ai-parent",
                "name": "ai-forked",
                "snapshot": "clean",
                "start": true,
                "wait": true
            }
        }
    }))
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_ne!(v["result"]["isError"], true, "{v}");
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    let payload: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(payload["job"]["kind"], "clone");
    assert_eq!(payload["job"]["state"], "succeeded");
    assert_eq!(payload["machine"]["name"], "ai-forked");
    assert_eq!(payload["machine"]["state"], "running");
    assert_eq!(payload["machine"]["forked_from_machine_name"], "ai-parent");
    assert_eq!(payload["machine"]["forked_from_snapshot"], "clean");
}

#[tokio::test]
async fn clone_locks_source_machine_against_concurrent_mutations() {
    let app = test_app().await;
    let src = create_ready(&app, ALICE, "busy-src").await;
    let src_id = src["id"].as_str().unwrap();

    // Slow down clone_machine so the job stays in flight while we probe concurrent mutations.
    *app.provider.op_delay.lock().unwrap() = std::time::Duration::from_millis(250);

    let (s, resp) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "busy-fork-1" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let job_id = resp["job"]["id"].as_str().unwrap().to_owned();

    // Concurrent stop, delete, and second clone on the source must all be refused with 409 Conflict.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "busy-fork-2" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");

    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{src_id}"),
        Some(ALICE),
        Some(json!({ "confirm_name": "busy-src" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");

    // Once the clone finishes, source lock is released and actions succeed again.
    let j = wait_job(&app, &job_id).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    *app.provider.op_delay.lock().unwrap() = std::time::Duration::ZERO;
    let stop_j = act(
        &app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_j.state, JobState::Succeeded, "{stop_j:?}");
}

#[tokio::test]
async fn clone_rejects_hibernated_source_machine() {
    use lab_core::{CloneSpec, Provider as _};

    let app = test_app().await;
    let src = create_ready(&app, ALICE, "hib-src").await;
    let src_id = src["id"].as_str().unwrap();
    let backend_ref = src["backend_ref"].as_str().unwrap();

    // Take a snapshot before hibernating so we test both current-state and snapshot clone rejection.
    let snap_j = act(
        &app,
        &format!("/api/machines/{src_id}/snapshots"),
        ALICE,
        json!({ "name": "before-hib", "description": "baseline" }),
    )
    .await;
    assert_eq!(snap_j.state, JobState::Succeeded, "{snap_j:?}");

    // Hibernate the source machine.
    let hib_j = act(
        &app,
        &format!("/api/machines/{src_id}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(hib_j.state, JobState::Succeeded, "{hib_j:?}");

    // Cloning current state of a hibernated machine returns 409 Conflict with actionable hint.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "hib-fork-1" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    assert!(
        v["hint"]
            .as_str()
            .is_some_and(|h| h.contains("Resume") && h.contains("Force stop")),
        "{v}"
    );

    // Cloning a snapshot of a hibernated machine also returns 409 Conflict.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "hib-fork-2", "snapshot": "before-hib" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");

    // Provider-level guard (FakeProvider::clone_machine) also rejects hibernated source.
    let err = app
        .provider
        .clone_machine(
            &CloneSpec {
                source_backend_ref: backend_ref.to_owned(),
                target_backend_name: "tl-direct-hib-fork".into(),
                snapshot: None,
                resources: None,
                network: None,
            },
            &|_| {},
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, lab_core::LabError::Conflict { .. }),
        "expected Conflict from FakeProvider::clone_machine, got {err:?}"
    );

    // Discarding saved state via force stop unblocks cloning.
    let stop_j = act(
        &app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_j.state, JobState::Succeeded, "{stop_j:?}");

    let (s, resp) = post(
        &app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "hib-fork-ok" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp}");
    let j = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}
