//! Wave 1A tests: PostgreSQL advisory leader-lock self-fencing, `NodeRegistry` + `node_for`,
//! `(node_id, backend_ref)` reconciler/DB keying, offline-node reconciler skip, Protocol v2
//! `lab-node::NodeSession` live WebSocket handshake, and §3.2 disconnect recovery invariants.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::http::{StatusCode, header};
use futures_util::SinkExt as _;
use lab_core::{
    DiscoveredMachine, JobState, LabError, Machine, MachineState, NodeCapabilities, NodeCapacity,
    OsFamily, Ownership, Provider, ProviderKind, Resources,
};
use lab_node::{NodeMessage, NodeRpcOp, NodeRpcResult, NodeSession, NodeSessionConfig};
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::*;
use crate::api::nodes::generate_node_token;
use crate::capacity::FixedProbe;
use crate::config::Config;
use crate::db::{self, LEADER_LOCK_KEY, LeaderLock};
use crate::providers::{NodeHandle, NodeRegistry};
use crate::services::machines::node_for;
use crate::state::{AppState, Deps};

/// Helper to assemble a multi-node `TestApp` with two independent local-transport fake nodes
/// (`node-a` and `node-b`) backed by an isolated PostgreSQL database.
struct MultiNodeEnv {
    app: TestApp,
    provider_a: Arc<FakeProvider>,
    provider_b: Arc<FakeProvider>,
    handle_a: Arc<NodeHandle>,
    handle_b: Arc<NodeHandle>,
}

async fn multi_node_env() -> MultiNodeEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = db::TestDb::create().await.expect("create test db");
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        archive_dir: Some(dir.path().join("archive")),
        ..Config::default()
    };
    std::fs::create_dir_all(dir.path().join("archive")).unwrap();
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();
    let (_, hash_a) = generate_node_token();
    let (_, hash_b) = generate_node_token();
    db::ensure_static_node(
        &pool,
        "node-a",
        "KVM Alpha",
        ProviderKind::Libvirt,
        &hash_a,
        None,
        config.memory_reserve_mib,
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
        config.memory_reserve_mib,
    )
    .await
    .unwrap();

    let provider_a = Arc::new(FakeProvider::new());
    let provider_b = Arc::new(FakeProvider::new());
    let handle_a = Arc::new(NodeHandle::local(
        "node-a",
        "KVM Alpha",
        provider_a.clone(),
        config.memory_reserve_mib,
    ));
    let handle_b = Arc::new(NodeHandle::local(
        "node-b",
        "KVM Beta",
        provider_b.clone(),
        config.memory_reserve_mib,
    ));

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
    MultiNodeEnv {
        app,
        provider_a,
        provider_b,
        handle_a,
        handle_b,
    }
}

fn sample_machine(
    owner_id: Uuid,
    owner_login: &str,
    name: &str,
    backend_ref: &str,
    state: MachineState,
) -> Machine {
    let now = db::now();
    Machine {
        id: Uuid::new_v4(),
        name: name.to_owned(),
        owner_id,
        owner_login: owner_login.to_owned(),
        os: OsFamily::Linux,
        os_variant: "debian-12".to_owned(),
        provider: ProviderKind::Libvirt,
        node_id: String::new(),
        node_name: String::new(),
        backend_ref: backend_ref.to_owned(),
        state,
        resources: Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
        packs: Vec::new(),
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
        active_consoles: Vec::new(),
        forked_from_machine_id: None,
        forked_from_machine_name: None,
        forked_from_snapshot: None,
    }
}

#[tokio::test]
async fn leader_lock_keepalive_self_fences_when_backend_terminated() {
    let test_db = db::TestDb::create().await.unwrap();
    let lock = LeaderLock::acquire(&test_db.url)
        .await
        .expect("acquire leader lock");
    let shutdown = CancellationToken::new();
    let tracker = TaskTracker::new();
    let fenced = lock.spawn_keepalive(shutdown.clone(), &tracker, Duration::from_millis(50));

    // Terminate ONLY this test database's PostgreSQL backend session holding the advisory lock.
    let terminated: bool = sqlx::query_scalar(
        "SELECT COALESCE(bool_or(pg_terminate_backend(pid)), FALSE)
         FROM pg_locks
         WHERE locktype = 'advisory'
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND objsubid = 1
           AND granted
           AND ((classid::bigint << 32) | objid::bigint) = $1",
    )
    .bind(LEADER_LOCK_KEY)
    .fetch_one(&test_db.pool)
    .await
    .unwrap();
    assert!(
        terminated,
        "expected an active leader-lock backend in pg_locks"
    );

    tokio::time::timeout(Duration::from_secs(5), shutdown.cancelled())
        .await
        .expect("keepalive must cancel shutdown promptly after lock loss");
    assert!(
        fenced.load(Ordering::Acquire),
        "fenced flag must be set when keepalive loses the advisory lock"
    );
    tracker.close();
    tokio::time::timeout(Duration::from_secs(5), tracker.wait())
        .await
        .expect("tracker drains cleanly");
}

#[tokio::test]
async fn node_registry_and_node_for_fast_fail_when_offline_or_unknown() {
    let env = multi_node_env().await;

    assert_eq!(env.app.state.nodes.online_nodes().len(), 2);
    assert!(node_for(&env.app.state, "node-a").is_ok());
    assert!(node_for(&env.app.state, "node-b").is_ok());

    // Unknown node fails fast with Backend error.
    let err = node_for(&env.app.state, "does-not-exist").err().unwrap();
    assert!(matches!(err, LabError::Backend { .. }), "{err:?}");

    // Offline node fails fast with Backend error mentioning offline.
    env.handle_b.set_local_online(false);
    assert_eq!(env.app.state.nodes.online_nodes().len(), 1);
    let err = node_for(&env.app.state, "node-b").err().unwrap();
    assert!(
        matches!(err, LabError::Backend { ref message, .. } if message.to_lowercase().contains("offline")),
        "{err:?}"
    );
}

#[tokio::test]
async fn reconciler_keys_by_node_id_and_skips_offline_nodes() {
    let env = multi_node_env().await;
    let (alice, _) = db::upsert_user(&env.app.state.db, ALICE, "alice")
        .await
        .unwrap();

    // Two distinct nodes hold VMs with the EXACT same backend_ref ("tl-shared-ref"):
    // node-a has it Running, node-b has it Stopped.
    let m_a = sample_machine(
        alice.id,
        "alice",
        "alpha-vm",
        "tl-shared-ref",
        MachineState::Stopped,
    );
    let m_b = sample_machine(
        alice.id,
        "alice",
        "beta-vm",
        "tl-shared-ref",
        MachineState::Running,
    );
    db::insert_machine_on_node(&env.app.state.db, &m_a, "node-a")
        .await
        .unwrap();
    db::insert_machine_on_node(&env.app.state.db, &m_b, "node-b")
        .await
        .unwrap();

    // Verify DB UNIQUE(node_id, backend_ref) blocks duplicates on the same node.
    let dup = sample_machine(
        alice.id,
        "alice",
        "alpha-dup",
        "tl-shared-ref",
        MachineState::Stopped,
    );
    assert!(
        db::insert_machine_on_node(&env.app.state.db, &dup, "node-a")
            .await
            .is_err(),
        "duplicate (node_id, backend_ref) must violate UNIQUE constraint"
    );

    env.provider_a.add_ours(
        "tl-shared-ref",
        MachineState::Running,
        m_a.resources.clone(),
    );
    env.provider_b.add_ours(
        "tl-shared-ref",
        MachineState::Stopped,
        m_b.resources.clone(),
    );

    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    let got_a = db::get_machine(&env.app.state.db, m_a.id)
        .await
        .unwrap()
        .unwrap();
    let got_b = db::get_machine(&env.app.state.db, m_b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_a.state, MachineState::Running);
    assert_eq!(got_b.state, MachineState::Stopped);

    // Take node-b offline and wipe its provider state: reconciler must skip node-b entirely,
    // leaving m_b in its last-known Stopped state (never Unknown, never deleted).
    env.handle_b.set_local_online(false);
    env.provider_b.delete("tl-shared-ref").await.unwrap();

    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    let got_b = db::get_machine(&env.app.state.db, m_b.id)
        .await
        .unwrap()
        .expect("offline node machine must not be deleted");
    assert_eq!(
        got_b.state,
        MachineState::Stopped,
        "offline node machine must retain last-known state, never Unknown"
    );

    // Bring node-b back online with the VM Running: reconciler catches up.
    env.provider_b.add_ours(
        "tl-shared-ref",
        MachineState::Running,
        m_b.resources.clone(),
    );
    env.handle_b.set_local_online(true);
    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    let got_b = db::get_machine(&env.app.state.db, m_b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got_b.state, MachineState::Running);
}

#[tokio::test]
async fn disconnect_recovery_create_setup_incomplete_not_flipped_to_healthy() {
    let env = multi_node_env().await;
    let (alice, _) = db::upsert_user(&env.app.state.db, ALICE, "alice")
        .await
        .unwrap();

    let m = sample_machine(
        alice.id,
        "alice",
        "half-built",
        "tl-half-built",
        MachineState::Error,
    );
    db::insert_machine_on_node(&env.app.state.db, &m, "node-a")
        .await
        .unwrap();
    db::set_machine_setup_incomplete(&env.app.state.db, m.id, true)
        .await
        .unwrap();
    env.provider_a
        .add_ours("tl-half-built", MachineState::Running, m.resources.clone());

    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    let got = db::get_machine(&env.app.state.db, m.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got.state,
        MachineState::Error,
        "reconciler must never silently flip a setup_incomplete Error VM to healthy Running"
    );
}

#[tokio::test]
async fn disconnect_recovery_delete_stays_deleting_and_reconciles_on_reconnect() {
    let env = multi_node_env().await;
    let (alice, _) = db::upsert_user(&env.app.state.db, ALICE, "alice")
        .await
        .unwrap();

    let m = sample_machine(
        alice.id,
        "alice",
        "del-drop",
        "tl-del-drop",
        MachineState::Stopped,
    );
    db::insert_machine_on_node(&env.app.state.db, &m, "node-a")
        .await
        .unwrap();
    env.provider_a
        .add_ours("tl-del-drop", MachineState::Stopped, m.resources.clone());

    // Inject a Backend error (disconnect mid-delete).
    *env.provider_a.fail_method.lock().unwrap() =
        Some(("delete".into(), "node disconnected mid-delete".into()));

    let (status, resp) = call(
        &env.app,
        "DELETE",
        &format!("/api/machines/{}", m.id),
        Some(ALICE),
        Some(json!({ "confirm_name": m.name })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resp}");
    let job = wait_job(&env.app, resp["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");

    // §3.2 invariant: state remains Deleting (never overwritten to Error).
    let got = db::get_machine(&env.app.state.db, m.id)
        .await
        .unwrap()
        .expect("row stays in Deleting until confirmed gone");
    assert_eq!(got.state, MachineState::Deleting);

    // Simulate node reconnecting after the VM was actually deleted on the hypervisor.
    env.provider_a.delete("tl-del-drop").await.unwrap();
    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    assert!(
        db::get_machine(&env.app.state.db, m.id)
            .await
            .unwrap()
            .is_none(),
        "reconciler must automatically remove the Deleting row once domain is confirmed gone"
    );
}

#[tokio::test]
async fn disconnect_recovery_clone_preserves_child_owner_on_uncertain_disconnect() {
    let env = multi_node_env().await;
    // Alice signs in first (first_admin), Bob owns the source machine.
    let _ = get(&env.app, "/api/me", ALICE).await;
    let (bob, _) = db::upsert_user(&env.app.state.db, BOB, "bob")
        .await
        .unwrap();

    let src = sample_machine(
        bob.id,
        "bob",
        "bob-src",
        "tl-bob-src",
        MachineState::Stopped,
    );
    db::insert_machine_on_node(&env.app.state.db, &src, "node-a")
        .await
        .unwrap();
    env.provider_a
        .add_ours("tl-bob-src", MachineState::Stopped, src.resources.clone());

    // Simulate uncertain disconnect during clone: the node drops offline right as `clone_machine`
    // fires and fails with a Backend error.
    let handle_a = env.handle_a.clone();
    *env.provider_a.on_mutate.lock().unwrap() = Some(Arc::new(move |method| {
        if method == "clone_machine" {
            handle_a.set_local_online(false);
        }
    }));
    *env.provider_a.fail_method_error.lock().unwrap() = Some((
        "clone_machine".into(),
        LabError::backend("ws disconnected during clone", None),
    ));
    let (status, resp) = post(
        &env.app,
        &format!("/api/machines/{}/clone", src.id),
        BOB,
        json!({ "name": "bob-fork", "start": false }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resp}");
    let child_id: Uuid = resp["machine"]["id"].as_str().unwrap().parse().unwrap();

    let job = wait_job(&env.app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");

    // §3.2 invariant: child DB row is preserved under BOB in Error + setup_incomplete.
    let child = db::get_machine(&env.app.state.db, child_id)
        .await
        .unwrap()
        .expect("child row must be preserved on uncertain disconnect");
    assert_eq!(child.owner_id, bob.id);
    assert_eq!(child.state, MachineState::Error);
    assert!(
        db::is_machine_setup_incomplete(&env.app.state.db, child_id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn disconnect_recovery_archive_remove_exported_not_found_and_error_preserves_archive() {
    let env = multi_node_env().await;
    let (alice, _) = db::upsert_user(&env.app.state.db, ALICE, "alice")
        .await
        .unwrap();

    // Case 1: `remove_exported` returns NotFound (already deleted before WS blip) -> succeeds.
    let m1 = sample_machine(
        alice.id,
        "alice",
        "arch-nf",
        "tl-arch-nf",
        MachineState::Stopped,
    );
    db::insert_machine_on_node(&env.app.state.db, &m1, "node-a")
        .await
        .unwrap();
    env.provider_a
        .add_ours("tl-arch-nf", MachineState::Stopped, m1.resources.clone());
    *env.provider_a.fail_method_error.lock().unwrap() = Some((
        "remove_exported".into(),
        LabError::not_found("VM tl-arch-nf"),
    ));

    let (status, resp) = post(
        &env.app,
        &format!("/api/machines/{}/archive", m1.id),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resp}");
    let j1 = wait_job(&env.app, resp["id"].as_str().unwrap()).await;
    assert_eq!(j1.state, JobState::Succeeded, "{j1:?}");
    let got1 = db::get_machine(&env.app.state.db, m1.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got1.state, MachineState::Archived);
    assert!(got1.archive.is_some());

    // Case 2: `remove_exported` returns Backend disconnect error -> archive directory and DB
    // archive record are NEVER deleted!
    let m2 = sample_machine(
        alice.id,
        "alice",
        "arch-err",
        "tl-arch-err",
        MachineState::Stopped,
    );
    db::insert_machine_on_node(&env.app.state.db, &m2, "node-a")
        .await
        .unwrap();
    env.provider_a
        .add_ours("tl-arch-err", MachineState::Stopped, m2.resources.clone());
    *env.provider_a.fail_method_error.lock().unwrap() = Some((
        "remove_exported".into(),
        LabError::backend("node disconnected before remove_exported", None),
    ));

    let (status, resp) = post(
        &env.app,
        &format!("/api/machines/{}/archive", m2.id),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resp}");
    let j2 = wait_job(&env.app, resp["id"].as_str().unwrap()).await;
    // §3.2 invariant: surfaces an actionable cleanup warning and NEVER deletes the promoted
    // archive directory or its manifest.json.
    assert_eq!(j2.state, JobState::Failed, "{j2:?}");
    let err = j2.error.as_ref().expect("cleanup warning error");
    assert!(
        err.message.contains("Archive was saved"),
        "expected preserved-archive warning: {err:?}"
    );
    let archive_root = env
        .app
        .state
        .config
        .archive_dir
        .as_ref()
        .unwrap()
        .join("machines");
    let preserved_manifests: Vec<_> = std::fs::read_dir(&archive_root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("arch-err-"))
        .map(|e| e.path().join("manifest.json"))
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(
        preserved_manifests.len(),
        1,
        "promoted archive directory and manifest.json must NEVER be deleted on remove_exported error"
    );
}

#[tokio::test]
async fn disconnect_recovery_restore_adopts_target_node_without_duplicate() {
    let env = multi_node_env().await;
    let (alice, _) = db::upsert_user(&env.app.state.db, ALICE, "alice")
        .await
        .unwrap();

    // Machine originally lived on node-a, was archived, and started restoring to node-b before
    // a WS disconnect interrupted the Restore job right after ImportFromArtifact created the VM.
    let m = sample_machine(
        alice.id,
        "alice",
        "restoring-vm",
        "tl-restored-vm",
        MachineState::Creating,
    );
    db::insert_machine_on_node(&env.app.state.db, &m, "node-a")
        .await
        .unwrap();
    db::set_machine_restore_target(&env.app.state.db, m.id, Some("node-b"))
        .await
        .unwrap();
    env.provider_b
        .add_ours("tl-restored-vm", MachineState::Stopped, m.resources.clone());

    crate::reconciler::reconcile_once(&env.app.state)
        .await
        .unwrap();

    let all = db::list_machines(&env.app.state.db).await.unwrap();
    assert_eq!(
        all.len(),
        1,
        "reconciler must adopt into existing row, not create a duplicate imported VM"
    );
    let got = &all[0];
    assert_eq!(got.id, m.id);
    assert_eq!(got.state, MachineState::Stopped);
    assert_eq!(
        db::machine_node_id(&env.app.state.db, m.id)
            .await
            .unwrap()
            .as_deref(),
        Some("node-b")
    );
    assert_eq!(
        db::get_machine_restore_target(&env.app.state.db, m.id)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn disconnect_recovery_reaps_orphaned_build_vms_on_node_reconnect() {
    let env = multi_node_env().await;

    // Persist an active build VM record and a live running build VM on node-a, with no active
    // BuildGolden/CloudBuild job in memory.
    db::register_active_build_vm(&env.app.state.db, "node-a", "tl-golden-orphaned-1", None)
        .await
        .unwrap();
    env.provider_a.add_ours(
        "tl-golden-orphaned-1",
        MachineState::Running,
        Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
    );

    crate::api::nodes::on_node_connected(&env.app.state, &env.handle_a).await;

    // Wait briefly for the spawned reap task to finish.
    for _ in 0..50 {
        let remaining = db::list_active_build_vms(&env.app.state.db, "node-a")
            .await
            .unwrap();
        if remaining.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        db::list_active_build_vms(&env.app.state.db, "node-a")
            .await
            .unwrap()
            .is_empty(),
        "active_build_vms row must be cleared after reconnect reap"
    );
    assert!(
        matches!(
            env.provider_a.state("tl-golden-orphaned-1").await,
            Err(LabError::NotFound { .. })
        ),
        "orphaned running tl-golden-* build VM must be stopped and deleted on node reconnect"
    );
}

#[tokio::test]
async fn protocol_v2_node_session_ws_handshake_and_rpc_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    let instance_id = db::instance_id(&pool).await.unwrap();
    let (admin, _) = db::upsert_user(&pool, ALICE, "alice").await.unwrap();

    // Issue a join token and atomically claim it to enroll a Protocol v2 node in Postgres.
    let (_tok_rec, raw_join) = db::create_join_token(
        &pool,
        admin.id,
        Some("Worker One"),
        Some(ProviderKind::Libvirt),
        900,
    )
    .await
    .unwrap();
    let (rec, node_token) = db::claim_join_token_and_register_node(
        &pool,
        &raw_join,
        "kvm-worker-1",
        "Worker One",
        ProviderKind::Libvirt,
        "x86_64",
        4096,
        None,
    )
    .await
    .unwrap();

    let session_cfg = NodeSessionConfig::new(&rec.id, &rec.name, &instance_id)
        .with_expected_provider(ProviderKind::Libvirt)
        .with_memory_reserve_mib(rec.memory_reserve_mib);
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
        db: pool,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: Arc::new(FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let r2 = router.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            r2.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    // Connect a Protocol v2 worker client to `/api/node/ws` with `Authorization: Bearer <token>`.
    let mut ws_req = format!("ws://{addr}/api/node/ws")
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        header::AUTHORIZATION,
        header::HeaderValue::from_str(&format!("Bearer {node_token}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

    let hello = NodeMessage::Hello {
        protocol_version: lab_node::PROTOCOL_VERSION,
        node_id: "kvm-worker-1".into(),
        node_name: "Worker One".into(),
        node_version: "0.2.0".into(),
        provider: ProviderKind::Libvirt,
        arch: "x86_64".into(),
        supported_os: vec![OsFamily::Linux, OsFamily::Windows],
        capabilities: NodeCapabilities {
            live_snapshots: true,
            hibernate: true,
            send_key: true,
            send_mouse: true,
            net_offline: true,
            net_isolated: true,
            net_slow_tc: true,
            flatten_disk: true,
            archive_export: true,
            domain_stats: true,
        },
        capacity: NodeCapacity {
            hostname: "kvm-worker-1.local".into(),
            memory_total_mib: 65_536,
            memory_available_mib: 48_000,
            memory_reserved_mib: 4_096,
            disk_total_gib: 1000,
            disk_free_gib: 800,
            cpu_threads: 16,
            max_vms: 0,
            running_vms: 1,
            cached_images: vec!["sha256-test".into()],
        },
    };
    ws.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();

    // Expect Welcome carrying labd's ADR-0003 instance_id.
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let TungMsg::Text(txt) = frame else {
        panic!("expected text Welcome frame, got {frame:?}");
    };
    let welcome: NodeMessage = serde_json::from_str(&txt).unwrap();
    match welcome {
        NodeMessage::Welcome {
            protocol_version,
            labd_instance_id,
            ..
        } => {
            assert_eq!(protocol_version, lab_node::PROTOCOL_VERSION);
            assert_eq!(labd_instance_id, instance_id);
        }
        other => panic!("expected Welcome, got {other:?}"),
    }

    // Spawn worker loop to answer one `List` RPC over the live WebSocket.
    let worker = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws.next().await {
            if let TungMsg::Text(txt) = msg
                && let Ok(NodeMessage::RpcRequest {
                    id,
                    op: NodeRpcOp::List,
                    ..
                }) = serde_json::from_str::<NodeMessage>(&txt)
            {
                let resp = NodeMessage::RpcResponse {
                    id,
                    result: Ok(NodeRpcResult::Machines(vec![DiscoveredMachine {
                        backend_ref: "tl-v2-vm-1".into(),
                        state: MachineState::Running,
                        resources: Resources {
                            vcpus: 2,
                            memory_mib: 2048,
                            disk_gib: 20,
                        },
                        os_hint: Some(OsFamily::Linux),
                        disk_used_bytes: None,
                        managed: true,
                        ownership: Ownership::Ours,
                    }])),
                };
                let _ = ws
                    .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                    .await;
                break;
            }
        }
    });

    // Wait for node handle to report Online and verify live RPC via RemoteProvider.
    for _ in 0..50 {
        if handle.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(handle.is_online(), "Protocol v2 node should be online");

    let provider = node_for(&state, "kvm-worker-1").unwrap().provider();
    let listed = provider.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].backend_ref, "tl-v2-vm-1");

    let _ = worker.await;
    state.shutdown.cancel();
    server.abort();
}

#[tokio::test]
async fn disconnect_recovery_make_image_preserves_safety_snapshot_and_image_row() {
    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let pool = test_db.pool.clone();
    db::ensure_local_node(&pool, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .unwrap();
    let provider = Arc::new(FakeProvider::new());
    let handle = Arc::new(NodeHandle::local(
        "local",
        "Local",
        provider.clone(),
        config.memory_reserve_mib,
    ));
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(handle.clone());
    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let lib = Arc::new(crate::images::ImageLibrary::new(
        crate::catalog::Catalog::embedded().clone(),
        dir.path().to_owned(),
    ));
    let state = AppState::try_new(Deps {
        config,
        db: pool.clone(),
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images: lib,
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());
    let app = TestApp::from_parts_with_db(state, provider.clone(), probe, router, dir, test_db);

    let (alice, _) = db::upsert_user(&pool, ALICE, "alice").await.unwrap();
    let golden_id = Uuid::new_v4();
    let golden_path = app.state.config.data_dir.join("images/golden/ubuntu.qcow2");
    std::fs::create_dir_all(golden_path.parent().unwrap()).unwrap();
    std::fs::write(&golden_path, b"fake qcow2").unwrap();
    crate::images::store::insert_image(
        &pool,
        &crate::images::store::ImageRecord {
            image: lab_core::Image {
                id: golden_id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: lab_core::ImageKind::Golden,
                name: "Ubuntu 24.04".into(),
                path: golden_path.to_string_lossy().into_owned(),
                managed: true,
                state: lab_core::ImageState::Ready,
                size_bytes: Some(10),
                sha256: None,
                job_id: None,
                error: None,
                created_at: db::now(),
                used_by: 0,
                used_by_names: Vec::new(),
                custom: None,
                baked_packs: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    let mut m = sample_machine(
        alice.id,
        "alice",
        "img-src",
        "tl-img-src",
        MachineState::Running,
    );
    m.os_variant = "ubuntu-24.04-server".into();
    db::insert_machine_on_node(&pool, &m, "local")
        .await
        .unwrap();
    provider.add_ours("tl-img-src", MachineState::Running, m.resources.clone());
    // Seed a guest row pointing at the golden image so MakeImage treats it as a Linux base VM.
    crate::images::store::insert_guest(
        &pool,
        &app.state.secrets,
        &crate::images::store::GuestRecord {
            machine_id: m.id,
            image_id: Some(golden_id),
            hostname: "img-src".into(),
            username: "lab".into(),
            password: "secret".into(),
            seed_path: None,
        },
    )
    .await
    .unwrap();

    // Simulate node disconnect right when `flatten_disk` starts: both `flatten_disk` AND
    // `revert` fail with Backend errors and the node drops offline.
    let provider_for_hook = provider.clone();
    let handle_for_hook = handle.clone();
    *provider.on_mutate.lock().unwrap() = Some(Arc::new(move |method| {
        if method == "flatten_disk" {
            handle_for_hook.set_local_online(false);
            *provider_for_hook.fail_next.lock().unwrap() =
                Some("node disconnected mid-flatten".into());
        } else if method == "revert" {
            *provider_for_hook.fail_next.lock().unwrap() =
                Some("node still offline during revert".into());
        }
    }));

    let (status, resp) = post(
        &app,
        &format!("/api/machines/{}/make-image", m.id),
        ALICE,
        json!({ "name": "Disconnected Golden", "description": "test" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resp}");
    let iid: Uuid = resp["image"]["id"].as_str().unwrap().parse().unwrap();
    let job = wait_job(&app, resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");

    // §3.2 invariant: before-base-image safety snapshot is preserved on the VM, and the failed
    // image row is preserved in DB so the operator can see and recover cleanly.
    let vm = provider.vm("tl-img-src").unwrap();
    assert!(
        vm.snapshots
            .iter()
            .any(|s| s.name == crate::images::custom::SAFETY_SNAPSHOT),
        "before-base-image safety snapshot must be preserved on disconnect: {:?}",
        vm.snapshots
    );
    let img_row = crate::images::store::get_image(&pool, iid)
        .await
        .unwrap()
        .expect("failed image row must be preserved when node disconnects before revert");
    assert_eq!(img_row.image.state, lab_core::ImageState::Failed);
}
