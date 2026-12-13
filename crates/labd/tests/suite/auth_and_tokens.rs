//! Tests for API token CRUD, scopes, server-enforced `machine_prefix`, hard-blocked admin
//! routes, HTTP hardening (`Host`, `Origin`, `Sec-Fetch-Site`, security headers), and rate limits.

use axum::http::header;
use lab_core::TokenScope;

use super::*;
use labd::config::Config;

async fn composite_app(tweak: impl FnOnce(&mut Config)) -> CompositeTestApp {
    composite_test_app(Arc::new(FakeImages), tweak).await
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
    let env = composite_app(|_| {}).await;
    let router = env.app.router.clone();
    let state = &env.app.state;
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
    let mut imported_machine =
        sample_machine(alice.id, &alice.login, db::LOCAL_NODE_ID, "ai-imported-box");
    imported_machine.os_variant = "ubuntu-24.04-server".into();
    imported_machine.node_name = "Local host".into();
    imported_machine.backend_ref = "preexisting-domain".into();
    imported_machine.state = MachineState::Stopped;
    imported_machine.imported = true;
    db::insert_machine(&state.db, &imported_machine)
        .await
        .expect("insert imported machine");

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

    // Hard-blocked human-only admin, auth, upload, console, secret-reveal & HITL routes are ALWAYS
    // 403 even for an admin's full-scope Bearer token (ADR-0006/0007 defense-in-depth).
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob")
        .await
        .expect("seed bob");
    let (_, full_secret) = db::create_token(
        &state.db,
        alice.id,
        "admin-all-scopes",
        &[
            TokenScope::Read,
            TokenScope::Vm,
            TokenScope::Guest,
            TokenScope::Packs,
        ],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .expect("create full token");
    let fake_uuid = Uuid::new_v4();
    let human_only_routes: Vec<(&str, String, Option<Value>)> = vec![
        // Auth & session management (/api/auth/*)
        ("POST", "/api/auth/logout".into(), Some(json!({}))),
        ("GET", "/api/auth/sessions".into(), None),
        ("DELETE", format!("/api/auth/sessions/{fake_uuid}"), None),
        ("GET", "/api/auth/me/security".into(), None),
        (
            "POST",
            "/api/auth/password".into(),
            Some(json!({ "current_password": "old", "new_password": "NewPassword123!" })),
        ),
        ("POST", "/api/auth/totp/setup".into(), Some(json!({}))),
        (
            "POST",
            "/api/auth/totp/confirm".into(),
            Some(json!({ "code": "123456" })),
        ),
        (
            "POST",
            "/api/auth/totp/disable".into(),
            Some(json!({ "password": "pw" })),
        ),
        ("GET", "/api/auth/invites".into(), None),
        (
            "POST",
            "/api/auth/invites".into(),
            Some(json!({ "email": "new@example.com" })),
        ),
        ("DELETE", format!("/api/auth/invites/{fake_uuid}"), None),
        // Tokens & user lifecycle (/api/tokens*, /api/users*)
        ("GET", "/api/tokens".into(), None),
        (
            "POST",
            "/api/tokens".into(),
            Some(json!({ "name": "x", "scopes": ["lab:read"] })),
        ),
        ("DELETE", format!("/api/tokens/{fake_uuid}"), None),
        ("GET", "/api/users".into(), None),
        (
            "PATCH",
            format!("/api/users/{}", bob.id),
            Some(json!({ "role": "admin" })),
        ),
        (
            "POST",
            format!("/api/users/{}/disable", bob.id),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/api/users/{}/enable", bob.id),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/api/users/{}/reset-totp", bob.id),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/api/users/{}/reset-password", bob.id),
            Some(json!({})),
        ),
        // Audit, team, host, lifecycle & settings
        ("GET", "/api/audit".into(), None),
        ("GET", format!("/api/machines/{ai_id}/audit"), None),
        (
            "PATCH",
            "/api/team/settings".into(),
            Some(json!({ "default_max_running": 5 })),
        ),
        (
            "PATCH",
            "/api/host".into(),
            Some(json!({ "memory_reserve_mib": 4096 })),
        ),
        (
            "PATCH",
            "/api/host/lifecycle".into(),
            Some(json!({ "idle_action": "stop" })),
        ),
        (
            "PUT",
            "/api/settings/theme_notice".into(),
            Some(json!({ "value": "x" })),
        ),
        // Image backups, downloads & multipart uploads (ISO + pack artifacts)
        ("GET", "/api/images/backups".into(), None),
        (
            "POST",
            "/api/images/download".into(),
            Some(json!({ "catalog_id": "ubuntu-24.04-server" })),
        ),
        (
            "POST",
            "/api/images/uploads".into(),
            Some(json!({
                "catalog_id": "ubuntu-24.04-server",
                "filename": "u.iso",
                "size_bytes": 1024
            })),
        ),
        (
            "POST",
            "/api/packs/uploads".into(),
            Some(json!({
                "pack_id": fake_uuid,
                "os": "linux",
                "filename": "a.sh",
                "size_bytes": 16
            })),
        ),
        (
            "PUT",
            format!("/api/packs/{fake_uuid}/artifacts/linux?file_name=a.sh"),
            Some(json!({})),
        ),
        // Console, login credential reveal & HITL human takeover/resume
        ("GET", format!("/api/machines/{ai_id}/login"), None),
        (
            "POST",
            format!("/api/machines/{ai_id}/console"),
            Some(json!({ "protocol": "vnc" })),
        ),
        (
            "POST",
            format!("/api/images/builds/{fake_uuid}/console"),
            Some(json!({ "protocol": "vnc" })),
        ),
        (
            "POST",
            format!("/api/machines/{ai_id}/hitl/{fake_uuid}/takeover"),
            Some(json!({})),
        ),
        (
            "POST",
            format!("/api/machines/{ai_id}/hitl/{fake_uuid}/resume"),
            Some(json!({ "approved": true })),
        ),
    ];
    for (method, path, body) in human_only_routes {
        let (s, resp) = bearer_call(&router, method, &path, &full_secret, body).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "{method} {path} must be 403 for Bearer tokens, got {s}: {resp}"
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
    let env = composite_app(|cfg| {
        cfg.allowed_hosts = vec!["testlab.example.com".into()];
        cfg.public_origin = Some("https://testlab.example.com".into());
    })
    .await;
    let router = env.app.router;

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
    let env = composite_app(|c| {
        c.public_origin = None;
        c.allowed_hosts = vec![];
    })
    .await;
    let router = env.app.router;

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

    let env = composite_app(|_| {}).await;
    let router = env.app.router.clone();
    let state = &env.app.state;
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
        iso_boot: false,
        attached_media: Vec::new(),
        hardware: None,
        visibility: lab_core::MachineVisibility::Private,
        group_id: None,
        group_name: None,
        tags: Vec::new(),
        shares: Vec::new(),
        can_control: true,
    };
    db::insert_machine(&state.db, &imported_machine)
        .await
        .unwrap();
    let imported_job = Job {
        id: Uuid::new_v4(),
        kind: JobKind::StopMachine,
        state: JobState::Succeeded,
        machine_id: Some(imported_id),
        machine_name: None,
        machine_imported: None,
        user_id: Some(alice.id),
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
        user_id: Some(bob.id),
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

#[tokio::test]
async fn bearer_jobs_list_paginates_prefix_scoped_and_excludes_imported_in_sql() {
    use lab_core::{Job, JobKind, JobState, MachineState, OsFamily, ProviderKind};

    let env = composite_app(|_| {}).await;
    let state = &env.app.state;
    let router = &env.app.router;

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice")
        .await
        .expect("seed alice");
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob")
        .await
        .expect("seed bob");
    let (_, scoped_secret) = db::create_token(
        &state.db,
        alice.id,
        "ai-reader",
        &[TokenScope::Read],
        Some("ai-"),
        None,
    )
    .await
    .expect("create prefix-scoped token");

    let base_time = db::now();
    let seed_machine = |name: &'static str, owner_id: Uuid, imported: bool| {
        let pool = state.db.clone();
        async move {
            let id = Uuid::new_v4();
            let m = lab_core::Machine {
                id,
                name: name.into(),
                owner_id,
                owner_login: if owner_id == alice.id {
                    ALICE.into()
                } else {
                    BOB.into()
                },
                os: OsFamily::Linux,
                os_variant: "ubuntu-24.04-server".into(),
                provider: ProviderKind::Libvirt,
                node_id: db::LOCAL_NODE_ID.into(),
                node_name: "Local host".into(),
                backend_ref: format!("ref-{name}"),
                state: MachineState::Running,
                resources: Resources {
                    vcpus: 2,
                    memory_mib: 2048,
                    disk_gib: 20,
                },
                packs: Vec::new(),
                ip_address: None,
                notes: String::new(),
                shared: true,
                imported,
                created_at: base_time,
                expires_at: None,
                keep_running: false,
                last_activity_at: None,
                idle_stop_at: None,
                idle_stopped_hours: None,
                state_changed_at: base_time,
                disk_used_gib: None,
                archive: None,
                network_condition: lab_core::NetworkCondition::default(),
                network_error: None,
                stats: None,
                active_consoles: Vec::new(),
                forked_from_machine_id: None,
                forked_from_machine_name: None,
                forked_from_snapshot: None,
                iso_boot: false,
                attached_media: Vec::new(),
                hardware: None,
                visibility: lab_core::MachineVisibility::Everyone,
                group_id: None,
                group_name: None,
                tags: Vec::new(),
                shares: Vec::new(),
                can_control: true,
            };
            db::insert_machine(&pool, &m).await.unwrap();
            id
        }
    };

    let ai_1 = seed_machine("ai-one", alice.id, false).await;
    let ai_2 = seed_machine("ai-two", bob.id, false).await;
    let ai_deleted = seed_machine("ai-deleted", alice.id, false).await;
    let ai_imported = seed_machine("ai-imported", alice.id, true).await;
    let prod_1 = seed_machine("prod-one", alice.id, false).await;
    let prod_2 = seed_machine("prod-two", alice.id, false).await;

    let seed_job = |machine_id: Option<Uuid>, user_id: Uuid, offset_secs: i64| {
        let pool = state.db.clone();
        async move {
            let ts = base_time + time::Duration::seconds(offset_secs);
            let job = Job {
                id: Uuid::new_v4(),
                kind: JobKind::StopMachine,
                state: JobState::Succeeded,
                machine_id,
                machine_name: None,
                machine_imported: None,
                user_id: Some(user_id),
                message: format!("job-{offset_secs}"),
                progress: Some(1.0),
                eta_seconds: None,
                steps: vec![],
                step_index: None,
                step_count: None,
                step_label: None,
                error: None,
                created_at: ts,
                updated_at: ts,
            };
            db::insert_job(&pool, &job).await.unwrap();
            job.id
        }
    };

    // Older matching jobs (timestamps 1..=4).
    let match_1 = seed_job(Some(ai_1), alice.id, 1).await;
    let match_2 = seed_job(Some(ai_2), bob.id, 2).await;
    let match_3 = seed_job(Some(ai_deleted), alice.id, 3).await;
    let match_4 = seed_job(Some(ai_1), alice.id, 4).await;

    // Delete `ai-deleted` AFTER inserting its job so the deleted-machine snapshot branch is tested.
    db::delete_machine(&state.db, ai_deleted).await.unwrap();

    // Newer non-matching jobs (timestamps 10..=15) that would starve naive post-LIMIT filtering!
    let _ = seed_job(Some(prod_1), alice.id, 10).await;
    let _ = seed_job(Some(prod_2), alice.id, 11).await;
    let _ = seed_job(Some(ai_imported), alice.id, 12).await;
    let _ = seed_job(None, alice.id, 13).await;
    let _ = seed_job(Some(prod_1), bob.id, 14).await;

    // Page 1 (limit=2, offset=0): must return the 2 newest matching jobs (match_4, match_3).
    let (s, page1) = bearer_call(
        router,
        "GET",
        "/api/jobs?limit=2&offset=0",
        &scoped_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page1}");
    let ids1: Vec<Uuid> = page1
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids1, vec![match_4, match_3]);

    // Page 2 (limit=2, offset=2): must return the remaining 2 matching jobs (match_2, match_1).
    let (s, page2) = bearer_call(
        router,
        "GET",
        "/api/jobs?limit=2&offset=2",
        &scoped_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page2}");
    let ids2: Vec<Uuid> = page2
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["id"].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids2, vec![match_2, match_1]);

    // Page 3 (limit=2, offset=4): exhausted -> empty.
    let (s, page3) = bearer_call(
        router,
        "GET",
        "/api/jobs?limit=2&offset=4",
        &scoped_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{page3}");
    assert_eq!(page3.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn bearer_token_rename_enforces_scope_and_machine_prefix() {
    let env = composite_app(|_| {}).await;
    let router = &env.app.router;
    let state = &env.app.state;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();

    let (_, admin_vm_secret) = db::create_token(
        &state.db,
        alice.id,
        "all-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, prefixed_vm_secret) = db::create_token(
        &state.db,
        alice.id,
        "ai-vm",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, read_only_secret) = db::create_token(
        &state.db,
        alice.id,
        "ai-read",
        &[TokenScope::Read],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    // Create one in-prefix and one out-of-prefix machine and wait for both to finish setup.
    let (s, ai_created) = bearer_call(
        router,
        "POST",
        "/api/machines",
        &admin_vm_secret,
        Some(linux("ai-rename-src")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{ai_created}");
    let ai_id = ai_created["machine"]["id"].as_str().unwrap().to_owned();
    let ai_job = ai_created["job"]["id"].as_str().unwrap().to_owned();
    wait_job(&env.app, &ai_job).await;

    let (s, prod_created) = bearer_call(
        router,
        "POST",
        "/api/machines",
        &admin_vm_secret,
        Some(linux("prod-rename-src")),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{prod_created}");
    let prod_id = prod_created["machine"]["id"].as_str().unwrap().to_owned();
    let prod_job = prod_created["job"]["id"].as_str().unwrap().to_owned();
    wait_job(&env.app, &prod_job).await;

    // 1. Read-only token cannot rename -> 403.
    let (s, v) = bearer_call(
        router,
        "PATCH",
        &format!("/api/machines/{ai_id}"),
        &read_only_secret,
        Some(json!({ "name": "ai-rename-denied" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 2. Prefixed token cannot rename an out-of-prefix machine -> 403.
    let (s, v) = bearer_call(
        router,
        "PATCH",
        &format!("/api/machines/{prod_id}"),
        &prefixed_vm_secret,
        Some(json!({ "name": "ai-hijack" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 3. Prefixed token cannot rename an in-prefix machine outside its prefix -> 403.
    let (s, v) = bearer_call(
        router,
        "PATCH",
        &format!("/api/machines/{ai_id}"),
        &prefixed_vm_secret,
        Some(json!({ "name": "prod-escaped" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 4. Prefixed lab:vm token CAN rename within its prefix -> 200.
    let (s, v) = bearer_call(
        router,
        "PATCH",
        &format!("/api/machines/{ai_id}"),
        &prefixed_vm_secret,
        Some(json!({ "name": "ai-rename-dst" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["name"], "ai-rename-dst");
}

#[tokio::test]
async fn bearer_token_delete_image_enforces_custom_only_scope_and_prefix() {
    use lab_core::{
        CustomImageInfo, Image, ImageKind, ImageState, Machine, OsFamily, ProviderKind,
    };
    use labd::catalog::Catalog;
    use labd::images::ImageLibrary;
    use labd::images::store::{self, GuestRecord, ImageRecord};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    let env = composite_test_app(Arc::new(lib), move |c| {
        c.data_dir = data;
    })
    .await;
    let router = &env.app.router;
    let state = &env.app.state;

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob").await.unwrap();

    let (_, alice_all_secret) = db::create_token(
        &state.db,
        alice.id,
        "alice-all",
        TokenScope::ALL,
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, alice_prefixed_vm) = db::create_token(
        &state.db,
        alice.id,
        "alice-ai-vm",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, alice_read_only) = db::create_token(
        &state.db,
        alice.id,
        "alice-read",
        &[TokenScope::Read],
        Some("ai-"),
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    let (_, bob_vm) = db::create_token(
        &state.db,
        bob.id,
        "bob-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();

    let golden_dir = dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();

    let insert_img = |name: &str, custom: Option<CustomImageInfo>| {
        let id = Uuid::new_v4();
        let path = golden_dir.join(format!("{id}.qcow2"));
        std::fs::write(&path, b"img").unwrap();
        let rec = ImageRecord {
            image: Image {
                id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: name.into(),
                path: path.to_string_lossy().into(),
                state: ImageState::Ready,
                size_bytes: Some(3),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        };
        (id, rec)
    };

    let custom_info = |owner: &lab_core::User, src: &str| CustomImageInfo {
        description: String::new(),
        os: OsFamily::Linux,
        created_by: owner.id,
        created_by_login: owner.login.clone(),
        source_machine_id: Uuid::new_v4(),
        source_machine_name: src.into(),
        disk_gib: 24,
        boot_mode: lab_core::BaseImageBootMode::Generalized,
        hardware: None,
    };

    let (catalog_id, catalog_rec) = insert_img("ubuntu-24.04-server", None);
    let (unprefixed_id, unprefixed_rec) =
        insert_img("shared-base", Some(custom_info(&alice, "prod-src")));
    let (prefixed_id, prefixed_rec) =
        insert_img("ai-custom-base", Some(custom_info(&alice, "ai-src")));
    let (in_use_id, in_use_rec) =
        insert_img("ai-in-use-base", Some(custom_info(&alice, "ai-src2")));

    for rec in [catalog_rec, unprefixed_rec, prefixed_rec, in_use_rec] {
        store::insert_image(&state.db, &rec).await.unwrap();
    }

    // Attach a machine guest record to `in_use_id` so it is actively referenced.
    let m_id = Uuid::new_v4();
    db::insert_machine(
        &state.db,
        &Machine {
            id: m_id,
            name: "ai-clone-child".into(),
            owner_id: alice.id,
            owner_login: alice.login.clone(),
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: ProviderKind::Libvirt,
            node_id: "local".into(),
            node_name: "local".into(),
            backend_ref: format!("tl-alice-clone-{}", &m_id.simple().to_string()[..8]),
            state: MachineState::Stopped,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: false,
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
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            visibility: lab_core::MachineVisibility::Private,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        },
    )
    .await
    .unwrap();
    store::insert_guest(
        &state.db,
        &state.secrets,
        &GuestRecord {
            machine_id: m_id,
            image_id: Some(in_use_id),
            hostname: "ai-clone-child".into(),
            username: "testlab".into(),
            password: "pw".into(),
            seed_path: None,
        },
    )
    .await
    .unwrap();

    // 1. Catalog image is ALWAYS 403 for Bearer tokens, even admin token with ALL scopes.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{catalog_id}"),
        &alice_all_secret,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 2. PATCH /api/images/{id} remains hard-blocked for Bearer tokens.
    let (s, v) = bearer_call(
        router,
        "PATCH",
        &format!("/api/images/{prefixed_id}"),
        &alice_all_secret,
        Some(json!({ "name": "ai-renamed" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 3. Read-only token cannot delete even a matching custom image -> 403.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{prefixed_id}"),
        &alice_read_only,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 4. Prefixed token cannot delete an unprefixed custom image -> 403.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{unprefixed_id}"),
        &alice_prefixed_vm,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 5. Non-admin member token cannot delete another user's custom image -> 403.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{prefixed_id}"),
        &bob_vm,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // 6. Custom image still referenced by a machine -> 409 Conflict.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{in_use_id}"),
        &alice_prefixed_vm,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // 7. Prefixed lab:vm token CAN delete a matching unused custom image -> 204 + audit entry.
    let (s, v) = bearer_call(
        router,
        "DELETE",
        &format!("/api/images/{prefixed_id}"),
        &alice_prefixed_vm,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    assert!(
        store::get_image(&state.db, prefixed_id)
            .await
            .unwrap()
            .is_none()
    );

    let audit_rows = db::list_audit(&state.db, None, 20).await.unwrap();
    let del_audit = audit_rows
        .iter()
        .find(|e| {
            e.action == "image.delete" && e.target_id.as_deref() == Some(&prefixed_id.to_string())
        })
        .expect("image.delete audit entry");
    assert_eq!(del_audit.detail["auth_method"], "api_token");
    assert_eq!(del_audit.detail["token_name"], "alice-ai-vm");
}
