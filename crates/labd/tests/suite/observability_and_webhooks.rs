//! End-to-end integration tests for observability (`/api/health/ready`, `/api/system/health`,
//! `/api/nodes/{id}/metrics`, `/api/machines/{id}/metrics`, `/metrics`), outbound webhooks CRUD,
//! storage retention policies, and Bearer token isolation against PostgreSQL 17.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{
    NodeCapacity, ProviderKind, SystemHealthReport, TokenScope, WebhookEndpoint, WebhookFormat,
};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use labd::auth::CompositeAuth;
use labd::capacity::FixedProbe;
use labd::config::Config;
use labd::db;
use labd::images::FakeImages;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::test_support::{FakeProvider, call_json, roomy_host, test_app};
use labd::{AppState, Deps};

use super::{ALICE, BOB, call, create_ready, get, post};

async fn call_raw_bearer(
    router: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, String, String) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = if let Some(v) = body {
        b.header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap()
    } else {
        b.body(Body::empty()).unwrap()
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn health_metrics_webhooks_and_retention_end_to_end() {
    let app = test_app().await;

    // Seed an admin (ALICE) and a regular member (BOB).
    let (s, _) = get(&app, "/api/me", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get(&app, "/api/me", BOB).await;
    assert_eq!(s, StatusCode::OK);

    // 1. Public readiness probe + admin-only system health report.
    let (s, ready_v) = call(&app, "GET", "/api/health/ready", None, None).await;
    assert_eq!(s, StatusCode::OK, "ready probe: {ready_v}");
    let ready: SystemHealthReport = serde_json::from_value(ready_v).unwrap();
    assert!(
        ready.components.iter().any(|c| c.name == "database"),
        "expected database component in readiness report: {ready:?}"
    );

    let (s, sys_v) = get(&app, "/api/system/health", ALICE).await;
    assert_eq!(s, StatusCode::OK, "admin system health: {sys_v}");
    let sys: SystemHealthReport = serde_json::from_value(sys_v).unwrap();
    assert!(!sys.components.is_empty());

    let (s, _) = get(&app, "/api/system/health", BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // 2. Node & machine metrics history + Prometheus `/metrics`.
    let mut cap = NodeCapacity {
        cpu_threads: 16,
        memory_total_mib: 32768,
        memory_available_mib: 24576,
        disk_total_gib: 500,
        disk_free_gib: 320,
        running_vms: 1,
        ..NodeCapacity::default()
    };
    cap.cpu_usage_pct = Some(28.5);
    cap.load_avg_1m = Some(1.25);
    app.state.telemetry.record_node("local", &cap, None);

    let (s, node_m) = get(&app, "/api/nodes/local/metrics?limit=5", BOB).await;
    assert_eq!(s, StatusCode::OK, "node metrics: {node_m}");
    assert_eq!(node_m["node_id"], "local");
    assert_eq!(node_m["points"].as_array().unwrap().len(), 1);
    assert_eq!(node_m["points"][0]["cpu_usage_pct"], 28.5);

    let m = create_ready(&app, ALICE, "obs-vm").await;
    let mid = m["id"].as_str().unwrap();
    let (s, vm_m) = get(&app, &format!("/api/machines/{mid}/metrics?limit=5"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "machine metrics: {vm_m}");
    assert_eq!(vm_m["machine_id"], mid);

    // 3. Webhooks CRUD + SSRF rejection + secret redaction + deliveries list.
    let (s, bad_url) = post(
        &app,
        "/api/webhooks",
        ALICE,
        json!({
            "name": "Local SSRF",
            "url": "http://127.0.0.1:8080/hook",
            "format": "generic",
            "events": ["node_offline"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "SSRF URL must fail: {bad_url}");
    assert_eq!(bad_url["field"], "url");

    let (s, created_v) = post(
        &app,
        "/api/webhooks",
        ALICE,
        json!({
            "name": "Ops Slack",
            "url": "https://hooks.slack.com/services/T0/B0/XYZ",
            "format": "slack",
            "secret": "whsec-super-secret",
            "events": ["node_offline", "job_failed", "node_offline"],
            "enabled": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create webhook: {created_v}");
    let created: WebhookEndpoint = serde_json::from_value(created_v.clone()).unwrap();
    assert_eq!(created.name, "Ops Slack");
    assert_eq!(created.format, WebhookFormat::Slack);
    assert!(created.has_secret);
    assert_eq!(created.events.len(), 2, "duplicate events must be deduped");
    assert!(!created_v.to_string().contains("whsec-super-secret"));

    // Non-admin member cannot read or mutate webhooks.
    let (s, _) = get(&app, "/api/webhooks", BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, list_v) = get(&app, "/api/webhooks", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list_v.as_array().unwrap().len(), 1);

    let (s, patched_v) = call(
        &app,
        "PATCH",
        &format!("/api/webhooks/{}", created.id),
        Some(ALICE),
        Some(json!({ "name": "Ops Alerts", "secret": "", "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "patch webhook: {patched_v}");
    let patched: WebhookEndpoint = serde_json::from_value(patched_v).unwrap();
    assert_eq!(patched.name, "Ops Alerts");
    assert!(!patched.has_secret, "empty string must clear secret");
    assert!(!patched.enabled);

    let (s, deliv_v) = get(
        &app,
        &format!("/api/webhooks/{}/deliveries?limit=10", created.id),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "list deliveries: {deliv_v}");
    assert_eq!(deliv_v.as_array().unwrap().len(), 0);

    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/webhooks/{}", created.id),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // 4. Storage retention settings GET / PATCH / run.
    let (s, ret_v) = get(&app, "/api/host/retention", ALICE).await;
    assert_eq!(s, StatusCode::OK, "get retention: {ret_v}");
    assert_eq!(ret_v["job_retention_days"], 90);

    let (s, ret_v) = call(
        &app,
        "PATCH",
        "/api/host/retention",
        Some(ALICE),
        Some(json!({ "job_retention_days": 14, "orphan_gc_enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "patch retention: {ret_v}");
    assert_eq!(ret_v["job_retention_days"], 14);
    assert_eq!(ret_v["orphan_gc_enabled"], false);

    let (s, run_v) = post(&app, "/api/host/retention/run", ALICE, json!({})).await;
    assert_eq!(s, StatusCode::OK, "run retention: {run_v}");
    assert!(run_v["jobs_pruned"].is_u64());
}

#[tokio::test]
async fn bearer_token_scope_and_human_only_isolation_for_observability_and_ops() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ready_timeout_secs: 0,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();

    // Admin user with a full-scope Bearer token (even an Admin's Bearer token MUST get 403 on
    // human-only routes!).
    let (admin, _) = db::upsert_user(&pool, "admin@example.com", "Admin")
        .await
        .unwrap();
    let (_, read_token) = db::create_token(
        &pool,
        admin.id,
        "admin-read",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();
    let (_, all_scopes_token) = db::create_token(
        &pool,
        admin.id,
        "admin-all",
        &[
            TokenScope::Read,
            TokenScope::Vm,
            TokenScope::Packs,
            TokenScope::Guest,
        ],
        None,
        None,
    )
    .await
    .unwrap();

    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider as Arc<dyn lab_core::Provider>,
        config.memory_reserve_mib,
    )));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(CompositeAuth::new(pool, None)),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    labd::lifecycle::init(&state).await.unwrap();
    let router = labd::app(state);

    // Bearer `lab:read` is allowed on `/api/nodes/{id}/metrics` and `/metrics` (Prometheus text).
    let (s, _, body) = call_raw_bearer(
        &router,
        "GET",
        "/api/nodes/local/metrics",
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "node metrics with lab:read: {body}");

    let (s, ct, body) = call_raw_bearer(&router, "GET", "/metrics", Some(&read_token), None).await;
    assert_eq!(s, StatusCode::OK, "/metrics with lab:read: {body}");
    assert!(
        ct.starts_with("text/plain"),
        "expected text/plain content type, got: {ct}"
    );
    assert!(body.contains("testlab_nodes_total"), "{body}");

    // Unauthenticated `/metrics` must fail closed (401).
    let (s, _, _) = call_raw_bearer(&router, "GET", "/metrics", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Human-only ops & admin routes MUST return 403 even for an Admin's all-scopes Bearer token.
    for (method, path, body) in [
        ("GET", "/api/system/health", None),
        ("GET", "/api/webhooks", None),
        (
            "POST",
            "/api/webhooks",
            Some(json!({
                "name": "Blocked",
                "url": "https://hooks.example.com/blocked",
                "events": ["node_offline"]
            })),
        ),
        ("GET", "/api/host/retention", None),
        (
            "PATCH",
            "/api/host/retention",
            Some(json!({ "job_retention_days": 30 })),
        ),
        ("POST", "/api/host/retention/run", Some(json!({}))),
        ("POST", "/api/nodes/local/doctor", None),
        (
            "POST",
            "/api/nodes/local/cache/evict",
            Some(json!({ "all_unused": true })),
        ),
    ] {
        let (s, _, resp_body) =
            call_raw_bearer(&router, method, path, Some(&all_scopes_token), body).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "Bearer token must get 403 on {method} {path}, got {s}: {resp_body}"
        );
    }

    // Sanity-check: unknown machine ID on `GET /api/machines/{id}/metrics` returns 404 (not 403)
    // with `lab:read`, confirming Bearer read routing reaches the handler.
    let missing_id = Uuid::new_v4();
    let (s, _, _) = call_raw_bearer(
        &router,
        "GET",
        &format!("/api/machines/{missing_id}/metrics"),
        Some(&read_token),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Unused helper import check: keep call_json available if extended later.
    let (s, _) = call_json(&router, "GET", "/api/health/ready", None, None).await;
    assert_eq!(s, StatusCode::OK);
}
