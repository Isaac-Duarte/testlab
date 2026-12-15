//! `/api/node/ws` authentication, CSWSH Origin defense, token isolation, rate limiting,
//! `GET /api/nodes`, `HostCapacity::nodes`, and Bearer API token scope tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{ProviderKind, TokenScope};
use lab_node::{NodeSession, NodeSessionConfig};
use tower::ServiceExt as _;

use super::harness::{connect_fake_node, default_mac_capacity, tart_env};
use crate::{ALICE, get};
use labd::auth::CompositeAuth;
use labd::db;
use labd::images::FakeImages;
use labd::providers::NodeHandle;
use labd::state::{AppState, Deps};
use labd::test_support::{composite_test_app, test_app};

#[tokio::test]
async fn node_ws_security_and_auth_boundaries() {
    // 1. With no matching node token in Postgres, /api/node/ws rejects unknown tokens with 401.
    let empty_app = test_app().await;
    let resp = empty_app
        .router
        .clone()
        .oneshot(
            Request::get("/api/node/ws")
                .header(header::AUTHORIZATION, "Bearer labnode_00000000_anything")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Build an app with real CompositeAuth + DB-enrolled node to verify strict token isolation.
    let env = composite_test_app(Arc::new(FakeImages), |_| {}).await;
    let db = &env.app.state.db;
    let (alice, human_cookie) = env.session_cookie(ALICE).await;
    let (_, raw_join) = db::create_join_token(
        db,
        alice.id,
        Some("MacBook Pro"),
        Some(ProviderKind::Tart),
        900,
    )
    .await
    .unwrap();
    let (rec, node_token) = db::claim_join_token_and_register_node(
        db,
        &raw_join,
        "mac-node",
        "MacBook Pro",
        ProviderKind::Tart,
        "aarch64",
        16384,
        Some(1),
    )
    .await
    .unwrap();
    let (_, user_token) = db::create_token(
        db,
        alice.id,
        "cli",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    let session_cfg = NodeSessionConfig::new(&rec.id, &rec.name, "inst-1")
        .with_expected_provider(ProviderKind::Tart)
        .with_max_vms(Some(1))
        .with_memory_reserve_mib(16384);
    let session = Arc::new(NodeSession::new(session_cfg));
    env.app.state.nodes.register(Arc::new(NodeHandle::remote_v2(
        &rec,
        session,
        env.app.state.config.stop_timeout_secs,
    )));
    let router = &env.app.router;

    // Origin header is always rejected with 403 on /api/node/ws (CSWSH defense).
    let resp = router
        .clone()
        .oneshot(
            Request::get("/api/node/ws")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Human session cookie and user `lab_...` API token are rejected with 401 on /api/node/ws.
    for (hdr, val) in [
        (header::COOKIE.as_str(), human_cookie.as_str()),
        (
            header::AUTHORIZATION.as_str(),
            &format!("Bearer {user_token}"),
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::get("/api/node/ws")
                    .header(hdr, val)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{hdr} must not authenticate /api/node/ws"
        );
    }

    // Conversely, a valid `labnode_...` token NEVER authenticates regular `/api/*` routes.
    let resp = router
        .clone()
        .oneshot(
            Request::get("/api/machines")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Valid `labnode_...` token passes auth on /api/node/ws and reaches WS upgrade check (400).
    let resp = router
        .clone()
        .oneshot(
            Request::get("/api/node/ws")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Repeated auth failures trigger 429 rate limiting with Retry-After.
    let mut got_429 = false;
    for _ in 0..40 {
        let resp = router
            .clone()
            .oneshot(
                Request::get("/api/node/ws")
                    .header("x-forwarded-for", "203.0.113.9")
                    .header(header::AUTHORIZATION, "Bearer labnode_deadbeef_wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
            got_429 = true;
            break;
        }
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(
        got_429,
        "expected 429 after repeated failed /api/node/ws attempts"
    );
}

#[tokio::test]
async fn nodes_api_host_capacity_and_token_scopes() {
    // Pure-controller test_app registers the local in-memory node in NodeRegistry.
    let base = test_app().await;
    get(&base, "/api/me", ALICE).await;
    let (s, nodes) = get(&base, "/api/nodes", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(nodes.as_array().unwrap().len(), 1);
    assert_eq!(nodes[0]["id"], "local");
    let (_, cap) = get(&base, "/api/host/capacity", ALICE).await;
    assert_eq!(cap["nodes"], nodes);

    // Enrolled Tart node starts Offline and transitions to Online once the Mac node handshakes.
    let env = tart_env(1, 16_384).await;
    let (s, nodes) = get(&env.app, "/api/nodes", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let mac_node = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "mac-node")
        .expect("mac-node present");
    assert_eq!(mac_node["status"], "offline");

    let (_, cat) = get(&env.app, "/api/catalog", ALICE).await;
    let mac = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "macos-26")
        .unwrap();
    assert_eq!(mac["available"], false);
    assert!(mac["reason"].as_str().unwrap().contains("offline"));

    let peer = connect_fake_node(&env, default_mac_capacity(2, 0)).await;

    let (s, nodes) = get(&env.app, "/api/nodes", ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let mac_node = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "mac-node")
        .expect("mac-node present");
    assert_eq!(mac_node["status"], "online");
    assert_eq!(mac_node["name"], "MacBook Pro");
    // Controller policy (max_vms=1, memory_reserve_mib=16384) applies authoritatively.
    assert_eq!(mac_node["capacity"]["max_vms"], 1);
    assert_eq!(mac_node["capacity"]["memory_reserved_mib"], 16_384);

    // Lowering memory_reserve_mib below the worker's reported 8192 MiB takes effect live.
    let (s, patched) = crate::call(
        &env.app,
        "PATCH",
        "/api/nodes/mac-node",
        Some(ALICE),
        Some(serde_json::json!({ "memory_reserve_mib": 4096 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(patched["memory_reserve_mib"], 4_096);
    assert_eq!(patched["capacity"]["memory_reserved_mib"], 4_096);

    // Restore 16384 so subsequent assertions see the initial state.
    let (s, restored) = crate::call(
        &env.app,
        "PATCH",
        "/api/nodes/mac-node",
        Some(ALICE),
        Some(serde_json::json!({ "memory_reserve_mib": 16_384 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(restored["capacity"]["memory_reserved_mib"], 16_384);

    let (_, cap) = get(&env.app, "/api/host/capacity", ALICE).await;
    assert_eq!(cap["nodes"], nodes);

    let (_, cat) = get(&env.app, "/api/catalog", ALICE).await;
    let mac = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "macos-26")
        .unwrap();
    assert_eq!(mac["available"], true);
    assert!(mac.get("reason").is_none());

    // Bearer API token with `lab:read` can access GET /api/nodes and GET /api/nodes/{id},
    // while `lab:vm`-only gets 403.
    let (read_tok_secret, vm_only_secret) = {
        let alice = db::get_user_by_login(&env.app.state.db, ALICE)
            .await
            .unwrap()
            .unwrap();
        let (_, r) = db::create_token(
            &env.app.state.db,
            alice.id,
            "reader",
            &[TokenScope::Read],
            None,
            None,
        )
        .await
        .unwrap();
        let (_, v) = db::create_token(
            &env.app.state.db,
            alice.id,
            "vm-only",
            &[TokenScope::Vm],
            None,
            None,
        )
        .await
        .unwrap();
        (r, v)
    };
    let token_state = AppState::try_new(Deps {
        config: env.app.state.config.clone(),
        db: env.app.state.db.clone(),
        nodes: env.app.state.nodes.clone(),
        auth: Arc::new(CompositeAuth::new(env.app.state.db.clone())),
        probe: env.app.probe.clone(),
        images: Arc::new(FakeImages),
        secrets: env.app.state.secrets.clone(),
    })
    .unwrap();
    let token_router = labd::app(token_state);
    for path in ["/api/nodes", "/api/nodes/mac-node"] {
        let resp = token_router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::AUTHORIZATION, format!("Bearer {read_tok_secret}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
    }
    let resp = token_router
        .oneshot(
            Request::get("/api/nodes")
                .header(header::AUTHORIZATION, format!("Bearer {vm_only_secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    peer.disconnect(&env.session).await;
}

/// Regression test for shared-IP rate-limit isolation and NAT lockout protection on node auth:
/// - (a) Exhausting human `/api/*` or `/mcp` `auth_failures` on an IP never blocks valid
///       `POST /api/node/artifacts/uploads` or `GET /api/node/ws` from that same IP.
/// - (b) A looping revoked/bad plausible `labnode_...` token on the same IP gets `429`d without
///       blocking a distinct healthy enrolled worker on that same IP.
/// - (c) Missing/malformed tokens and random-prefix sprays are hard-blocked with `429` during
///       node IP lockout.
#[tokio::test]
async fn node_auth_rate_limit_isolation_and_nat_lockout_protection() {
    use axum::extract::ConnectInfo;
    use lab_core::UploadPurpose;
    use std::net::SocketAddr;

    let env = composite_test_app(Arc::new(FakeImages), |_| {}).await;
    let db = &env.app.state.db;
    let (alice, _) = db::upsert_user(db, ALICE, "alice").await.unwrap();
    let (_, raw_join) = db::create_join_token(
        db,
        alice.id,
        Some("KVM Worker"),
        Some(ProviderKind::Libvirt),
        900,
    )
    .await
    .unwrap();
    let (rec, healthy_token) = db::claim_join_token_and_register_node(
        db,
        &raw_join,
        "kvm-worker",
        "KVM Worker",
        ProviderKind::Libvirt,
        "x86_64",
        4096,
        None,
    )
    .await
    .unwrap();

    let router = &env.app.router;
    let shared_peer = SocketAddr::from(([198, 51, 100, 77], 44321));
    let shared_ip_key = "198.51.100.77";
    let sha_a = "a".repeat(64);

    // (a) Exhaust human `/api/*` and `/mcp` `auth_failures` on `shared_peer`.
    for i in 0..10 {
        let mut req = if i % 2 == 0 {
            Request::get("/api/me").body(Body::empty()).unwrap()
        } else {
            Request::post("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap()
        };
        req.extensions_mut().insert(ConnectInfo(shared_peer));
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    // Confirm human `/api/me` and `/mcp` are now rate-limited (429) on `shared_peer`.
    let mut blocked_api = Request::get("/api/me").body(Body::empty()).unwrap();
    blocked_api
        .extensions_mut()
        .insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(blocked_api).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut blocked_mcp = Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    blocked_mcp
        .extensions_mut()
        .insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(blocked_mcp).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // Healthy worker on the exact same IP MUST succeed on both `/api/node/ws` (400 past auth)
    // and `POST /api/node/artifacts/uploads` (201 Created).
    let mut ws_req = Request::get("/api/node/ws")
        .header(header::AUTHORIZATION, format!("Bearer {healthy_token}"))
        .body(Body::empty())
        .unwrap();
    ws_req.extensions_mut().insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(ws_req).await.unwrap().status(),
        StatusCode::BAD_REQUEST,
        "human auth_failures exhaustion must not block valid /api/node/ws"
    );

    let grant1 = env.app.state.uploads.issue_node_grant(
        &rec.id,
        None,
        UploadPurpose::Golden,
        1024 * 1024,
        time::Duration::hours(1),
        None,
    );
    let mut upload_req = Request::post("/api/node/artifacts/uploads")
        .header(header::AUTHORIZATION, format!("Bearer {healthy_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "grant_id": grant1.grant_id,
                "purpose": "golden",
                "size_bytes": 4096,
                "sha256": sha_a,
            })
            .to_string(),
        ))
        .unwrap();
    upload_req.extensions_mut().insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(upload_req).await.unwrap().status(),
        StatusCode::CREATED,
        "human auth_failures exhaustion must not block valid POST /api/node/artifacts/uploads"
    );

    // (b) A looping revoked/bad plausible `labnode_...` token on the same IP exhausts both
    // `node_auth_failures[ip]` and its per-prefix bucket, returning 429 on attempt 11+.
    let (revoked_like_token, _) = labd::api::nodes::generate_node_token();
    for _ in 0..10 {
        let mut req = Request::get("/api/node/ws")
            .header(
                header::AUTHORIZATION,
                format!("Bearer {revoked_like_token}"),
            )
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(shared_peer));
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut bad_locked = Request::get("/api/node/ws")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {revoked_like_token}"),
        )
        .body(Body::empty())
        .unwrap();
    bad_locked.extensions_mut().insert(ConnectInfo(shared_peer));
    let bad_resp = router.clone().oneshot(bad_locked).await.unwrap();
    assert_eq!(bad_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(bad_resp.headers().contains_key(header::RETRY_AFTER));

    // Meanwhile, the distinct healthy enrolled worker on that same IP MUST still succeed on both
    // `POST /api/node/artifacts/uploads` and `GET /api/node/ws`!
    let grant2 = env.app.state.uploads.issue_node_grant(
        &rec.id,
        None,
        UploadPurpose::Golden,
        1024 * 1024,
        time::Duration::hours(1),
        None,
    );
    let mut healthy_upload = Request::post("/api/node/artifacts/uploads")
        .header(header::AUTHORIZATION, format!("Bearer {healthy_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "grant_id": grant2.grant_id,
                "purpose": "golden",
                "size_bytes": 4096,
                "sha256": sha_a,
            })
            .to_string(),
        ))
        .unwrap();
    healthy_upload
        .extensions_mut()
        .insert(ConnectInfo(shared_peer));
    assert_eq!(
        router
            .clone()
            .oneshot(healthy_upload)
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED,
        "a looping bad worker on the same IP must not lock out a distinct healthy worker"
    );

    let mut healthy_ws = Request::get("/api/node/ws")
        .header(header::AUTHORIZATION, format!("Bearer {healthy_token}"))
        .body(Body::empty())
        .unwrap();
    healthy_ws.extensions_mut().insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(healthy_ws).await.unwrap().status(),
        StatusCode::BAD_REQUEST,
        "healthy worker /api/node/ws must pass auth during IP lockout"
    );

    // (c) During node IP lockout, missing/malformed tokens and random-prefix sprays get 429.
    let mut missing_tok = Request::post("/api/node/artifacts/uploads")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({
                "purpose": "golden",
                "size_bytes": 4096,
                "sha256": sha_a,
            })
            .to_string(),
        ))
        .unwrap();
    missing_tok
        .extensions_mut()
        .insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(missing_tok).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let mut short_tok = Request::get("/api/node/ws")
        .header(header::AUTHORIZATION, "Bearer labnode_deadbeef_short")
        .body(Body::empty())
        .unwrap();
    short_tok.extensions_mut().insert(ConnectInfo(shared_peer));
    assert_eq!(
        router.clone().oneshot(short_tok).await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // Random-prefix spray of plausible 60-char tokens: every attempt returns 429 and exhausts
    // `node-lockout:{ip}` within 5 probes so subsequent sprays are hard-blocked at zero DB cost.
    let probe_key = format!("node-lockout:{shared_ip_key}");
    assert!(
        env.app
            .state
            .ratelimit
            .node_auth_failures
            .is_limited(&probe_key)
            .is_none()
    );
    for _ in 0..5 {
        let (spray_tok, _) = labd::api::nodes::generate_node_token();
        let mut req = Request::get("/api/node/ws")
            .header(header::AUTHORIZATION, format!("Bearer {spray_tok}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(shared_peer));
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert!(
        env.app
            .state
            .ratelimit
            .node_auth_failures
            .is_limited(&probe_key)
            .is_some(),
        "5 failed plausible-token sprays during lockout must trip node-lockout probe cap"
    );
}

/// Regression test: if `POST /api/node/artifacts/uploads` fails transiently inside
/// `start_upload_common` (`500`), the single-use `UploadGrant` consumption is rolled back so
/// the worker can retry with the same `grant_id`, while replay after `201 Created` is still `403`.
#[tokio::test]
async fn node_start_upload_rolls_back_grant_on_transient_failure() {
    use lab_core::UploadPurpose;

    let env = composite_test_app(Arc::new(FakeImages), |_| {}).await;
    let db = &env.app.state.db;
    let (alice, _) = db::upsert_user(db, ALICE, "alice").await.unwrap();
    let (_, raw_join) = db::create_join_token(
        db,
        alice.id,
        Some("KVM Worker"),
        Some(ProviderKind::Libvirt),
        900,
    )
    .await
    .unwrap();
    let (rec, node_token) = db::claim_join_token_and_register_node(
        db,
        &raw_join,
        "kvm-worker-retry",
        "KVM Worker",
        ProviderKind::Libvirt,
        "x86_64",
        4096,
        None,
    )
    .await
    .unwrap();

    let grant = env.app.state.uploads.issue_node_grant(
        &rec.id,
        None,
        UploadPurpose::Golden,
        1024 * 1024,
        time::Duration::hours(1),
        None,
    );
    let body_str = serde_json::json!({
        "grant_id": grant.grant_id,
        "purpose": "golden",
        "size_bytes": 4096,
        "sha256": "b".repeat(64),
    })
    .to_string();

    // Force a transient 5xx (`LabError::Backend` -> 502) inside `start_upload_common` by placing a
    // regular file where the LocalFS golden `.staging` directory needs to be created.
    let golden_dir = env.app.state.config.data_dir.join("images").join("golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let staging_blocker = golden_dir.join(".staging");
    std::fs::write(&staging_blocker, b"blocker").unwrap();

    let resp_5xx = env
        .app
        .router
        .clone()
        .oneshot(
            Request::post("/api/node/artifacts/uploads")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_str.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_5xx.status(), StatusCode::BAD_GATEWAY);

    // Clear the transient failure and retry with the exact same `grant_id`: must succeed (201).
    std::fs::remove_file(&staging_blocker).unwrap();
    let resp_201 = env
        .app
        .router
        .clone()
        .oneshot(
            Request::post("/api/node/artifacts/uploads")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_str.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp_201.status(),
        StatusCode::CREATED,
        "grant must be rolled back on start_upload_common failure so worker retry succeeds"
    );

    // Once `201 Created` succeeds, replaying the same `grant_id` must be rejected with 403.
    let resp_403 = env
        .app
        .router
        .clone()
        .oneshot(
            Request::post("/api/node/artifacts/uploads")
                .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_str))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_403.status(), StatusCode::FORBIDDEN);
}
