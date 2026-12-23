//! API tests: `FakeProvider` + injected identities (`x-test-user`), driven with tower `oneshot`.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::StreamExt as _;
use lab_core::{Job, JobState, MachineState, Provider, Resources};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use labd::db;
use labd::images::{FakeImages, NoImages};
use labd::reconciler::{self, IMPORT_NOTE};
use labd::test_support::*;

mod activity_pagination;
mod api_reference;
mod archive;
mod auth_and_tokens;
mod auth_local_oidc;
mod battery;
mod ci_multinode_loopback;
mod clone;
mod console;
mod custom_images;
mod custom_iso_and_media;
mod db_contention_and_cancel;
mod desktop_image;
mod distributed_nodes;
mod estimates_and_job_recovery;
mod guest_ops;
mod images;
mod instances;
mod job_steps_and_metadata;
mod lifecycle;
mod mcp_http;
mod network_conditions_and_batch;
mod no_backdoor;
mod node_updates;
mod observability_and_webhooks;
mod packs;
mod phase2_multinode;
mod rbac_groups_fleet;
mod resize;
mod security_and_hardening;
mod sharing_quotas;
mod tart_node;
mod thermal;
mod wifi;

const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@example.com";
const CAROL: &str = "carol@example.com";

async fn call(
    app: &TestApp,
    method: &str,
    uri: &str,
    user: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_json(&app.router, method, uri, user, body).await
}

async fn get(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Value) {
    get_json(app, uri, user).await
}

async fn post(app: &TestApp, uri: &str, user: &str, body: Value) -> (StatusCode, Value) {
    post_json(app, uri, user, body).await
}

async fn seed_users(app: &TestApp) {
    for u in [ALICE, BOB, CAROL] {
        get(app, "/api/me", u).await;
    }
}

async fn user_id(app: &TestApp, login: &str) -> String {
    get_ok(app, "/api/me", login).await["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn get_ok(app: &TestApp, uri: &str, user: &str) -> Value {
    let (s, v) = get(app, uri, user).await;
    assert_eq!(s, StatusCode::OK, "GET {uri}: {v}");
    v
}

async fn post_ok(app: &TestApp, uri: &str, user: &str, body: Value) -> Value {
    let (s, v) = post(app, uri, user, body).await;
    assert_eq!(s, StatusCode::OK, "POST {uri}: {v}");
    v
}

async fn patch_ok(app: &TestApp, uri: &str, user: &str, body: Value) -> Value {
    let (s, v) = call(app, "PATCH", uri, Some(user), Some(body)).await;
    assert_eq!(s, StatusCode::OK, "PATCH {uri}: {v}");
    v
}

async fn post_err(
    app: &TestApp,
    uri: &str,
    user: &str,
    body: Value,
    status: StatusCode,
    code: &str,
) -> Value {
    let (s, v) = post(app, uri, user, body).await;
    assert_eq!(s, status, "POST {uri}: {v}");
    assert_api_error(&v, code);
    v
}

async fn get_bytes(
    app: &TestApp,
    uri: &str,
    user: Option<&str>,
) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(u) = user {
        req = req.header(TEST_USER_HEADER, u);
    }
    let resp = app
        .router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let hdr = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let (ct, cc) = (hdr("content-type"), hdr("cache-control"));
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, ct, cc, bytes)
}

async fn create_machine_with(app: &TestApp, user: &str, body: Value) -> Value {
    let (s, v) = post(app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    get_ok(
        app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        user,
    )
    .await
}

async fn create_windows_ready(app: &TestApp, user: &str, name: &str) -> Value {
    create_machine_with(
        app,
        user,
        json!({ "name": name, "os": "windows", "os_variant": "win11-24h2", "size": "medium", "take_clean_snapshot": false }),
    )
    .await
}

async fn audit_actions(app: &TestApp) -> Vec<String> {
    get_ok(app, "/api/audit?limit=1000", ALICE)
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str().map(str::to_owned))
        .collect()
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

async fn serve_router(router: axum::Router) -> (std::net::SocketAddr, AbortOnDrop) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    (addr, AbortOnDrop(task))
}

async fn wait_job(app: &TestApp, id: &str) -> Job {
    let id: Uuid = id.parse().expect("job uuid");
    wait_job_db(&app.state.db, id, Duration::from_secs(10)).await
}

/// POST an action that answers 202 + Job, wait for the job and return it.
async fn act(app: &TestApp, uri: &str, user: &str, body: Value) -> Job {
    let (s, v) = post(app, uri, user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{uri}: {v}");
    wait_job(app, v["id"].as_str().expect("job id")).await
}

fn linux(name: &str) -> Value {
    json!({ "name": name, "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "take_clean_snapshot": false })
}

/// Create a machine and wait for its job; returns the machine JSON (running).
async fn create_ready(app: &TestApp, user: &str, name: &str) -> Value {
    create_ready_machine(app, user, name).await
}

fn assert_api_error(v: &Value, code: &str) {
    let obj = v
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {v}"));
    // code/message/hint, plus `field` on validation errors targeting a specific field.
    let extra = usize::from(obj.get("field").is_some_and(Value::is_string));
    assert_eq!(
        obj.len(),
        3 + extra,
        "ApiError has exactly code/message/hint (+ field): {v}"
    );
    assert_eq!(v["code"], code, "{v}");
    assert!(!v["message"].as_str().unwrap().is_empty(), "{v}");
    assert!(obj.contains_key("hint"));
}

#[tokio::test]
async fn first_user_becomes_admin() {
    let app = test_app().await;
    let (s, me) = get(&app, "/api/me", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["login"], ALICE);
    assert_eq!(me["display_name"], "alice");
    assert_eq!(me["role"], "admin");
    let (_, bob) = get(&app, "/api/me", BOB).await;
    assert_eq!(bob["role"], "member");
    let (_, again) = get(&app, "/api/me", ALICE).await;
    assert_eq!(again["role"], "admin");
    assert_eq!(again["id"], me["id"]);
    // Default quota comes from settings.
    assert_eq!(bob["quota"]["max_running"], 3);
}

#[tokio::test]
async fn unauthenticated_gets_401_with_hint() {
    let app = test_app().await;
    let (s, v) = call(&app, "GET", "/api/me", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_api_error(&v, "unauthenticated");
    assert_eq!(v["hint"], labd::error::SIGN_IN_HINT);
    // Health is public and minimal (no version or instance_id).
    let (s, h) = call(&app, "GET", "/api/health", None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(h, json!({ "status": "ok" }));
    // OpenAPI requires authentication.
    let (s, _) = call(&app, "GET", "/api/openapi.json", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn error_json_shape() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (s, v) = get(&app, &format!("/api/machines/{}", Uuid::new_v4()), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_api_error(&v, "not_found");
    let (s, v) = get(&app, "/api/machines/not-a-uuid", ALICE).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    let (s, v) = post(&app, "/api/machines", ALICE, json!({ "name": "x" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    assert!(v["hint"].as_str().unwrap().contains("openapi"));
    let (s, v) = get(&app, "/api/nope", ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_api_error(&v, "not_found");
    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({ "name": "bad name!", "os": "linux", "os_variant": "u", "size": "small" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    assert!(v["hint"].as_str().unwrap().contains("letters"));
    // Typed body matches lab-core's ApiError exactly.
    let parsed: lab_core::ApiError = serde_json::from_value(v).unwrap();
    assert_eq!(parsed.code, "invalid");
}

#[tokio::test]
async fn create_job_and_sse_flow() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    // Open the event stream first.
    let req = Request::get("/api/events")
        .header(TEST_USER_HEADER, ALICE)
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let mut body = resp.into_body().into_data_stream();

    let (s, created) = post(&app, "/api/machines", ALICE, linux("web-1")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    assert_eq!(created["machine"]["state"], "creating");
    assert_eq!(created["job"]["kind"], "create_machine");
    let job_id = created["job"]["id"].as_str().unwrap().to_owned();
    let machine_id = created["machine"]["id"].as_str().unwrap().to_owned();

    // Read SSE frames until we've seen the job succeed and the machine running.
    let mut buf = String::new();
    let mut seen_types = vec![];
    let (mut job_done, mut machine_running) = (false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(job_done && machine_running) {
        let data = tokio::time::timeout_at(deadline, body.next())
            .await
            .expect("timed out waiting for SSE events")
            .unwrap()
            .unwrap();
        buf.push_str(std::str::from_utf8(&data).unwrap());
        while let Some(end) = buf.find("\n\n") {
            let msg: String = buf.drain(..end + 2).collect();
            for line in msg.lines() {
                let Some(json) = line.strip_prefix("data: ") else {
                    continue;
                };
                let ev: Value = serde_json::from_str(json).unwrap();
                seen_types.push(ev["type"].as_str().unwrap().to_owned());
                match ev["type"].as_str().unwrap() {
                    "job" if ev["data"]["id"] == job_id.as_str() => {
                        let j: Job = serde_json::from_value(ev["data"].clone()).unwrap();
                        if j.state == JobState::Succeeded {
                            assert_eq!(j.progress, Some(1.0));
                            job_done = true;
                        }
                    }
                    "machine"
                        if ev["data"]["id"] == machine_id.as_str()
                            && ev["data"]["state"] == "running" =>
                    {
                        machine_running = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(seen_types.contains(&"job".to_owned()) && seen_types.contains(&"machine".to_owned()));

    let (_, m) = get(&app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(m["state"], "running");
    assert!(
        m["ip_address"]
            .as_str()
            .unwrap()
            .starts_with("192.168.122.")
    );
    assert_eq!(m["resources"]["memory_mib"], 2048);
    let backend_ref = m["backend_ref"].as_str().unwrap();
    assert!(backend_ref.starts_with("tl-alice-web-1-"), "{backend_ref}");
    assert_eq!(
        app.provider.vm(backend_ref).unwrap().state,
        MachineState::Running
    );

    let (_, jobs) = get(&app, &format!("/api/jobs?machine_id={machine_id}"), ALICE).await;
    assert_eq!(jobs.as_array().unwrap().len(), 1);
    assert_eq!(jobs[0]["state"], "succeeded");
    let (_, j) = get(&app, &format!("/api/jobs/{job_id}"), ALICE).await;
    assert_eq!(j["message"], "Machine created and started");

    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "machine.create");
    assert_eq!(audit[0]["user_login"], ALICE);
}

#[tokio::test]
async fn ram_admission_rejection_names_amount_to_free() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "box").await;
    let id = m["id"].as_str().unwrap();
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({"force": true}),
    )
    .await;

    // Only 1 GiB usable above the 16 GiB reserve.
    app.probe.set_available(16_384 + 1024);
    let (s, v) = post(&app, "/api/machines", ALICE, linux("another")).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_api_error(&v, "capacity");
    assert!(
        v["hint"].as_str().unwrap().contains("Free at least 1 GiB"),
        "{v}"
    );

    let (s, v) = post(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(
        v["hint"].as_str().unwrap().contains("Free at least 1 GiB"),
        "{v}"
    );
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");

    app.probe.set_available(98_304);
    let job = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(job.kind, lab_core::JobKind::StartMachine);
    assert_eq!(job.state, JobState::Succeeded);
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "running");
}

#[tokio::test]
async fn create_without_images_is_a_clear_stub_error() {
    let app = test_app_with(std::sync::Arc::new(NoImages)).await;
    get(&app, "/api/me", ALICE).await;
    let (s, v) = post(&app, "/api/machines", ALICE, linux("x")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    assert_eq!(v["hint"], labd::images::NO_IMAGE_HINT);
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    assert!(list.as_array().unwrap().is_empty());
    assert!(
        app.provider.calls().iter().all(|c| c.starts_with("list")),
        "{:?}",
        app.provider.calls()
    );
}

#[tokio::test]
async fn custom_size_and_validation() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let mut req = linux("c");
    req["size"] = json!("custom");
    let (s, v) = post(&app, "/api/machines", ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["hint"].as_str().unwrap().contains("custom size"));
    req["resources"] = json!({"vcpus": 3, "memory_mib": 3000, "disk_gib": 30});
    let (s, v) = post(&app, "/api/machines", ALICE, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["resources"]["vcpus"], 3);
    // No Tart node registered on this cluster.
    let mut mac = linux("m");
    mac["os"] = json!("mac_os");
    let (s, v) = post(&app, "/api/machines", ALICE, mac).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(
        v["hint"].as_str().unwrap().contains("node")
            || v["hint"].as_str().unwrap().contains("lab-node"),
        "{v}"
    );
    // Duplicate names are rejected.
    wait_job(
        &app,
        &db::list_jobs(&app.state.db, None, 1).await.unwrap()[0]
            .id
            .to_string(),
    )
    .await;
    let mut dup = linux("C");
    dup["size"] = json!("small");
    let (s, v) = post(&app, "/api/machines", ALICE, dup).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["message"].as_str().unwrap().contains("already have"));
}

#[tokio::test]
async fn delete_requires_confirm_name() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "doomed").await;
    let id = m["id"].as_str().unwrap();
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let uri = format!("/api/machines/{id}");

    let (s, v) = call(&app, "DELETE", &uri, Some(ALICE), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    let (s, v) = call(
        &app,
        "DELETE",
        &uri,
        Some(ALICE),
        Some(json!({"confirm_name": "Doomed"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["hint"].as_str().unwrap().contains("\"doomed\""), "{v}");
    assert!(app.provider.vm(&backend_ref).is_some());

    let (s, job) = call(
        &app,
        "DELETE",
        &uri,
        Some(ALICE),
        Some(json!({"confirm_name": "doomed"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(job["kind"], "delete_machine");
    let job = wait_job(&app, job["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded);
    let (s, _) = get(&app, &uri, ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(app.provider.vm(&backend_ref).is_none());
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "machine.delete");
}

#[tokio::test]
async fn reconciler_ignores_existing_vms_by_default() {
    let app = test_app().await;
    app.provider.add_existing(
        "old-win10",
        MachineState::Running,
        Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
    );
    get(&app, "/api/me", ALICE).await;
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.imported, 0);
    let (_, list) = get(&app, "/api/machines?all=true", ALICE).await;
    assert!(list.as_array().unwrap().is_empty(), "{list}");
}

#[tokio::test]
async fn reconciler_imports_existing_vm_read_only() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let res = Resources {
        vcpus: 4,
        memory_mib: 8192,
        disk_gib: 64,
    };
    app.provider
        .add_existing("old-win10", MachineState::Running, res.clone());

    // No admin yet → nothing to own the import, so nothing happens.
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.imported, 0);

    // The first user's first request adopts it right away (no waiting for the next tick).
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let m = &list[0];
    assert_eq!(m["name"], "old-win10");
    assert_eq!(m["backend_ref"], "old-win10");
    assert_eq!(m["owner_id"], alice["id"]);
    assert_eq!(m["notes"], IMPORT_NOTE);
    assert_eq!(m["imported"], true);
    assert_eq!(m["owner_login"], ALICE);
    assert_eq!(m["state"], "running");
    assert_eq!(m["resources"]["memory_mib"], 8192);
    assert!(m["ip_address"].is_string());
    // Private by default: other members don't see Alice's imported machine and can't stop it.
    let (_, bobs) = get(&app, "/api/machines", BOB).await;
    assert_eq!(bobs.as_array().unwrap().len(), 0);
    let (s, _) = post(
        &app,
        &format!("/api/machines/{}/stop", m["id"].as_str().unwrap()),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Idempotent, follows backend state changes.
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.imported, 0);
    app.provider.set_state("old-win10", MachineState::Stopped);
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.updated, 1);
    let (_, m) = get(
        &app,
        &format!("/api/machines/{}", m["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(m["state"], "stopped");
    assert!(m["ip_address"].is_null());

    // It never acted on the backend.
    let calls = app.provider.calls();
    assert!(!calls.is_empty());
    for c in &calls {
        let method = c.split(':').next().unwrap();
        assert!(!MUTATING_METHODS.contains(&method), "reconciler called {c}");
    }
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "machine.import");
    assert_eq!(audit[0]["user_login"], "labd");
}

#[tokio::test]
async fn reconciler_marks_vanished_machines_unknown() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "gone").await;
    // Removed behind labd's back.
    app.provider
        .delete(m["backend_ref"].as_str().unwrap())
        .await
        .unwrap();
    app.provider.clear_calls();
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.missing, 1);
    let (_, after) = get(
        &app,
        &format!("/api/machines/{}", m["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(after["state"], "unknown");
    assert!(app.provider.calls().iter().all(|c| c.starts_with("list")));
}

#[tokio::test]
async fn cancel_running_job() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    *app.provider.create_delay.lock().unwrap() = Duration::from_secs(30);
    let (s, v) = post(&app, "/api/machines", ALICE, linux("slow")).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let job_id = v["job"]["id"].as_str().unwrap();
    let machine_id = v["machine"]["id"].as_str().unwrap();
    let backend_ref = v["machine"]["backend_ref"].as_str().unwrap();

    // Busy machine: other operations are refused while the job runs.
    let (s, b) = post(
        &app,
        &format!("/api/machines/{machine_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_api_error(&b, "conflict");
    assert!(b["hint"].as_str().unwrap().contains("cancel"), "{b}");
    // Bob cannot see or cancel Alice's private machine's job (404 avoids leaking private job IDs).
    let (s, v) = post(&app, &format!("/api/jobs/{job_id}/cancel"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_api_error(&v, "not_found");

    let (s, _) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Cancelled);
    let (s, v) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Cancelling a create job automatically deletes the partly created machine and frees its name.
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (s, _) = get(&app, &format!("/api/machines/{machine_id}"), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(
        app.provider.state(backend_ref).await.is_err(),
        "cancelled create must not leave a backend VM behind"
    );

    // The freed name can be reused immediately.
    *app.provider.create_delay.lock().unwrap() = Duration::ZERO;
    let (s, recreated) = post(&app, "/api/machines", ALICE, linux("slow")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{recreated}");
    let recreated_job = wait_job(&app, recreated["job"]["id"].as_str().unwrap()).await;
    assert_eq!(recreated_job.state, JobState::Succeeded);
}

#[tokio::test]
async fn failed_job_stores_api_error() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    *app.provider.fail_next.lock().unwrap() = Some("disk pool is full".into());
    let (_, v) = post(&app, "/api/machines", ALICE, linux("f")).await;
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.unwrap();
    assert_eq!(err.code, "backend");
    assert!(err.message.contains("disk pool is full"));
    assert!(err.hint.is_some());
    let (_, m) = get(
        &app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(m["state"], "error");
}

#[tokio::test]
async fn snapshot_revert_delete() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "snappy").await;
    let base = format!("/api/machines/{}/snapshots", m["id"].as_str().unwrap());
    let (s, j) = post(
        &app,
        &base,
        ALICE,
        json!({"name": "fresh", "description": "fresh install"}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{j}");
    assert_eq!(j["kind"], "snapshot");
    assert_eq!(
        wait_job(&app, j["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
    let (_, list) = get(&app, &base, ALICE).await;
    assert_eq!(list[0]["name"], "fresh");
    let (s, j) = post(&app, &format!("{base}/fresh/revert"), ALICE, json!({})).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    assert_eq!(
        wait_job(&app, j["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
    let (s, j) = call(&app, "DELETE", &format!("{base}/fresh"), Some(ALICE), None).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{j}");
    assert_eq!(j["kind"], "delete_snapshot");
    assert_eq!(
        wait_job(&app, j["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
    let (_, list) = get(&app, &base, ALICE).await;
    assert!(list.as_array().unwrap().is_empty());
    let (s, v) = post(&app, &base, ALICE, json!({"name": "no spaces"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let actions: Vec<_> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        &actions[..3],
        ["snapshot.delete", "snapshot.revert", "snapshot.create"]
    );
}

#[tokio::test]
async fn last_admin_cannot_be_demoted() {
    let app = test_app().await;
    let (_, me) = get(&app, "/api/me", ALICE).await;
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/users/{}", me["id"].as_str().unwrap()),
        Some(ALICE),
        Some(json!({"role": "member"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["hint"], "Make someone else an admin first.");
    let (_, bob) = get(&app, "/api/me", BOB).await;
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/users/{}", bob["id"].as_str().unwrap()),
        Some(ALICE),
        Some(json!({"role": "admin"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["role"], "admin");
    let (_, users) = get(&app, "/api/users", BOB).await;
    assert_eq!(users.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn interrupted_jobs_fail_at_startup() {
    let app = test_app().await;
    let (_, me) = get(&app, "/api/me", ALICE).await;
    let now = db::now();
    let job = Job {
        id: Uuid::new_v4(),
        kind: lab_core::JobKind::CreateMachine,
        state: JobState::Running,
        machine_id: None,
        machine_name: None,
        machine_imported: None,
        user_id: Some(me["id"].as_str().unwrap().parse().unwrap()),
        message: "Creating".into(),
        progress: Some(0.4),
        eta_seconds: None,
        step_index: None,
        step_count: None,
        step_label: None,
        steps: vec![],
        error: None,
        created_at: now,
        updated_at: now,
    };
    db::insert_job(&app.state.db, &job).await.unwrap();
    assert_eq!(db::fail_interrupted_jobs(&app.state.db).await.unwrap(), 1);
    let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert_eq!(
        j.error.unwrap().hint.as_deref(),
        Some("labd restarted during this job — try again")
    );
}

#[tokio::test]
async fn host_capacity() {
    let app = test_app().await;
    let (s, v) = get(&app, "/api/host/capacity", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["memory_reserved_mib"], 16384);
}

#[tokio::test]
async fn openapi_is_valid_json_with_paths() {
    let app = test_app().await;
    let (s, _) = call(&app, "GET", "/api/openapi.json", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = get(&app, "/api/openapi.json", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["openapi"].as_str().unwrap().starts_with('3'));
    let paths = v["paths"].as_object().unwrap();
    for p in [
        "/api/me",
        "/api/host/capacity",
        "/api/machines",
        "/api/machines/{id}",
        "/api/machines/{id}/start",
        "/api/machines/{id}/stop",
        "/api/machines/{id}/reboot",
        "/api/machines/{id}/snapshots",
        "/api/machines/{id}/snapshots/{name}",
        "/api/machines/{id}/snapshots/{name}/revert",
        "/api/jobs",
        "/api/jobs/{id}",
        "/api/jobs/{id}/cancel",
        "/api/users",
        "/api/users/{id}",
        "/api/audit",
        "/api/events",
    ] {
        assert!(paths.contains_key(p), "missing {p}");
    }
    let schemas = v["components"]["schemas"].as_object().unwrap();
    for s in [
        "Machine",
        "Job",
        "ApiError",
        "CreateMachineRequest",
        "Event",
    ] {
        assert!(schemas.contains_key(s), "missing schema {s}");
    }
}

#[tokio::test]
async fn spa_fallback_and_placeholder() {
    let app = test_app().await;
    for uri in ["/", "/machines/123"] {
        let resp = app
            .router
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert!(
            resp.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert_eq!(resp.headers()["cache-control"], "no-cache");
    }
    let resp = app
        .router
        .clone()
        .oneshot(Request::get("/nope.js").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    if !std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/build/index.html"
    ))
    .exists()
    {
        let resp = app
            .router
            .clone()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("UI not built yet"));
    }
}

#[tokio::test]
async fn tour_is_seen_once_per_person() {
    let app = test_app().await;
    let (s, v) = get(&app, "/api/me/tour", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({ "seen": false, "seen_at": null }));
    let (s, v) = call(
        &app,
        "PUT",
        "/api/me/tour",
        Some(ALICE),
        Some(json!({ "seen": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["seen"], true);
    let first = v["seen_at"].as_str().unwrap().to_owned();
    // Idempotent: the first time it was seen is kept.
    let (_, v) = call(
        &app,
        "PUT",
        "/api/me/tour",
        Some(ALICE),
        Some(json!({ "seen": true })),
    )
    .await;
    assert_eq!(v["seen_at"], first.as_str());
    // Per person.
    assert_eq!(get(&app, "/api/me/tour", BOB).await.1["seen"], false);
    // "Restart the tour".
    let (_, v) = call(
        &app,
        "PUT",
        "/api/me/tour",
        Some(ALICE),
        Some(json!({ "seen": false })),
    )
    .await;
    assert_eq!(v, json!({ "seen": false, "seen_at": null }));
    // Signed out, and bad bodies.
    assert_eq!(
        call(&app, "GET", "/api/me/tour", None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (s, _) = call(
        &app,
        "PUT",
        "/api/me/tour",
        Some(ALICE),
        Some(json!({ "seen": "yes" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// Every non-API, non-docs path without a file extension serves the SPA (its own
/// not-found page handles unknown routes); /api and /docs keep real 404s.
#[tokio::test]
async fn unknown_paths_get_the_spa_but_api_and_docs_404() {
    let app = test_app().await;
    let req = |uri: &str| {
        app.router
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
    };
    for uri in ["/no-such-page", "/agent-profiles", "/machines/nope/deeper"] {
        let resp = req(uri).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert!(
            resp.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html"),
            "{uri}"
        );
    }
    for uri in [
        "/api/no-such-endpoint",
        "/api/machines/x/y/z",
        "/docs/no/such/page/",
        "/nope.js",
    ] {
        assert_eq!(
            req(uri).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let resp = req("/api/no-such-endpoint").await.unwrap();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["code"], "not_found", "{v}");
}

#[tokio::test]
async fn docs_are_served_under_docs() {
    let app = test_app().await;
    let req = |uri: &str| {
        app.router
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
    };
    let resp = req("/docs").await.unwrap();
    assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(resp.headers()["location"], "/docs/");
    let resp = req("/docs/").await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    // Unknown docs paths are 404s, never the SPA's index.html.
    for uri in [
        "/docs/nope.js",
        "/docs/no/such/page/",
        "/docs/a/../../Cargo.toml",
    ] {
        assert_eq!(
            req(uri).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let built = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs-site/dist/quick-start/index.html"
    ))
    .exists();
    if built {
        let resp = req("/docs/quick-start").await.unwrap();
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(resp.headers()["location"], "/docs/quick-start/");
        let resp = req("/docs/quick-start/").await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["cache-control"], "no-cache");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("/docs/_astro/"));
    } else {
        let body = axum::body::to_bytes(req("/docs/").await.unwrap().into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("docs weren't built"));
    }
}

#[tokio::test]
async fn start_stop_reboot_are_jobs() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "cycle").await;
    let id = m["id"].as_str().unwrap();
    assert_eq!(m["owner_login"], ALICE);
    assert_eq!(
        (m["shared"].clone(), m["imported"].clone()),
        (json!(false), json!(false))
    );

    let j = act(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(
        (j.kind, j.state),
        (lab_core::JobKind::RebootMachine, JobState::Succeeded)
    );
    // Graceful stop with no body.
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/machines/{id}/stop"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(
        wait_job(&app, v["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");
    // Stopping a stopped machine is a no-op job; rebooting it is refused.
    let j = act(&app, &format!("/api/machines/{id}/stop"), ALICE, json!({})).await;
    assert_eq!(j.message, "Already stopped");
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["hint"], "Start it instead.");
    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded);
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "running");
    assert!(after["ip_address"].is_string());
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let actions: Vec<_> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        &actions[..3],
        ["machine.start", "machine.stop", "machine.reboot"]
    );
}

#[tokio::test]
async fn graceful_stop_timeout_says_use_force_stop() {
    let app = test_app_custom(std::sync::Arc::new(labd::images::FakeImages), |c| {
        c.stop_timeout_secs = 1;
    })
    .await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "stubborn").await;
    let id = m["id"].as_str().unwrap();
    app.provider
        .ignore_shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let j = act(&app, &format!("/api/machines/{id}/stop"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Failed);
    let err = j.error.unwrap();
    assert_eq!(err.code, "conflict");
    assert_eq!(err.hint.as_deref(), Some("Use Force stop."));
    assert!(
        err.message.contains("didn't shut down within 1s"),
        "{}",
        err.message
    );
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "running");

    let j = act(
        &app,
        &format!("/api/machines/{id}/stop"),
        ALICE,
        json!({"force": true}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded);
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");
}

#[tokio::test]
async fn imported_vs_managed_and_imported_cannot_be_deleted() {
    use lab_core::Provider;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let res = Resources {
        vcpus: 2,
        memory_mib: 2048,
        disk_gib: 20,
    };
    app.provider
        .add_existing("win11-legacy", MachineState::Stopped, res.clone());
    // A Testlab-made VM that labd's DB doesn't know (e.g. after a DB reset).
    let spec = lab_core::CreateSpec {
        backend_name: "tl-alice-lost-1234".into(),
        os: lab_core::OsFamily::Linux,
        os_variant: "ubuntu".into(),
        resources: res,
        base_image: None,
        install_media: vec![],
        network: "default".into(),
        hardware: lab_core::MachineHardwareConfig::default(),
    };
    app.provider.create(&spec).await.unwrap();

    get(&app, "/api/me", ALICE).await;
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let by = |n: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|m| m["backend_ref"] == n)
            .unwrap()
            .clone()
    };
    let win = by("win11-legacy");
    let lost = by("tl-alice-lost-1234");
    assert_eq!(win["imported"], true);
    assert_eq!(win["notes"], IMPORT_NOTE);
    assert_eq!(lost["imported"], false);
    assert_eq!(lost["notes"], reconciler::READOPT_NOTE);

    app.provider.clear_calls();
    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{}", win["id"].as_str().unwrap()),
        Some(ALICE),
        Some(json!({"confirm_name": "win11-legacy"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_api_error(&v, "forbidden");
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("on the host with virt-manager")
    );
    assert!(
        app.provider.calls().is_empty(),
        "{:?}",
        app.provider.calls()
    );
    assert!(app.provider.vm("win11-legacy").is_some());
}

#[tokio::test]
async fn member_job_list_filters_before_limit() {
    let app = test_app().await;
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let (_, bob) = get(&app, "/api/me", BOB).await;
    let mk = |user: &Value, offset_ms: i64| {
        let t = db::now() + time::Duration::milliseconds(offset_ms);
        Job {
            id: Uuid::new_v4(),
            kind: lab_core::JobKind::DownloadImage,
            state: JobState::Succeeded,
            machine_id: None,
            machine_name: None,
            machine_imported: None,
            user_id: Some(user["id"].as_str().unwrap().parse().unwrap()),
            message: String::new(),
            progress: None,
            eta_seconds: None,
            step_index: None,
            step_count: None,
            step_label: None,
            steps: vec![],
            error: None,
            created_at: t,
            updated_at: t,
        }
    };
    let bobs = mk(&bob, -10_000);
    db::insert_job(&app.state.db, &bobs).await.unwrap();
    for i in 0..10 {
        db::insert_job(&app.state.db, &mk(&alice, i)).await.unwrap();
    }
    let (_, jobs) = get(&app, "/api/jobs?limit=3", BOB).await;
    let jobs = jobs.as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["id"], bobs.id.to_string());
    let (_, jobs) = get(&app, "/api/jobs?limit=3", ALICE).await;
    assert_eq!(jobs.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn new_contract_types_round_trip() {
    // Request/response/event types come from lab-core, with RFC 3339 timestamps.
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (_, v) = post(&app, "/api/machines", ALICE, linux("rt")).await;
    let resp: lab_core::CreateMachineResponse = serde_json::from_value(v.clone()).unwrap();
    assert!(v["machine"]["created_at"].as_str().unwrap().ends_with('Z'));
    let ev = lab_core::Event::Machine(resp.machine.clone());
    let j = serde_json::to_value(&ev).unwrap();
    assert_eq!(j["type"], "machine");
    assert_eq!(serde_json::from_value::<lab_core::Event>(j).unwrap(), ev);
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let entries: Vec<lab_core::AuditEntry> = serde_json::from_value(audit).unwrap();
    assert_eq!(entries[0].action, "machine.create");
}
