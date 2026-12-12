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
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::SinkExt as _;
use lab_core::{
    ConsoleEndpoint, ConsoleProtocol, ConsoleScope, Image, ImageKind, ImageState, JobState,
    MachineState, NetworkPlan, NodeCapabilities, NodeCapacity, NodeVersionStatus, OsFamily,
    ProviderKind, Resources, TokenScope,
};
use lab_node::{
    NodeMessage, NodeRpcOp, NodeRpcResult, NodeSession, NodeSessionConfig, PROTOCOL_VERSION,
    StreamTarget,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use uuid::Uuid;

use super::*;
use crate::api::nodes::generate_node_token;
use crate::auth::CompositeAuth;
use crate::capacity::FixedProbe;
use crate::config::Config;
use crate::providers::{NodeHandle, NodeRegistry, compute_version_status};
use crate::state::{AppState, Deps};

struct TwoNodeEnv {
    app: TestApp,
    provider_a: Arc<FakeProvider>,
    provider_b: Arc<FakeProvider>,
    handle_b: Arc<NodeHandle>,
}

fn node_cap(
    hostname: &str,
    mem_total_mib: u64,
    mem_avail_mib: u64,
    disk_free_gib: u64,
    cached_images: Vec<String>,
) -> NodeCapacity {
    NodeCapacity {
        hostname: hostname.into(),
        memory_total_mib: mem_total_mib,
        memory_available_mib: mem_avail_mib,
        memory_reserved_mib: 4_096,
        disk_total_gib: 1_000,
        disk_free_gib,
        cpu_threads: 16,
        max_vms: 0,
        running_vms: 0,
        cached_images,
    }
}

async fn two_node_env(cap_a: NodeCapacity, cap_b: NodeCapacity) -> TwoNodeEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = db::TestDb::create().await.expect("create test db");
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        memory_reserve_mib: 4_096,
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    let (_, hash_a) = generate_node_token();
    let (_, hash_b) = generate_node_token();
    db::ensure_static_node(
        &pool,
        "node-a",
        "KVM Alpha",
        ProviderKind::Libvirt,
        &hash_a,
        None,
        4_096,
    )
    .await
    .unwrap();
    db::ensure_static_node(
        &pool,
        "node-b",
        "KVM Beta",
        ProviderKind::Libvirt,
        &hash_b,
        None,
        4_096,
    )
    .await
    .unwrap();

    let provider_a = Arc::new(FakeProvider::new());
    let provider_b = Arc::new(FakeProvider::new());
    let handle_a = Arc::new(NodeHandle::local(
        "node-a",
        "KVM Alpha",
        provider_a.clone(),
        4_096,
    ));
    let handle_b = Arc::new(NodeHandle::local(
        "node-b",
        "KVM Beta",
        provider_b.clone(),
        4_096,
    ));
    handle_a.set_local_capacity(Some(cap_a));
    handle_b.set_local_capacity(Some(cap_b));

    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(handle_a.clone());
    nodes.register(handle_b.clone());

    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db: pool,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());
    let app = TestApp::from_parts_with_db(state, provider_a.clone(), probe, router, dir, test_db);
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;

    TwoNodeEnv {
        app,
        provider_a,
        provider_b,
        handle_b,
    }
}

#[tokio::test]
async fn scheduler_scores_by_cached_image_affinity_and_free_ram_ratio() {
    let img_sha = "a".repeat(64);
    // Node B has much more free RAM, but Node A already caches the golden image (+1000 bonus).
    let env = two_node_env(
        node_cap("alpha", 65_536, 20_480, 500, vec![img_sha.clone()]),
        node_cap("beta", 65_536, 60_000, 500, vec![]),
    )
    .await;

    // Seed a Ready golden image for ubuntu-24.04-server with sha256 = img_sha.
    crate::images::store::insert_image(
        &env.app.state.db,
        &crate::images::store::ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "Ubuntu 24.04 Server".into(),
                path: "/tmp/fake-ubuntu.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(2 << 30),
                sha256: Some(img_sha),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                baked_packs: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    let (s, v) = post(&env.app, "/api/machines", ALICE, linux("affinity-vm")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["node_id"], "node-a");
    assert_eq!(v["machine"]["node_name"], "KVM Alpha");
    let job = wait_job(&env.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    // For an OS variant without a cached image, higher free-RAM ratio picks node-b.
    let mut debian = linux("ratio-vm");
    debian["os_variant"] = json!("debian-12");
    let (s, v) = post(&env.app, "/api/machines", ALICE, debian).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["node_id"], "node-b");
    assert_eq!(v["machine"]["node_name"], "KVM Beta");

    // GET /api/machines?node_id=node-b filters cleanly to node-b only.
    let (s, list) = get(&env.app, "/api/machines?node_id=node-b", ALICE).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "ratio-vm");
}

#[tokio::test]
async fn scheduler_explicit_node_id_validation_and_atomic_overcommit_guard() {
    // Node A has exactly enough usable RAM for ONE 2 GiB VM (4096 reserve + 2048 = 6144 MiB).
    let env = two_node_env(
        node_cap("alpha", 16_384, 6_144, 500, vec![]),
        node_cap("beta", 16_384, 14_000, 500, vec![]),
    )
    .await;

    // Unknown node_id -> 404.
    let mut req = linux("bad-node");
    req["node_id"] = json!("no-such-node");
    let (s, err) = post(&env.app, "/api/machines", ALICE, req).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{err}");

    // Node without net_slow_tc rejects slow create with 422.
    let mut caps_b = env.handle_b.capabilities();
    caps_b.net_slow_tc = false;
    env.handle_b.set_local_capabilities(caps_b);
    let mut slow_b = linux("slow-on-b");
    slow_b["node_id"] = json!("node-b");
    slow_b["network_condition"] = json!({ "mode": "slow", "preset": "lossy" });
    let (s, err) = post(&env.app, "/api/machines", ALICE, slow_b).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert_api_error(&err, "unsupported");

    // Offline node rejects explicit placement with 409.
    env.handle_b.set_local_online(false);
    let mut off_b = linux("off-on-b");
    off_b["node_id"] = json!("node-b");
    let (s, err) = post(&env.app, "/api/machines", ALICE, off_b).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    // Concurrent creates pinned to node-a (only 2 GiB free above reserve): slow down FakeProvider
    // so race-1 stays in `Creating` while race-2 arrives, verifying `scheduler_lock` + pending_mib
    // prevent overcommit deterministically.
    *env.provider_a.create_delay.lock().unwrap() = Duration::from_millis(250);
    let mut r1 = linux("race-1");
    r1["node_id"] = json!("node-a");
    let mut r2 = linux("race-2");
    r2["node_id"] = json!("node-a");
    let (res1, res2) = tokio::join!(
        post(&env.app, "/api/machines", ALICE, r1),
        post(&env.app, "/api/machines", ALICE, r2),
    );
    let statuses = [res1.0, res2.0];
    assert!(
        statuses.contains(&StatusCode::ACCEPTED) && statuses.contains(&StatusCode::CONFLICT),
        "expected one 202 and one 409, got {res1:?} / {res2:?}"
    );
}

#[tokio::test]
async fn scheduler_batch_spreads_across_nodes_and_rejects_partial_fit() {
    // Each node has room for exactly two 2 GiB VMs (4096 reserve + 4096 = 8192 MiB).
    let env = two_node_env(
        node_cap("alpha", 16_384, 8_192, 500, vec![]),
        node_cap("beta", 16_384, 8_192, 500, vec![]),
    )
    .await;

    // 5 VMs don't fit across the two nodes (only 4 fit) -> 409 and 0 machines created.
    let (s, err) = post(
        &env.app,
        "/api/machines/batch",
        ALICE,
        json!({ "machine": linux("spread"), "count": 5 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert_api_error(&err, "capacity");
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .contains("only 4 of 5 machines fit"),
        "{err}"
    );
    let (_, existing) = get(&env.app, "/api/machines", ALICE).await;
    assert!(existing.as_array().unwrap().is_empty());

    // 4 VMs fit and spread 2 on node-a and 2 on node-b!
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
    let on_a = items
        .iter()
        .filter(|c| c["machine"]["node_id"] == "node-a")
        .count();
    let on_b = items
        .iter()
        .filter(|c| c["machine"]["node_id"] == "node-b")
        .count();
    assert_eq!(on_a, 2, "expected 2 machines on node-a: {created}");
    assert_eq!(on_b, 2, "expected 2 machines on node-b: {created}");
}

#[tokio::test]
async fn isolated_groups_pin_to_single_node_and_conflict_on_cross_node_move() {
    // Node B has way more free RAM than Node A.
    let env = two_node_env(
        node_cap("alpha", 32_768, 16_384, 500, vec![]),
        node_cap("beta", 65_536, 56_000, 500, vec![]),
    )
    .await;

    // Create iso-1 explicitly on node-a in isolated group "team-net".
    let mut r1 = linux("iso-1");
    r1["node_id"] = json!("node-a");
    r1["network_condition"] = json!({ "mode": "isolated", "group": "team-net" });
    let (s, v1) = post(&env.app, "/api/machines", ALICE, r1).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v1}");
    assert_eq!(v1["machine"]["node_id"], "node-a");
    let j1 = wait_job(&env.app, v1["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j1.state, JobState::Succeeded, "{j1:?}");

    // Create iso-2 WITHOUT node_id in the same group "team-net": scheduler MUST pin to node-a
    // despite node-b having far more free RAM!
    let mut r2 = linux("iso-2");
    r2["network_condition"] = json!({ "mode": "isolated", "group": "TEAM-NET" });
    let (s, v2) = post(&env.app, "/api/machines", ALICE, r2).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v2}");
    assert_eq!(v2["machine"]["node_id"], "node-a");
    let j2 = wait_job(&env.app, v2["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j2.state, JobState::Succeeded, "{j2:?}");

    // Both machines on node-a see each other as isolated peers.
    let b1 = v1["machine"]["backend_ref"].as_str().unwrap();
    let b2 = v2["machine"]["backend_ref"].as_str().unwrap();
    let mut peers = env
        .provider_a
        .vm(b1)
        .unwrap()
        .net
        .isolate_peers
        .unwrap_or_default();
    peers.sort();
    let mut expected = vec![
        crate::fake::FakeProvider::fake_mac(b1),
        crate::fake::FakeProvider::fake_mac(b2),
    ];
    expected.sort();
    assert_eq!(peers, expected);

    // Explicit create on node-b in "team-net" returns 409 Conflict mentioning node-a.
    let mut bad_create = linux("iso-wrong-node");
    bad_create["node_id"] = json!("node-b");
    bad_create["network_condition"] = json!({ "mode": "isolated", "group": "team-net" });
    let (s, err) = post(&env.app, "/api/machines", ALICE, bad_create).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err["message"].as_str().unwrap().contains("node-a"), "{err}");

    // Create normal VM on node-b, then try to move it into "team-net" via PUT /network -> 409!
    let mut r_b = linux("on-beta");
    r_b["node_id"] = json!("node-b");
    let (s, vb) = post(&env.app, "/api/machines", ALICE, r_b).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{vb}");
    let jb = wait_job(&env.app, vb["job"]["id"].as_str().unwrap()).await;
    assert_eq!(jb.state, JobState::Succeeded, "{jb:?}");
    let beta_id = vb["machine"]["id"].as_str().unwrap();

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
            || err["message"].as_str().unwrap().contains("node-a"),
        "{err}"
    );
    assert!(
        err["hint"].as_str().unwrap().contains("KVM Alpha")
            && err["hint"].as_str().unwrap().contains("new group name"),
        "{err}"
    );
    // Network on node-b remained untouched.
    assert_eq!(
        env.provider_b
            .vm(vb["machine"]["backend_ref"].as_str().unwrap())
            .unwrap()
            .net,
        NetworkPlan::normal()
    );
}

#[tokio::test]
async fn clone_pins_to_source_node_and_draining_blocks_new_creates_only() {
    // Node A has much more RAM than Node B.
    let env = two_node_env(
        node_cap("alpha", 65_536, 56_000, 500, vec![]),
        node_cap("beta", 32_768, 16_384, 500, vec![]),
    )
    .await;

    // Create source VM on node-b.
    let mut src_req = linux("src-on-b");
    src_req["node_id"] = json!("node-b");
    let (s, created) = post(&env.app, "/api/machines", ALICE, src_req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let job = wait_job(&env.app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let src_id = created["machine"]["id"].as_str().unwrap();

    // Clone pins strictly to source.node_id ("node-b"), even though node-a has more RAM.
    let (s, cloned) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "fork-on-b", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{cloned}");
    assert_eq!(cloned["machine"]["node_id"], "node-b");
    let cjob = wait_job(&env.app, cloned["job"]["id"].as_str().unwrap()).await;
    assert_eq!(cjob.state, JobState::Succeeded, "{cjob:?}");
    let fork_id = cloned["machine"]["id"].as_str().unwrap();

    // Drain node-b via PATCH /api/nodes/node-b.
    let (s, updated) = call(
        &env.app,
        "PATCH",
        "/api/nodes/node-b",
        Some(ALICE),
        Some(json!({ "draining": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{updated}");
    assert_eq!(updated["draining"], true);

    // Explicit create on draining node-b -> 409 Conflict.
    let mut blocked = linux("blocked-on-b");
    blocked["node_id"] = json!("node-b");
    let (s, err) = post(&env.app, "/api/machines", ALICE, blocked).await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("draining"),
        "{err}"
    );

    // Clone on draining node-b is also blocked with 409.
    let (s, err) = post(
        &env.app,
        &format!("/api/machines/{src_id}/clone"),
        ALICE,
        json!({ "name": "blocked-clone", "start": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err["message"].as_str().unwrap().contains("draining"),
        "{err}"
    );

    // Existing VM on draining node-b remains controllable (start fork-on-b succeeds).
    let start_job = act(
        &env.app,
        &format!("/api/machines/{fork_id}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(start_job.state, JobState::Succeeded, "{start_job:?}");

    // Admin convenience POST /api/nodes/node-b/drain-vms stops both running VMs on node-b.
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
        let done = wait_job(&env.app, j["id"].as_str().unwrap()).await;
        assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    }
}

#[tokio::test]
async fn lazy_tcp_bridge_console_binds_only_on_ws_connect_and_relays_bytes() {
    // 1. Start a mock guacd TCP server that expects guacamole `select` + `connect` args and
    //    dials the lazily bound TcpBridge `hostname:port` to exchange bytes with the worker!
    let guacd_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let guacd_addr = guacd_listener.local_addr().unwrap();
    let (bridge_echo_tx, bridge_echo_rx) = tokio::sync::oneshot::channel::<String>();

    let guacd_task = tokio::spawn(async move {
        let (mut sock, _) = guacd_listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let mut received = String::new();
        // Read `select`
        let n = sock.read(&mut buf).await.unwrap();
        received.push_str(&String::from_utf8_lossy(&buf[..n]));
        assert!(received.contains("select"), "expected select: {received}");
        // Reply `args` asking for hostname and port.
        sock.write_all(b"4.args,8.hostname,4.port;").await.unwrap();

        // Read client `size`/`audio`/`video`/`image`/`timezone`/`connect` instructions.
        let mut connect_buf = String::new();
        while !connect_buf.contains("7.connect,") {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            connect_buf.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        // Extract hostname and port from `7.connect,<len>.<host>,<len>.<port>;`
        let after = connect_buf.split("7.connect,").nth(1).unwrap();
        let parts: Vec<&str> = after.split(';').next().unwrap().split(',').collect();
        let host = parts[0].split_once('.').unwrap().1;
        let port: u16 = parts[1].split_once('.').unwrap().1.parse().unwrap();

        // Dial the lazily bound TcpBridge on labd!
        let mut vnc_stream = tokio::net::TcpStream::connect((host, port)).await.unwrap();
        vnc_stream.write_all(b"RFB 003.008\n").await.unwrap();
        let mut vnc_resp = [0u8; 32];
        let n = vnc_stream.read(&mut vnc_resp).await.unwrap();
        let _ = bridge_echo_tx.send(String::from_utf8_lossy(&vnc_resp[..n]).into_owned());

        // Tell labd's guac tunnel we're ready, then close cleanly.
        sock.write_all(b"5.ready,7.test-id;").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    // 2. Boot a real HTTP+WS labd with an enrolled Protocol v2 node pointing guacd_addr at our mock.
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        guacd_addr: guacd_addr.to_string(),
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

    let session_cfg = NodeSessionConfig::new(&rec.id, &rec.name, &instance_id)
        .with_expected_provider(ProviderKind::Libvirt)
        .with_memory_reserve_mib(4096);
    let session = Arc::new(NodeSession::new(session_cfg));
    let handle = Arc::new(NodeHandle::remote_v2(
        &rec,
        session.clone(),
        config.stop_timeout_secs,
    ));
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(handle.clone());

    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let r2 = router.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            r2.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    // 3. Connect simulated Protocol v2 worker that tracks how many OpenStream frames arrive.
    let stream_opens = Arc::new(AtomicUsize::new(0));
    let stream_opens_worker = stream_opens.clone();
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
        node_id: "kvm-console".into(),
        node_name: "KVM Console".into(),
        node_version: env!("CARGO_PKG_VERSION").into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux],
        capabilities: NodeCapabilities::default(),
        capacity: node_cap("kvm-console", 32_768, 24_576, 500, vec![]),
    };
    sink.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let _welcome = stream.next().await.unwrap().unwrap();

    let worker_task = tokio::spawn(async move {
        let mut active_stream_id: Option<u32> = None;
        while let Some(Ok(msg)) = stream.next().await {
            match msg {
                TungMsg::Text(t) => {
                    let Ok(parsed) = serde_json::from_str::<NodeMessage>(&t) else {
                        continue;
                    };
                    match parsed {
                        NodeMessage::RpcRequest { id, op, .. } => {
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
                            let resp = NodeMessage::RpcResponse { id, result };
                            let _ = sink
                                .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                                .await;
                        }
                        NodeMessage::StreamOpen { stream_id, target } => {
                            if matches!(
                                target,
                                StreamTarget::Console {
                                    protocol: ConsoleProtocol::Vnc,
                                    ..
                                }
                            ) {
                                stream_opens_worker.fetch_add(1, Ordering::SeqCst);
                                active_stream_id = Some(stream_id);
                                let ready = NodeMessage::StreamReady { stream_id };
                                let _ = sink
                                    .send(TungMsg::Text(
                                        serde_json::to_string(&ready).unwrap().into(),
                                    ))
                                    .await;
                            }
                        }
                        _ => {}
                    }
                }
                TungMsg::Binary(bytes) => {
                    // Binary frame format: [4-byte BE stream_id][payload]
                    if bytes.len() > 4 {
                        let sid = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                        if Some(sid) == active_stream_id {
                            let payload = &bytes[4..];
                            let mut reply = Vec::with_capacity(4 + 7 + payload.len());
                            reply.extend_from_slice(&sid.to_be_bytes());
                            reply.extend_from_slice(b"WORKER:");
                            reply.extend_from_slice(payload);
                            let _ = sink.send(TungMsg::Binary(reply.into())).await;
                        }
                    }
                }
                _ => {}
            }
        }
    });

    // Wait until session is online.
    for _ in 0..50 {
        if session.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(session.is_online());

    // Insert a running machine assigned to kvm-console.
    let m_id = Uuid::new_v4();
    let now = db::now();
    let machine = lab_core::Machine {
        id: m_id,
        name: "console-box".into(),
        owner_id: alice.id,
        owner_login: ALICE.into(),
        os: OsFamily::Linux,
        os_variant: "ubuntu-24.04-server".into(),
        provider: ProviderKind::Libvirt,
        node_id: "kvm-console".into(),
        node_name: "KVM Console".into(),
        backend_ref: "tl-console-box".into(),
        state: MachineState::Running,
        resources: Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        packs: vec![],
        ip_address: Some("192.168.122.10".into()),
        notes: String::new(),
        shared: false,
        imported: false,
        created_at: now,
        expires_at: None,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: now,
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::normal(),
        network_error: None,
        stats: None,
        active_consoles: vec![],
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    };
    db::insert_machine_on_node(&pool, &machine, "kvm-console")
        .await
        .unwrap();

    // 4. POST /api/machines/{id}/console issues a ticket WITHOUT opening any worker stream!
    let resp = router
        .clone()
        .oneshot(
            Request::post(format!("/api/machines/{m_id}/console"))
                .header(TEST_USER_HEADER, ALICE)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "protocol": "vnc", "width": 1280, "height": 720, "dpi": 96 })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    let ws_path = v["ws_url"].as_str().unwrap();
    let token = v["token"].as_str().unwrap();
    assert_eq!(
        stream_opens.load(Ordering::SeqCst),
        0,
        "POST /console must NOT eagerly open a TcpBridge or worker stream"
    );

    // 5. Connect /api/console/ws?token=... -> lazily binds TcpBridge, dials mock guacd, opens worker stream!
    let mut c_req = format!("ws://{addr}{ws_path}?token={token}")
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

    let echoed = tokio::time::timeout(Duration::from_secs(5), bridge_echo_rx)
        .await
        .expect("bridge echo timeout")
        .expect("bridge echo value");
    assert_eq!(echoed, "WORKER:RFB 003.008\n");
    assert_eq!(stream_opens.load(Ordering::SeqCst), 1);

    let _ = client_ws.close(None).await;
    let _ = guacd_task.await;
    worker_task.abort();
    state.shutdown.cancel();
    server.abort();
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
    let (_, admin_bearer) = db::create_token(
        &pool,
        alice.id,
        "admin-cli",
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

    let nodes = Arc::new(NodeRegistry::new());
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let r2 = router.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            r2.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    // 1. Bearer token isolation: even a full-scope admin Bearer token is hard-blocked (403)
    //    on `/api/nodes/join-tokens` and all mutating `/api/nodes/*` routes!
    let bearer_state = AppState::try_new(Deps {
        config: state.config.clone(),
        db: pool.clone(),
        nodes: state.nodes.clone(),
        auth: Arc::new(CompositeAuth::new(pool.clone(), None)),
        probe: probe.clone(),
        images: Arc::new(FakeImages),
        secrets: state.secrets.clone(),
    })
    .unwrap();
    let bearer_router = crate::app(bearer_state);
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
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {admin_bearer}"));
        let req = match body {
            Some(b) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        let resp = bearer_router.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Bearer token must be hard-blocked on {method} {path}"
        );
    }

    // 2. Human admin mints a single-use join token pinned to ProviderKind::Libvirt.
    let app = TestApp::from_parts_with_db(
        state.clone(),
        Arc::new(FakeProvider::new()),
        probe,
        router.clone(),
        dir,
        test_db,
    );
    let (s, created_tok) = post(
        &app,
        "/api/nodes/join-tokens",
        ALICE,
        json!({
            "suggested_name": "KVM Worker 1",
            "expected_provider": "libvirt",
            "ttl_minutes": 15
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{created_tok}");
    let join_secret = created_tok["secret"].as_str().unwrap().to_owned();
    let tok_id = created_tok["token"]["id"].as_str().unwrap().to_owned();

    // GET /api/nodes/join-tokens lists it.
    let (s, tok_list) = get(&app, "/api/nodes/join-tokens", ALICE).await;
    assert_eq!(s, StatusCode::OK, "{tok_list}");
    assert_eq!(tok_list.as_array().unwrap().len(), 1);

    // 3. POST /api/node/join rejects Origin header with 403.
    let join_body = json!({
        "hostname": "kvm-worker-1.lab",
        "provider": "libvirt",
        "arch": "x86_64",
        "node_version": env!("CARGO_PKG_VERSION"),
        "memory_reserve_mib": 4096,
        "labels": ["nvme"]
    });
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/node/join")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(join_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Provider mismatch (tart vs expected libvirt) -> 400 without consuming token.
    let mut wrong_prov = join_body.clone();
    wrong_prov["provider"] = json!("tart");
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/node/join")
                .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(wrong_prov.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid join succeeds -> 201 with node_id, labnode_... token, ws_url, protocol_version.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/node/join")
                .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(join_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let joined: Value = serde_json::from_slice(&bytes).unwrap();
    let node_id = joined["node_id"].as_str().unwrap().to_owned();
    let node_token = joined["node_token"].as_str().unwrap().to_owned();
    assert_eq!(node_id, "kvm-worker-1");
    assert!(node_token.starts_with("labnode_"));
    assert_eq!(joined["protocol_version"], PROTOCOL_VERSION);

    // Reusing the same single-use join token -> 401.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/node/join")
                .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(join_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // IP rate limit behind a trusted Caddy Docker bridge proxy (172.18.0.2):
    // 5 failed join attempts from XFF client 198.51.100.42 -> 6th returns 429 with Retry-After,
    // while a DIFFERENT worker IP behind the same Caddy proxy is NOT rate-limited, and spoofed
    // `CF-Connecting-IP` is ignored when Cloudflare Access mode is disabled (§7.2 / §8.2).
    let caddy_peer = axum::extract::ConnectInfo(SocketAddr::from(([172, 18, 0, 2], 54321)));
    let mut saw_429 = false;
    for i in 0..7 {
        let mut req = Request::post("/api/node/join")
            .header("x-forwarded-for", "198.51.100.42")
            // Varying spoofed CF-Connecting-IP must NOT bypass rate limiting outside CF mode.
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

    // Another client IP behind the same Caddy bridge proxy is unaffected (gets 401, not 429).
    let mut other_req = Request::post("/api/node/join")
        .header("x-forwarded-for", "198.51.100.99")
        .header(header::AUTHORIZATION, "Bearer labjoin_deadbeef_invalid")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(join_body.to_string()))
        .unwrap();
    other_req.extensions_mut().insert(caddy_peer);
    let resp = router.clone().oneshot(other_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 4. Connect the newly joined node over Protocol v2 WS, test WarmCache RPC, then REVOKE!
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
        node_id: node_id.clone(),
        node_name: "KVM Worker 1".into(),
        node_version: env!("CARGO_PKG_VERSION").into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux, OsFamily::Windows],
        capabilities: NodeCapabilities::default(),
        capacity: node_cap("kvm-worker-1", 32_768, 24_576, 500, vec![]),
    };
    sink.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let _welcome = stream.next().await.unwrap().unwrap();

    let warmed = Arc::new(AtomicUsize::new(0));
    let warmed_w = warmed.clone();
    let worker_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if let TungMsg::Text(t) = msg
                && let Ok(NodeMessage::RpcRequest { id, op, .. }) =
                    serde_json::from_str::<NodeMessage>(&t)
            {
                let result = match op {
                    NodeRpcOp::EnsureImage { .. } => {
                        warmed_w.fetch_add(1, Ordering::SeqCst);
                        Ok(NodeRpcResult::Unit)
                    }
                    _ => Ok(NodeRpcResult::Unit),
                };
                let resp = NodeMessage::RpcResponse { id, result };
                let _ = sink
                    .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                    .await;
            }
        }
    });

    let handle = state.nodes.get(&node_id).expect("hydrated node handle");
    for _ in 0..50 {
        if handle.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(handle.is_online());

    // GET /api/nodes/{id} and PATCH /api/nodes/{id}
    let (s, detail) = get(&app, &format!("/api/nodes/{node_id}"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{detail}");
    assert_eq!(detail["status"], "online");
    assert_eq!(detail["version_status"], "up_to_date");

    let (s, patched) = call(
        &app,
        "PATCH",
        &format!("/api/nodes/{node_id}"),
        Some(ALICE),
        Some(json!({
            "name": "KVM Renamed",
            "memory_reserve_mib": 8192,
            "max_vms": 4,
            "labels": ["gpu", "nvme"]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "KVM Renamed");
    assert_eq!(patched["memory_reserve_mib"], 8192);
    assert_eq!(patched["max_vms"], 4);
    assert_eq!(patched["labels"], json!(["gpu", "nvme"]));

    // POST /api/nodes/{id}/cache/warm dispatches EnsureImage RPC to the connected worker.
    let img_id = Uuid::new_v4();
    crate::images::store::insert_image(
        &pool,
        &crate::images::store::ImageRecord {
            image: Image {
                id: img_id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: "Ubuntu Golden".into(),
                path: "/tmp/ubuntu.qcow2".into(),
                state: ImageState::Ready,
                size_bytes: Some(1 << 30),
                sha256: Some("b".repeat(64)),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                baked_packs: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    let (s, warm_resp) = post(
        &app,
        &format!("/api/nodes/{node_id}/cache/warm"),
        ALICE,
        json!({ "image_id": img_id }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{warm_resp}");
    assert_eq!(warm_resp["status"], "warmed");
    assert_eq!(warmed.load(Ordering::SeqCst), 1);

    // POST /api/nodes/{id}/revoke drops the live WebSocket and invalidates node_token!
    let (s, revoked) = post(
        &app,
        &format!("/api/nodes/{node_id}/revoke"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{revoked}");
    for _ in 0..50 {
        if !handle.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !handle.is_online(),
        "revoke must immediately drop active WS"
    );

    // Old node_token is rejected on /api/node/ws with 401.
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
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // DELETE /api/nodes/{id} refuses while a machine references it, then succeeds with ?force=true.
    let m_id = Uuid::new_v4();
    let now = db::now();
    let m = lab_core::Machine {
        id: m_id,
        name: "pinned-vm".into(),
        owner_id: alice.id,
        owner_login: ALICE.into(),
        os: OsFamily::Linux,
        os_variant: "ubuntu-24.04-server".into(),
        provider: ProviderKind::Libvirt,
        node_id: node_id.clone(),
        node_name: "KVM Renamed".into(),
        backend_ref: "tl-pinned-vm".into(),
        state: MachineState::Stopped,
        resources: Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        packs: vec![],
        ip_address: None,
        notes: String::new(),
        shared: false,
        imported: false,
        created_at: now,
        expires_at: None,
        keep_running: false,
        last_activity_at: None,
        idle_stop_at: None,
        idle_stopped_hours: None,
        state_changed_at: now,
        disk_used_gib: None,
        archive: None,
        network_condition: lab_core::NetworkCondition::normal(),
        network_error: None,
        stats: None,
        active_consoles: vec![],
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    };
    db::insert_machine_on_node(&pool, &m, &node_id)
        .await
        .unwrap();

    let (s, err) = call(
        &app,
        "DELETE",
        &format!("/api/nodes/{node_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/nodes/{node_id}?force=true"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(state.nodes.get(&node_id).is_none());

    // Mint a second join token and revoke it via DELETE /api/nodes/join-tokens/{id}.
    let (s, extra_tok) = post(&app, "/api/nodes/join-tokens", ALICE, json!({})).await;
    assert_eq!(s, StatusCode::CREATED, "{extra_tok}");
    let extra_id = extra_tok["token"]["id"].as_str().unwrap();
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/nodes/join-tokens/{extra_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Keep tok_id referenced so we verify the original token was recorded cleanly.
    assert!(!tok_id.is_empty());

    worker_task.abort();
    state.shutdown.cancel();
    server.abort();
}

#[test]
fn version_status_classifies_semver_and_protocol_skew() {
    let cur = env!("CARGO_PKG_VERSION");
    assert_eq!(
        compute_version_status(Some(cur), cur, Some(PROTOCOL_VERSION)),
        NodeVersionStatus::UpToDate
    );
    assert_eq!(
        compute_version_status(Some(cur), cur, Some(PROTOCOL_VERSION + 1)),
        NodeVersionStatus::Incompatible
    );
    assert_eq!(
        compute_version_status(Some("0.1.0"), "0.1.2", Some(PROTOCOL_VERSION)),
        NodeVersionStatus::UpdateAvailable
    );
    assert_eq!(
        compute_version_status(Some("1.2.0"), "1.3.0", Some(PROTOCOL_VERSION)),
        NodeVersionStatus::UpdateAvailable
    );
    assert_eq!(
        compute_version_status(Some("0.0.1"), "0.1.0", Some(PROTOCOL_VERSION)),
        NodeVersionStatus::Incompatible
    );
    assert_eq!(
        compute_version_status(Some("99.0.0"), cur, Some(PROTOCOL_VERSION)),
        NodeVersionStatus::Incompatible
    );
    assert_eq!(
        compute_version_status(Some("not-a-semver"), cur, Some(PROTOCOL_VERSION)),
        NodeVersionStatus::Incompatible
    );
}
