//! Live Linux desktop and agent checks against the host's libvirt. Ignored by default:
//! `LAB_TEST_ROOT=/srv/testlab/test-scratch/linux-desktop cargo test -p labd --test linux_desktop_and_agent_live -- --ignored --nocapture --test-threads=1`
//!
//! * `ubuntu_desktop_golden_and_clones`: downloads (or reuses `$LAB_TEST_ROOT/cache/`) the
//!   Ubuntu Server cloud image, builds the Ubuntu Desktop golden image (needs the Ubuntu
//!   archive; about 15 minutes), makes two clones and checks each has its own host name,
//!   machine-id and SSH host keys, that GNOME signed in automatically, takes a
//!   `virsh screenshot` of each (kept in `$LAB_TEST_ROOT/evidence/`) and opens the VNC
//!   console through guacd (`LABD_GUACD_ADDR`, default 127.0.0.1:4822).
//! * `linux_agent_with_a_stand_in_installer`: on an Ubuntu Server clone, a profile with a fake
//!   tenant and code and a stand-in Linux agent installer script (same options and
//!   layout, downloads nothing): install, check status, collect logs, uninstall, and the
//!   secrets appear in none of the jobs, job logs, audit or the logs zip. No external
//!   installer is run.
//!
//! Only `tl-test-l12-*` domains are created and removed (machine names start with `l12-`; the
//! build VM uses the `tl-test-l12-golden-` prefix); cleanup refuses any other name. Each run
//! uses `$LAB_TEST_ROOT/work/<tag>-<random>/` and deletes it unless `LAB_LIVE_KEEP` is set.

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]
#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::io::Read;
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
const UBUNTU_FILE: &str = "ubuntu-24.04-server-cloudimg-amd64.img";
/// Backend names become `tl-test-<name>-<tag>`.
const DEV_USER: &str = "test@example.com";
/// Every domain this file may create or remove starts with this.
const OURS: &str = "tl-test-l12-";
/// Fake, and never a real tenant or code.
const TENANT: &str = "l12-fake-tenant";
const CODE: &str = "L12-FAKE-CODE-7Q2W9";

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

/// Wait until the host has `gib` GB of memory available (other live tests share the host).
async fn wait_for_ram(gib: u64) {
    let start = Instant::now();
    loop {
        let avail = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find(|l| l.starts_with("MemAvailable:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            })
            .unwrap_or(0)
            / (1024 * 1024);
        if avail >= gib {
            eprintln!("host has {avail} GB available");
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(3600),
            "less than {gib} GB of RAM available for an hour"
        );
        eprintln!("waiting: {avail} GB available, need {gib}");
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Removes this run's `tl-test-l12-*` domains and its work folder on drop.
struct Cleanup {
    domains: std::sync::Mutex<Vec<String>>,
    dir: PathBuf,
}

fn virsh(args: &[&str]) -> std::process::Output {
    std::process::Command::new("virsh")
        .args(["-c", URI])
        .args(args)
        .output()
        .unwrap()
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in self.domains.lock().unwrap().iter() {
            assert!(d.starts_with(OURS), "refusing to clean up {d}");
            let _ = virsh(&["destroy", d]);
            let _ = virsh(&["undefine", d, "--nvram", "--tpm", "--snapshots-metadata"]);
        }
        // Build VMs this run made (the library removes them; this is for a failed run).
        let out = virsh(&["list", "--all", "--name"]);
        let prefix = format!("{OURS}golden-");
        let tag = self
            .dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for d in String::from_utf8_lossy(&out.stdout).lines() {
            let d = d.trim();
            if d.starts_with(&prefix)
                && self.dir.join("machines").join(d).exists()
                && !tag.is_empty()
            {
                let _ = virsh(&["destroy", d]);
                let _ = virsh(&["undefine", d, "--nvram"]);
            }
        }
        let root = test_root();
        assert!(
            self.dir.starts_with(root.join("work")),
            "refusing to delete {}",
            self.dir.display()
        );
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
    let root = test_root();
    assert!(
        root.ends_with("linux-desktop"),
        "set LAB_TEST_ROOT=/srv/testlab/test-scratch/linux-desktop (got {})",
        root.display()
    );
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with_test_writer()
        .try_init();
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    let data_dir = root.join("work").join(format!("{tag}-{suffix}"));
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
    let mut lib = ImageLibrary::new(Catalog::embedded().clone(), data_dir.clone());
    lib.build_prefix = format!("{OURS}golden-");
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

async fn raw(
    router: &axum::Router,
    method: &str,
    uri: &str,
    ctype: &str,
    body: Vec<u8>,
) -> (u16, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", ctype)
        .body(Body::from(body))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn api(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let (status, bytes) = raw(
        router,
        method,
        uri,
        "application/json",
        body.map_or(Vec::new(), |b| b.to_string().into_bytes()),
    )
    .await;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!((200..300).contains(&status), "{method} {uri}: {status} {v}");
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

/// Download (or reuse the cached) Ubuntu Server cloud image into this run's library.
async fn server_image(l: &Live) -> f64 {
    let t = Instant::now();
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
    t.elapsed().as_secs_f64()
}

/// Create a machine; returns (machine, seconds until its create job succeeded).
async fn create(l: &Live, body: Value) -> (Value, f64) {
    assert!(body["name"].as_str().unwrap().starts_with("l12-"));
    let t = Instant::now();
    let v = api(&l.router, "POST", "/api/machines", Some(body)).await;
    let backend = v["machine"]["backend_ref"].as_str().unwrap().to_owned();
    assert!(backend.starts_with(OURS), "{backend}");
    l.cleanup.domains.lock().unwrap().push(backend);
    let job = wait_job(
        &l.router,
        v["job"]["id"].as_str().unwrap(),
        Duration::from_mins(15),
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
async fn guest(l: &Live, vm: &str, prog: &str, args: &[&str], limit: Duration) -> String {
    let p = provider(l);
    let start = Instant::now();
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    loop {
        match p
            .require_guest()
            .unwrap()
            .exec(vm, prog, &args, Some(Duration::from_secs(60)))
            .await
        {
            Ok(o) if o.exit_code == 0 => return o.stdout,
            _ => {}
        }
        assert!(
            start.elapsed() < limit,
            "{prog} {args:?} didn't succeed in {vm} within {limit:?}"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn sh(l: &Live, vm: &str, script: &str, limit: Duration) -> String {
    guest(l, vm, "/bin/sh", &["-c", script], limit).await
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
        Duration::from_secs(180),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
}

/// Open the VNC console through labd + guacd and wait for the first full frame.
async fn vnc_frame(l: &Live, id: &str) -> std::collections::BTreeMap<String, usize> {
    let open = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/console"),
        Some(json!({ "protocol": "vnc", "width": 1280, "height": 800, "dpi": 96 })),
    )
    .await;
    assert_eq!(open["protocol"], "vnc");
    let mut req = format!(
        "ws://{}{}?token={}",
        l.addr,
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
    let _ = ws.send(Message::text("10.disconnect;")).await;
    seen
}

/// `virsh screenshot` into `$LAB_TEST_ROOT/evidence/`; returns its path and size.
fn screenshot(vm: &str, name: &str) -> (PathBuf, u64) {
    assert!(vm.starts_with(OURS));
    let dir = test_root().join("evidence");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let out = virsh(&["screenshot", vm, &path.to_string_lossy()]);
    assert!(out.status.success(), "{out:?}");
    let size = std::fs::metadata(&path).unwrap().len();
    (path, size)
}

#[tokio::test]
#[ignore = "needs libvirt, guacd, the Ubuntu archive, 12 GB free RAM and ~25 minutes"]
async fn ubuntu_desktop_golden_and_clones() {
    wait_for_ram(12).await;
    let l = start("l12-desktop").await;
    let secs = server_image(&l).await;
    eprintln!("TIMING server image ready: {secs:.0}s");

    // Build the desktop golden image, or use one an earlier run built
    // (`LAB_DESKTOP_GOLDEN=<qcow2>`, e.g. kept with LAB_LIVE_KEEP).
    let t = Instant::now();
    if let Ok(path) = std::env::var("LAB_DESKTOP_GOLDEN") {
        let size = std::fs::metadata(&path).expect("LAB_DESKTOP_GOLDEN").len();
        labd::images::store::insert_image(
            &l.state.db,
            &labd::images::store::ImageRecord {
                image: lab_core::Image {
                    id: uuid::Uuid::new_v4(),
                    catalog_id: "ubuntu-24.04-desktop".into(),
                    kind: lab_core::ImageKind::Golden,
                    name: "Ubuntu Desktop 24.04 base image".into(),
                    path,
                    state: lab_core::ImageState::Ready,
                    size_bytes: Some(size),
                    sha256: None,
                    managed: false,
                    used_by: 0,
                    used_by_names: vec![],
                    job_id: None,
                    error: None,
                    created_at: labd::db::now(),
                    custom: None,
                    baked_packs: Vec::new(),
                },
                source_url: None,
                built_from: None,
            },
        )
        .await
        .unwrap();
        eprintln!("using the golden image from an earlier run");
    } else {
        let job = api(
            &l.router,
            "POST",
            "/api/images/build",
            Some(json!({ "catalog_id": "ubuntu-24.04-desktop",
            "keep_vm_on_failure": std::env::var_os("LAB_LIVE_KEEP").is_some() })),
        )
        .await;
        let job_id = job["id"].as_str().unwrap().to_owned();
        let job = wait_job(&l.router, &job_id, Duration::from_mins(90)).await;
        let log = std::fs::read_to_string(l.cleanup.dir.join(format!("images/logs/{job_id}.log")))
            .unwrap_or_default();
        eprintln!("--- build log ---\n{log}");
        assert_eq!(job["state"], "succeeded", "{job}");
        eprintln!(
            "TIMING desktop golden build: {:.0}s",
            t.elapsed().as_secs_f64()
        );
    }
    let imgs = api(&l.router, "GET", "/api/images", None).await;
    let golden = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["catalog_id"] == "ubuntu-24.04-desktop" && i["state"] == "ready")
        .expect("a ready desktop golden")
        .clone();
    eprintln!(
        "golden: {} ({:.1} GB)",
        golden["path"],
        golden["size_bytes"].as_f64().unwrap() / 1e9
    );

    // Two clones, one after the other (one VM at a time: the host's disk is shared with
    // production): each its own machine.
    let mut ids = Vec::new();
    for name in ["l12-desk-a", "l12-desk-b"] {
        let (m, secs) = create(
            &l,
            json!({ "name": name, "os": "linux", "os_variant": "ubuntu-24.04-desktop", "size": "medium" }),
        )
        .await;
        eprintln!("TIMING {name} created and started: {secs:.1}s");
        let m = &m;
        let t = Instant::now();
        let id = m["id"].as_str().unwrap();
        let vm = m["backend_ref"].as_str().unwrap();
        let login = api(&l.router, "GET", &format!("/api/machines/{id}/login"), None).await;
        let host = guest(&l, vm, "/usr/bin/hostname", &[], Duration::from_mins(15)).await;
        eprintln!(
            "TIMING {vm} guest agent up: {:.0}s",
            t.elapsed().as_secs_f64()
        );
        assert_eq!(host.trim(), login["hostname"].as_str().unwrap());
        // GNOME signed the machine's account in on its own.
        let who = login["username"].as_str().unwrap();
        let sessions = sh(
            &l,
            vm,
            &format!(
                "for s in $(loginctl list-sessions --no-legend | awk '{{print $1}}'); do loginctl show-session $s -p Name -p Type -p Class -p State --value | tr '\\n' ' '; echo; done | grep -E '^{who} (x11|wayland) user (active|online)'"
            ),
            Duration::from_secs(600),
        )
        .await;
        eprintln!(
            "TIMING {vm} desktop session: {:.0}s ({})",
            t.elapsed().as_secs_f64(),
            sessions.trim()
        );
        let id_line = sh(
            &l,
            vm,
            "cat /etc/machine-id; ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | awk '{print $2}'; systemctl is-active ssh.socket qemu-guest-agent gdm; systemctl get-default; lsmod | grep -c '^virtio_gpu'; grep -c '^Prompt=never' /etc/update-manager/release-upgrades",
            Duration::from_secs(120),
        )
        .await;
        eprintln!("{vm}: {}", id_line.replace('\n', " | "));
        let lines: Vec<&str> = id_line.lines().collect();
        assert_eq!(lines[0].len(), 32, "a machine-id: {id_line}");
        assert!(lines[1].starts_with("SHA256:"), "{id_line}");
        assert_eq!(&lines[2..5], &["active", "active", "active"], "{id_line}");
        assert_eq!(lines[5], "graphical.target");
        assert_eq!(lines[6], "1", "virtio_gpu is loaded: {id_line}");
        assert_eq!(lines[7], "1", "no release-upgrade prompt: {id_line}");
        ids.push((
            host.trim().to_owned(),
            lines[0].to_owned(),
            lines[1].to_owned(),
        ));

        // Give GNOME a moment to draw, then the evidence.
        tokio::time::sleep(Duration::from_secs(20)).await;
        let (png, size) = screenshot(vm, &format!("{}.ppm", m["name"].as_str().unwrap()));
        eprintln!("screenshot {} ({size} bytes)", png.display());
        let frame = vnc_frame(&l, id).await;
        eprintln!("VNC console through guacd: {frame:?}");
        delete_machine(&l, m).await;
    }
    assert_ne!(ids[0].0, ids[1].0, "host names differ");
    assert_ne!(ids[0].1, ids[1].1, "machine-ids differ");
    assert_ne!(ids[0].2, ids[1].2, "SSH host keys differ");
}

/// A stand-in Linux endpoint agent installer script: standard options and layout
/// (`/opt/acme-agent/bin/acme-agentd`, `acme-agent.service`, `/var/log/acme-agent`), coloured output;
/// it writes the tenant and code into its output, log and journal so the
/// test can prove labd scrubs them. Downloads nothing.
const STAND_IN: &str = r#"#!/bin/sh
TENANT= CODE= PROXY= TESTIP= GROUP=
while getopts ":t:d:p:x:g:" o; do
  case $o in
    t) TENANT=$OPTARG ;; d) CODE=$OPTARG ;; p) PROXY=$OPTARG ;; x) TESTIP=$OPTARG ;; g) GROUP=$OPTARG ;;
    *) echo "usage: $0 -t tenant -d code [-p proxy [-x ip]] [-g group]"; exit 1 ;;
  esac
done
[ -n "$TENANT" ] && [ -n "$CODE" ] || { echo "-t and -d are required"; exit 1; }
printf '\033[0;32mAcme Endpoint Agent Install Script (testlab stand-in)\033[0m\n'
echo "Registering with tenant $TENANT, code $CODE, group ${GROUP:-none}"
mkdir -p /opt/acme-agent/bin /var/log/acme-agent
printf '%s' "$TENANT" > /opt/acme-agent/tenant
printf '%s' "$CODE" > /opt/acme-agent/code
cat > /opt/acme-agent/bin/acme-agentd <<'EOF'
#!/bin/sh
while true; do
  echo "$(date -Is) acme-agentd tenant=$(cat /opt/acme-agent/tenant) devregcode=$(cat /opt/acme-agent/code)" >> /var/log/acme-agent/agent.log
  echo "heartbeat devregcode=$(cat /opt/acme-agent/code)"
  sleep 5
done
EOF
chmod 755 /opt/acme-agent/bin/acme-agentd
cat > /etc/systemd/system/acme-agent.service <<'EOF'
[Unit]
Description=Acme Endpoint Agent Service
After=network-online.target

[Service]
ExecStart=/opt/acme-agent/bin/acme-agentd
Restart=always

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable --now acme-agent.service
sleep 3
pidof -x acme-agentd >/dev/null || { echo "acme-agentd didn't start"; exit 1; }
echo "Acme Endpoint Agent installed"
"#;

fn no_secret(what: &str, text: &str) {
    assert!(!text.contains(CODE), "the code leaked into {what}");
    assert!(!text.contains(TENANT), "the tenant leaked into {what}");
}

#[tokio::test]
#[ignore = "needs libvirt, the Ubuntu archive (for the guest agent), 12 GB free RAM, ~5 minutes"]
async fn linux_agent_with_a_stand_in_installer() {
    wait_for_ram(12).await;
    let l = start("l12-agent").await;
    server_image(&l).await;
    let r = &l.router;

    // Profile: fake tenant and code, automatic, uploaded stand-in, default command.
    let p = api(
        r,
        "POST",
        "/api/agent-profiles",
        Some(
            json!({ "name": "l12 stand-in", "tenant": TENANT, "code": CODE, "group": "Lab Group",
            "linux": { "method": "automatic", "source": "upload" } }),
        ),
    )
    .await;
    let pid = p["id"].as_str().unwrap().to_owned();
    eprintln!("install command: {}", p["methods"]["linux"]["command"]);
    let (s, b) = raw(
        r,
        "PUT",
        &format!("/api/agent-profiles/{pid}/installers/linux?file_name=acme-agent-install.sh"),
        "application/octet-stream",
        STAND_IN.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&b));

    let (m, _) = create(
        &l,
        json!({ "name": "l12-agent", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small" }),
    )
    .await;
    let id = m["id"].as_str().unwrap();
    let vm = m["backend_ref"].as_str().unwrap();
    let t = Instant::now();
    guest(&l, vm, "/usr/bin/hostname", &[], Duration::from_secs(600)).await;
    eprintln!("TIMING guest agent up: {:.0}s", t.elapsed().as_secs_f64());
    let base = format!("/api/machines/{id}/agent");
    let mut seen_text = String::new();
    let mut job_ids = Vec::new();
    let mut act = async |what: &str, body: Value| -> (Value, Value) {
        let t = Instant::now();
        let j = api(r, "POST", &format!("{base}/{what}"), Some(body)).await;
        let j = wait_job(r, j["id"].as_str().unwrap(), Duration::from_secs(600)).await;
        eprintln!(
            "TIMING agent {what}: {:.1}s -> {}",
            t.elapsed().as_secs_f64(),
            j["state"]
        );
        job_ids.push(j["id"].as_str().unwrap().to_owned());
        let a = api(r, "GET", &base, None).await;
        eprintln!("agent after {what}: {a}");
        seen_text += &j.to_string();
        seen_text += &a.to_string();
        (j, a)
    };

    // Not installed yet.
    let (j, a) = act("check", json!({})).await;
    assert_eq!(j["state"], "succeeded", "{j}");
    assert_eq!(a["state"], "not_installed", "{a}");

    let (j, a) = act("install", json!({ "profile_id": pid })).await;
    assert_eq!(j["state"], "succeeded", "{j}");
    assert_eq!(a["state"], "installed", "{a}");
    assert_eq!(
        a["message"],
        "Acme Endpoint Agent is installed and its service is running."
    );
    assert_eq!(
        a["service"],
        "Acme Endpoint Agent Service (acme-agent.service): Running"
    );

    // The service stops: check says so; started again: running.
    sh(&l, vm, "systemctl stop acme-agent", Duration::from_secs(60)).await;
    let (_, a) = act("check", json!({})).await;
    assert_ne!(a["state"], "installed", "{a}");
    sh(
        &l,
        vm,
        "systemctl start acme-agent",
        Duration::from_secs(60),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let (_, a) = act("check", json!({})).await;
    assert_eq!(a["state"], "installed", "{a}");

    // Logs: the zip has the install output, the agent's log and its journal; scrubbed.
    let (j, a) = act("logs", json!({})).await;
    assert_eq!(j["state"], "succeeded", "{j}");
    let url = a["logs"]["download_url"].as_str().unwrap().to_owned();
    let (s, zip_bytes) = raw(r, "GET", &url, "text/plain", Vec::new()).await;
    assert_eq!(s, 200);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let names: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
    eprintln!("logs zip: {names:?}");
    for want in [
        "MANIFEST.txt",
        "var/tmp/testlab-agent/install-output.log",
        "var/log/acme-agent/agent.log",
        "var/tmp/testlab-agent/journal/acme-agent.service.txt",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
    }
    let mut all = String::new();
    for i in 0..z.len() {
        let mut f = z.by_index(i).unwrap();
        let mut b = Vec::new();
        f.read_to_end(&mut b).unwrap();
        all += &String::from_utf8_lossy(&b);
    }
    no_secret("the logs zip", &all);
    assert!(
        all.contains("devregcode=<redacted>"),
        "the agent's log is in it, scrubbed"
    );
    assert!(
        all.contains("heartbeat devregcode=<redacted>"),
        "and its journal"
    );

    // Uninstall: everything the script made is gone.
    let (j, a) = act("uninstall", json!({})).await;
    assert_eq!(j["state"], "succeeded", "{j}");
    assert_eq!(a["state"], "not_installed", "{a}");
    let left = sh(
        &l,
        vm,
        "ls -d /opt/acme-agent /etc/systemd/system/acme-agent.service /var/log/acme-agent 2>/dev/null; pidof -x acme-agentd; true",
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(left.trim(), "", "left behind: {left}");

    // Nothing anyone can read has the secrets.
    let mut logs = String::new();
    for jid in &job_ids {
        let lines = labd::db::job_log(&l.state.db, jid.parse().unwrap(), 2000)
            .await
            .unwrap();
        for line in lines {
            logs += &line.message;
            logs.push('\n');
        }
    }
    eprintln!("--- install/uninstall job logs ---\n{logs}");
    no_secret("job logs", &logs);
    no_secret("jobs and agent answers", &seen_text);
    let audit = labd::db::list_audit(&l.state.db, None, 1000).await.unwrap();
    no_secret("the audit log", &serde_json::to_string(&audit).unwrap());
    let staged = sh(
        &l,
        vm,
        "ls -A /var/tmp/testlab-logs 2>/dev/null; true",
        Duration::from_secs(60),
    )
    .await;
    assert_eq!(staged.trim(), "", "the staging folder is cleaned up");

    delete_machine(&l, &m).await;
}
