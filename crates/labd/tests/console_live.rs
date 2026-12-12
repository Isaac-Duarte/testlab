//! Live console check: a throwaway `tl-test-*` VM on the host's libvirt, labd in dev mode
//! (real libvirt backend, `dev_user`), and the real guacd from `deploy/guacd/compose.yaml`.
//!
//! Run with: `cargo test -p labd --test console_live -- --ignored --nocapture`
//!
//! Needs guacd on `LABD_GUACD_ADDR` (default 127.0.0.1:4822) and the cached Alpine image
//! the lab-libvirt integration tests download. `LAB_CONSOLE_LIVE_PORT` fixes labd's port
//! (default: any free one); `LAB_CONSOLE_LIVE_HOLD_SECS` keeps labd and the VM up that long
//! afterwards, to look at `/machines/<id>/console` in a browser.
//!
//! Only the `tl-test-*` domain it creates is ever started, stopped or deleted. The
//! reconciler lists the host's other VMs (read-only) into the scratch database.

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]
#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use futures_util::{SinkExt, StreamExt};
use lab_core::{CreateSpec, OsFamily, ProviderKind, Resources};
use lab_guac::{Instruction, LengthUnit};
use labd::auth::DevIdentity;
use labd::capacity::SystemProbe;
use labd::config::Config;
use labd::images::NoImages;
use labd::{AppState, Deps};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;

const URI: &str = "qemu:///system";
/// Scratch root: `$LAB_TEST_ROOT` or `/srv/testlab/test-scratch`; a root inside
/// production data is refused.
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
const ALPINE: &str = "cache/alpine-3.25.0-x86_64-tiny-r0.qcow2";
const DEV_USER: &str = "console-live@example.com";

/// Removes the domain and its directory on drop, whatever happened in the test.
struct TestDomain(String);

impl Drop for TestDomain {
    fn drop(&mut self) {
        assert!(
            self.0.starts_with("tl-test-"),
            "refusing to clean up {}",
            self.0
        );
        let virsh = |args: &[&str]| {
            let _ = std::process::Command::new("virsh")
                .args(["-c", URI])
                .args(args)
                .output();
        };
        virsh(&["destroy", &self.0]);
        virsh(&["undefine", &self.0, "--nvram", "--snapshots-metadata"]);
        let dir = test_root().join("machines").join(&self.0);
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

async fn api(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(status.is_success(), "{method} {uri}: {status} {v}");
    v
}

#[tokio::test]
#[ignore = "needs libvirt, guacd (deploy/guacd) and the cached Alpine image"]
async fn vnc_console_through_real_guacd() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with_test_writer()
        .try_init();
    let guacd_addr =
        std::env::var("LABD_GUACD_ADDR").unwrap_or_else(|_| "127.0.0.1:4822".to_owned());
    tokio::net::TcpStream::connect(&guacd_addr).await.unwrap_or_else(|e| {
        panic!(
            "guacd isn't reachable at {guacd_addr} ({e}); start it: docker compose -f deploy/guacd/compose.yaml up -d"
        )
    });
    let base = test_root().join(ALPINE);
    assert!(
        base.is_file(),
        "{} is missing; run the lab-libvirt integration tests once to download it",
        base.display()
    );

    // 1. A throwaway VM (linked clone of the Alpine image, VNC display on 127.0.0.1).
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let guard = TestDomain(format!("tl-test-console-{suffix}"));
    let name = guard.0.clone();
    // labd's scratch data dir and database come first: the VM is created with labd's
    // instance id, so that labd re-adopts it as its own.
    let data_dir: PathBuf = test_root()
        .join("work")
        .join(format!("console-live-{suffix}"));
    std::fs::create_dir_all(&data_dir).unwrap();
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("LABD_DATABASE_URL"))
        .unwrap_or_else(|_| {
            "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock".into()
        });
    let db = labd::db::open(&db_url).await.unwrap();
    let instance = labd::db::instance_id(&db).await.unwrap();
    let port: u16 = std::env::var("LAB_CONSOLE_LIVE_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    let config = Config {
        listen: SocketAddr::from(([127, 0, 0, 1], port)),
        data_dir: data_dir.clone(),
        database_url: db_url,
        dev_user: Some(DEV_USER.into()),
        guacd_addr: guacd_addr.clone(),
        reconcile_interval_secs: 2,
        ..Config::default()
    };
    config.validate().unwrap();
    let nodes = labd::providers::build_nodes(&config, &db, &instance)
        .await
        .unwrap();
    let p = nodes
        .first_for_provider(ProviderKind::Libvirt)
        .expect("no libvirt worker node enrolled for live test")
        .provider();
    p.create(&CreateSpec {
        backend_name: name.clone(),
        os: OsFamily::Linux,
        os_variant: "integration-test".into(),
        resources: Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: 1,
        },
        base_image: Some(base.to_string_lossy().into_owned()),
        install_media: vec![],
        network: String::new(),
    })
    .await
    .unwrap();
    p.start(&name).await.unwrap();
    eprintln!("created and started {name}");
    let state = AppState::try_new(Deps {
        probe: Arc::new(SystemProbe {
            data_dir: data_dir.clone(),
            memory_reserve_mib: 0,
        }),
        config,
        db,
        nodes,
        auth: Arc::new(DevIdentity::new(DEV_USER)),
        images: Arc::new(NoImages),
        secrets: std::sync::Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    let reconciler = labd::reconciler::spawn(state.clone());
    let router = labd::app(state.clone());
    let listener = tokio::net::TcpListener::bind(state.config.listen)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let r2 = router.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            r2.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    eprintln!(
        "labd (dev mode) on http://{addr}, data in {}",
        data_dir.display()
    );

    // The first dev user is admin; signing in imports the backend's VMs.
    api(&router, "GET", "/api/me", None).await;
    let mut machine = Value::Null;
    for _ in 0..60 {
        let list = api(&router, "GET", "/api/machines?all=true", None).await;
        if let Some(m) = list
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["backend_ref"] == name.as_str())
            && m["state"] == "running"
        {
            machine = m.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let id = machine["id"]
        .as_str()
        .expect("labd imported the test VM")
        .to_owned();

    // 3. Console token for the VNC display.
    let open = api(
        &router,
        "POST",
        &format!("/api/machines/{id}/console"),
        Some(json!({ "protocol": "vnc", "width": 1024, "height": 768, "dpi": 96 })),
    )
    .await;
    assert_eq!(open["protocol"], "vnc");
    let token = open["token"].as_str().unwrap();

    // 4. Through the tunnel: UUID, ready, then the display.
    let mut req = format!(
        "ws://{addr}{}?token={token}",
        open["ws_url"].as_str().unwrap()
    )
    .into_client_request()
    .unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(resp.headers()["sec-websocket-protocol"], "guacamole");

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut order: Vec<String> = vec![];
    let mut sizes: Vec<Vec<String>> = vec![];
    let mut image_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    // Until the first frame of pixels is complete: an image stream, blobs, its end, a sync.
    while !(counts.contains_key("img")
        && counts.contains_key("blob")
        && counts.contains_key("end")
        && counts.contains_key("sync"))
    {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no full frame within 20s; saw {counts:?}"))
            .expect("tunnel closed")
            .unwrap();
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(f) => panic!("tunnel closed: {f:?}; saw {counts:?}"),
            _ => continue,
        };
        for i in lab_guac::protocol::parse_all(text.as_str(), LengthUnit::Utf16).unwrap() {
            if order.len() < 12 {
                order.push(if i.opcode.is_empty() {
                    "<internal>".into()
                } else {
                    i.opcode.clone()
                });
            }
            match i.opcode.as_str() {
                "error" => panic!("guacd error: {:?}", i.args),
                "size" => sizes.push(i.args.clone()),
                "blob" => image_bytes += i.args.get(1).map_or(0, String::len),
                // Acknowledge frames like Guacamole.Client does, so guacd keeps sending.
                "sync" => {
                    let ack = Instruction::new("sync", [i.args[0].as_str()]);
                    ws.send(Message::text(ack.encode(LengthUnit::Utf16)))
                        .await
                        .unwrap();
                }
                _ => {}
            }
            *counts.entry(i.opcode).or_default() += 1;
        }
    }
    eprintln!("first instructions: {order:?}");
    eprintln!("instruction counts: {counts:?}");
    eprintln!("size instructions: {sizes:?}; base64 image data: {image_bytes} bytes");
    assert_eq!(order[0], "<internal>", "tunnel UUID first");
    assert_eq!(order[1], "ready");
    assert!(
        sizes.iter().any(|s| s[0] == "0"),
        "default layer sized: {sizes:?}"
    );

    if let Some(hold) = std::env::var("LAB_CONSOLE_LIVE_HOLD_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    {
        eprintln!("holding for {hold}s: open http://{addr}/machines/{id}/console");
        // Behave like Guacamole.Client meanwhile: acknowledge frames, and send `nop` every
        // 5 s (guacd drops a user it hasn't heard from in 15 s).
        let until = tokio::time::Instant::now() + Duration::from_secs(hold);
        let mut keepalive = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(until) => break,
                _ = keepalive.tick() => {
                    ws.send(Message::text("3.nop;")).await.expect("tunnel still open");
                }
                m = ws.next() => {
                    let Some(Ok(Message::Text(t))) = m else {
                        // Keep the VM and labd up for the rest of the hold anyway.
                        eprintln!("tunnel ended while holding: {m:?}");
                        tokio::time::sleep_until(until).await;
                        break;
                    };
                    for i in lab_guac::protocol::parse_all(t.as_str(), LengthUnit::Utf16).unwrap() {
                        match i.opcode.as_str() {
                            "sync" => {
                                let ack = Instruction::new("sync", [i.args[0].as_str()]);
                                ws.send(Message::text(ack.encode(LengthUnit::Utf16))).await.unwrap();
                            }
                            "error" | "disconnect" => eprintln!("guacd: {i:?}"),
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // 5. Close from the browser side; both audit rows are written.
    let _ = ws.send(Message::text("10.disconnect;")).await;
    let mut closed = None;
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
        if let Ok(Message::Close(f)) = m {
            closed = f;
            break;
        }
    }
    eprintln!("close frame: {closed:?}");
    let mut actions = vec![];
    for _ in 0..50 {
        let audit = api(&router, "GET", &format!("/api/audit?target_id={id}"), None).await;
        actions = audit
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["action"].as_str().unwrap().to_owned(),
                    a["detail"].clone(),
                )
            })
            .collect::<Vec<_>>();
        if actions.iter().any(|(a, _)| a == "console.close") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("audit: {actions:?}");
    assert!(actions.iter().any(|(a, _)| a == "console.open"));
    let close = actions
        .iter()
        .find(|(a, _)| a == "console.close")
        .expect("console.close audited");
    assert!(close.1["duration_secs"].as_f64().unwrap() > 0.0);

    // 6. Tear down: labd, then the VM (the guard double-checks).
    state.shutdown.cancel();
    server.abort();
    let _ = reconciler.await;
    p.stop(&name, true).await.unwrap();
    p.delete(&name).await.unwrap();
    let _ = std::fs::remove_dir_all(&data_dir);
    eprintln!("deleted {name}");
    drop(guard);
}
