//! Live network-conditions check against the host's libvirt. Ignored by default:
//! `LAB_TEST_ROOT=/srv/testlab/test-scratch/netcond LAB_TC_COMMAND=$PWD/crates/labd/tests/tc-via-docker
//!  cargo test -p labd --test network_conditions_live -- --ignored --nocapture --test-threads=1`
//!
//! `network_conditions_on_ubuntu`: one Ubuntu Server clone (`tl-test-n15-*`), its network
//! changed through the API while it runs, checked from inside through the guest agent:
//! offline (no ping to the gateway, no HTTP; the guest agent still answers), normal again,
//! isolated (gateway unreachable), slow (the added latency shows in ping, tc on its tap
//! shows netem/tbf), the slow condition survives a restart and a stop/start (new tap), and
//! normal clears the tap's qdiscs.
//!
//! `LAB_TC_COMMAND` runs tc another way when the test user lacks `CAP_NET_ADMIN` (the
//! `tc-via-docker` wrapper next to this file runs the host's tc in a container with only
//! `NET_ADMIN`). tc only ever runs on this test's own tap, checked to belong to its domain.
//! Only `tl-test-n15-*` domains are created and removed; cleanup refuses any other name.
//! Pauses (suspends its own domain) while the host's I/O pressure is high.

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
use lab_core::{Provider, ProviderKind};
use labd::auth::DevIdentity;
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::images::ImageLibrary;
use labd::{AppState, Deps};
use serde_json::{Value, json};
use tower::ServiceExt;

const URI: &str = "qemu:///system";
const UBUNTU_FILE: &str = "ubuntu-24.04-server-cloudimg-amd64.img";
const DEV_USER: &str = "test@example.com";
/// Every domain this file may create or remove starts with this.
const OURS: &str = "tl-test-n15-";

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

fn virsh(args: &[&str]) -> std::process::Output {
    std::process::Command::new("virsh")
        .args(["-c", URI])
        .args(args)
        .output()
        .unwrap()
}

fn tc_command() -> Vec<String> {
    std::env::var("LAB_TC_COMMAND").ok().map_or_else(
        || vec!["tc".into()],
        |s| s.split_whitespace().map(str::to_owned).collect(),
    )
}

/// `some avg10` of /proc/pressure/io.
fn io_pressure() -> f64 {
    std::fs::read_to_string("/proc/pressure/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("some"))?
                .split_whitespace()
                .find_map(|f| f.strip_prefix("avg10="))?
                .parse()
                .ok()
        })
        .unwrap_or(0.0)
}

/// Above 25: suspend our own domain until the host's I/O pressure drops below 10.
async fn mind_io(vm: &str) {
    let p = io_pressure();
    if p <= 25.0 {
        return;
    }
    assert!(vm.starts_with(OURS));
    eprintln!("io pressure {p}: suspending {vm}");
    let _ = virsh(&["suspend", vm]);
    let start = Instant::now();
    while io_pressure() >= 10.0 && start.elapsed() < Duration::from_mins(30) {
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
    eprintln!("io pressure {}: resuming {vm}", io_pressure());
    let _ = virsh(&["resume", vm]);
}

/// Removes this run's `tl-test-n15-*` domains and its work folder on drop.
struct Cleanup {
    domains: std::sync::Mutex<Vec<String>>,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in self.domains.lock().unwrap().iter() {
            assert!(d.starts_with(OURS), "refusing to clean up {d}");
            let _ = virsh(&["destroy", d]);
            let _ = virsh(&["undefine", d, "--nvram", "--snapshots-metadata"]);
        }
        assert!(
            self.dir.starts_with(test_root().join("work")),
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
    cleanup: Cleanup,
}

async fn start() -> Live {
    let root = test_root();
    assert!(
        root.ends_with("netcond"),
        "set LAB_TEST_ROOT=/srv/testlab/test-scratch/netcond (got {})",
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
    let data_dir = root.join("work").join(format!("net-{suffix}"));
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
        memory_reserve_mib: 4096,
        tc_command: tc_command(),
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
    eprintln!("labd (dev mode), data in {}", data_dir.display());
    api(&router, "GET", "/api/me", None).await; // first user = admin
    Live {
        router,
        state,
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
        .body(Body::from(
            body.map_or(Vec::new(), |b| b.to_string().into_bytes()),
        ))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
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

async fn job_ok(l: &Live, job: &Value, limit: Duration) {
    let j = wait_job(&l.router, job["id"].as_str().unwrap(), limit).await;
    assert_eq!(j["state"], "succeeded", "{j}");
}

/// The Ubuntu Server cloud image from `$LAB_TEST_ROOT/cache/` (or downloaded) into this
/// run's library.
async fn server_image(l: &Live) {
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
    job_ok(l, &job, Duration::from_mins(30)).await;
}

fn provider(l: &Live) -> Arc<dyn Provider> {
    l.state
        .nodes
        .first_for_provider(ProviderKind::Libvirt)
        .unwrap()
        .provider()
}

/// Run a shell script in the guest once; (exit code, stdout).
async fn sh_once(l: &Live, vm: &str, script: &str) -> (i32, String) {
    let args = vec!["-c".to_owned(), script.to_owned()];
    match provider(l)
        .require_guest()
        .unwrap()
        .exec(vm, "/bin/sh", &args, Some(Duration::from_secs(90)))
        .await
    {
        Ok(o) => (o.exit_code, o.stdout),
        Err(e) => panic!("guest agent didn't answer in {vm}: {e}"),
    }
}

/// Retry until the guest agent answers and the script exits 0.
async fn sh_until_ok(l: &Live, vm: &str, script: &str, limit: Duration) -> String {
    let start = Instant::now();
    let args = vec!["-c".to_owned(), script.to_owned()];
    loop {
        if let Ok(o) = provider(l)
            .require_guest()
            .unwrap()
            .exec(vm, "/bin/sh", &args, Some(Duration::from_secs(90)))
            .await
            && o.exit_code == 0
        {
            return o.stdout;
        }
        assert!(
            start.elapsed() < limit,
            "`{script}` didn't succeed in {vm} within {limit:?}"
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

const PING: &str = "ping -n -c 6 -i 0.3 -W 2 192.168.122.1";
const HTTP: &str = "curl -sS -m 8 -o /dev/null -w '%{http_code}' http://archive.ubuntu.com/ubuntu/";

/// Average RTT to the gateway in ms, waiting until ping works.
async fn rtt(l: &Live, vm: &str) -> f64 {
    let out = sh_until_ok(l, vm, PING, Duration::from_secs(120)).await;
    let line = out
        .lines()
        .find(|l| l.contains("min/avg/max"))
        .unwrap_or_default();
    // rtt min/avg/max/mdev = 0.213/0.296/0.402/0.061 ms
    line.split('=')
        .nth(1)
        .and_then(|v| v.trim().split('/').nth(1))
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no rtt in {out}"))
}

/// The domain's live tap, checked to be on this domain and no other.
fn tap(vm: &str) -> String {
    assert!(vm.starts_with(OURS));
    let out = virsh(&["domiflist", vm]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let tap = text
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|t| t.starts_with("vnet") || t.starts_with("tap"))
        .unwrap_or_else(|| panic!("no tap for {vm}: {text}"))
        .to_owned();
    // No other running domain may own it.
    let all = virsh(&["list", "--name"]);
    for d in String::from_utf8_lossy(&all.stdout).lines().map(str::trim) {
        if d.is_empty() || d == vm {
            continue;
        }
        let o = virsh(&["domiflist", d]);
        assert!(
            !String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .any(|w| w == tap),
            "{tap} also on {d}"
        );
    }
    tap
}

fn qdiscs(tap: &str) -> String {
    let cmd = tc_command();
    let out = std::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .args(["qdisc", "show", "dev", tap])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn set_net(l: &Live, id: &str, c: Value) -> Value {
    let m = api(
        &l.router,
        "PUT",
        &format!("/api/machines/{id}/network"),
        Some(c),
    )
    .await;
    assert!(m["network_error"].is_null(), "{m}");
    m
}

#[tokio::test]
#[ignore = "needs the host's libvirt, the Ubuntu cloud image and CAP_NET_ADMIN for tc (LAB_TC_COMMAND)"]
async fn network_conditions_on_ubuntu() {
    let l = start().await;
    let t0 = Instant::now();
    server_image(&l).await;
    let opts = api(&l.router, "GET", "/api/network-conditions", None).await;
    assert_eq!(opts["slow"]["available"], true, "{opts}");

    let v = api(
        &l.router,
        "POST",
        "/api/machines",
        Some(json!({ "name": "n15-net", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "take_clean_snapshot": false })),
    )
    .await;
    let vm = v["machine"]["backend_ref"].as_str().unwrap().to_owned();
    assert!(vm.starts_with(OURS), "{vm}");
    l.cleanup.domains.lock().unwrap().push(vm.clone());
    let id = v["machine"]["id"].as_str().unwrap().to_owned();
    job_ok(&l, &v["job"], Duration::from_mins(15)).await;
    eprintln!("ready after {:.0} s", t0.elapsed().as_secs_f64());

    // Normal: the gateway and the internet answer.
    let base = rtt(&l, &vm).await;
    let http = sh_until_ok(&l, &vm, HTTP, Duration::from_secs(60)).await;
    eprintln!("normal: rtt {base:.2} ms, http {http}");
    assert!(base < 50.0);

    // Offline: no link, nothing gets through; the guest agent still answers.
    mind_io(&vm).await;
    let t = Instant::now();
    let m = set_net(&l, &id, json!({ "mode": "offline" })).await;
    eprintln!("offline applied in {} ms", t.elapsed().as_millis());
    assert_eq!(m["network_condition"]["mode"], "offline");
    let xml = String::from_utf8_lossy(&virsh(&["dumpxml", &vm]).stdout).into_owned();
    assert!(xml.contains("<link state='down'/>"), "{xml}");
    let (code, out) = sh_once(&l, &vm, PING).await;
    assert_ne!(code, 0, "ping worked while offline: {out}");
    let (code, out) = sh_once(&l, &vm, HTTP).await;
    assert_ne!(code, 0, "http worked while offline: {out}");
    let carrier = sh_once(&l, &vm, "cat /sys/class/net/*/carrier | tr '\\n' ' '")
        .await
        .1;
    eprintln!("offline: ping and http fail; carrier {carrier}");

    // Normal again.
    set_net(&l, &id, json!({ "mode": "normal" })).await;
    let back = rtt(&l, &vm).await;
    let http = sh_until_ok(&l, &vm, HTTP, Duration::from_secs(60)).await;
    eprintln!("normal again: rtt {back:.2} ms, http {http}");

    // Isolated (alone in its group): the gateway doesn't answer, nor does the internet.
    mind_io(&vm).await;
    set_net(&l, &id, json!({ "mode": "isolated", "group": "n15" })).await;
    let (code, _) = sh_once(&l, &vm, PING).await;
    assert_ne!(code, 0, "ping to the gateway worked while isolated");
    let (code, _) = sh_once(&l, &vm, HTTP).await;
    assert_ne!(code, 0, "http worked while isolated");
    let bindings = String::from_utf8_lossy(&virsh(&["nwfilter-binding-list"]).stdout).into_owned();
    eprintln!("isolated: ping and http fail; bindings:\n{bindings}");
    set_net(&l, &id, json!({ "mode": "normal" })).await;
    rtt(&l, &vm).await;

    // Slow: 200 ms more on the round trip, and tc shows it on its tap.
    mind_io(&vm).await;
    let slow = json!({ "mode": "slow", "shaping": { "delay_ms": 200, "jitter_ms": 0, "loss_pct": 0.0, "rate_kbit": 4000 } });
    set_net(&l, &id, slow).await;
    let tap1 = tap(&vm);
    let q = qdiscs(&tap1);
    eprintln!("slow on {tap1}:\n{q}");
    assert!(
        q.contains("netem") && q.contains("delay 200ms") && q.contains("tbf"),
        "{q}"
    );
    let slow_rtt = rtt(&l, &vm).await;
    eprintln!("slow: rtt {slow_rtt:.1} ms (was {base:.2})");
    assert!((190.0..400.0).contains(&slow_rtt), "{slow_rtt}");

    // Survives a restart (the job puts it back on the new boot's tap).
    mind_io(&vm).await;
    let job = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/reboot"),
        None,
    )
    .await;
    job_ok(&l, &job, Duration::from_secs(600)).await;
    let tap2 = tap(&vm);
    let q = qdiscs(&tap2);
    eprintln!("after restart, {tap2}:\n{q}");
    assert!(q.contains("delay 200ms"), "{q}");
    let r = rtt(&l, &vm).await;
    eprintln!("after restart: rtt {r:.1} ms");
    assert!(r >= 190.0, "{r}");

    // And a stop and start (a new tap for sure).
    mind_io(&vm).await;
    let job = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/stop"),
        Some(json!({ "force": false })),
    )
    .await;
    job_ok(&l, &job, Duration::from_secs(300)).await;
    let job = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/start"),
        None,
    )
    .await;
    job_ok(&l, &job, Duration::from_secs(600)).await;
    let tap3 = tap(&vm);
    let q = qdiscs(&tap3);
    eprintln!("after stop/start, {tap3}:\n{q}");
    assert!(q.contains("delay 200ms"), "{q}");
    let r = rtt(&l, &vm).await;
    eprintln!("after stop/start: rtt {r:.1} ms");
    assert!(r >= 190.0, "{r}");
    let m = api(&l.router, "GET", &format!("/api/machines/{id}"), None).await;
    assert_eq!(m["network_condition"]["mode"], "slow", "{m}");

    // Normal clears the tap.
    set_net(&l, &id, json!({ "mode": "normal" })).await;
    let q = qdiscs(&tap3);
    eprintln!("normal, {tap3}:\n{q}");
    assert!(
        !q.contains("netem") && !q.contains("tbf") && !q.contains("ingress"),
        "{q}"
    );
    let r = rtt(&l, &vm).await;
    eprintln!("normal: rtt {r:.2} ms");
    assert!(r < 50.0);

    // Delete through labd.
    let job = api(
        &l.router,
        "DELETE",
        &format!("/api/machines/{id}"),
        Some(json!({ "confirm_name": "n15-net" })),
    )
    .await;
    job_ok(&l, &job, Duration::from_secs(300)).await;
    eprintln!("done in {:.0} s", t0.elapsed().as_secs_f64());
}
