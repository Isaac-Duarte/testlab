//! End-to-end PostgreSQL 17 integration tests for Global Packs & Shareable User Packs,
//! Pack Profiles, and Runbooks with Role, Group, and Direct User selection.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{
    OsFamily, PackManifest, PackSource, ResourceScope, ResourceVisibility, Role, TokenScope,
};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use labd::auth::CompositeAuth;
use labd::capacity::FixedProbe;
use labd::config::Config;
use labd::db;
use labd::images::FakeImages;
use labd::packs::store;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::test_support::{FakeProvider, TestApp, roomy_host, test_app, wait_job_db};
use labd::{AppState, Deps};

const ADMIN: &str = "admin@example.com";
const OPERATOR: &str = "operator@example.com";
const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@example.com";
const CAROL: &str = "carol@example.com";
const VIEWER: &str = "viewer@example.com";

async fn call_as(
    app: &TestApp,
    method: &str,
    uri: &str,
    user: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-test-user", user);
    let req = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
        .await
        .unwrap();
    let val = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw).unwrap_or(Value::Null)
    };
    (status, val)
}

async fn bearer_call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
        .await
        .unwrap();
    let val = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw).unwrap_or(Value::Null)
    };
    (status, val)
}

async fn seed_user(app: &TestApp, login: &str, role: Role) -> Uuid {
    let (status, me) = call_as(app, "GET", "/api/me", login, None).await;
    assert_eq!(status, StatusCode::OK, "seed_user {login}: {me}");
    let id: Uuid = me["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE users SET role = $1 WHERE id = $2")
        .bind(role.as_str())
        .bind(id)
        .execute(&app.state.db)
        .await
        .unwrap();
    id
}

async fn seed_group(app: &TestApp, slug: &str, name: &str, member_ids: &[Uuid]) -> Uuid {
    let gid = Uuid::new_v4();
    let ts = db::now();
    sqlx::query(
        "INSERT INTO groups (id, slug, name, description, created_at, updated_at)
         VALUES ($1, $2, $3, '', $4, $4)",
    )
    .bind(gid)
    .bind(slug)
    .bind(name)
    .bind(ts)
    .execute(&app.state.db)
    .await
    .unwrap();
    for &uid in member_ids {
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id, group_role, added_at)
             VALUES ($1, $2, 'member', $3)",
        )
        .bind(gid)
        .bind(uid)
        .bind(ts)
        .execute(&app.state.db)
        .await
        .unwrap();
    }
    gid
}

fn sample_pack_manifest(slug: &str, name: &str, labels: &[&str]) -> Value {
    json!({
        "schema_version": 1,
        "slug": slug,
        "name": name,
        "description": "Scoped test pack",
        "version": "1.0.0",
        "category": "app",
        "required_node_labels": labels,
        "params": [
            {
                "key": "public_tag",
                "label": "Public Tag",
                "kind": "string",
                "required": false,
                "member_visible": true
            },
            {
                "key": "hidden_endpoint",
                "label": "Hidden Endpoint",
                "kind": "string",
                "required": true,
                "member_visible": false
            },
            {
                "key": "api_secret",
                "label": "API Secret",
                "kind": "secret",
                "required": true
            }
        ],
        "os": {
            "linux": {
                "mode": "automatic",
                "install": {
                    "shell": "bash",
                    "script": "echo TOP_SECRET_INSTALL_BODY"
                },
                "health_check": {
                    "shell": "bash",
                    "script": "echo '{\"healthy\": true, \"summary\": \"ok\"}'"
                }
            }
        }
    })
}

fn sample_runbook_manifest(slug: &str, name: &str) -> Value {
    json!({
        "schema_version": 1,
        "slug": slug,
        "name": name,
        "description": "Scoped test runbook",
        "category": "diagnostics",
        "os": {
            "linux": {
                "shell": "bash",
                "script": "echo TOP_SECRET_RUNBOOK_BODY"
            }
        }
    })
}

async fn create_running_machine(app: &TestApp, owner: &str, name: &str) -> Uuid {
    let (status, resp) = call_as(
        app,
        "POST",
        "/api/machines",
        owner,
        Some(json!({
            "name": name,
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false,
            "visibility": "everyone"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "create machine: {resp}");
    let mid: Uuid = resp["machine"]["id"].as_str().unwrap().parse().unwrap();
    let job_id: Uuid = resp["job"]["id"].as_str().unwrap().parse().unwrap();
    wait_job_db(&app.state.db, job_id, Duration::from_secs(10)).await;
    mid
}

#[tokio::test]
async fn global_and_user_packs_profiles_and_runbooks_scoping_end_to_end() {
    let app = test_app().await;

    // Seed all 4 roles: Admin, Operator, Members (Alice, Bob, Carol), Viewer.
    let _admin_id = seed_user(&app, ADMIN, Role::Admin).await;
    let _op_id = seed_user(&app, OPERATOR, Role::Operator).await;
    let alice_id = seed_user(&app, ALICE, Role::Member).await;
    let bob_id = seed_user(&app, BOB, Role::Member).await;
    let carol_id = seed_user(&app, CAROL, Role::Member).await;
    let viewer_id = seed_user(&app, VIEWER, Role::Viewer).await;

    let sec_group = seed_group(&app, "sec-eng", "Security Engineering", &[alice_id]).await;
    let qa_group = seed_group(&app, "qa", "QA Team", &[bob_id, viewer_id]).await;

    // ------------------------------------------------------------------
    // 1. Global pack authored by Operator, scoped to Member + sec_group
    // ------------------------------------------------------------------
    let (st, global_pack) = call_as(
        &app,
        "POST",
        "/api/packs",
        OPERATOR,
        Some(json!({
            "manifest": sample_pack_manifest("edr-agent", "EDR Agent", &["gpu", "nvme"]),
            "scope": "global",
            "visibility": "scoped",
            "allowed_roles": ["member"],
            "allowed_group_ids": [sec_group]
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "operator create global pack: {global_pack}"
    );
    assert_eq!(global_pack["scope"], "global");
    assert_eq!(global_pack["visibility"], "scoped");
    assert_eq!(global_pack["can_edit"], true);
    assert_eq!(global_pack["required_node_labels"], json!(["gpu", "nvme"]));
    let global_pack_id: Uuid = global_pack["id"].as_str().unwrap().parse().unwrap();

    // Validation: scoped with no roles/groups/users -> 400; nonexistent group -> 400.
    let (st, bad_scoped) = call_as(
        &app,
        "POST",
        "/api/packs",
        OPERATOR,
        Some(json!({
            "manifest": sample_pack_manifest("bad-scoped", "Bad Scoped", &[]),
            "visibility": "scoped"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "empty scoped: {bad_scoped}");

    let (st, bad_fk) = call_as(
        &app,
        "POST",
        "/api/packs",
        OPERATOR,
        Some(json!({
            "manifest": sample_pack_manifest("bad-fk", "Bad FK", &[]),
            "visibility": "scoped",
            "allowed_group_ids": [Uuid::new_v4()]
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "nonexistent group FK: {bad_fk}"
    );

    // Matching member (Alice: Member in sec_group) sees the global pack, with scripts stripped.
    let (st, list_alice) = call_as(&app, "GET", "/api/packs", ALICE, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        list_alice
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == global_pack_id.to_string()),
        "Alice should see global pack: {list_alice}"
    );
    let (st, alice_pack) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{global_pack_id}"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(alice_pack["can_edit"], false);
    assert_eq!(
        alice_pack["manifest"]["os"]["linux"]["install"]["script"],
        ""
    );

    // Non-matching member (Bob: Member in qa_group, not sec_group) does NOT see the pack (filtered + 404).
    let (st, list_bob) = call_as(&app, "GET", "/api/packs", BOB, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        !list_bob
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == global_pack_id.to_string()),
        "Bob must NOT see global pack: {list_bob}"
    );
    let (st, _) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{global_pack_id}"),
        BOB,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Operator & Admin see full script body.
    let (st, op_pack) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{global_pack_id}"),
        OPERATOR,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(op_pack["can_edit"], true);
    assert_eq!(
        op_pack["manifest"]["os"]["linux"]["install"]["script"],
        "echo TOP_SECRET_INSTALL_BODY"
    );

    // ------------------------------------------------------------------
    // 2. User packs authored by Members: private default, duplicate slugs
    //    across owners, sharing, script redaction, Admin moderation delete
    // ------------------------------------------------------------------
    // Member cannot create global pack.
    let (st, err) = call_as(
        &app,
        "POST",
        "/api/packs",
        ALICE,
        Some(json!({
            "manifest": sample_pack_manifest("member-global", "Nope", &[]),
            "scope": "global"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "member global pack: {err}");

    // Alice creates a personal user pack (defaults to scope=user, visibility=private).
    let (st, alice_user_pack) = call_as(
        &app,
        "POST",
        "/api/packs",
        ALICE,
        Some(json!({
            "manifest": sample_pack_manifest("my-tool", "Alice Tool", &[])
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "alice user pack: {alice_user_pack}"
    );
    assert_eq!(alice_user_pack["scope"], "user");
    assert_eq!(alice_user_pack["visibility"], "private");
    assert_eq!(alice_user_pack["owner_id"], alice_id.to_string());
    assert_eq!(alice_user_pack["can_edit"], true);
    assert_eq!(
        alice_user_pack["manifest"]["os"]["linux"]["install"]["script"],
        "echo TOP_SECRET_INSTALL_BODY"
    );
    let alice_pack_id: Uuid = alice_user_pack["id"].as_str().unwrap().parse().unwrap();

    // Duplicate slug for same owner -> 409 Conflict.
    let (st, _) = call_as(
        &app,
        "POST",
        "/api/packs",
        ALICE,
        Some(json!({
            "manifest": sample_pack_manifest("my-tool", "Alice Dup", &[])
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // Same slug `"my-tool"` for a DIFFERENT owner (Bob) -> 201 Created!
    let (st, bob_user_pack) = call_as(
        &app,
        "POST",
        "/api/packs",
        BOB,
        Some(json!({
            "manifest": sample_pack_manifest("my-tool", "Bob Tool", &[])
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "bob same slug: {bob_user_pack}");
    let bob_pack_id: Uuid = bob_user_pack["id"].as_str().unwrap().parse().unwrap();

    // Private user pack is invisible to Bob and Operator (not Admin).
    let (st, _) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{alice_pack_id}"),
        BOB,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{alice_pack_id}"),
        OPERATOR,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Alice shares her pack directly with Carol (and qa_group via scoped visibility).
    let (st, shared_pack) = call_as(
        &app,
        "PATCH",
        &format!("/api/packs/{alice_pack_id}"),
        ALICE,
        Some(json!({
            "visibility": "scoped",
            "shared_user_ids": [carol_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "share user pack: {shared_pack}");
    assert_eq!(shared_pack["visibility"], "scoped");
    assert_eq!(shared_pack["shared_user_ids"], json!([carol_id]));

    // Carol can view the shared pack, but scripts are stripped and export/edit are 403.
    let (st, carol_view) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{alice_pack_id}"),
        CAROL,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(carol_view["can_edit"], false);
    assert_eq!(
        carol_view["manifest"]["os"]["linux"]["install"]["script"],
        ""
    );
    let (st, _) = call_as(
        &app,
        "GET",
        &format!("/api/packs/{alice_pack_id}/export"),
        CAROL,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = call_as(
        &app,
        "DELETE",
        &format!("/api/packs/{alice_pack_id}"),
        CAROL,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Admin can moderate/delete Bob's personal user pack.
    let (st, _) = call_as(
        &app,
        "DELETE",
        &format!("/api/packs/{bob_pack_id}"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    // ------------------------------------------------------------------
    // 3. User profile on Global pack: secret isolation & install
    // ------------------------------------------------------------------
    // First make global_pack visible to Carol as well (add carol_id as direct user).
    let (st, _) = call_as(
        &app,
        "PATCH",
        &format!("/api/packs/{global_pack_id}"),
        OPERATOR,
        Some(json!({
            "visibility": "scoped",
            "allowed_roles": ["member"],
            "allowed_group_ids": [sec_group],
            "shared_user_ids": [carol_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Alice creates a personal User profile on the Global pack and shares it with Carol.
    let (st, alice_prof) = call_as(
        &app,
        "POST",
        "/api/pack-profiles",
        ALICE,
        Some(json!({
            "pack_id": global_pack_id,
            "name": "Alice Lab Config",
            "params": {
                "public_tag": "blue-team",
                "hidden_endpoint": "https://internal-secret.corp"
            },
            "secrets": {
                "api_secret": "super-secret-value-123"
            },
            "visibility": "scoped",
            "shared_user_ids": [carol_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "alice profile: {alice_prof}");
    assert_eq!(alice_prof["scope"], "user");
    assert_eq!(alice_prof["owner_id"], alice_id.to_string());
    assert_eq!(alice_prof["can_edit"], true);
    assert_eq!(
        alice_prof["params"]["hidden_endpoint"],
        "https://internal-secret.corp"
    );
    let alice_prof_id: Uuid = alice_prof["id"].as_str().unwrap().parse().unwrap();

    // Owner (Alice) can reveal her own personal profile secret.
    let (st, rev) = call_as(
        &app,
        "POST",
        &format!("/api/pack-profiles/{alice_prof_id}/secrets/api_secret/reveal"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "owner reveal: {rev}");
    assert_eq!(rev["value"], "super-secret-value-123");

    // Recipient (Carol) sees profile with hidden_endpoint stripped and CANNOT reveal secret (403).
    let (st, carol_prof) = call_as(
        &app,
        "GET",
        &format!("/api/pack-profiles/{alice_prof_id}"),
        CAROL,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(carol_prof["can_edit"], false);
    assert_eq!(carol_prof["params"]["public_tag"], "blue-team");
    assert!(
        carol_prof["params"].get("hidden_endpoint").is_none(),
        "hidden_endpoint must be stripped for recipient: {carol_prof}"
    );
    let (st, _) = call_as(
        &app,
        "POST",
        &format!("/api/pack-profiles/{alice_prof_id}/secrets/api_secret/reveal"),
        CAROL,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Even Admin cannot reveal another user's personal profile secret (403)!
    let (st, _) = call_as(
        &app,
        "POST",
        &format!("/api/pack-profiles/{alice_prof_id}/secrets/api_secret/reveal"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Carol can install global_pack using Alice's shared profile on Carol's running machine.
    let carol_vm = create_running_machine(&app, CAROL, "carol-vm").await;
    let (st, install_job) = call_as(
        &app,
        "POST",
        &format!("/api/machines/{carol_vm}/packs/{global_pack_id}/install"),
        CAROL,
        Some(json!({ "profile_id": alice_prof_id })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::ACCEPTED,
        "carol install shared profile: {install_job}"
    );
    let install_job_id: Uuid = install_job["id"].as_str().unwrap().parse().unwrap();
    wait_job_db(&app.state.db, install_job_id, Duration::from_secs(10)).await;

    // Bob cannot install global_pack (not visible to Bob -> 404).
    let bob_vm = create_running_machine(&app, BOB, "bob-vm").await;
    let (st, _) = call_as(
        &app,
        "POST",
        &format!("/api/machines/{bob_vm}/packs/{global_pack_id}/install"),
        BOB,
        Some(json!({ "profile_id": alice_prof_id })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // ------------------------------------------------------------------
    // 4. Global + Shareable User Runbooks
    // ------------------------------------------------------------------
    let (st, global_rb) = call_as(
        &app,
        "POST",
        "/api/runbooks",
        OPERATOR,
        Some(json!({
            "manifest": sample_runbook_manifest("net-diag", "Global Net Diag"),
            "scope": "global",
            "visibility": "scoped",
            "allowed_group_ids": [qa_group]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "global runbook: {global_rb}");
    let global_rb_id: Uuid = global_rb["id"].as_str().unwrap().parse().unwrap();

    // Bob (in qa_group) sees global runbook (scripts stripped); Alice (not in qa_group) gets 404.
    let (st, bob_rb) = call_as(
        &app,
        "GET",
        &format!("/api/runbooks/{global_rb_id}"),
        BOB,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bob_rb["can_edit"], false);
    assert_eq!(bob_rb["manifest"]["os"]["linux"]["script"], "");
    let (st, _) = call_as(
        &app,
        "GET",
        &format!("/api/runbooks/{global_rb_id}"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Alice creates her own personal runbook with the SAME slug `"net-diag"`, shared with Carol.
    let (st, alice_rb) = call_as(
        &app,
        "POST",
        "/api/runbooks",
        ALICE,
        Some(json!({
            "manifest": sample_runbook_manifest("net-diag", "Alice Net Diag"),
            "visibility": "scoped",
            "shared_user_ids": [carol_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "alice runbook: {alice_rb}");
    assert_eq!(alice_rb["scope"], "user");
    assert_eq!(alice_rb["can_edit"], true);
    assert_eq!(
        alice_rb["manifest"]["os"]["linux"]["script"],
        "echo TOP_SECRET_RUNBOOK_BODY"
    );

    // Carol can run Alice's shared runbook by slug on carol_vm.
    let (st, rb_job) = call_as(
        &app,
        "POST",
        &format!("/api/machines/{carol_vm}/runbooks/net-diag/run"),
        CAROL,
        Some(json!({})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::ACCEPTED,
        "carol run shared runbook: {rb_job}"
    );
    let rb_job_id: Uuid = rb_job["id"].as_str().unwrap().parse().unwrap();
    wait_job_db(&app.state.db, rb_job_id, Duration::from_secs(10)).await;

    // ------------------------------------------------------------------
    // 5. Viewer blocked (403) on authoring & execution; can view permitted
    // ------------------------------------------------------------------
    // Viewer is in qa_group so Viewer CAN view global_rb.
    let (st, viewer_rb) = call_as(
        &app,
        "GET",
        &format!("/api/runbooks/{global_rb_id}"),
        VIEWER,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(viewer_rb["can_edit"], false);

    // Viewer CANNOT create a pack, create a runbook, or install/run on any machine.
    let (st, _) = call_as(
        &app,
        "POST",
        "/api/packs",
        VIEWER,
        Some(json!({ "manifest": sample_pack_manifest("v-pack", "V", &[]) })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = call_as(
        &app,
        "POST",
        "/api/runbooks",
        VIEWER,
        Some(json!({ "manifest": sample_runbook_manifest("v-rb", "V") })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = call_as(
        &app,
        "POST",
        &format!("/api/machines/{carol_vm}/runbooks/net-diag/run"),
        VIEWER,
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // ------------------------------------------------------------------
    // 6. Bearer API tokens blocked (403) on authoring & secret reveal,
    //    and receive sanitized manifests even when owned by the token user
    // ------------------------------------------------------------------
    let (_tok_row, alice_token) = db::create_token(
        &app.state.db,
        alice_id,
        "alice-ci",
        &[TokenScope::Read, TokenScope::Packs],
        None,
        None,
    )
    .await
    .unwrap();
    let bearer_dir = tempfile::tempdir().unwrap();
    let bearer_cfg = Config {
        data_dir: bearer_dir.path().to_owned(),
        ready_timeout_secs: 0,
        ..Config::default()
    };
    let bearer_nodes = Arc::new(NodeRegistry::new());
    bearer_nodes.register(Arc::new(NodeHandle::local(
        "local",
        "Local",
        Arc::new(FakeProvider::new()) as Arc<dyn lab_core::Provider>,
        bearer_cfg.memory_reserve_mib,
    )));
    let bearer_state = AppState::try_new(Deps {
        config: bearer_cfg,
        db: app.state.db.clone(),
        nodes: bearer_nodes,
        auth: Arc::new(CompositeAuth::new(app.state.db.clone(), None)),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: app.state.secrets.clone(),
    })
    .unwrap();
    let bearer_router = labd::app(bearer_state);

    // Bearer token reading Alice's own user pack gets sanitized manifest + can_edit = false.
    let (st, tok_pack) = bearer_call(
        &bearer_router,
        "GET",
        &format!("/api/packs/{alice_pack_id}"),
        &alice_token,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bearer get own pack: {tok_pack}");
    assert_eq!(tok_pack["can_edit"], false);
    assert_eq!(tok_pack["manifest"]["os"]["linux"]["install"]["script"], "");

    // Bearer token cannot create/update/delete/reveal even on Alice's own resources.
    let (st, _) = bearer_call(
        &bearer_router,
        "POST",
        "/api/packs",
        &alice_token,
        Some(json!({ "manifest": sample_pack_manifest("tok-pack", "Tok", &[]) })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = bearer_call(
        &bearer_router,
        "POST",
        &format!("/api/pack-profiles/{alice_prof_id}/secrets/api_secret/reveal"),
        &alice_token,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // ------------------------------------------------------------------
    // 7. GitOps pack manifest is read-only (409), but Operator can update
    //    visibility/sharing metadata via PATCH
    // ------------------------------------------------------------------
    let gitops_manifest: PackManifest =
        serde_json::from_value(sample_pack_manifest("gitops-pkg", "GitOps Pack", &[])).unwrap();
    let gitops_pack = store::insert_pack(&app.state.db, &gitops_manifest, PackSource::Gitops)
        .await
        .unwrap();
    assert_eq!(gitops_pack.scope, ResourceScope::Global);
    assert_eq!(gitops_pack.visibility, ResourceVisibility::Everyone);

    // Manifest edit rejected with 409 Conflict.
    let (st, _) = call_as(
        &app,
        "PATCH",
        &format!("/api/packs/{}", gitops_pack.id),
        OPERATOR,
        Some(json!({ "name": "Renamed GitOps" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    // Visibility-only PATCH succeeds cleanly for Operator.
    let (st, patched_gitops) = call_as(
        &app,
        "PATCH",
        &format!("/api/packs/{}", gitops_pack.id),
        OPERATOR,
        Some(json!({
            "visibility": "scoped",
            "allowed_group_ids": [sec_group]
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "gitops visibility patch: {patched_gitops}"
    );
    assert_eq!(patched_gitops["visibility"], "scoped");
    assert_eq!(patched_gitops["allowed_group_ids"], json!([sec_group]));
    assert_eq!(patched_gitops["can_edit"], false);

    // Verify check_create_packs_for_user blocks Bob from installing global_pack on create.
    let bob_user = db::get_user(&app.state.db, bob_id).await.unwrap().unwrap();
    let bob_cur = labd::auth::CurrentUser::new(bob_user, labd::auth::AuthMethod::Dev);
    let create_err = labd::services::packs::check_create_packs_for_user(
        &app.state,
        &bob_cur,
        OsFamily::Linux,
        &[lab_core::MachinePackInstallSpec {
            pack_id: global_pack_id,
            profile_id: None,
            options: std::collections::BTreeMap::new(),
        }],
    )
    .await;
    assert!(create_err.is_err());

    // ------------------------------------------------------------------
    // 8. TOML import accepts scope/visibility/sharing via JSON envelope
    //    and blocks members from importing global packs
    // ------------------------------------------------------------------
    let imported_manifest: PackManifest =
        serde_json::from_value(sample_pack_manifest("imported-tool", "Imported Tool", &[]))
            .unwrap();
    let imported_toml = imported_manifest.to_toml().unwrap();

    // Member cannot import as global (403).
    let (st, _) = call_as(
        &app,
        "POST",
        "/api/packs/import",
        ALICE,
        Some(json!({
            "toml": imported_toml,
            "scope": "global"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Member imports a personal pack shared directly with Bob.
    let (st, imp) = call_as(
        &app,
        "POST",
        "/api/packs/import",
        ALICE,
        Some(json!({
            "toml": imported_toml,
            "scope": "user",
            "visibility": "scoped",
            "shared_user_ids": [bob_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "member import user pack: {imp}");
    assert_eq!(imp["scope"], "user");
    assert_eq!(imp["owner_id"], alice_id.to_string());
    assert_eq!(imp["visibility"], "scoped");
    assert_eq!(imp["shared_user_ids"], json!([bob_id]));
    let imp_id: Uuid = imp["id"].as_str().unwrap().parse().unwrap();

    // Bob sees the shared imported pack (sanitized); Carol gets 404.
    let (st, bob_imp) = call_as(&app, "GET", &format!("/api/packs/{imp_id}"), BOB, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bob_imp["can_edit"], false);
    assert!(bob_imp["manifest"]["os"]["linux"]["install_script"].is_null());
    let (st, _) = call_as(&app, "GET", &format!("/api/packs/{imp_id}"), CAROL, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
