//! `/api/node/ws` authentication, CSWSH Origin defense, token isolation, rate limiting,
//! `GET /api/nodes`, `HostCapacity::nodes`, and Bearer API token scope tests.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{ProviderKind, TokenScope};
use lab_node::{NodeSession, NodeSessionConfig};
use serde_json::json;
use tower::ServiceExt as _;

use super::harness::{connect_fake_node, default_mac_capacity, tart_env};
use crate::auth::{CloudflareAccessAuth, CompositeAuth};
use crate::capacity::FixedProbe;
use crate::config::{CloudflareAccessConfig, Config};
use crate::db;
use crate::images::FakeImages;
use crate::providers::{NodeHandle, NodeRegistry};
use crate::state::{AppState, Deps};
use crate::test_support::{roomy_host, sign_rs256_jwt, test_app, test_rsa_keypair};
use crate::tests::{ALICE, get};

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
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let db = test_db.pool.clone();
    let (alice, _) = db::upsert_user(&db, ALICE, "alice").await.unwrap();
    let (_, raw_join) = db::create_join_token(
        &db,
        alice.id,
        Some("MacBook Pro"),
        Some(ProviderKind::Tart),
        900,
    )
    .await
    .unwrap();
    let (rec, node_token) = db::claim_join_token_and_register_node(
        &db,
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
        &db,
        alice.id,
        "cli",
        &[TokenScope::Read, TokenScope::Vm],
        None,
        None,
    )
    .await
    .unwrap();

    let (kp, jwk) = test_rsa_keypair();
    let mut keys = HashMap::new();
    keys.insert("k1".into(), jwk);
    let cf = CloudflareAccessAuth::with_static_keys(
        CloudflareAccessConfig {
            team_domain: "team.cloudflareaccess.com".into(),
            aud: vec!["aud-1".into()],
            allowed_emails: vec![ALICE.into()],
        },
        keys,
    );
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let human_jwt = sign_rs256_jwt(
        &kp,
        &json!({ "alg": "RS256", "kid": "k1" }),
        &json!({
            "iss": "https://team.cloudflareaccess.com",
            "aud": ["aud-1"],
            "exp": now + 300,
            "iat": now - 10,
            "type": "app",
            "sub": "sub-alice",
            "email": ALICE,
        }),
    );

    let session_cfg = NodeSessionConfig::new(&rec.id, &rec.name, "inst-1")
        .with_expected_provider(ProviderKind::Tart)
        .with_max_vms(Some(1))
        .with_memory_reserve_mib(16384);
    let session = Arc::new(NodeSession::new(session_cfg));
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::remote_v2(
        &rec,
        session,
        config.stop_timeout_secs,
    )));
    let state = AppState::try_new(Deps {
        config,
        db: db.clone(),
        nodes,
        auth: Arc::new(CompositeAuth::new(db, Some(cf))),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    let router = crate::app(state);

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

    // Human CF Access JWT and user `lab_...` API token are rejected with 401 on /api/node/ws.
    for (hdr, val) in [
        (crate::auth::CF_ACCESS_JWT_HEADER, human_jwt.as_str()),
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
                    .header("cf-connecting-ip", "203.0.113.9")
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
    // Clamped to labd's max_vms=1 and reserve=max(16384, 8192)=16384.
    assert_eq!(mac_node["capacity"]["max_vms"], 1);
    assert_eq!(mac_node["capacity"]["memory_reserved_mib"], 16_384);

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
        auth: Arc::new(CompositeAuth::new(env.app.state.db.clone(), None)),
        probe: env.app.probe.clone(),
        images: Arc::new(FakeImages),
        secrets: env.app.state.secrets.clone(),
    })
    .unwrap();
    let token_router = crate::app(token_state);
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
