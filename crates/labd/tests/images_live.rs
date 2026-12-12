//! Live image-library checks against the host's libvirt. Ignored by default:
//! `cargo test -p labd --test images_live -- --ignored --nocapture --test-threads=1`
//!
//! * `ubuntu_clone_boots_and_ssh_works`: downloads (or reuses a cached copy of) the Ubuntu
//!   Server 24.04 cloud image, creates a linked clone through the API, waits for its guest
//!   agent, checks the host name and logs in over SSH with the generated password.
//! * `windows_golden_build_and_rdp_console`: only when `LAB_WIN_ISO` (and `LAB_VIRTIO_ISO`)
//!   point at a Windows 11 ISO and virtio-win ISO: builds the golden image (about 30-45
//!   minutes, 8 GB RAM), clones it, waits for the guest agent and opens an RDP console
//!   through guacd (needs guacd on `LABD_GUACD_ADDR`, default 127.0.0.1:4822).
//!
//! Only `tl-test-*` (clones) and `tl-golden-*` (build) domains are created, and removed
//! again. Scratch data goes to `$LAB_TEST_ROOT/work/` (default `/srv/testlab/test-scratch`) and is deleted.

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]
#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use futures_util::{SinkExt, StreamExt};
use lab_core::{Provider, ProviderKind};
use lab_guac::{Instruction, LengthUnit};
use labd::auth::DevIdentity;
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::images::ImageLibrary;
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
const UBUNTU_FILE: &str = "ubuntu-24.04-server-cloudimg-amd64.img";
/// Backend names become `tl-test-<name>-<tag>`.
const DEV_USER: &str = "test@example.com";

/// Removes leftover `tl-test-*`/`tl-golden-*` domains and the scratch folder on drop.
struct Cleanup {
    domains: std::sync::Mutex<Vec<String>>,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in self.domains.lock().unwrap().iter() {
            assert!(
                d.starts_with("tl-test-") || d.starts_with("tl-golden-"),
                "refusing to clean up {d}"
            );
            for args in [
                vec!["destroy", d.as_str()],
                vec![
                    "undefine",
                    d.as_str(),
                    "--nvram",
                    "--tpm",
                    "--snapshots-metadata",
                ],
            ] {
                let _ = std::process::Command::new("virsh")
                    .args(["-c", URI])
                    .args(&args)
                    .output();
            }
        }
        if std::env::var_os("LAB_LIVE_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

struct Live {
    router: axum::Router,
    state: AppState,
    addr: SocketAddr,
    cleanup: Cleanup,
}

async fn start(tag: &str) -> Live {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with_test_writer()
        .try_init();
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let data_dir = test_root().join("work").join(format!("{tag}-{suffix}"));
    std::fs::create_dir_all(&data_dir).unwrap();
    let config = Config {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        data_dir: data_dir.clone(),
        database_url: std::env::var("TEST_DATABASE_URL")
            .or_else(|_| std::env::var("LABD_DATABASE_URL"))
            .unwrap_or_else(|_| {
                "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock".into()
            }),
        dev_user: Some(DEV_USER.into()),
        guacd_addr: std::env::var("LABD_GUACD_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:4822".to_owned()),
        memory_reserve_mib: 4096,
        ..Config::default()
    };
    config.validate().unwrap();
    let db = labd::db::open(&config.database_url).await.unwrap();
    let instance = labd::db::instance_id(&db).await.unwrap();
    let nodes = labd::providers::build_nodes(&config, &db, &instance)
        .await
        .unwrap();
    assert!(
        nodes.first_for_provider(ProviderKind::Libvirt).is_some(),
        "no libvirt worker node enrolled for live test"
    );
    let lib = ImageLibrary::new(Catalog::embedded().clone(), data_dir.clone());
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
        secrets: std::sync::Arc::new(labd::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    let router = labd::app(state.clone());
    let listener = tokio::net::TcpListener::bind(state.config.listen)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let r2 = router.clone();
    tokio::spawn(async move {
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
    api(&router, "GET", "/api/me", None).await; // first user = admin
    Live {
        router,
        state,
        addr,
        cleanup: Cleanup {
            domains: std::sync::Mutex::default(),
            dir: data_dir,
        },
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

async fn wait_job(router: &axum::Router, id: &str, limit: Duration) -> Value {
    let start = Instant::now();
    let mut last = String::new();
    loop {
        let j = api(router, "GET", &format!("/api/jobs/{id}"), None).await;
        let msg = j["message"].as_str().unwrap_or_default().to_owned();
        if msg != last {
            eprintln!("[{:>5}s] {msg}", start.elapsed().as_secs());
            last = msg;
        }
        if ["succeeded", "failed", "cancelled"].contains(&j["state"].as_str().unwrap()) {
            return j;
        }
        assert!(
            start.elapsed() < limit,
            "job {id} still running after {limit:?}"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Create a machine; returns (machine, seconds until its create job succeeded).
async fn create(l: &Live, body: Value) -> (Value, f64) {
    let t = Instant::now();
    let v = api(&l.router, "POST", "/api/machines", Some(body)).await;
    let backend = v["machine"]["backend_ref"].as_str().unwrap().to_owned();
    assert!(backend.starts_with("tl-test-"), "{backend}");
    l.cleanup.domains.lock().unwrap().push(backend);
    let job = wait_job(
        &l.router,
        v["job"]["id"].as_str().unwrap(),
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    (v["machine"].clone(), t.elapsed().as_secs_f64())
}

fn provider(l: &Live) -> Arc<dyn Provider> {
    l.state
        .nodes
        .first_for_provider(ProviderKind::Libvirt)
        .unwrap()
        .provider()
}

/// Run `prog args` through the guest agent until it succeeds; returns its stdout.
async fn agent_exec(l: &Live, vm: &str, prog: &str, args: &[&str], limit: Duration) -> String {
    let p = provider(l);
    let start = Instant::now();
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    loop {
        match p
            .require_guest()
            .unwrap()
            .exec(vm, prog, &args, Some(Duration::from_secs(30)))
            .await
        {
            Ok(o) if o.exit_code == 0 => {
                eprintln!("guest agent answered after {}s", start.elapsed().as_secs());
                return o.stdout;
            }
            _ => {}
        }
        assert!(
            start.elapsed() < limit,
            "no guest agent in {vm} after {limit:?}"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn delete_machine(l: &Live, m: &Value) {
    let id = m["id"].as_str().unwrap();
    let job = api(
        &l.router,
        "DELETE",
        &format!("/api/machines/{id}"),
        Some(json!({ "confirm_name": m["name"] })),
    )
    .await;
    let job = wait_job(
        &l.router,
        job["id"].as_str().unwrap(),
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert!(
        std::fs::read_dir(l.cleanup.dir.join("seeds")).map_or(true, |d| d.count() == 0),
        "seed removed with the machine"
    );
}

#[tokio::test]
#[ignore = "needs libvirt and internet (or a cached Ubuntu cloud image)"]
async fn ubuntu_clone_boots_and_ssh_works() {
    let l = start("images-live-ubuntu").await;
    // Reuse a cached download: an already complete `.part` is verified and accepted.
    let cache = test_root().join("cache").join(UBUNTU_FILE);
    let golden_dir = l.cleanup.dir.join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    if cache.is_file() {
        std::fs::copy(&cache, golden_dir.join(format!("{UBUNTU_FILE}.part"))).unwrap();
    }
    let job = api(
        &l.router,
        "POST",
        "/api/images/download",
        Some(json!({ "catalog_id": "ubuntu-24.04-server" })),
    )
    .await;
    let job = wait_job(
        &l.router,
        job["id"].as_str().unwrap(),
        Duration::from_mins(30),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    if !cache.is_file() {
        let _ = std::fs::create_dir_all(cache.parent().unwrap());
        let _ = std::fs::copy(golden_dir.join(UBUNTU_FILE), &cache);
    }

    let (m, secs) = create(
        &l,
        json!({ "name": "live-ubuntu", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small" }),
    )
    .await;
    eprintln!("clone created and started in {secs:.2}s");
    assert!(secs < 30.0, "linked clones are quick ({secs}s)");
    let id = m["id"].as_str().unwrap();
    let vm = m["backend_ref"].as_str().unwrap();
    let login = api(&l.router, "GET", &format!("/api/machines/{id}/login"), None).await;
    let host = agent_exec(&l, vm, "/usr/bin/hostname", &[], Duration::from_secs(600)).await;
    assert_eq!(host.trim(), login["hostname"].as_str().unwrap());

    // SSH with the generated password (OpenSSH's askpass, so no extra tools are needed).
    let ip = provider(&l)
        .ip_address(vm)
        .await
        .unwrap()
        .expect("guest has an address");
    let askpass = l.cleanup.dir.join("askpass.sh");
    std::fs::write(
        &askpass,
        format!(
            "#!/bin/sh\necho '{}'\n",
            login["password"].as_str().unwrap()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &askpass,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
    )
    .unwrap();
    let out = tokio::process::Command::new("setsid")
        .args([
            "ssh",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "PubkeyAuthentication=no",
            "-o",
            "PreferredAuthentications=password",
            "-o",
            "ConnectTimeout=10",
        ])
        .arg(format!("{}@{ip}", login["username"].as_str().unwrap()))
        .arg("hostname; sudo -n true && echo sudo-ok")
        .env("SSH_ASKPASS", &askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("DISPLAY", ":0")
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    eprintln!("ssh: {stdout}");
    assert!(
        stdout.contains(login["hostname"].as_str().unwrap()),
        "{out:?}"
    );
    assert!(stdout.contains("sudo-ok"), "{out:?}");

    delete_machine(&l, &m).await;
}

/// Open a console through labd + guacd and wait for the first full frame.
async fn first_frame(l: &Live, id: &str, protocol: &str) {
    let open = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/console"),
        Some(json!({ "protocol": protocol, "width": 1280, "height": 800, "dpi": 96 })),
    )
    .await;
    assert_eq!(open["protocol"], protocol);
    frame_through(&l.addr.to_string(), &open).await;
}

/// Connect to an opened console (`POST /api/machines/{id}/console` response) on labd at
/// `host:port` and wait for the first full frame from guacd.
async fn frame_through(labd: &str, open: &Value) {
    let protocol = open["protocol"].as_str().unwrap_or_default().to_owned();
    let mut req = format!(
        "ws://{}{}?token={}",
        labd,
        open["ws_url"].as_str().unwrap(),
        open["token"].as_str().unwrap()
    )
    .into_client_request()
    .unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !(seen.contains_key("img") && seen.contains_key("sync")) {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no frame within 60s; saw {seen:?}"))
            .expect("tunnel closed")
            .unwrap();
        let Message::Text(t) = msg else { continue };
        for i in lab_guac::protocol::parse_all(t.as_str(), LengthUnit::Utf16).unwrap() {
            match i.opcode.as_str() {
                "error" => panic!("guacd error: {:?}", i.args),
                "sync" => {
                    let ack = Instruction::new("sync", [i.args[0].as_str()]);
                    ws.send(Message::text(ack.encode(LengthUnit::Utf16)))
                        .await
                        .unwrap();
                }
                _ => {}
            }
            *seen.entry(i.opcode).or_default() += 1;
        }
    }
    eprintln!("{protocol} console through guacd: {seen:?}");
    let _ = ws.send(Message::text("10.disconnect;")).await;
}

#[tokio::test]
#[ignore = "needs libvirt, guacd, 8 GB free RAM, ~45 minutes, and LAB_WIN_ISO/LAB_VIRTIO_ISO"]
async fn windows_golden_build_and_rdp_console() {
    let (Ok(win), Ok(virtio)) = (
        std::env::var("LAB_WIN_ISO"),
        std::env::var("LAB_VIRTIO_ISO"),
    ) else {
        eprintln!("skipped: set LAB_WIN_ISO and LAB_VIRTIO_ISO to run the Windows build");
        return;
    };
    let l = start("images-live-win").await;
    for (id, path) in [("win11-24h2", &win), ("virtio-win", &virtio)] {
        let job = api(
            &l.router,
            "POST",
            "/api/images/register",
            Some(json!({ "catalog_id": id, "path": path })),
        )
        .await;
        let job = wait_job(
            &l.router,
            job["id"].as_str().unwrap(),
            Duration::from_mins(30),
        )
        .await;
        assert_eq!(job["state"], "succeeded", "{job}");
    }
    let job = api(
        &l.router,
        "POST",
        "/api/images/build",
        Some(json!({ "catalog_id": "win11-24h2" })),
    )
    .await;
    let job_id = job["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.router, &job_id, Duration::from_hours(3)).await;
    let log = std::fs::read_to_string(l.cleanup.dir.join(format!("images/logs/{job_id}.log")))
        .unwrap_or_default();
    eprintln!("--- build log ---\n{log}");
    assert_eq!(job["state"], "succeeded", "{job}");

    let (m, secs) = create(
        &l,
        json!({ "name": "live-win", "os": "windows", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    eprintln!("clone created and started in {secs:.2}s");
    let id = m["id"].as_str().unwrap();
    let vm = m["backend_ref"].as_str().unwrap();
    let login = api(&l.router, "GET", &format!("/api/machines/{id}/login"), None).await;
    let host = agent_exec(
        &l,
        vm,
        r"C:\Windows\System32\cmd.exe",
        &["/c", "hostname"],
        Duration::from_mins(20),
    )
    .await;
    assert_eq!(
        host.trim().to_ascii_uppercase(),
        login["hostname"].as_str().unwrap()
    );
    // RDP needs the guest's address (the reconciler fills it in).
    let start = Instant::now();
    while provider(&l).ip_address(vm).await.ok().flatten().is_none() {
        assert!(start.elapsed() < Duration::from_secs(300), "no IP");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    first_frame(&l, id, "vnc").await;
    first_frame(&l, id, "rdp").await;
    delete_machine(&l, &m).await;
}

/// Open a console on a machine of an already running labd (e.g. a dev-mode labd with real
/// libvirt) and wait for guacd's first frame:
/// `LAB_LABD=127.0.0.1:7619 LAB_MACHINE=<id> LAB_PROTOCOL=rdp cargo test -p labd --test images_live existing -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a running labd (LAB_LABD), a running machine (LAB_MACHINE) and guacd"]
async fn console_on_existing_machine() {
    let (Ok(labd), Ok(id)) = (std::env::var("LAB_LABD"), std::env::var("LAB_MACHINE")) else {
        eprintln!("skipped: set LAB_LABD and LAB_MACHINE");
        return;
    };
    let protocol = std::env::var("LAB_PROTOCOL").unwrap_or_else(|_| "rdp".into());
    let resp = reqwest::Client::new()
        .post(format!("http://{labd}/api/machines/{id}/console"))
        .json(&json!({ "protocol": protocol, "width": 1280, "height": 800, "dpi": 96 }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let open: Value = resp.json().await.unwrap();
    assert!(status.is_success(), "{status} {open}");
    assert_eq!(open["protocol"], protocol.as_str());
    assert!(
        !open.to_string().contains("password"),
        "the browser never gets the guest password"
    );
    frame_through(&labd, &open).await;
}
