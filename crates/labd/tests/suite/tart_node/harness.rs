//! Shared WebSocket Protocol v2 test harness and simulated remote Tart Mac node for `labd`
//! integration tests.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{StatusCode, header};
use futures_util::{SinkExt as _, StreamExt as _};
use lab_core::{
    DiscoveredMachine, ExecOutput, MachineState, NodeCapabilities, NodeCapacity, OsFamily,
    Ownership, ProviderKind, Resources, Snapshot,
};
use lab_node::{
    NodeMessage, NodeRpcOp, NodeRpcResult, NodeSession, NodeSessionConfig, PROTOCOL_VERSION,
    RpcError,
};
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use crate::{ALICE, get};
use labd::capacity::FixedProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::db;
use labd::images::ImageLibrary;
use labd::providers::{NodeHandle, NodeRegistry};
use labd::state::{AppState, Deps};
use labd::test_support::{FakeProvider, HeaderIdentity, TestApp, roomy_host};

pub(super) fn default_mac_capacity(max_vms: u32, running_vms: u32) -> NodeCapacity {
    NodeCapacity {
        hostname: "macbook-pro.local".into(),
        memory_total_mib: 49_152,
        memory_available_mib: 36_864,
        memory_reserved_mib: 8_192,
        disk_total_gib: 1000,
        disk_free_gib: 300,
        cpu_threads: 14,
        max_vms,
        running_vms,
        cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
        ..NodeCapacity::default()
    }
}

pub(super) fn default_tart_capabilities() -> NodeCapabilities {
    NodeCapabilities {
        live_snapshots: false,
        hibernate: true,
        send_key: false,
        send_mouse: false,
        net_offline: false,
        net_isolated: false,
        net_slow_tc: false,
        flatten_disk: false,
        archive_export: false,
        domain_stats: false,
        cdrom_media: false,
        remote_update: false,
        thermal_sensors: false,
        battery_emulation: false,
        wifi_passthrough: false,
    }
}

pub(super) struct TartTestEnv {
    pub(super) app: TestApp,
    pub(super) session: Arc<NodeSession>,
    pub(super) node_token: String,
    pub(super) ws_url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for TartTestEnv {
    fn drop(&mut self) {
        self.app.state.shutdown.cancel();
        self.server.abort();
    }
}

pub(super) async fn tart_env(max_vms: u32, memory_reserve_mib: u64) -> TartTestEnv {
    let dir = tempfile::tempdir().expect("tempdir");
    let test_db = db::TestDb::create().await.expect("create test db");
    let config = Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..Config::default()
    };
    let db = test_db.pool.clone();
    let instance_id = db::instance_id(&db).await.expect("instance_id");
    db::ensure_local_node(&db, ProviderKind::Libvirt, config.memory_reserve_mib)
        .await
        .expect("seed local node");
    let (admin, _) = db::upsert_user(&db, ALICE, "alice")
        .await
        .expect("seed admin");
    let (_, raw_join) = db::create_join_token(
        &db,
        admin.id,
        Some("MacBook Pro"),
        Some(ProviderKind::Tart),
        900,
    )
    .await
    .expect("create join token");
    let (mac_rec, node_token) = db::claim_join_token_and_register_node(
        &db,
        &raw_join,
        "mac-node",
        "MacBook Pro",
        ProviderKind::Tart,
        "aarch64",
        memory_reserve_mib,
        Some(max_vms),
    )
    .await
    .expect("enroll mac-node");

    let session_cfg = NodeSessionConfig::new(&mac_rec.id, &mac_rec.name, &instance_id)
        .with_expected_provider(ProviderKind::Tart)
        .with_max_vms(Some(max_vms))
        .with_memory_reserve_mib(memory_reserve_mib);
    let session = Arc::new(NodeSession::new(session_cfg));
    let fake_libvirt = Arc::new(FakeProvider::new());
    let nodes = Arc::new(NodeRegistry::new());
    nodes.register(Arc::new(NodeHandle::local(
        db::LOCAL_NODE_ID,
        "Local host",
        fake_libvirt.clone(),
        config.memory_reserve_mib,
    )));
    nodes.register(Arc::new(NodeHandle::remote_v2(
        &mac_rec,
        session.clone(),
        config.stop_timeout_secs,
    )));

    let probe = Arc::new(FixedProbe::new(roomy_host()));
    let images = Arc::new(
        ImageLibrary::new(Catalog::embedded().clone(), config.data_dir.clone())
            .with_nodes(nodes.clone()),
    );
    let state = AppState::try_new(Deps {
        config,
        db,
        nodes,
        auth: Arc::new(HeaderIdentity),
        probe: probe.clone(),
        images,
        secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .expect("app state");
    labd::lifecycle::init(&state).await.expect("lifecycle init");

    let router = labd::app(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let serve_router = router.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            serve_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let app = TestApp::from_parts_with_db(state, fake_libvirt, probe, router, dir, test_db);
    get(&app, "/api/me", ALICE).await;

    TartTestEnv {
        app,
        session,
        node_token,
        ws_url: format!("ws://{addr}/api/node/ws"),
        server,
    }
}

pub(super) struct SimulatedMacNode {
    pub(super) vms: HashMap<String, (MachineState, Resources, Option<String>)>,
    pub(super) snapshots: HashMap<String, Vec<Snapshot>>,
    pub(super) suspendable: bool,
    pub(super) exec_log: Vec<(String, String, Vec<String>)>,
    pub(super) clipboard: String,
}

impl Default for SimulatedMacNode {
    fn default() -> Self {
        Self {
            vms: HashMap::new(),
            snapshots: HashMap::new(),
            suspendable: true,
            exec_log: Vec::new(),
            clipboard: String::new(),
        }
    }
}

pub(super) struct ConnectedNode {
    pub(super) state: Arc<Mutex<SimulatedMacNode>>,
    session: Arc<NodeSession>,
    heartbeat_tx: mpsc::UnboundedSender<NodeCapacity>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ConnectedNode {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ConnectedNode {
    pub(super) async fn send_heartbeat(&self, cap: NodeCapacity) {
        let mut expected = cap.clone();
        expected.memory_reserved_mib = self.session.node_info().memory_reserve_mib;
        let _ = self.heartbeat_tx.send(cap);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if self.session.capacity().as_ref() == Some(&expected) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "NodeSession did not observe updated heartbeat capacity {expected:?}; got {:?}",
                self.session.capacity()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub(super) async fn disconnect(self, session: &NodeSession) {
        self.task.abort();
        for _ in 0..50 {
            if !session.is_online() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("session did not transition offline after peer disconnect");
    }
}

pub(super) async fn connect_fake_node(
    env: &TartTestEnv,
    initial_cap: NodeCapacity,
) -> ConnectedNode {
    let mut req = env.ws_url.as_str().into_client_request().expect("ws req");
    req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", env.node_token).parse().unwrap(),
    );
    let (ws, resp) = tokio_tungstenite::connect_async(req)
        .await
        .expect("connect /api/node/ws");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    let (mut sink, mut stream) = ws.split();
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: "mac-node".into(),
        node_name: "MacBook Pro M4".into(),
        node_version: env!("CARGO_PKG_VERSION").into(),
        provider: ProviderKind::Tart,
        arch: "aarch64".into(),
        supported_os: vec![OsFamily::MacOs],
        capabilities: default_tart_capabilities(),
        capacity: initial_cap,
        target_triple: None,
        boot_id: None,
        min_protocol_version: None,
        max_protocol_version: None,
        update_report: None,
    };
    sink.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();

    // Wait for Welcome so the session is guaranteed Online before returning.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("welcome timeout")
        .expect("ws frame")
        .expect("ws ok");
    let TungMsg::Text(welcome_text) = first else {
        panic!("expected text Welcome, got {first:?}");
    };
    let welcome: NodeMessage = serde_json::from_str(&welcome_text).unwrap();
    assert!(matches!(
        welcome,
        NodeMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            ..
        }
    ));

    let state = Arc::new(Mutex::new(SimulatedMacNode::default()));
    let state_clone = state.clone();
    let (hb_tx, mut hb_rx) = mpsc::unbounded_channel::<NodeCapacity>();

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(cap) = hb_rx.recv() => {
                    let msg = NodeMessage::Heartbeat {
                        capacity: cap,
                        capabilities: default_tart_capabilities(),
                    };
                    if sink.send(TungMsg::Text(serde_json::to_string(&msg).unwrap().into())).await.is_err() {
                        break;
                    }
                }
                next = stream.next() => {
                    let Some(Ok(msg)) = next else { break };
                    match msg {
                        TungMsg::Text(t) => {
                            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str::<NodeMessage>(&t) else {
                                continue;
                            };
                            let result = handle_rpc(&state_clone, op);
                            let resp = NodeMessage::RpcResponse { id, result };
                            if sink.send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into())).await.is_err() {
                                break;
                            }
                        }
                        TungMsg::Ping(p) => {
                            let _ = sink.send(TungMsg::Pong(p)).await;
                        }
                        TungMsg::Close(_) => break,
                        _ => {}
                    }
                }
            }
        }
    });

    for _ in 0..50 {
        if env.session.is_online() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(env.session.is_online());

    ConnectedNode {
        state,
        session: env.session.clone(),
        heartbeat_tx: hb_tx,
        task,
    }
}

fn handle_rpc(
    state: &Arc<Mutex<SimulatedMacNode>>,
    op: NodeRpcOp,
) -> Result<NodeRpcResult, RpcError> {
    let mut s = state.lock().unwrap();
    match op {
        NodeRpcOp::List => {
            let list = s
                .vms
                .iter()
                .map(|(name, (st, res, _))| DiscoveredMachine {
                    backend_ref: name.clone(),
                    os_hint: Some(OsFamily::MacOs),
                    state: *st,
                    resources: res.clone(),
                    managed: true,
                    ownership: Ownership::Ours,
                    disk_used_bytes: Some(25 << 30),
                })
                .collect();
            Ok(NodeRpcResult::Machines(list))
        }
        NodeRpcOp::State { backend_ref } => s
            .vms
            .get(&backend_ref)
            .map(|(st, _, _)| NodeRpcResult::MachineState(*st))
            .ok_or_else(|| RpcError::not_found(format!("VM {backend_ref} not found"))),
        NodeRpcOp::Create { spec } => {
            let base = spec.base_image.as_ref().map(|img| match img {
                lab_node::ImageRef::Oci { reference } => reference.clone(),
                lab_node::ImageRef::Artifact { sha256, .. } => sha256.clone(),
                lab_node::ImageRef::LocalPath { path } => path.clone(),
            });
            s.vms.insert(
                spec.backend_name.clone(),
                (MachineState::Stopped, spec.resources, base),
            );
            Ok(NodeRpcResult::String(spec.backend_name))
        }
        NodeRpcOp::Clone { spec } => {
            let Some((st, res, base)) = s.vms.get(&spec.source_backend_ref).cloned() else {
                return Err(RpcError::not_found(format!(
                    "VM {} not found",
                    spec.source_backend_ref
                )));
            };
            if let Some(snap) = spec.snapshot.as_deref() {
                let has_snap = s
                    .snapshots
                    .get(&spec.source_backend_ref)
                    .is_some_and(|list| list.iter().any(|x| x.name == snap));
                if !has_snap {
                    return Err(RpcError::not_found(format!(
                        "Snapshot {snap:?} for {}",
                        spec.source_backend_ref
                    )));
                }
            } else if st == MachineState::Hibernated {
                return Err(RpcError::conflict(
                    format!(
                        "{} is hibernated and can't be cloned right now",
                        spec.source_backend_ref
                    ),
                    Some(
                        "Resume and stop it, use Force stop to discard its saved state, or clone from an offline snapshot.",
                    ),
                ));
            } else if st != MachineState::Stopped {
                return Err(RpcError::conflict(
                    format!("{} must be stopped before cloning", spec.source_backend_ref),
                    Some("Stop the macOS machine first, or clone from an offline snapshot."),
                ));
            }
            let target_res = spec.resources.unwrap_or(res);
            s.vms.insert(
                spec.target_backend_name.clone(),
                (MachineState::Stopped, target_res, base),
            );
            Ok(NodeRpcResult::String(spec.target_backend_name))
        }
        NodeRpcOp::Start { backend_ref } => {
            let entry = s
                .vms
                .get_mut(&backend_ref)
                .ok_or_else(|| RpcError::not_found("VM not found"))?;
            entry.0 = MachineState::Running;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::Stop {
            backend_ref, force, ..
        } => {
            let entry = s
                .vms
                .get_mut(&backend_ref)
                .ok_or_else(|| RpcError::not_found("VM not found"))?;
            if entry.0 == MachineState::Hibernated && !force {
                return Err(RpcError::conflict(
                    format!("{backend_ref} is hibernated"),
                    Some("Start it to resume, or use Force stop to discard its saved state."),
                ));
            }
            entry.0 = MachineState::Stopped;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::Hibernate { backend_ref } => {
            if !s.suspendable {
                return Err(RpcError::unsupported(
                    "Hibernating macOS VMs",
                    Some("Enable suspendable = true in lab-node config."),
                ));
            }
            let entry = s
                .vms
                .get_mut(&backend_ref)
                .ok_or_else(|| RpcError::not_found("VM not found"))?;
            match entry.0 {
                MachineState::Hibernated => Ok(NodeRpcResult::Unit),
                MachineState::Running => {
                    entry.0 = MachineState::Hibernated;
                    Ok(NodeRpcResult::Unit)
                }
                _ => Err(RpcError::conflict(
                    format!("{backend_ref} is not running"),
                    Some("Only running macOS machines can be hibernated."),
                )),
            }
        }
        NodeRpcOp::Delete { backend_ref } => {
            s.vms.remove(&backend_ref);
            s.snapshots.remove(&backend_ref);
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::Snapshots { backend_ref } => Ok(NodeRpcResult::Snapshots(
            s.snapshots.get(&backend_ref).cloned().unwrap_or_default(),
        )),
        NodeRpcOp::IpAddress { backend_ref } => {
            let running = s
                .vms
                .get(&backend_ref)
                .is_some_and(|(st, _, _)| *st == MachineState::Running);
            Ok(NodeRpcResult::OptString(
                running.then(|| "192.168.64.5".into()),
            ))
        }
        NodeRpcOp::GuestPing { backend_ref } => {
            let running = s
                .vms
                .get(&backend_ref)
                .is_some_and(|(st, _, _)| *st == MachineState::Running);
            Ok(NodeRpcResult::Bool(running))
        }
        NodeRpcOp::Snapshot {
            backend_ref,
            name,
            description,
        } => {
            if s.vms
                .get(&backend_ref)
                .is_some_and(|(st, _, _)| *st == MachineState::Running)
            {
                Err(RpcError::unsupported(
                    "Live snapshots while macOS is running",
                    Some("Stop the macOS machine first to take a snapshot."),
                ))
            } else {
                s.snapshots.entry(backend_ref).or_default().push(Snapshot {
                    name,
                    description,
                    created_at: OffsetDateTime::now_utc(),
                    is_current: false,
                    created_by: None,
                    size_bytes: None,
                    packs_snapshot: Vec::new(),
                    clean_packs: Vec::new(),
                });
                Ok(NodeRpcResult::Unit)
            }
        }
        NodeRpcOp::Resize {
            backend_ref,
            resources,
        } => {
            let entry = s
                .vms
                .get_mut(&backend_ref)
                .ok_or_else(|| RpcError::not_found("VM not found"))?;
            if entry.0 != MachineState::Stopped {
                return Err(RpcError::conflict("VM must be stopped to resize", None));
            }
            entry.1 = resources;
            Ok(NodeRpcResult::Unit)
        }
        NodeRpcOp::Exec {
            backend_ref,
            program,
            args,
            ..
        } => {
            s.exec_log
                .push((backend_ref, program.clone(), args.clone()));
            let joined = args.join(" ");
            if joined.contains("pbcopy") {
                if let Some(after) = joined.split("printf '%s' '").nth(1)
                    && let Some(b64) = after.split('\'').next()
                {
                    use base64::Engine as _;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    s.clipboard = String::from_utf8_lossy(&bytes).into_owned();
                }
                return Ok(NodeRpcResult::Exec(ExecOutput {
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                }));
            }
            if joined.contains("pbpaste") {
                use base64::Engine as _;
                let b64 = base64::engine::general_purpose::STANDARD.encode(s.clipboard.as_bytes());
                return Ok(NodeRpcResult::Exec(ExecOutput {
                    exit_code: 0,
                    stdout: format!("TESTLAB_CLIP_B64:{b64}\n"),
                    stderr: String::new(),
                }));
            }
            if joined.contains("kern.boottime") {
                return Ok(NodeRpcResult::Exec(ExecOutput {
                    exit_code: 0,
                    stdout: "42\n".into(),
                    stderr: String::new(),
                }));
            }
            Ok(NodeRpcResult::Exec(ExecOutput {
                exit_code: 0,
                stdout: format!("ran:{program}:{joined}\n"),
                stderr: String::new(),
            }))
        }
        _ => Err(RpcError::unsupported("not needed in mock", None)),
    }
}
