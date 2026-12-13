//! Consolidated live KVM integration suite (ADR-0007 pure-controller `labd` + outbound
//! `lab-node` worker over loopback WebSocket + isolated PostgreSQL database).
//!
//! All tests in this binary are `#[ignore]` and require a Linux KVM host with `libvirtd`,
//! a built `lab-node` binary (`LAB_NODE_BIN` or on `PATH`), and cached golden images under
//! `$LAB_TEST_ROOT/cache/` (default `/srv/testlab/test-scratch`).
//!
//! Run a single scenario:
//! ```bash
//! cargo test -p labd --test live_kvm live_kvm_machine_lifecycle_pack_and_snapshot -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Safety invariants:
//! - Every test allocates an isolated PostgreSQL database (`tl_live_*`) and drops it with
//!   `DROP DATABASE ... WITH (FORCE)` on drop (never mutates the shared template database).
//! - Refuses `$LAB_TEST_ROOT` inside `/var/lib/testlab`.
//! - Spawns `lab-node` with `.kill_on_drop(true)` and tears down the `labd` listener on drop.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::{SinkExt as _, StreamExt as _};
use lab_core::{Image, ImageKind, ImageState, ProviderKind};
use lab_guac::{Instruction, LengthUnit};
use labd::auth::DevIdentity;
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::images::ImageLibrary;
use labd::images::store::{self, ImageRecord};
use labd::{AppState, Deps};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection as _, Executor as _, PgConnection};
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tower::ServiceExt as _;

const DEV_USER: &str = "live-kvm@example.com";
const DEFAULT_PG_URL: &str =
    "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock";

fn test_root() -> PathBuf {
    let root = std::env::var("LAB_TEST_ROOT").map_or_else(
        |_| PathBuf::from("/srv/testlab/test-scratch"),
        PathBuf::from,
    );
    assert!(
        !root.starts_with("/var/lib/testlab"),
        "refusing live test root inside production data: {}",
        root.display()
    );
    root
}

fn lab_node_binary() -> PathBuf {
    if let Ok(p) = std::env::var("LAB_NODE_BIN") {
        let pb = PathBuf::from(p);
        assert!(
            pb.is_file(),
            "LAB_NODE_BIN does not exist: {}",
            pb.display()
        );
        return pb;
    }
    which::which("lab-node").expect(
        "lab-node binary not found; build `cargo build -p lab-node-bin` and set LAB_NODE_BIN",
    )
}

fn replace_db_name(url: &str, db_name: &str) -> String {
    let (base, query) = url.split_once('?').map_or((url, ""), |(b, q)| (b, q));
    let prefix = base.rsplit_once('/').map_or(base, |(head, _)| head);
    if query.is_empty() {
        format!("{prefix}/{db_name}")
    } else {
        format!("{prefix}/{db_name}?{query}")
    }
}

/// Isolated PostgreSQL database for a single live test run, dropped with `FORCE` on drop.
struct IsolatedLiveDb {
    base_url: String,
    url: String,
    db_name: String,
    pool: labd::db::Db,
}

impl IsolatedLiveDb {
    async fn create() -> Self {
        let base_url = std::env::var("TEST_DATABASE_URL")
            .or_else(|_| std::env::var("LABD_DATABASE_URL"))
            .unwrap_or_else(|_| DEFAULT_PG_URL.to_owned());
        let db_name = format!(
            "tl_live_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let opts = labd::db::connect_options(&base_url).expect("parse pg url");
        let mut admin = PgConnection::connect_with(&opts)
            .await
            .expect("connect to postgres admin db");
        admin
            .execute(AssertSqlSafe(format!(r#"CREATE DATABASE "{db_name}""#)))
            .await
            .expect("create isolated live database");
        let _ = admin.close().await;

        let url = replace_db_name(&base_url, &db_name);
        let pool = labd::db::open(&url)
            .await
            .expect("open and migrate isolated live database");
        Self {
            base_url,
            url,
            db_name,
            pool,
        }
    }
}

impl Drop for IsolatedLiveDb {
    fn drop(&mut self) {
        let base_url = self.base_url.clone();
        let db_name = self.db_name.clone();
        let _ = std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(async move {
                    if let Ok(opts) = labd::db::connect_options(&base_url)
                        && let Ok(mut admin) = PgConnection::connect_with(&opts).await
                    {
                        let _ = admin
                            .execute(AssertSqlSafe(format!(
                                r#"DROP DATABASE IF EXISTS "{db_name}" WITH (FORCE)"#
                            )))
                            .await;
                        let _ = admin.close().await;
                    }
                });
            }
        })
        .join();
    }
}

/// Live `labd` controller + spawned `lab-node` KVM worker bound to an isolated PostgreSQL DB.
struct LiveCluster {
    router: axum::Router,
    state: AppState,
    addr: SocketAddr,
    data_dir: PathBuf,
    _worker: Child,
    server: tokio::task::JoinHandle<()>,
    _db_guard: IsolatedLiveDb,
}

impl Drop for LiveCluster {
    fn drop(&mut self) {
        self.state.shutdown.cancel();
        self.server.abort();
        if std::env::var_os("LAB_LIVE_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }
}

impl LiveCluster {
    async fn start(tag: &str, guacd_addr: Option<String>) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info,sqlx=warn".into()),
            )
            .with_test_writer()
            .try_init();

        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
        let data_dir = test_root().join("work").join(format!("{tag}-{suffix}"));
        std::fs::create_dir_all(&data_dir).expect("create live work dir");

        let live_db = IsolatedLiveDb::create().await;
        let mut config = Config {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            data_dir: data_dir.clone(),
            database_url: live_db.url.clone(),
            dev_user: Some(DEV_USER.into()),
            memory_reserve_mib: 4096,
            ..Config::default()
        };
        if let Some(addr) = guacd_addr {
            config.guacd_addr = addr;
        }
        config.validate().expect("validate live labd config");

        let db = live_db.pool.clone();
        let instance = labd::db::instance_id(&db).await.expect("load instance id");
        let nodes = labd::providers::build_nodes(&config, &db, &instance)
            .await
            .expect("build node registry");

        let mut lib = ImageLibrary::new(Catalog::embedded().clone(), data_dir.clone());
        lib.build_prefix = "tl-test-golden-".into();

        let state = AppState::try_new(Deps {
            probe: Arc::new(SystemProbe {
                data_dir: data_dir.clone(),
                memory_reserve_mib: 4096,
            }),
            config,
            db,
            nodes,
            auth: Arc::new(DevIdentity::new(DEV_USER)),
            images: Arc::new(lib),
            secrets: Arc::new(labd::secrets::SecretBox::ephemeral()),
        })
        .expect("build live AppState");
        labd::lifecycle::init(&state)
            .await
            .expect("init lifecycle settings");

        let router = labd::app(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind live labd listener");
        let addr = listener.local_addr().expect("live listener addr");
        let serve_router = router.clone();
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                serve_router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        // First sign-in creates admin user, then mint a single-use KVM worker join token.
        let _ = api(&router, "GET", "/api/me", None).await;
        let tok_resp = api(
            &router,
            "POST",
            "/api/nodes/join-tokens",
            Some(json!({
                "label": format!("live-kvm-{suffix}"),
                "provider": "libvirt",
                "ttl_secs": 300
            })),
        )
        .await;
        let join_token = tok_resp["token_plaintext"]
            .as_str()
            .expect("join token plaintext");

        let worker_data = data_dir.join("node-worker");
        std::fs::create_dir_all(&worker_data).expect("create worker data dir");
        let worker_cfg = worker_data.join("node.toml");
        let lab_node = lab_node_binary();

        let join_out = Command::new(&lab_node)
            .args([
                "join",
                "--controller",
                &format!("http://{addr}"),
                "--token",
                join_token,
                "--provider",
                "libvirt",
                "--name",
                &format!("live-kvm-{suffix}"),
                "--config",
            ])
            .arg(&worker_cfg)
            .arg("--data-dir")
            .arg(&worker_data)
            .output()
            .await
            .expect("run lab-node join");
        assert!(
            join_out.status.success(),
            "lab-node join failed: {}",
            String::from_utf8_lossy(&join_out.stderr)
        );

        let worker = Command::new(&lab_node)
            .arg("run")
            .arg("--config")
            .arg(&worker_cfg)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn lab-node run");

        // Wait until the outbound KVM worker registers online over /api/node/ws.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if state
                .nodes
                .first_for_provider(ProviderKind::Libvirt)
                .is_some_and(|n| n.is_online())
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for lab-node KVM worker to connect over /api/node/ws"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        Self {
            router,
            state,
            addr,
            data_dir,
            _worker: worker,
            server,
            _db_guard: live_db,
        }
    }

    async fn seed_cached_golden(&self, catalog_id: &str, filename: &str) {
        let src = test_root().join("cache").join(filename);
        assert!(
            src.is_file(),
            "cached golden missing at {}; seed it before running live_kvm tests",
            src.display()
        );
        let size = std::fs::metadata(&src).expect("golden metadata").len();
        store::insert_image(
            &self.state.db,
            &ImageRecord {
                image: Image {
                    id: uuid::Uuid::new_v4(),
                    catalog_id: catalog_id.into(),
                    kind: ImageKind::Golden,
                    name: format!("Live Cached {catalog_id}"),
                    path: src.to_string_lossy().into_owned(),
                    state: ImageState::Ready,
                    size_bytes: Some(size),
                    sha256: None,
                    managed: false,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: labd::db::now(),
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
        .expect("insert cached golden");
    }

    async fn wait_job(&self, id: &str, timeout: Duration) -> Value {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let j = api(&self.router, "GET", &format!("/api/jobs/{id}"), None).await;
            match j["state"].as_str() {
                Some("succeeded") => return j,
                Some("failed" | "cancelled") => panic!("job {id} failed: {j}"),
                _ => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "job {id} timed out after {timeout:?}: {j}"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn api(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let req = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .expect("build request");
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(status.is_success(), "{method} {uri} returned {status}: {v}");
    v
}

#[tokio::test]
#[ignore = "requires live KVM host, lab-node binary, and cached ubuntu-24.04-server golden"]
async fn live_kvm_machine_lifecycle_pack_and_snapshot() {
    let cluster = LiveCluster::start("lifecycle-pack", None).await;
    cluster
        .seed_cached_golden("ubuntu-24.04-server", "ubuntu-24.04-server-golden.qcow2")
        .await;

    // 1. Create a Linux VM over the real Protocol v2 KVM worker.
    let created = api(
        &cluster.router,
        "POST",
        "/api/machines",
        Some(json!({
            "name": "live-pack-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": true
        })),
    )
    .await;
    let mid = created["machine"]["id"].as_str().expect("machine id");
    let create_job = created["job"]["id"].as_str().expect("create job id");
    cluster.wait_job(create_job, Duration::from_mins(5)).await;

    // 2. Author and install a modern ADR-0008 Software Pack via `/api/packs`.
    let pack = api(
        &cluster.router,
        "POST",
        "/api/packs",
        Some(json!({
            "manifest": {
                "schema_version": 1,
                "slug": "live-smoke-pack",
                "name": "Live Smoke Pack",
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "install": { "script": "echo ok > /tmp/live-smoke-pack.txt" },
                        "health_check": { "script": "test -f /tmp/live-smoke-pack.txt" },
                        "uninstall": { "script": "rm -f /tmp/live-smoke-pack.txt" }
                    }
                }
            }
        })),
    )
    .await;
    let pack_id = pack["id"].as_str().expect("pack id");

    let install_job = api(
        &cluster.router,
        "POST",
        &format!("/api/machines/{mid}/packs/{pack_id}/install"),
        Some(json!({})),
    )
    .await;
    cluster
        .wait_job(
            install_job["id"].as_str().expect("install job id"),
            Duration::from_mins(2),
        )
        .await;

    // 3. Take a snapshot and delete cleanly.
    let snap_job = api(
        &cluster.router,
        "POST",
        &format!("/api/machines/{mid}/snapshots"),
        Some(json!({ "name": "after-pack", "description": "live smoke" })),
    )
    .await;
    cluster
        .wait_job(
            snap_job["id"].as_str().expect("snap job id"),
            Duration::from_mins(2),
        )
        .await;

    let del_job = api(
        &cluster.router,
        "DELETE",
        &format!("/api/machines/{mid}"),
        Some(json!({ "confirm_name": "live-pack-vm" })),
    )
    .await;
    cluster
        .wait_job(
            del_job["id"].as_str().expect("delete job id"),
            Duration::from_mins(2),
        )
        .await;
}

#[tokio::test]
#[ignore = "requires live KVM host, lab-node binary, real guacd, and cached ubuntu golden"]
async fn live_kvm_console_through_real_guacd() {
    let guacd_addr =
        std::env::var("LABD_GUACD_ADDR").unwrap_or_else(|_| "127.0.0.1:4822".to_owned());
    tokio::net::TcpStream::connect(&guacd_addr)
        .await
        .unwrap_or_else(|e| panic!("guacd unreachable at {guacd_addr}: {e}"));

    let cluster = LiveCluster::start("console", Some(guacd_addr)).await;
    cluster
        .seed_cached_golden("ubuntu-24.04-server", "ubuntu-24.04-server-golden.qcow2")
        .await;

    let created = api(
        &cluster.router,
        "POST",
        "/api/machines",
        Some(json!({
            "name": "live-console-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        })),
    )
    .await;
    let mid = created["machine"]["id"].as_str().expect("machine id");
    cluster
        .wait_job(
            created["job"]["id"].as_str().expect("create job id"),
            Duration::from_mins(5),
        )
        .await;

    let ticket = api(
        &cluster.router,
        "POST",
        &format!("/api/machines/{mid}/console"),
        Some(json!({ "protocol": "vnc", "width": 1024, "height": 768, "dpi": 96 })),
    )
    .await;
    let token = ticket["token"].as_str().expect("console token");
    let mut ws_req = format!("ws://{}/api/console/ws?token={token}", cluster.addr)
        .into_client_request()
        .expect("ws req");
    ws_req.headers_mut().insert(
        "sec-websocket-protocol",
        "guacamole".parse().expect("protocol header"),
    );
    ws_req.headers_mut().insert(
        "origin",
        format!("http://{}", cluster.addr)
            .parse()
            .expect("origin header"),
    );

    let (mut ws, resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect console ws");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    let mut saw_ready = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(Duration::from_secs(5), ws.next()).await
            && lab_guac::protocol::parse_all(&txt, LengthUnit::Utf16)
                .is_ok_and(|ins| ins.iter().any(|i| i.opcode == "ready"))
        {
            saw_ready = true;
            break;
        }
    }
    assert!(
        saw_ready,
        "expected guacamole `ready` instruction from live guacd"
    );

    let disconnect = Instruction::new("disconnect", Vec::<&str>::new()).to_string();
    let _ = ws.send(Message::Text(disconnect.into())).await;
    let _ = ws.close(None).await;

    let del_job = api(
        &cluster.router,
        "DELETE",
        &format!("/api/machines/{mid}"),
        Some(json!({ "confirm_name": "live-console-vm" })),
    )
    .await;
    cluster
        .wait_job(
            del_job["id"].as_str().expect("delete job id"),
            Duration::from_mins(2),
        )
        .await;
}

#[tokio::test]
#[ignore = "requires live KVM host, lab-node binary, and cached win11-24h2 golden"]
async fn live_kvm_windows_custom_base_image_and_network_conditions() {
    let cluster = LiveCluster::start("win-custom", None).await;
    cluster
        .seed_cached_golden("win11-24h2", "win11-24h2-golden.qcow2")
        .await;

    let created = api(
        &cluster.router,
        "POST",
        "/api/machines",
        Some(json!({
            "name": "live-win-src",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "medium",
            "take_clean_snapshot": false
        })),
    )
    .await;
    let mid = created["machine"]["id"].as_str().expect("machine id");
    cluster
        .wait_job(
            created["job"]["id"].as_str().expect("create job id"),
            Duration::from_mins(10),
        )
        .await;

    // Toggle offline network condition and restore to normal via modern network API.
    let _ = api(
        &cluster.router,
        "PUT",
        &format!("/api/machines/{mid}/network"),
        Some(json!({ "mode": "offline" })),
    )
    .await;
    let _ = api(
        &cluster.router,
        "PUT",
        &format!("/api/machines/{mid}/network"),
        Some(json!({ "mode": "normal" })),
    )
    .await;

    // Make a custom base image from the running Windows machine.
    let img = api(
        &cluster.router,
        "POST",
        &format!("/api/machines/{mid}/make-image"),
        Some(json!({ "name": "Live Custom Win11", "description": "live_kvm round trip" })),
    )
    .await;
    cluster
        .wait_job(
            img["job"]["id"].as_str().expect("make-image job id"),
            Duration::from_mins(15),
        )
        .await;

    let del_job = api(
        &cluster.router,
        "DELETE",
        &format!("/api/machines/{mid}"),
        Some(json!({ "confirm_name": "live-win-src" })),
    )
    .await;
    cluster
        .wait_job(
            del_job["id"].as_str().expect("delete job id"),
            Duration::from_mins(2),
        )
        .await;
}
