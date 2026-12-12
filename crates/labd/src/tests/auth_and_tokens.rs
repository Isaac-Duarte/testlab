//! Tests for API token CRUD, scopes, server-enforced `machine_prefix`, hard-blocked admin
//! routes, HTTP hardening (`Host`, `Origin`, `Sec-Fetch-Site`, security headers), and rate limits.

use std::collections::HashMap;

use axum::http::header;
use lab_core::TokenScope;

use super::*;
use crate::auth::{CloudflareAccessAuth, CompositeAuth};
use crate::capacity::FixedProbe;
use crate::config::{AuthConfig, CloudflareAccessConfig, Config};
use crate::providers::{NodeHandle, NodeRegistry};
use crate::state::{AppState, Deps};

/// Build a production-auth `TestApp` (`CompositeAuth` backed by Postgres `api_tokens`) with
/// optional Host/Origin hardening config.
async fn composite_app(
    tweak: impl FnOnce(&mut Config),
) -> (axum::Router, AppState, (tempfile::TempDir, db::TestDb)) {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let mut config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        auth: AuthConfig {
            cloudflare_access: Some(CloudflareAccessConfig {
                team_domain: "your-team.cloudflareaccess.com".into(),
                aud: vec!["aud-1".into()],
                allowed_emails: vec![ALICE.into()],
            }),
            ..AuthConfig::default()
        },
        ..Config::default()
    };
    tweak(&mut config);
    let db = test_db.pool.clone();
    db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider,
        config.memory_reserve_mib,
    )));
    let cf = CloudflareAccessAuth::with_static_keys(
        config.auth.cloudflare_access.clone().unwrap(),
        HashMap::new(),
    );
    let auth = Arc::new(CompositeAuth::new(db.clone(), Some(cf)));
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth,
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    (crate::app(state.clone()), state, (dir, test_db))
}

async fn bearer_call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, v)
}

#[tokio::test]
async fn token_crud_and_audit_log() {
    let app = test_app().await;

    // Create a token as human user ALICE.
    let (s, created) = post(
        &app,
        "/api/tokens",
        ALICE,
        json!({
            "name": "work-claude",
            "scopes": ["lab:read", "lab:vm"],
            "machine_prefix": "ai-",
            "expires_in_days": 30
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let secret = created["secret"].as_str().unwrap();
    assert!(secret.starts_with("lab_"), "{secret}");
    let token_id = created["token"]["id"].as_str().unwrap();
    assert_eq!(created["token"]["name"], "work-claude");
    assert_eq!(created["token"]["machine_prefix"], "ai-");

    // List tokens never returns the plaintext secret.
    let (s, list) = get(&app, "/api/tokens", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert!(arr[0].get("secret").is_none());
    assert!(arr[0]["revoked_at"].is_null());

    // Revoke token.
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/tokens/{token_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Audit log recorded token.create and token.revoke.
    let (s, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .collect();
    assert!(actions.contains(&"token.create"), "{actions:?}");
    assert!(actions.contains(&"token.revoke"), "{actions:?}");
}

#[tokio::test]
async fn bearer_token_enforces_scopes_prefix_and_hard_blocks() {
    let (router, state, _dir) = composite_app(|_| {}).await;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();

    // Seed two machines: one inside prefix `ai-`, one outside (`prod-box`).
    let (_, all_secret) = db::create_token(
        &state.db,
        alice.id,
        "unprefixed-vm",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    let (s, prod) = bearer_call(
        &router,
        "POST",
        "/api/machines",
        &all_secret,
        Some(linux("prod-box")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{prod}");
    let prod_id = prod["machine"]["id"].as_str().unwrap().to_owned();
    let prod_job_id = prod["job"]["id"].as_str().unwrap().to_owned();

    // Also insert an imported machine row to verify API tokens never see it in GET /api/machines.
    let imported_id = Uuid::new_v4();
    db::insert_machine(
        &state.db,
        &lab_core::Machine {
            id: imported_id,
            name: "ai-imported-box".into(),
            owner_id: alice.id,
            owner_login: alice.login.clone(),
            os: lab_core::OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: db::LOCAL_NODE_ID.into(),
            node_name: "Local host".into(),
            backend_ref: "preexisting-domain".into(),
            state: MachineState::Stopped,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 20,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: true,
            created_at: db::now(),
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: db::now(),
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
        },
    )
    .await
    .unwrap();

    // Mint a prefixed token (`ai-`) with `lab:read` + `lab:vm` (no `lab:guest`).
    let (_, prefixed_secret) = db::create_token(
        &state.db,
        alice.id,
        "ai-scoped",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    // Creating outside prefix is refused server-side with 403.
    let (s, err) = bearer_call(
        &router,
        "POST",
        "/api/machines",
        &prefixed_secret,
        Some(linux("other-box")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");

    // Creating inside prefix succeeds.
    let (s, ai) = bearer_call(
        &router,
        "POST",
        "/api/machines",
        &prefixed_secret,
        Some(linux("ai-test-1")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{ai}");
    let ai_id = ai["machine"]["id"].as_str().unwrap().to_owned();

    // List machines with prefixed token only returns `ai-*`.
    let (s, list) = bearer_call(&router, "GET", "/api/machines", &prefixed_secret, None).await;
    assert_eq!(s, StatusCode::OK);
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert_eq!(names, vec!["ai-test-1"]);

    // Direct GET / DELETE on out-of-prefix `prod-box` by UUID is refused with 403.
    let (s, _) = bearer_call(
        &router,
        "GET",
        &format!("/api/machines/{prod_id}"),
        &prefixed_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Out-of-prefix job read/log/cancel and paginated machine jobs are also refused with 403 even for an admin's token.
    for (method, path) in [
        ("GET", format!("/api/jobs/{prod_job_id}")),
        ("GET", format!("/api/jobs/{prod_job_id}/log")),
        ("POST", format!("/api/jobs/{prod_job_id}/cancel")),
        ("GET", format!("/api/machines/{prod_id}/jobs")),
    ] {
        let (s, _) = bearer_call(&router, method, &path, &prefixed_secret, None).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{method} {path} must be 403 for out-of-prefix token"
        );
    }

    // In-prefix paginated machine jobs work with `lab:read`.
    let (s, ai_jobs) = bearer_call(
        &router,
        "GET",
        &format!("/api/machines/{ai_id}/jobs?limit=10&offset=0"),
        &prefixed_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ai_jobs}");
    assert!(ai_jobs["total"].as_u64().unwrap() >= 1);

    // `GET /api/jobs` omits out-of-prefix jobs for prefixed tokens.
    let (s, job_list) = bearer_call(&router, "GET", "/api/jobs", &prefixed_secret, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !job_list
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["id"] == prod_job_id.as_str())
    );

    // Unprefixed API tokens still hide imported machines in `GET /api/machines`.
    let (s, unprefixed_list) =
        bearer_call(&router, "GET", "/api/machines", &all_secret, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !unprefixed_list
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "ai-imported-box")
    );

    // Calling `exec` without `lab:guest` scope is refused with 403.
    let (s, err) = bearer_call(
        &router,
        "POST",
        &format!("/api/machines/{ai_id}/exec"),
        &prefixed_secret,
        Some(json!({ "command": "id" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("lab:guest"),
        "{err}"
    );

    // Hard-blocked admin/sensitive routes are ALWAYS 403 even for an admin's Bearer token.
    for (method, path) in [
        ("GET", "/api/tokens"),
        ("POST", "/api/tokens"),
        ("GET", "/api/users"),
        ("GET", "/api/audit"),
        ("GET", &format!("/api/machines/{ai_id}/audit")),
        ("PATCH", "/api/host"),
        ("GET", &format!("/api/machines/{ai_id}/login")),
        ("POST", &format!("/api/machines/{ai_id}/console")),
        ("POST", "/api/images/download"),
    ] {
        let (s, _) = bearer_call(&router, method, path, &all_secret, None).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{method} {path} must be 403 for Bearer tokens"
        );
    }

    // Audit entries include `auth_method: "api_token"` and `token_name`.
    let entries = db::list_audit(&state.db, None, 20).await.unwrap();
    let create_entry = entries
        .iter()
        .find(|e| e.action == "machine.create" && e.target_id.as_deref() == Some(ai_id.as_str()))
        .expect("machine.create audit entry");
    assert_eq!(create_entry.detail["auth_method"], "api_token");
    assert_eq!(create_entry.detail["token_name"], "ai-scoped");
}

#[tokio::test]
async fn hardening_host_origin_csrf_headers_and_rate_limit() {
    let (router, _state, _dir) = composite_app(|cfg| {
        cfg.allowed_hosts = vec!["testlab.example.com".into()];
        cfg.public_origin = Some("https://testlab.example.com".into());
    })
    .await;

    // 1. Disallowed Host header -> 403 (DNS rebinding defense).
    let req = Request::get("/api/health")
        .header(header::HOST, "evil.example.com")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 2. Allowed Host header -> 200 with defensive security headers.
    let req = Request::get("/api/health")
        .header(header::HOST, "testlab.example.com")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(resp.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
    assert_eq!(
        resp.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );

    // 3. Wrong Origin header on /api/* -> 403.
    let req = Request::get("/api/me")
        .header(header::HOST, "testlab.example.com")
        .header(header::ORIGIN, "https://attacker.example.com")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Cross-site mutating request without Bearer -> 403.
    let req = Request::post("/api/machines")
        .header(header::HOST, "testlab.example.com")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 5. Auth failure rate limit: 10 failures from same CF-Connecting-IP (via loopback) -> 11th gets 429.
    for i in 0..10 {
        let mut req = Request::get("/api/me")
            .header(header::HOST, "testlab.example.com")
            .header("cf-connecting-ip", "203.0.113.42")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                50000 + i,
            ))));
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let mut req = Request::get("/api/me")
        .header(header::HOST, "testlab.example.com")
        .header("cf-connecting-ip", "203.0.113.42")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            50099,
        ))));
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn hardening_fails_closed_when_origin_present_without_expected_origin() {
    let (router, _state, _dir) = composite_app(|c| {
        c.public_origin = None;
        c.allowed_hosts = vec![];
    })
    .await;

    // Request carries an Origin header with neither public_origin nor a Host header, so
    // expected_origin is None -> must fail closed with 403 Forbidden.
    let req = Request::get("/api/me")
        .header(header::ORIGIN, "https://attacker.example.com")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn deleted_machine_job_isolation_and_sse_event_filtering() {
    use futures_util::StreamExt as _;
    use lab_core::{Event, Job, JobKind, JobState};

    let (router, state, _dir) = composite_app(|_| {}).await;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, "bob@example.com", "Bob")
        .await
        .unwrap();

    let (_, all_secret) = db::create_token(
        &state.db,
        alice.id,
        "unprefixed",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, prefixed_secret) = db::create_token(
        &state.db,
        alice.id,
        "ai-only",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    // Seed three machines: out-of-prefix `prod-box`, in-prefix `ai-mine`, and imported `ai-imported`.
    let (s, prod) = bearer_call(
        &router,
        "POST",
        "/api/machines",
        &all_secret,
        Some(linux("prod-box")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{prod}");
    let prod_id: Uuid = prod["machine"]["id"].as_str().unwrap().parse().unwrap();
    let prod_job_id = prod["job"]["id"].as_str().unwrap().to_owned();

    let (s, mine) = bearer_call(
        &router,
        "POST",
        "/api/machines",
        &prefixed_secret,
        Some(linux("ai-mine")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{mine}");
    let mine_id: Uuid = mine["machine"]["id"].as_str().unwrap().parse().unwrap();
    let mine_job_id = mine["job"]["id"].as_str().unwrap().to_owned();

    // Wait for both create jobs to settle before deleting.
    for jid in [&prod_job_id, &mine_job_id] {
        let j_uuid: Uuid = jid.parse().unwrap();
        for _ in 0..100 {
            if let Some(j) = db::get_job(&state.db, j_uuid).await.unwrap()
                && j.state != JobState::Queued
                && j.state != JobState::Running
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    // Insert an imported machine and a job attached to it, plus Bob's in-prefix machine & job.
    let imported_id = Uuid::new_v4();
    let imported_machine = lab_core::Machine {
        id: imported_id,
        name: "ai-imported".into(),
        owner_id: alice.id,
        owner_login: alice.login.clone(),
        os: lab_core::OsFamily::Linux,
        os_variant: "ubuntu-24.04-server".into(),
        provider: lab_core::ProviderKind::Libvirt,
        node_id: db::LOCAL_NODE_ID.into(),
        node_name: "Local host".into(),
        backend_ref: "imported-dom".into(),
        state: MachineState::Stopped,
        resources: Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        packs: Vec::new(),
        ip_address: None,
        notes: String::new(),
        shared: false,
        imported: true,
        created_at: db::now(),
        expires_at: None,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: db::now(),
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::default(),
        network_error: None,
        stats: None,
        active_consoles: Vec::new(),
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    };
    db::insert_machine(&state.db, &imported_machine)
        .await
        .unwrap();
    let imported_job = Job {
        id: Uuid::new_v4(),
        kind: JobKind::StopMachine,
        state: JobState::Succeeded,
        machine_id: Some(imported_id),
        user_id: alice.id,
        message: "stopped".into(),
        progress: Some(1.0),
        eta_seconds: None,
        step_index: None,
        step_count: None,
        step_label: None,
        steps: Vec::new(),
        error: None,
        created_at: db::now(),
        updated_at: db::now(),
    };
    db::insert_job(&state.db, &imported_job).await.unwrap();

    let bob_machine_id = Uuid::new_v4();
    let bob_machine = lab_core::Machine {
        id: bob_machine_id,
        name: "ai-bob".into(),
        owner_id: bob.id,
        owner_login: bob.login.clone(),
        backend_ref: "bob-dom".into(),
        imported: false,
        ..imported_machine.clone()
    };
    db::insert_machine(&state.db, &bob_machine).await.unwrap();
    let bob_job = Job {
        id: Uuid::new_v4(),
        machine_id: Some(bob_machine_id),
        user_id: bob.id,
        ..imported_job.clone()
    };
    db::insert_job(&state.db, &bob_job).await.unwrap();

    let prod_machine = db::get_machine(&state.db, prod_id).await.unwrap().unwrap();
    let mine_machine = db::get_machine(&state.db, mine_id).await.unwrap().unwrap();

    // Delete all four machines from DB.
    db::delete_machine(&state.db, prod_id).await.unwrap();
    db::delete_machine(&state.db, mine_id).await.unwrap();
    db::delete_machine(&state.db, imported_id).await.unwrap();
    db::delete_machine(&state.db, bob_machine_id).await.unwrap();

    // 1. Deleted out-of-prefix machine job is FORBIDDEN for `ai-` prefixed token.
    let (s, _) = bearer_call(
        &router,
        "GET",
        &format!("/api/jobs/{prod_job_id}"),
        &prefixed_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // 2. Deleted imported machine job is FORBIDDEN for BOTH prefixed and unprefixed API tokens.
    for tok in [&prefixed_secret, &all_secret] {
        let (s, _) = bearer_call(
            &router,
            "GET",
            &format!("/api/jobs/{}", imported_job.id),
            tok,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    // 3. Another user's deleted `ai-bob` job is FORBIDDEN for Alice's prefixed token.
    let (s, _) = bearer_call(
        &router,
        "GET",
        &format!("/api/jobs/{}", bob_job.id),
        &prefixed_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // 4. Alice's own deleted prefix-matched `ai-mine` job remains readable by her `ai-` token.
    let (s, _) = bearer_call(
        &router,
        "GET",
        &format!("/api/jobs/{mine_job_id}"),
        &prefixed_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // 5. SSE `/api/events` filters Event::Job and Event::MachineDeleted by token visibility & prefix.
    let sse_req = Request::get("/api/events")
        .header(header::AUTHORIZATION, format!("Bearer {prefixed_secret}"))
        .body(Body::empty())
        .unwrap();
    let sse_resp = router.clone().oneshot(sse_req).await.unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let prod_job = db::get_job(&state.db, prod_job_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    let mine_job = db::get_job(&state.db, mine_job_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();

    // Publish mixed events after subscriber is registered.
    state.events.send(Event::Job(prod_job.clone()));
    state.events.send(Event::Job(imported_job.clone()));
    state.events.send(Event::Job(mine_job.clone()));
    state.events.send_machine_deleted(&prod_machine);
    state.events.send_machine_deleted(&imported_machine);
    state.events.send_machine_deleted(&mine_machine);
    state.events.send(Event::Resync);

    let mut body_stream = sse_resp.into_body().into_data_stream();
    let mut received: Vec<Event> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut buf = String::new();
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), body_stream.next()).await
        else {
            break;
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        for line in buf.split('\n') {
            if let Some(json_str) = line.strip_prefix("data: ")
                && let Ok(ev) = serde_json::from_str::<Event>(json_str.trim())
            {
                let is_resync = matches!(ev, Event::Resync);
                received.push(ev);
                if is_resync {
                    break;
                }
            }
        }
        buf.clear();
        if received.iter().any(|e| matches!(e, Event::Resync)) {
            break;
        }
    }

    assert!(
        received
            .iter()
            .any(|e| matches!(e, Event::Job(j) if j.id == mine_job.id)),
        "expected own prefix-matched job event, got {received:?}"
    );
    assert!(
        received
            .iter()
            .any(|e| matches!(e, Event::MachineDeleted { id } if *id == mine_id)),
        "expected prefix-matched machine_deleted event, got {received:?}"
    );
    assert!(
        !received
            .iter()
            .any(|e| matches!(e, Event::Job(j) if j.id == prod_job.id || j.id == imported_job.id)),
        "out-of-prefix or imported job event leaked into SSE: {received:?}"
    );
    assert!(
        !received.iter().any(
            |e| matches!(e, Event::MachineDeleted { id } if *id == prod_id || *id == imported_id)
        ),
        "out-of-prefix or imported machine_deleted event leaked into SSE: {received:?}"
    );
}
