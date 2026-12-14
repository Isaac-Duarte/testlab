//! Tests for API token CRUD, scopes, server-enforced `machine_prefix`, hard-blocked admin
//! routes, HTTP hardening (`Host`, `Origin`, `Sec-Fetch-Site`, security headers), and rate limits.

use axum::http::header;
use lab_core::{Event, Job, JobKind, JobState, TokenScope};

use super::*;
use labd::config::Config;

async fn composite_app(tweak: impl FnOnce(&mut Config)) -> CompositeTestApp {
    composite_test_app(Arc::new(FakeImages), tweak).await
}

async fn mint_tok(
    db: &db::Db,
    user_id: Uuid,
    name: &str,
    scopes: &[TokenScope],
    prefix: Option<&str>,
) -> String {
    db::create_token(
        db,
        user_id,
        name,
        scopes,
        prefix,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap()
    .1
}

async fn bearer_create_linux(
    app: &TestApp,
    secret: &str,
    name: &str,
    wait: bool,
) -> (String, String) {
    let (s, v) = bearer_call(
        &app.router,
        "POST",
        "/api/machines",
        secret,
        Some(linux(name)),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["machine"]["id"].as_str().unwrap().to_owned();
    let job_id = v["job"]["id"].as_str().unwrap().to_owned();
    if wait {
        wait_job(app, &job_id).await;
    }
    (id, job_id)
}

#[tokio::test]
async fn token_crud_and_audit_log() {
    let app = test_app().await;

    let (s, created) = post(
        &app,
        "/api/tokens",
        ALICE,
        json!({ "name": "work-claude", "scopes": ["lab:read", "lab:vm"], "machine_prefix": "ai-", "expires_in_days": 30 }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    assert!(created["secret"].as_str().unwrap().starts_with("lab_"));
    let token_id = created["token"]["id"].as_str().unwrap();
    assert_eq!(created["token"]["name"], "work-claude");
    assert_eq!(created["token"]["machine_prefix"], "ai-");

    let list = get_ok(&app, "/api/tokens", ALICE).await;
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert!(arr[0].get("secret").is_none());
    assert!(arr[0]["revoked_at"].is_null());

    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/tokens/{token_id}"),
            Some(ALICE),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    let actions = audit_actions(&app).await;
    assert!(actions.iter().any(|a| a == "token.create"), "{actions:?}");
    assert!(actions.iter().any(|a| a == "token.revoke"), "{actions:?}");
}

#[tokio::test]
async fn bearer_token_enforces_scopes_prefix_and_hard_blocks() {
    let env = composite_app(|_| {}).await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob").await.unwrap();

    let all_secret = mint_tok(
        &state.db,
        alice.id,
        "unprefixed-vm",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        None,
    )
    .await;
    let (prod_id, prod_job_id) =
        bearer_create_linux(&env.app, &all_secret, "prod-box", false).await;

    // Insert an imported machine row to verify API tokens never see it in GET /api/machines.
    let mut imported_machine =
        sample_machine(alice.id, &alice.login, db::LOCAL_NODE_ID, "ai-imported-box");
    imported_machine.os_variant = "ubuntu-24.04-server".into();
    imported_machine.node_name = "Local host".into();
    imported_machine.backend_ref = "preexisting-domain".into();
    imported_machine.state = MachineState::Stopped;
    imported_machine.imported = true;
    db::insert_machine(&state.db, &imported_machine)
        .await
        .unwrap();

    let prefixed_secret = mint_tok(
        &state.db,
        alice.id,
        "ai-scoped",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;

    // Creating outside prefix is refused; creating inside prefix succeeds.
    assert_eq!(
        bearer_call(
            &router,
            "POST",
            "/api/machines",
            &prefixed_secret,
            Some(linux("other-box"))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (ai_id, _) = bearer_create_linux(&env.app, &prefixed_secret, "ai-test-1", false).await;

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

    // Direct access to out-of-prefix machine & its jobs is refused with 403.
    for (method, path) in [
        ("GET", format!("/api/machines/{prod_id}")),
        ("GET", format!("/api/jobs/{prod_job_id}")),
        ("GET", format!("/api/jobs/{prod_job_id}/log")),
        ("POST", format!("/api/jobs/{prod_job_id}/cancel")),
        ("GET", format!("/api/machines/{prod_id}/jobs")),
    ] {
        assert_eq!(
            bearer_call(&router, method, &path, &prefixed_secret, None)
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{method} {path}"
        );
    }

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

    let (s, job_list) = bearer_call(&router, "GET", "/api/jobs", &prefixed_secret, None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !job_list
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["id"] == prod_job_id.as_str())
    );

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

    // Hard-blocked human-only routes are ALWAYS 403 even for an admin's full-scope Bearer token.
    let full_secret = mint_tok(
        &state.db,
        alice.id,
        "admin-all-scopes",
        TokenScope::ALL,
        None,
    )
    .await;
    let fake_uuid = Uuid::new_v4();
    let human_only_routes: Vec<(&str, String, Option<Value>)> = vec![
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
        ("GET", "/api/images/backups".into(), None),
        (
            "POST",
            "/api/images/download".into(),
            Some(json!({ "catalog_id": "ubuntu-24.04-server" })),
        ),
        (
            "POST",
            "/api/images/uploads".into(),
            Some(
                json!({ "catalog_id": "ubuntu-24.04-server", "filename": "u.iso", "size_bytes": 1024 }),
            ),
        ),
        (
            "POST",
            "/api/packs/uploads".into(),
            Some(
                json!({ "pack_id": fake_uuid, "os": "linux", "filename": "a.sh", "size_bytes": 16 }),
            ),
        ),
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
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {path}: {resp}");
    }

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

    // 1. Disallowed Host -> 403; 2. Allowed Host -> 200 + security headers.
    let req = Request::get("/api/health")
        .header(header::HOST, "evil.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let req = Request::get("/api/health")
        .header(header::HOST, "testlab.example.com")
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(resp.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");

    // 3. Wrong Origin -> 403; 4. Cross-site mutating request without Bearer -> 403.
    let req = Request::get("/api/me")
        .header(header::HOST, "testlab.example.com")
        .header(header::ORIGIN, "https://attacker.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let req = Request::post("/api/machines")
        .header(header::HOST, "testlab.example.com")
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // 5. Auth failure rate limit: 10 failures -> 11th gets 429 with Retry-After.
    for port in 50000..50011u16 {
        let mut req = Request::get("/api/me")
            .header(header::HOST, "testlab.example.com")
            .header("x-forwarded-for", "203.0.113.42")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                port,
            ))));
        let resp = router.clone().oneshot(req).await.unwrap();
        if port < 50010 {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        } else {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
        }
    }
}

#[tokio::test]
async fn hardening_fails_closed_when_origin_present_without_expected_origin() {
    let env = composite_app(|c| {
        c.public_origin = None;
        c.allowed_hosts = vec![];
    })
    .await;
    let req = Request::get("/api/me")
        .header(header::ORIGIN, "https://attacker.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        env.app.router.oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn deleted_machine_job_isolation_and_sse_event_filtering() {
    let env = composite_app(|_| {}).await;
    let router = env.app.router.clone();
    let state = &env.app.state;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob").await.unwrap();

    let all_secret = mint_tok(
        &state.db,
        alice.id,
        "unprefixed",
        &[TokenScope::Read, TokenScope::Vm],
        None,
    )
    .await;
    let prefixed_secret = mint_tok(
        &state.db,
        alice.id,
        "ai-only",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;

    let (prod_id_s, prod_job_id) =
        bearer_create_linux(&env.app, &all_secret, "prod-box", true).await;
    let (mine_id_s, mine_job_id) =
        bearer_create_linux(&env.app, &prefixed_secret, "ai-mine", true).await;
    let prod_id: Uuid = prod_id_s.parse().unwrap();
    let mine_id: Uuid = mine_id_s.parse().unwrap();

    let mut imported_machine =
        sample_machine(alice.id, &alice.login, db::LOCAL_NODE_ID, "ai-imported");
    imported_machine.backend_ref = "imported-dom".into();
    imported_machine.state = MachineState::Stopped;
    imported_machine.imported = true;
    let imported_id = imported_machine.id;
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

    let mut bob_machine = sample_machine(bob.id, &bob.login, db::LOCAL_NODE_ID, "ai-bob");
    bob_machine.backend_ref = "bob-dom".into();
    bob_machine.state = MachineState::Stopped;
    let bob_machine_id = bob_machine.id;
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
    for id in [prod_id, mine_id, imported_id, bob_machine_id] {
        db::delete_machine(&state.db, id).await.unwrap();
    }

    // 1-4. Deleted machine job isolation.
    for (job_id, tok, expected) in [
        (
            prod_job_id.as_str(),
            &prefixed_secret,
            StatusCode::FORBIDDEN,
        ),
        (
            &imported_job.id.to_string(),
            &prefixed_secret,
            StatusCode::FORBIDDEN,
        ),
        (
            &imported_job.id.to_string(),
            &all_secret,
            StatusCode::FORBIDDEN,
        ),
        (
            &bob_job.id.to_string(),
            &prefixed_secret,
            StatusCode::FORBIDDEN,
        ),
        (mine_job_id.as_str(), &prefixed_secret, StatusCode::OK),
    ] {
        assert_eq!(
            bearer_call(&router, "GET", &format!("/api/jobs/{job_id}"), tok, None)
                .await
                .0,
            expected
        );
    }

    // 5. SSE `/api/events` filters Event::Job and Event::MachineDeleted by token visibility & prefix.
    let sse_resp = router
        .clone()
        .oneshot(
            Request::get("/api/events")
                .header(header::AUTHORIZATION, format!("Bearer {prefixed_secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let prod_job = db::get_job(&state.db, prod_job_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    let mine_job = db::get_job(&state.db, mine_job_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    state.events.send(Event::Job(prod_job.clone()));
    state.events.send(Event::Job(imported_job.clone()));
    state.events.send(Event::Job(mine_job.clone()));
    state.events.send_machine_deleted(&prod_machine);
    state.events.send_machine_deleted(&imported_machine);
    state.events.send_machine_deleted(&mine_machine);
    state.events.send(Event::Resync);

    let mut body_stream = sse_resp.into_body().into_data_stream();
    let mut received: Vec<Event> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline
        && !received.iter().any(|e| matches!(e, Event::Resync))
    {
        let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_millis(500), body_stream.next()).await
        else {
            break;
        };
        for raw in String::from_utf8_lossy(&chunk)
            .split('\n')
            .filter_map(|l| l.strip_prefix("data: "))
        {
            if let Ok(ev) = serde_json::from_str::<Event>(raw.trim()) {
                let done = matches!(ev, Event::Resync);
                received.push(ev);
                if done {
                    break;
                }
            }
        }
    }

    assert!(
        received
            .iter()
            .any(|e| matches!(e, Event::Job(j) if j.id == mine_job.id)),
        "{received:?}"
    );
    assert!(
        received
            .iter()
            .any(|e| matches!(e, Event::MachineDeleted { id } if *id == mine_id)),
        "{received:?}"
    );
    assert!(
        !received
            .iter()
            .any(|e| matches!(e, Event::Job(j) if j.id == prod_job.id || j.id == imported_job.id)),
        "{received:?}"
    );
    assert!(
        !received.iter().any(
            |e| matches!(e, Event::MachineDeleted { id } if *id == prod_id || *id == imported_id)
        ),
        "{received:?}"
    );
}

#[tokio::test]
async fn bearer_jobs_list_paginates_prefix_scoped_and_excludes_imported_in_sql() {
    let env = composite_app(|_| {}).await;
    let state = &env.app.state;
    let router = &env.app.router;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob").await.unwrap();
    let scoped_secret = mint_tok(
        &state.db,
        alice.id,
        "ai-reader",
        &[TokenScope::Read],
        Some("ai-"),
    )
    .await;

    let base_time = db::now();
    let seed_machine = |name: &'static str, owner_id: Uuid, imported: bool| {
        let pool = state.db.clone();
        async move {
            let login = if owner_id == alice.id { ALICE } else { BOB };
            let mut m = sample_machine(owner_id, login, db::LOCAL_NODE_ID, name);
            m.backend_ref = format!("ref-{name}");
            m.shared = true;
            m.visibility = lab_core::MachineVisibility::Everyone;
            m.imported = imported;
            m.created_at = base_time;
            m.state_changed_at = base_time;
            db::insert_machine(&pool, &m).await.unwrap();
            m.id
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

    let match_1 = seed_job(Some(ai_1), alice.id, 1).await;
    let match_2 = seed_job(Some(ai_2), bob.id, 2).await;
    let match_3 = seed_job(Some(ai_deleted), alice.id, 3).await;
    let match_4 = seed_job(Some(ai_1), alice.id, 4).await;
    db::delete_machine(&state.db, ai_deleted).await.unwrap();
    for (mid, uid, off) in [
        (Some(prod_1), alice.id, 10),
        (Some(prod_2), alice.id, 11),
        (Some(ai_imported), alice.id, 12),
        (None, alice.id, 13),
        (Some(prod_1), bob.id, 14),
    ] {
        seed_job(mid, uid, off).await;
    }

    for (offset, expected) in [
        (0, vec![match_4, match_3]),
        (2, vec![match_2, match_1]),
        (4, vec![]),
    ] {
        let (s, page) = bearer_call(
            router,
            "GET",
            &format!("/api/jobs?limit=2&offset={offset}"),
            &scoped_secret,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{page}");
        let ids: Vec<Uuid> = page
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["id"].as_str().unwrap().parse().unwrap())
            .collect();
        assert_eq!(ids, expected);
    }
}

#[tokio::test]
async fn bearer_token_rename_enforces_scope_and_machine_prefix() {
    let env = composite_app(|_| {}).await;
    let router = &env.app.router;
    let state = &env.app.state;
    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();

    let admin_vm_secret = mint_tok(
        &state.db,
        alice.id,
        "all-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
    )
    .await;
    let prefixed_vm_secret = mint_tok(
        &state.db,
        alice.id,
        "ai-vm",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;
    let read_only_secret = mint_tok(
        &state.db,
        alice.id,
        "ai-read",
        &[TokenScope::Read],
        Some("ai-"),
    )
    .await;

    let (ai_id, _) = bearer_create_linux(&env.app, &admin_vm_secret, "ai-rename-src", true).await;
    let (prod_id, _) =
        bearer_create_linux(&env.app, &admin_vm_secret, "prod-rename-src", true).await;

    for (id, tok, new_name) in [
        (&ai_id, &read_only_secret, "ai-rename-denied"),
        (&prod_id, &prefixed_vm_secret, "ai-hijack"),
        (&ai_id, &prefixed_vm_secret, "prod-escaped"),
    ] {
        assert_eq!(
            bearer_call(
                router,
                "PATCH",
                &format!("/api/machines/{id}"),
                tok,
                Some(json!({ "name": new_name }))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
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
    use lab_core::{CustomImageInfo, Image, ImageKind, ImageState, OsFamily};
    use labd::catalog::Catalog;
    use labd::images::ImageLibrary;
    use labd::images::store::{self, GuestRecord, ImageRecord};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    let env = composite_test_app(Arc::new(lib), move |c| c.data_dir = data).await;
    let router = &env.app.router;
    let state = &env.app.state;

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (bob, _) = db::upsert_user(&state.db, BOB, "Bob").await.unwrap();
    let alice_all_secret = mint_tok(&state.db, alice.id, "alice-all", TokenScope::ALL, None).await;
    let alice_prefixed_vm = mint_tok(
        &state.db,
        alice.id,
        "alice-ai-vm",
        &[TokenScope::Read, TokenScope::Vm],
        Some("ai-"),
    )
    .await;
    let alice_read_only = mint_tok(
        &state.db,
        alice.id,
        "alice-read",
        &[TokenScope::Read],
        Some("ai-"),
    )
    .await;
    let bob_vm = mint_tok(
        &state.db,
        bob.id,
        "bob-vm",
        &[TokenScope::Read, TokenScope::Vm],
        None,
    )
    .await;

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

    let mut child = sample_machine(alice.id, &alice.login, db::LOCAL_NODE_ID, "ai-clone-child");
    child.state = MachineState::Stopped;
    let m_id = child.id;
    db::insert_machine(&state.db, &child).await.unwrap();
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

    for (method, id, tok, body, expected) in [
        (
            "DELETE",
            catalog_id,
            &alice_all_secret,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "PATCH",
            prefixed_id,
            &alice_all_secret,
            Some(json!({ "name": "ai-renamed" })),
            StatusCode::FORBIDDEN,
        ),
        (
            "DELETE",
            prefixed_id,
            &alice_read_only,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "DELETE",
            unprefixed_id,
            &alice_prefixed_vm,
            None,
            StatusCode::FORBIDDEN,
        ),
        ("DELETE", prefixed_id, &bob_vm, None, StatusCode::FORBIDDEN),
        (
            "DELETE",
            in_use_id,
            &alice_prefixed_vm,
            None,
            StatusCode::CONFLICT,
        ),
        (
            "DELETE",
            prefixed_id,
            &alice_prefixed_vm,
            None,
            StatusCode::NO_CONTENT,
        ),
    ] {
        let (s, v) = bearer_call(router, method, &format!("/api/images/{id}"), tok, body).await;
        assert_eq!(s, expected, "{method} /api/images/{id}: {v}");
    }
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
