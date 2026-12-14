//! Phase 2 pure-controller integration tests:
//! - Atomic multi-node scheduler (`scheduler_lock`, cached-image affinity, free-RAM scoring,
//!   explicit `node_id` errors, concurrent overcommit prevention)
//! - Multi-node batch spreading with virtual pending accounting
//! - Node-pinned `isolated` groups (`409 Conflict` with hint on cross-node move) & node-scoped `peers()`
//! - Same-node clone pinning & node draining semantics (`PATCH /api/nodes/{id}`, `POST /drain-vms`)
//! - Lazy `TcpBridge` console relay over Protocol v2 WebSocket (`StreamTarget::Console`)
//! - Full `/api/nodes` CRUD, `POST /api/node/join` (Origin 403, IP rate limit 5/5m, atomic single-use),
//!   `POST /api/nodes/{id}/revoke` (drops live WS + invalidates token), `POST /cache/warm`,
//!   `version_status` semver checks, Bearer token isolation, and MCP `list_nodes` / `node_id`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::header;
use futures_util::SinkExt as _;
use lab_core::{
    ConsoleEndpoint, ConsoleProtocol, ConsoleScope, Image, ImageKind, ImageState, NetworkPlan,
    NodeCapabilities, NodeCapacity, OsFamily, ProviderKind, TokenScope,
};
use lab_node::{
    NodeMessage, NodeRpcOp, NodeRpcResult, NodeSession, NodeSessionConfig, PROTOCOL_VERSION,
    StreamTarget,
};
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::*;
use labd::auth::CompositeAuth;
use labd::capacity::FixedProbe;
use labd::config::Config;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::state::{AppState, Deps};

async fn two_node_env_with_users(cap_a: NodeCapacity, cap_b: NodeCapacity) -> TwoNodeEnv {
    let env = two_node_env(Some(cap_a), Some(cap_b), false).await;
    get(&env.app, "/api/me", ALICE).await;
    get(&env.app, "/api/me", BOB).await;
    env
}

async fn seed_golden_image(pool: &db::Db, name: &str, sha: String) -> Uuid {
    let id = Uuid::new_v4();
    labd::images::store::insert_image(
        pool,
        &labd::images::store::ImageRecord {
            image: Image {
                id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: name.into(),
                path: "/tmp/fake-ubuntu.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(2 << 30),
                sha256: Some(sha),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    id
}

async fn connect_worker_ws(
    addr: SocketAddr,
    node_token: &str,
    node_id: &str,
    node_name: &str,
    supported_os: Vec<OsFamily>,
) -> (
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        TungMsg,
    >,
    futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) {
    let mut ws_req = format!("ws://{addr}/api/node/ws")
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {node_token}").parse().unwrap(),
    );
    let (ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let (mut sink, mut stream) = ws.split();
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: node_id.into(),
        node_name: node_name.into(),
        node_version: env!("CARGO_PKG_VERSION").into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os,
        capabilities: NodeCapabilities::default(),
        capacity: node_capacity(node_id, 32_768, 24_576, 500, vec![]),
        target_triple: None,
        boot_id: None,
        min_protocol_version: None,
        max_protocol_version: None,
        update_report: None,
    };
    sink.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let _welcome = stream.next().await.unwrap().unwrap();
    (sink, stream)
}

#[tokio::test]
async fn scheduler_scores_by_cached_image_affinity_and_free_ram_ratio() {
    let img_sha = "a".repeat(64);
    let env = two_node_env_with_users(
        node_capacity("alpha", 65_536, 20_480, 500, vec![img_sha.clone()]),
        node_capacity("beta", 65_536, 60_000, 500, vec![]),
    )
    .await;
    seed_golden_image(&env.app.state.db, "Ubuntu 24.04 Server", img_sha).await;

    let m = create_machine_with(&env.app, ALICE, linux("affinity-vm")).await;
    assert_eq!(m["node_id"], "node-a");
    assert_eq!(m["node_name"], "KVM Alpha");

    let mut debian = linux("ratio-vm");
    debian["os_variant"] = json!("debian-12");
    let (s, v) = post(&env.app, "/api/machines", ALICE, debian).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["node_id"], "node-b");
    assert_eq!(v["machine"]["node_name"], "KVM Beta");

    let list = get_ok(&env.app, "/api/machines?node_id=node-b", ALICE).await;
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "ratio-vm");
}

#[tokio::test]
async fn scheduler_explicit_node_id_validation_and_atomic_overcommit_guard() {
    let env = two_node_env_with_users(
        node_capacity("alpha", 16_384, 6_144, 500, vec![]),
        node_capacity("beta", 16_384, 14_000, 500, vec![]),
    )
    .await;

    let mut req = linux("bad-node");
    req["node_id"] = json!("no-such-node");
    assert_eq!(
        post(&env.app, "/api/machines", ALICE, req).await.0,
        StatusCode::NOT_FOUND
    );

    let mut caps_b = env.handle_b.capabilities();
    caps_b.net_slow_tc = false;
    env.handle_b.set_local_capabilities(caps_b);
    let mut slow_b = linux("slow-on-b");
    slow_b["node_id"] = json!("node-b");
    slow_b["network_condition"] = json!({ "mode": "slow", "preset": "lossy" });
    post_err(
        &env.app,
        "/api/machines",
        ALICE,
        slow_b,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unsupported",
    )
    .await;

    env.handle_b.set_local_online(false);
    let mut off_b = linux("off-on-b");
    off_b["node_id"] = json!("node-b");
    assert_eq!(
        post(&env.app, "/api/machines", ALICE, off_b).await.0,
        StatusCode::CONFLICT
    );

    let barrier = FakeBarrier::new();
    *env.provider_a.create_gate.lock().unwrap() = Some(barrier.clone());
    let (mut r1, mut r2) = (linux("race-1"), linux("race-2"));
    r1["node_id"] = json!("node-a");
    r2["node_id"] = json!("node-a");
    let (res1, res2) = tokio::join!(
        post(&env.app, "/api/machines", ALICE, r1),
        post(&env.app, "/api/machines", ALICE, r2)
    );
    let statuses = [res1.0, res2.0];
    assert!(
        statuses.contains(&StatusCode::ACCEPTED) && statuses.contains(&StatusCode::CONFLICT),
        "{res1:?} / {res2:?}"
    );
    *env.provider_a.create_gate.lock().unwrap() = None;
    barrier.release();
}

#[tokio::test]
async fn scheduler_batch_spreads_across_nodes_and_rejects_partial_fit() {
    let env = two_node_env_with_users(
        node_capacity("alpha", 16_384, 8_192, 500, vec![]),
        node_capacity("beta", 16_384, 8_192, 500, vec![]),
    )
    .await;

    let err = post_err(
        &env.app,
        "/api/machines/batch",
        ALICE,
        json!({ "machine": linux("spread"), "count": 5 }),
        StatusCode::CONFLICT,
        "capacity",
    )
    .await;
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("only 4 of 5 machines fit"),
        "{err}"
    );
    assert!(
        get_ok(&env.app, "/api/machines", ALICE)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );

    let (s, created) = post(
        &env.app,
        "/api/machines/batch",
        ALICE,
        json!({ "machine": linux("spread"), "count": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let items = created["machines"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(
        items
            .iter()
            .filter(|c| c["machine"]["node_id"] == "node-a")
            .count(),
        2
    );
    assert_eq!(
        items
            .iter()
            .filter(|c| c["machine"]["node_id"] == "node-b")
            .count(),
        2
    );
}

#[tokio::test]
async fn isolated_groups_pin_to_single_node_and_conflict_on_cross_node_move() {
    let env = two_node_env_with_users(
        node_capacity("alpha", 32_768, 16_384, 500, vec![]),
        node_capacity("beta", 65_536, 56_000, 500, vec![]),
    )
    .await;

    let mut r1 = linux("iso-1");
    r1["node_id"] = json!("node-a");
    r1["network_condition"] = json!({ "mode": "isolated", "group": "team-net" });
    let m1 = create_machine_with(&env.app, ALICE, r1).await;
    assert_eq!(m1["node_id"], "node-a");

    let mut r2 = linux("iso-2");
    r2["network_condition"] = json!({ "mode": "isolated", "group": "TEAM-NET" });
    let m2 = create_machine_with(&env.app, ALICE, r2).await;
    assert_eq!(m2["node_id"], "node-a");

    let (b1, b2) = (
        m1["backend_ref"].as_str().unwrap(),
        m2["backend_ref"].as_str().unwrap(),
    );
    let mut peers = env
        .provider_a
        .vm(b1)
        .unwrap()
        .net
        .isolate_peers
        .unwrap_or_default();
    peers.sort();
    let mut expected = vec![FakeProvider::fake_mac(b1), FakeProvider::fake_mac(b2)];
    expected.sort();
    assert_eq!(peers, expected);

    let mut bad_create = linux("iso-wrong-node");
    bad_create["node_id"] = json!("node-b");
    bad_create["network_condition"] = json!({ "mode": "isolated", "group": "team-net" });
    let (s, err) = post(&env.app, "/api/machines", ALICE, bad_create).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err["message"].as_str().unwrap().contains("node-a"), "{err}");

    let mut r_b = linux("on-beta");
    r_b["node_id"] = json!("node-b");
    let mb = create_machine_with(&env.app, ALICE, r_b).await;
    let beta_id = mb["id"].as_str().unwrap();

    let (s, err) = call(
        &env.app,
        "PUT",
        &format!("/api/machines/{beta_id}/network"),
        Some(ALICE),
        Some(json!({ "mode": "isolated", "group": "team-net" })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "conflict");
    assert!(
        err["message"].as_str().unwrap().contains("KVM Alpha")
            || err["message"].as_str().unwrap().contains("node-a")
    );
    assert!(
        err["hint"].as_str().unwrap().contains("KVM Alpha")
            && err["hint"].as_str().unwrap().contains("new group name")
    );
    assert_eq!(
        env.provider_b
            .vm(mb["backend_ref"].as_str().unwrap())
            .unwrap()
            .net,
        NetworkPlan::normal()
    );
}

#[tokio::test]
async fn clone_pins_to_source_node_and_draining_blocks_new_creates_only() {
    let env = two_node_env_with_users(
        node_capacity("alpha", 65_536, 56_000, 500, vec![]),
        node_capacity("beta", 32_768, 16_384, 500, vec![]),
    )
    .await;

    let mut src_req = linux("src-on-b");
    src_req["node_id"] = json!("node-b");
    let src = create_machine_with(&env.app, ALICE, src_req).await;
    let src_id = src["id"].as_str().unwrap();

    let (s, cloned) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "fork-on-b", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned}");
    assert_eq!(cloned["machine"]["node_id"], "node-b");
    assert_eq!(
        wait_job(&env.app, cloned["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let fork_id = cloned["machine"]["id"].as_str().unwrap();

    assert_eq!(
        patch_ok(
            &env.app,
            "/api/nodes/node-b",
            ALICE,
            json!({ "draining": true })
        )
        .await["draining"],
        true
    );

    let mut blocked = linux("blocked-on-b");
    blocked["node_id"] = json!("node-b");
    let (s, err) = post(&env.app, "/api/machines", ALICE, blocked).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err["message"].as_str().unwrap().contains("draining"));

    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "blocked-clone", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err["message"].as_str().unwrap().contains("draining"));

    assert_eq!(
        act(
            &env.app,
            &format!("/api/machines/{fork_id}/start"),
            ALICE,
            json!({})
        )
        .await
        .state,
        JobState::Succeeded
    );

    let (s, drained) = post(
        &env.app,
        "/api/nodes/node-b/drain-vms",
        ALICE,
        json!({ "action": "stop", "force": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{drained}");
    let jobs = drained["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2, "{drained}");
    for j in jobs {
        assert_eq!(
            wait_job(&env.app, j["id"].as_str().unwrap()).await.state,
            JobState::Succeeded
        );
    }
}

#[tokio::test]
async fn lazy_tcp_bridge_console_binds_only_on_ws_connect_and_relays_bytes() {
    let mut mock_guacd = spawn_mock_guacd_bridge(b"RFB 003.008\n").await;
    let bridge_echo_rx = mock_guacd.bridge_echo.take().expect("bridge echo rx");

    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        guacd_addr: mock_guacd.addr.clone(),
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    let instance_id = db::instance_id(&pool).await.unwrap();
    let (alice, _) = db::upsert_user(&pool, ALICE, "alice").await.unwrap();
    let (_, raw_join) = db::create_join_token(
        &pool,
        alice.id,
        Some("KVM Console"),
        Some(ProviderKind::Libvirt),
        900,
    )
    .await
    .unwrap();
    let (rec, node_token) = db::claim_join_token_and_register_node(
        &pool,
        &raw_join,
        "kvm-console",
        "KVM Console",
        ProviderKind::Libvirt,
        "x86_64",
        4096,
        None,
    )
    .await
    .unwrap();

    let session = Arc::new(NodeSession::new(
        NodeSessionConfig::new(&rec.id, &rec.name, &instance_id)
            .with_expected_provider(ProviderKind::Libvirt)
            .with_memory_reserve_mib(4096),
    ));
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::remote_v2(
        &rec,
        session.clone(),
        config.stop_timeout_secs,
    )));

    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    labd::lifecycle::init(&state).await.unwrap();
    let router = labd::app(state.clone());
    let (addr, server) = serve_router(router.clone()).await;

    let stream_opens = Arc::new(AtomicUsize::new(0));
    let stream_opens_worker = stream_opens.clone();
    let (mut sink, mut stream) = connect_worker_ws(
        addr,
        &node_token,
        "kvm-console",
        "KVM Console",
        vec![OsFamily::Linux],
    )
    .await;
    let worker_task = AbortOnDrop(tokio::spawn(async move {
        let mut active_stream_id: Option<u32> = None;
        while let Some(Ok(msg)) = stream.next().await {
            match msg {
                TungMsg::Text(t) => match serde_json::from_str::<NodeMessage>(&t) {
                    Ok(NodeMessage::RpcRequest { id, op, .. }) => {
                        let result = match op {
                            NodeRpcOp::Consoles { .. } => {
                                Ok(NodeRpcResult::Consoles(vec![ConsoleEndpoint {
                                    protocol: ConsoleProtocol::Vnc,
                                    host: "127.0.0.1".into(),
                                    port: 5900,
                                    username: None,
                                    password: None,
                                    scope: ConsoleScope::HostLoopback,
                                }]))
                            }
                            NodeRpcOp::State { .. } => {
                                Ok(NodeRpcResult::MachineState(MachineState::Running))
                            }
                            _ => Ok(NodeRpcResult::Unit),
                        };
                        let _ = sink
                            .send(TungMsg::Text(
                                serde_json::to_string(&NodeMessage::RpcResponse { id, result })
                                    .unwrap()
                                    .into(),
                            ))
                            .await;
                    }
                    Ok(NodeMessage::StreamOpen {
                        stream_id,
                        target:
                            StreamTarget::Console {
                                protocol: ConsoleProtocol::Vnc,
                                ..
                            },
                    }) => {
                        stream_opens_worker.fetch_add(1, Ordering::SeqCst);
                        active_stream_id = Some(stream_id);
                        let _ = sink
                            .send(TungMsg::Text(
                                serde_json::to_string(&NodeMessage::StreamReady { stream_id })
                                    .unwrap()
                                    .into(),
                            ))
                            .await;
                    }
                    _ => {}
                },
                TungMsg::Binary(bytes) if bytes.len() > 4 => {
                    let sid = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                    if Some(sid) == active_stream_id {
                        let mut reply = Vec::with_capacity(4 + 7 + bytes.len() - 4);
                        reply.extend_from_slice(&sid.to_be_bytes());
                        reply.extend_from_slice(b"WORKER:");
                        reply.extend_from_slice(&bytes[4..]);
                        let _ = sink.send(TungMsg::Binary(reply.into())).await;
                    }
                }
                _ => {}
            }
        }
    }));

    for _ in 0..50 {
        if session.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(session.is_online());

    let mut machine = sample_machine(alice.id, ALICE, "kvm-console", "console-box");
    machine.node_name = "KVM Console".into();
    machine.backend_ref = "tl-console-box".into();
    machine.ip_address = Some("192.168.122.10".into());
    let m_id = machine.id;
    db::insert_machine_on_node(&pool, &machine, "kvm-console")
        .await
        .unwrap();

    let (s, v) = call_json(
        &router,
        "POST",
        &format!("/api/machines/{m_id}/console"),
        Some(ALICE),
        Some(json!({ "protocol": "vnc", "width": 1280, "height": 720, "dpi": 96 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stream_opens.load(Ordering::SeqCst), 0);

    let mut c_req = format!(
        "ws://{addr}{}?token={}",
        v["ws_url"].as_str().unwrap(),
        v["token"].as_str().unwrap()
    )
    .into_client_request()
    .unwrap();
    c_req
        .headers_mut()
        .insert(header::ORIGIN, format!("http://{addr}").parse().unwrap());
    c_req
        .headers_mut()
        .insert(TEST_USER_HEADER, ALICE.parse().unwrap());
    c_req
        .headers_mut()
        .insert(header::SEC_WEBSOCKET_PROTOCOL, "guacamole".parse().unwrap());
    let (mut client_ws, ws_resp) = tokio_tungstenite::connect_async(c_req).await.unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), bridge_echo_rx)
            .await
            .unwrap()
            .unwrap(),
        "WORKER:RFB 003.008\n"
    );
    assert_eq!(stream_opens.load(Ordering::SeqCst), 1);

    let _ = client_ws.close(None).await;
    drop((mock_guacd, worker_task, server));
    state.shutdown.cancel();
}

#[tokio::test]
async fn node_join_crud_revoke_warm_cache_and_bearer_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    let (alice, _) = db::upsert_user(&pool, ALICE, "alice").await.unwrap();
    let (_, admin_bearer) =
        db::create_token(&pool, alice.id, "admin-cli", TokenScope::ALL, None, None)
            .await
            .unwrap();

    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes: Arc::new(NodeRegistry::new()),
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images: Arc::new(FakeImages),
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    labd::lifecycle::init(&state).await.unwrap();
    let router = labd::app(state.clone());
    let (addr, server) = serve_router(router.clone()).await;

    // 1. Bearer token isolation: hard-blocked (403) on join-tokens and mutating `/api/nodes/*`.
    let bearer_router = labd::app(
        AppState::try_new(Deps {
            config: state.config.clone(),
            db: pool.clone(),
            nodes: state.nodes.clone(),
            auth: Arc::new(CompositeAuth::new(pool.clone())),
            probe: probe.clone(),
            images: Arc::new(FakeImages),
            secrets: state.secrets.clone(),
        })
        .unwrap(),
    );
    for (method, path, body) in [
        ("POST", "/api/nodes/join-tokens", Some(json!({}))),
        ("GET", "/api/nodes/join-tokens", None),
        (
            "PATCH",
            "/api/nodes/any-node",
            Some(json!({ "draining": true })),
        ),
        ("DELETE", "/api/nodes/any-node", None),
        ("POST", "/api/nodes/any-node/revoke", None),
        ("POST", "/api/nodes/any-node/drain-vms", Some(json!({}))),
        (
            "POST",
            "/api/nodes/any-node/cache/warm",
            Some(json!({ "image_id": Uuid::new_v4() })),
        ),
    ] {
        assert_eq!(
            bearer_call(&bearer_router, method, path, &admin_bearer, body)
                .await
                .0,
            StatusCode::FORBIDDEN,
            "{method} {path}"
        );
    }

    // 2. Human admin mints a single-use join token pinned to Libvirt.
    let app = TestApp::from_parts_with_db(
        state.clone(),
        Arc::new(FakeProvider::new()),
        probe,
        router.clone(),
        dir,
        test_db,
    );
    let (s, created_tok) = post(&app, "/api/nodes/join-tokens", ALICE, json!({ "suggested_name": "KVM Worker 1", "expected_provider": "libvirt", "ttl_minutes": 15 })).await;
    assert_eq!(s, StatusCode::CREATED, "{created_tok}");
    let join_secret = created_tok["secret"].as_str().unwrap().to_owned();
    assert!(!created_tok["token"]["id"].as_str().unwrap().is_empty());
    assert_eq!(
        get_ok(&app, "/api/nodes/join-tokens", ALICE)
            .await
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 3. POST /api/node/join: Origin 403, provider mismatch 400, valid join 201, replay 401.
    let join_body = json!({
        "hostname": "kvm-worker-1.lab", "provider": "libvirt", "arch": "x86_64",
        "node_version": env!("CARGO_PKG_VERSION"), "memory_reserve_mib": 4096, "labels": ["nvme"]
    });
    let origin_req = Request::post("/api/node/join")
        .header(header::ORIGIN, "https://evil.example")
        .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(join_body.to_string()))
        .unwrap();
    assert_eq!(
        router.clone().oneshot(origin_req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let mut wrong_prov = join_body.clone();
    wrong_prov["provider"] = json!("tart");
    assert_eq!(
        bearer_call(
            &router,
            "POST",
            "/api/node/join",
            &join_secret,
            Some(wrong_prov)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let (s, joined) = bearer_call(
        &router,
        "POST",
        "/api/node/join",
        &join_secret,
        Some(join_body.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{joined}");
    let node_id = joined["node_id"].as_str().unwrap().to_owned();
    let node_token = joined["node_token"].as_str().unwrap().to_owned();
    assert_eq!(node_id, "kvm-worker-1");
    assert!(node_token.starts_with("labnode_"));
    assert_eq!(joined["protocol_version"], PROTOCOL_VERSION);
    assert_eq!(
        bearer_call(
            &router,
            "POST",
            "/api/node/join",
            &join_secret,
            Some(join_body.clone())
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // IP rate limit behind trusted Caddy proxy (ignores spoofed CF-Connecting-IP; isolates other IPs).
    let caddy_peer = axum::extract::ConnectInfo(SocketAddr::from(([172, 18, 0, 2], 54321)));
    let mut saw_429 = false;
    for i in 0..7 {
        let mut req = Request::post("/api/node/join")
            .header("x-forwarded-for", "198.51.100.42")
            .header("cf-connecting-ip", format!("203.0.113.{}", 10 + i))
            .header(header::AUTHORIZATION, "Bearer labjoin_deadbeef_invalid")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(join_body.to_string()))
            .unwrap();
        req.extensions_mut().insert(caddy_peer);
        let resp = router.clone().oneshot(req).await.unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
            saw_429 = true;
            break;
        }
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(saw_429, "expected 429 after 5 failed /api/node/join tries");

    let mut other_req = Request::post("/api/node/join")
        .header("x-forwarded-for", "198.51.100.99")
        .header(header::AUTHORIZATION, "Bearer labjoin_deadbeef_invalid")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(join_body.to_string()))
        .unwrap();
    other_req.extensions_mut().insert(caddy_peer);
    assert_eq!(
        router.clone().oneshot(other_req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // 4. Connect joined node over WS, test PATCH, WarmCache, Revoke, and DELETE.
    let (mut sink, mut stream) = connect_worker_ws(
        addr,
        &node_token,
        &node_id,
        "KVM Worker 1",
        vec![OsFamily::Linux, OsFamily::Windows],
    )
    .await;
    let warmed = Arc::new(AtomicUsize::new(0));
    let warmed_w = warmed.clone();
    let worker_task = AbortOnDrop(tokio::spawn(async move {
        while let Some(Ok(TungMsg::Text(t))) = stream.next().await {
            if let Ok(NodeMessage::RpcRequest { id, op, .. }) =
                serde_json::from_str::<NodeMessage>(&t)
            {
                if matches!(op, NodeRpcOp::EnsureImage { .. }) {
                    warmed_w.fetch_add(1, Ordering::SeqCst);
                }
                let resp = NodeMessage::RpcResponse {
                    id,
                    result: Ok(NodeRpcResult::Unit),
                };
                let _ = sink
                    .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                    .await;
            }
        }
    }));

    let handle = state.nodes.get(&node_id).expect("hydrated node handle");
    for _ in 0..50 {
        if handle.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(handle.is_online());

    let detail = get_ok(&app, &format!("/api/nodes/{node_id}"), ALICE).await;
    assert_eq!(detail["status"], "online");
    assert_eq!(detail["version_status"], "up_to_date");

    let patched = patch_ok(&app, &format!("/api/nodes/{node_id}"), ALICE, json!({ "name": "KVM Renamed", "memory_reserve_mib": 8192, "max_vms": 4, "labels": ["gpu", "nvme"] })).await;
    assert_eq!(patched["name"], "KVM Renamed");
    assert_eq!(patched["memory_reserve_mib"], 8192);
    assert_eq!(patched["max_vms"], 4);
    assert_eq!(patched["labels"], json!(["gpu", "nvme"]));

    let img_id = seed_golden_image(&pool, "Ubuntu Golden", "b".repeat(64)).await;
    assert_eq!(
        post_ok(
            &app,
            &format!("/api/nodes/{node_id}/cache/warm"),
            ALICE,
            json!({ "image_id": img_id })
        )
        .await["status"],
        "warmed"
    );
    assert_eq!(warmed.load(Ordering::SeqCst), 1);

    post_ok(
        &app,
        &format!("/api/nodes/{node_id}/revoke"),
        ALICE,
        json!({}),
    )
    .await;
    for _ in 0..50 {
        if !handle.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!handle.is_online());
    assert_eq!(
        bearer_call(&router, "GET", "/api/node/ws", &node_token, None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    let mut m = sample_machine(alice.id, ALICE, &node_id, "pinned-vm");
    m.node_name = "KVM Renamed".into();
    m.backend_ref = "tl-pinned-vm".into();
    m.state = MachineState::Stopped;
    db::insert_machine_on_node(&pool, &m, &node_id)
        .await
        .unwrap();

    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/nodes/{node_id}"),
            Some(ALICE),
            None
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!("/api/nodes/{node_id}?force=true"),
            Some(ALICE),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(state.nodes.get(&node_id).is_none());

    let (s, extra_tok) = post(&app, "/api/nodes/join-tokens", ALICE, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{extra_tok}");
    assert_eq!(
        call(
            &app,
            "DELETE",
            &format!(
                "/api/nodes/join-tokens/{}",
                extra_tok["token"]["id"].as_str().unwrap()
            ),
            Some(ALICE),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    drop((worker_task, server));
    state.shutdown.cancel();
}
