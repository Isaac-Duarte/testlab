//! Live Windows Secure Boot and Server checks against the host's libvirt: Secure Boot with Microsoft's keys, no
//! automatic Store updates, base images keeping the inbox apps, and Windows Server.
//!
//! `LAB_TEST_ROOT=/srv/testlab/test-scratch/windows-secure-boot cargo test -p labd --test windows_secure_boot_live -- --ignored --nocapture --test-threads=1`
//!
//! * `w24_win11`: builds (or reuses `$LAB_TEST_ROOT/cache/w24-win11-24h2-golden.qcow2`) a
//!   Windows 11 golden image with this labd's templates, from `LAB_WIN_ISO` / `LAB_VIRTIO_ISO`
//!   (defaults: the ISOs in `/srv/testlab/iso`, read only). Clones it and checks Secure
//!   Boot is on (`Confirm-SecureBootUEFI`, Microsoft's CAs in db) and the Store policy is set.
//!   Then makes a base image from the running clone (after `LAB_W24_DWELL_MIN` minutes online,
//!   default 10, so the Store had its chance) and checks that no inbox app was removed and
//!   that a clone of the image has Notepad, Calculator and Terminal, with Secure Boot on.
//! * `w24_server`: the same for Windows Server (`LAB_SRV_ID`, default `winsrv-2025`) from
//!   `LAB_SRV_ISO` (an evaluation ISO; skipped when unset): golden build, a clone signed in as
//!   `labadmin` with Secure Boot on, no Server Manager, sshd running; with
//!   `LAB_W24_SERVER_IMAGE=1` also a base image from it and a clone of that.
//!
//! Only `tl-test-w24-*` domains are created (machines are named `w24-*`; build VMs
//! `tl-test-w24-golden-*`), at most one per test at a time, and removed again; cleanup
//! refuses any other name. Before each VM starts the test waits for 16 GB of available RAM,
//! and it checks 30 GB stay free on the test root's disk. Scratch data goes to
//! `$LAB_TEST_ROOT/work/` and is deleted unless `LAB_LIVE_KEEP` is set.

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]
#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use lab_core::{Image, ImageKind, ImageState, Provider, ProviderKind};
use labd::auth::DevIdentity;
use labd::capacity::SystemProbe;
use labd::catalog::Catalog;
use labd::config::Config;
use labd::images::ImageLibrary;
use labd::images::store::{self, ImageRecord};
use labd::{AppState, Deps};
use serde_json::{Value, json};
use tower::ServiceExt;

const URI: &str = "qemu:///system";
const DEV_USER: &str = "test@example.com";
/// Every domain this test makes starts with this; cleanup refuses anything else.
const OURS: &str = "tl-test-w24-";
const GIB: u64 = 1 << 30;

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

fn cached_golden(catalog_id: &str) -> PathBuf {
    test_root()
        .join("cache")
        .join(format!("w24-{catalog_id}-golden.qcow2"))
}

fn mins(t: Instant) -> String {
    format!("{:.1} min", t.elapsed().as_secs_f64() / 60.0)
}

/// Removes leftover `tl-test-w24-*` domains and the scratch folder on drop.
struct Cleanup {
    domains: std::sync::Mutex<Vec<String>>,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in self.domains.lock().unwrap().iter() {
            assert!(d.starts_with(OURS), "refusing to clean up {d}");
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
            assert!(self.dir.starts_with(test_root()), "{}", self.dir.display());
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

struct Live {
    router: axum::Router,
    state: AppState,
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
        memory_reserve_mib: 4096,
        ..Config::default()
    };
    assert!(
        config.secure_boot_keys,
        "the default enrolls Microsoft's keys"
    );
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

async fn call(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn api(router: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let (status, v) = call(router, method, uri, body).await;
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
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn provider(l: &Live) -> Arc<dyn Provider> {
    l.state
        .nodes
        .first_for_provider(ProviderKind::Libvirt)
        .unwrap()
        .provider()
}

/// Wait (up to 30 min) until the host has 16 GB of available RAM: the host is shared.
async fn wait_for_ram() {
    let start = Instant::now();
    loop {
        let avail = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find(|l| l.starts_with("MemAvailable:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0)
            * 1024;
        if avail >= 16 * GIB {
            eprintln!("RAM available: {:.1} GB", avail as f64 / 1e9);
            return;
        }
        assert!(
            start.elapsed() < Duration::from_mins(30),
            "less than 16 GB RAM available for 30 minutes"
        );
        eprintln!(
            "waiting for RAM: {:.1} GB available, want 16",
            avail as f64 / 1e9
        );
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

/// Refuse to go on if `need` more bytes would leave less than 30 GB free under the test root.
fn check_disk(need: u64) {
    let out = std::process::Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(test_root())
        .output()
        .unwrap();
    let avail: u64 = String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0);
    eprintln!("disk: {:.1} GB free", avail as f64 / 1e9);
    assert!(
        avail >= need + 30 * GIB,
        "only {:.1} GB free; need {:.1} GB more and 30 GB spare",
        avail as f64 / 1e9,
        need as f64 / 1e9
    );
}

/// Register the installer + virtio ISOs, build the golden image, copy it into the cache.
async fn build_golden_into_cache(catalog_id: &str, iso: &str) {
    let virtio = std::env::var("LAB_VIRTIO_ISO")
        .unwrap_or_else(|_| "/srv/testlab/iso/virtio-win.iso".to_owned());
    let l = start(&format!("w24-golden-{catalog_id}")).await;
    for (id, path) in [(catalog_id, iso), ("virtio-win", virtio.as_str())] {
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
    check_disk(2 * 25 * GIB);
    wait_for_ram().await;
    let t = Instant::now();
    let job = api(
        &l.router,
        "POST",
        "/api/images/build",
        Some(json!({ "catalog_id": catalog_id })),
    )
    .await;
    let job_id = job["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.router, &job_id, Duration::from_hours(3)).await;
    let log = std::fs::read_to_string(l.cleanup.dir.join(format!("images/logs/{job_id}.log")))
        .unwrap_or_default();
    eprintln!("--- build log ---\n{log}");
    assert_eq!(job["state"], "succeeded", "{job}");
    eprintln!("GOLDEN {catalog_id} built in {}", mins(t));
    let images = api(&l.router, "GET", "/api/images", None).await;
    let golden = images
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "golden" && i["catalog_id"] == catalog_id)
        .unwrap()
        .clone();
    let dest = cached_golden(catalog_id);
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let part = dest.with_extension("part");
    let out = std::process::Command::new("cp")
        .arg("--sparse=always")
        .arg(golden["path"].as_str().unwrap())
        .arg(&part)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    std::fs::rename(&part, &dest).unwrap();
    eprintln!("cached the test golden at {}", dest.display());
}

/// Make the cached golden this labd's base image for `catalog_id` (building it if needed).
/// The row isn't `managed`, so deleting it never removes the cached file.
async fn use_cached_golden(l: &Live, catalog_id: &str, iso: &str) {
    if !cached_golden(catalog_id).is_file() {
        build_golden_into_cache(catalog_id, iso).await;
    }
    let path = cached_golden(catalog_id);
    let size = std::fs::metadata(&path).unwrap().len();
    store::insert_image(
        &l.state.db,
        &ImageRecord {
            image: Image {
                id: uuid::Uuid::new_v4(),
                catalog_id: catalog_id.into(),
                kind: ImageKind::Golden,
                name: format!("{catalog_id} test golden"),
                path: path.to_string_lossy().into_owned(),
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
                baked_packs: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
}

const PS: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

/// Run a PowerShell command in the guest until the guest agent answers; its stdout.
async fn guest_ps(l: &Live, vm: &str, script: &str, limit: Duration) -> String {
    let p = provider(l);
    let start = Instant::now();
    let args: Vec<String> = [
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect();
    loop {
        match p
            .require_guest()
            .unwrap()
            .exec(vm, PS, &args, Some(Duration::from_secs(120)))
            .await
        {
            Ok(o) if o.exit_code == 0 => return o.stdout,
            Ok(o) => eprintln!("({script}: exit {} {})", o.exit_code, o.stderr.trim()),
            Err(_) => {}
        }
        assert!(
            start.elapsed() < limit,
            "no answer from {vm} after {limit:?}"
        );
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

/// Create a machine (named `w24-*`) and wait for its create job.
async fn create(l: &Live, body: Value) -> (Value, f64) {
    assert!(body["name"].as_str().unwrap().starts_with("w24-"), "{body}");
    wait_for_ram().await;
    check_disk(10 * GIB);
    let t = Instant::now();
    let v = api(&l.router, "POST", "/api/machines", Some(body)).await;
    let backend = v["machine"]["backend_ref"].as_str().unwrap().to_owned();
    assert!(backend.starts_with(OURS), "{backend}");
    l.cleanup.domains.lock().unwrap().push(backend);
    let job = wait_job(
        &l.router,
        v["job"]["id"].as_str().unwrap(),
        Duration::from_mins(45),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
    let id = v["machine"]["id"].as_str().unwrap();
    let m = api(&l.router, "GET", &format!("/api/machines/{id}"), None).await;
    (m, t.elapsed().as_secs_f64())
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
        Duration::from_secs(300),
    )
    .await;
    assert_eq!(job["state"], "succeeded", "{job}");
}

async fn stop_machine(l: &Live, m: &Value) {
    let id = m["id"].as_str().unwrap();
    let job = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/stop"),
        Some(json!({ "force": true })),
    )
    .await;
    wait_job(
        &l.router,
        job["id"].as_str().unwrap(),
        Duration::from_secs(300),
    )
    .await;
}

/// Wait until explorer runs as `user` (signed in to a desktop), up to 20 minutes.
async fn wait_desktop(l: &Live, vm: &str, user: &str) {
    let start = Instant::now();
    loop {
        let who = guest_ps(
            l,
            vm,
            "(Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue | Select-Object -First 1).UserName",
            Duration::from_mins(15),
        )
        .await;
        if who
            .to_ascii_lowercase()
            .contains(&user.to_ascii_lowercase())
        {
            eprintln!("desktop signed in as {}", who.trim());
            return;
        }
        assert!(
            start.elapsed() < Duration::from_mins(20),
            "no signed-in desktop: {who:?}"
        );
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

/// Secure Boot is on, with Microsoft's CAs in db and KEK.
async fn assert_secure_boot(l: &Live, vm: &str) {
    let sb = guest_ps(
        l,
        vm,
        "$db = [Text.Encoding]::ASCII.GetString((Get-SecureBootUEFI -Name db).Bytes); \
         $kek = [Text.Encoding]::ASCII.GetString((Get-SecureBootUEFI -Name KEK).Bytes); \
         'secureboot=' + (Confirm-SecureBootUEFI) + \
         ' db2011=' + $db.Contains('Windows Production PCA 2011') + \
         ' db2023=' + $db.Contains('Windows UEFI CA 2023') + \
         ' kek2023=' + $kek.Contains('KEK 2K CA 2023') + \
         ' setupmode=' + (Get-SecureBootUEFI -Name SetupMode).Bytes[0]",
        Duration::from_secs(300),
    )
    .await;
    eprintln!("{vm}: {}", sb.trim());
    for want in [
        "secureboot=True",
        "db2011=True",
        "db2023=True",
        "kek2023=True",
        "setupmode=0",
    ] {
        assert!(sb.contains(want), "{want}: {sb}");
    }
}

/// The Windows machine policies configured on every clone.
async fn assert_policies(l: &Live, vm: &str) -> String {
    let p = guest_ps(
        l,
        vm,
        "'store=' + (Get-ItemProperty 'HKLM:\\SOFTWARE\\Policies\\Microsoft\\WindowsStore').AutoDownload + \
         ' storeapp=' + (Get-ItemProperty 'HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\WindowsStore\\WindowsUpdate').AutoDownload + \
         ' servermanager=' + (Get-ItemProperty 'HKLM:\\SOFTWARE\\Policies\\Microsoft\\Windows\\Server\\ServerManager').DoNotOpenAtLogon",
        Duration::from_secs(120),
    )
    .await;
    eprintln!("{vm} policies: {}", p.trim());
    for want in ["store=2", "storeapp=2", "servermanager=1"] {
        assert!(p.contains(want), "{want}: {p}");
    }
    let spec = guest_ps(
        l,
        vm,
        r"Get-Content C:\Windows\Temp\testlab-specialize.log",
        Duration::from_secs(60),
    )
    .await;
    assert!(
        spec.contains(r"Policy HKLM:\SOFTWARE\Policies\Microsoft\WindowsStore AutoDownload = 2"),
        "the clone specialize script sets it too: {spec}"
    );
    spec
}

const INBOX_APPS: [&str; 3] = [
    "Microsoft.WindowsNotepad",
    "Microsoft.WindowsCalculator",
    "Microsoft.WindowsTerminal",
];

/// Which of [`INBOX_APPS`] are installed (for any user) in `vm`.
async fn inbox_apps(l: &Live, vm: &str) -> String {
    let names = INBOX_APPS
        .iter()
        .map(|a| format!("'{a}'"))
        .collect::<Vec<_>>()
        .join(",");
    guest_ps(
        l,
        vm,
        &format!(
            "Get-AppxPackage -AllUsers | Where-Object {{ @({names}) -contains $_.Name }} | \
             ForEach-Object {{ $_.Name + ' ' + $_.Version }}"
        ),
        Duration::from_secs(300),
    )
    .await
}

/// Store apps sysprep would refuse right now: installed for a user, not provisioned.
async fn per_user_store_apps(l: &Live, vm: &str) -> String {
    guest_ps(
        l,
        vm,
        // Same test as the make-image job (custom.rs).
        "$prov = @{}; $x = \"$env:ProgramData\\Microsoft\\Windows\\AppxProvisioning.xml\"; \
         if (Test-Path $x) { foreach ($p in ([xml](Get-Content -Raw $x)).AppxProvisionList.Provisioned.Package) { $prov[$p.FullName] = 1 } }; \
         Get-AppxProvisionedPackage -Online | ForEach-Object { $prov[\"$($_.DisplayName)_$($_.Version)\"] = 1 }; \
         @(Get-AppxPackage -AllUsers | Where-Object { -not $_.NonRemovable -and -not $_.IsFramework -and \
           $_.SignatureKind -eq 'Store' -and -not $prov.ContainsKey($_.PackageFullName) -and \
           -not $prov.ContainsKey(\"$($_.Name)_$($_.Version)\") } | \
           ForEach-Object { $_.PackageFullName }) -join \"`n\"",
        Duration::from_secs(300),
    )
    .await
}

/// Make a base image from machine `m` (running), return (image id, job log).
async fn make_image(l: &Live, m: &Value, name: &str) -> (String, String) {
    let t = Instant::now();
    // The flattened image is about the size of the golden plus what the machine added
    // (around 12 GB for Windows 11); the safety snapshot is internal and small.
    check_disk(15 * GIB);
    let id = m["id"].as_str().unwrap();
    let v = api(
        &l.router,
        "POST",
        &format!("/api/machines/{id}/make-image"),
        Some(json!({ "name": name, "description": "Windows Secure Boot live test" })),
    )
    .await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job_id = v["job"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.router, &job_id, Duration::from_mins(90)).await;
    let log = api(&l.router, "GET", &format!("/api/jobs/{job_id}/log"), None).await;
    let log = log.to_string();
    eprintln!("--- make-image log ---\n{log}");
    assert_eq!(job["state"], "succeeded", "{job}");
    eprintln!("MAKE IMAGE took {}", mins(t));
    (iid, log)
}

async fn delete_image(l: &Live, iid: &str) {
    let (s, v) = call(&l.router, "DELETE", &format!("/api/images/{iid}"), None).await;
    assert_eq!(s, 204, "{v}");
}

#[tokio::test]
#[ignore = "needs libvirt, 16 GB free RAM, the Windows 11 + virtio-win ISOs; ~1.5 hours"]
async fn w24_win11() {
    const ID: &str = "win11-24h2";
    let t0 = Instant::now();
    let iso = std::env::var("LAB_WIN_ISO")
        .unwrap_or_else(|_| "/srv/testlab/iso/Windows11_Client_x64_en-us_26300.iso".to_owned());
    let l = start("w24-win11").await;
    use_cached_golden(&l, ID, &iso).await;

    // (a) A clone of the golden: Secure Boot on, Store policy set.
    let (src, secs) = create(
        &l,
        json!({ "name": "w24-src", "os": "windows", "os_variant": ID, "size": "small",
                "take_clean_snapshot": true }),
    )
    .await;
    eprintln!("CLONE ready in {:.1} min", secs / 60.0);
    let sid = src["id"].as_str().unwrap().to_owned();
    let svm = src["backend_ref"].as_str().unwrap().to_owned();
    let login = api(
        &l.router,
        "GET",
        &format!("/api/machines/{sid}/login"),
        None,
    )
    .await;
    wait_desktop(&l, &svm, login["username"].as_str().unwrap()).await;
    eprintln!("clone desktop signed in after {}", mins(t0));
    assert_secure_boot(&l, &svm).await;
    assert_policies(&l, &svm).await;
    eprintln!("inbox apps on the clone:\n{}", inbox_apps(&l, &svm).await);

    // (b) Online for a while (the Store would update inbox apps now), then a base image.
    let dwell: u64 = std::env::var("LAB_W24_DWELL_MIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    eprintln!("leaving the clone online for {dwell} min");
    tokio::time::sleep(Duration::from_secs(dwell * 60)).await;
    let per_user = per_user_store_apps(&l, &svm).await;
    eprintln!(
        "Store apps installed for one user only (sysprep would refuse): {}\n{per_user}",
        per_user.lines().filter(|l| !l.trim().is_empty()).count()
    );
    let (iid, log) = make_image(&l, &src, "Windows Secure Boot live").await;
    let removed: Vec<&str> = log
        .split("Removed Store app ")
        .skip(1)
        .map(|s| s.split_whitespace().next().unwrap_or_default())
        .collect();
    eprintln!("Store apps the job removed: {}: {removed:?}", removed.len());
    for app in INBOX_APPS {
        assert!(!removed.contains(&app), "{app} was removed: {removed:?}");
    }
    stop_machine(&l, &src).await;

    // A clone of the image keeps them, and has Secure Boot on.
    let (c, secs) = create(
        &l,
        json!({ "name": "w24-img-clone", "os": "windows", "os_variant": ID, "size": "small",
                "base_image_id": iid }),
    )
    .await;
    eprintln!("CLONE of the base image ready in {:.1} min", secs / 60.0);
    let cvm = c["backend_ref"].as_str().unwrap().to_owned();
    let clogin = api(
        &l.router,
        "GET",
        &format!("/api/machines/{}/login", c["id"].as_str().unwrap()),
        None,
    )
    .await;
    wait_desktop(&l, &cvm, clogin["username"].as_str().unwrap()).await;
    assert_secure_boot(&l, &cvm).await;
    assert_policies(&l, &cvm).await;
    let apps = inbox_apps(&l, &cvm).await;
    eprintln!("inbox apps in the image's clone:\n{apps}");
    for app in INBOX_APPS {
        assert!(apps.contains(app), "{app} missing: {apps}");
    }

    delete_machine(&l, &c).await;
    delete_image(&l, &iid).await;
    delete_machine(&l, &src).await;
    eprintln!("whole test: {}", mins(t0));
}

#[tokio::test]
#[ignore = "needs libvirt, 16 GB free RAM, a Windows Server evaluation ISO (LAB_SRV_ISO); ~1 hour"]
async fn w24_server() {
    let Ok(iso) = std::env::var("LAB_SRV_ISO") else {
        eprintln!("LAB_SRV_ISO isn't set: skipped");
        return;
    };
    assert!(Path::new(&iso).is_file(), "{iso}");
    let id = std::env::var("LAB_SRV_ID").unwrap_or_else(|_| "winsrv-2025".to_owned());
    let t0 = Instant::now();
    let l = start("w24-server").await;
    use_cached_golden(&l, &id, &iso).await;

    let (m, secs) = create(
        &l,
        json!({ "name": "w24-srv", "os": "windows", "os_variant": id, "size": "small",
                "take_clean_snapshot": true }),
    )
    .await;
    eprintln!("SERVER CLONE ready in {:.1} min", secs / 60.0);
    let mid = m["id"].as_str().unwrap().to_owned();
    let vm = m["backend_ref"].as_str().unwrap().to_owned();
    let login = api(
        &l.router,
        "GET",
        &format!("/api/machines/{mid}/login"),
        None,
    )
    .await;
    wait_desktop(&l, &vm, login["username"].as_str().unwrap()).await;
    eprintln!("server desktop signed in after {}", mins(t0));
    let host = guest_ps(&l, &vm, "hostname", Duration::from_secs(120)).await;
    assert_eq!(
        host.trim().to_ascii_uppercase(),
        login["hostname"].as_str().unwrap()
    );
    let info = guest_ps(
        &l,
        &vm,
        "$os = Get-CimInstance Win32_OperatingSystem; \
         $os.Caption + ' | build ' + $os.BuildNumber + ' | producttype ' + $os.ProductType + \
         ' | servermanager=' + [bool](Get-Process ServerManager -ErrorAction SilentlyContinue) + \
         ' | sshd=' + (Get-Service sshd).Status + ' | qga=' + (Get-Service QEMU-GA).Status + \
         ' | rdp=' + (Get-ItemProperty 'HKLM:\\System\\CurrentControlSet\\Control\\Terminal Server').fDenyTSConnections",
        Duration::from_secs(120),
    )
    .await;
    eprintln!("server: {}", info.trim());
    assert!(info.contains("Server"), "{info}");
    assert!(info.contains("producttype 3"), "{info}");
    assert!(info.contains("servermanager=False"), "{info}");
    assert!(info.contains("sshd=Running"), "{info}");
    assert!(info.contains("qga=Running"), "{info}");
    assert!(info.contains("rdp=0"), "{info}");
    assert_secure_boot(&l, &vm).await;
    assert_policies(&l, &vm).await;
    // The clone's password works for labadmin and for the built-in Administrator.
    let check = format!(
        "Add-Type -AssemblyName System.DirectoryServices.AccountManagement; \
         $c = New-Object System.DirectoryServices.AccountManagement.PrincipalContext('Machine'); \
         'labadmin:' + $c.ValidateCredentials('{u}', '{p}') + ' administrator:' + $c.ValidateCredentials('Administrator', '{p}')",
        u = login["username"].as_str().unwrap(),
        p = login["password"].as_str().unwrap().replace('\'', "''"),
    );
    let creds = guest_ps(&l, &vm, &check, Duration::from_secs(60)).await;
    eprintln!("password check: {}", creds.trim());
    assert!(creds.contains("labadmin:True"), "{creds}");
    assert!(creds.contains("administrator:True"), "{creds}");

    if std::env::var("LAB_W24_SERVER_IMAGE").is_ok_and(|v| v == "1") {
        guest_ps(
            &l,
            &vm,
            r"Set-Content -Path C:\testlab-server-marker.txt -Value 'made on the server'; 'ok'",
            Duration::from_secs(60),
        )
        .await;
        let (iid, _log) = make_image(&l, &m, "Windows Server live").await;
        stop_machine(&l, &m).await;
        let (c, secs) = create(
            &l,
            json!({ "name": "w24-srv-img", "os": "windows", "os_variant": id, "size": "small",
                    "base_image_id": iid }),
        )
        .await;
        eprintln!(
            "CLONE of the server base image ready in {:.1} min",
            secs / 60.0
        );
        let cvm = c["backend_ref"].as_str().unwrap().to_owned();
        let clogin = api(
            &l.router,
            "GET",
            &format!("/api/machines/{}/login", c["id"].as_str().unwrap()),
            None,
        )
        .await;
        wait_desktop(&l, &cvm, clogin["username"].as_str().unwrap()).await;
        let marker = guest_ps(
            &l,
            &cvm,
            r"Get-Content C:\testlab-server-marker.txt",
            Duration::from_secs(120),
        )
        .await;
        assert!(marker.contains("made on the server"), "{marker}");
        assert_secure_boot(&l, &cvm).await;
        delete_machine(&l, &c).await;
        delete_image(&l, &iid).await;
    }
    delete_machine(&l, &m).await;
    eprintln!("whole test: {}", mins(t0));
}
