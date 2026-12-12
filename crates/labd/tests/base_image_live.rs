//! Live check against the host's libvirt: make a custom base image from a Windows machine.
//!
//! `cargo test -p labd --test base_image_live -- --ignored --nocapture --test-threads=1`
//!
//! * `win11_test_golden`: makes sure a Windows 11 test golden image is cached at
//!   `$LAB_TEST_ROOT/cache/win11-24h2-golden.qcow2`; builds it (about 20-45 minutes, 8 GB RAM)
//!   from `LAB_WIN_ISO` / `LAB_VIRTIO_ISO` (defaults: the ISOs in `/srv/testlab/iso`, read
//!   only) when it isn't. The build VM is named `tl-test-golden-*`.
//! * `windows_machine_to_base_image`: clones the cached golden, changes the clone (a file, a
//!   registry key, optionally the endpoint agent pack with a fake tenant and ONLYSTARTONBOOT),
//!   makes a base image from it while it runs, checks the source machine is back as it was,
//!   clones the new image and checks the clone: new host name, signed-in desktop, the
//!   change present, guest agent working. At most two Windows VMs run at once.
//!
//! Only `tl-test-*` domains are created, and removed again. Scratch data goes to
//! `$LAB_TEST_ROOT/work/` (default `/srv/testlab/test-scratch`) and is deleted unless
//! `LAB_LIVE_KEEP` is set. The cached golden stays until you delete `$LAB_TEST_ROOT/cache`.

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
const CATALOG_ID: &str = "win11-24h2";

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

fn cached_golden() -> PathBuf {
    test_root().join("cache").join("win11-24h2-golden.qcow2")
}

/// Removes leftover `tl-test-*` domains and the scratch folder on drop.
struct Cleanup {
    domains: std::sync::Mutex<Vec<String>>,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in self.domains.lock().unwrap().iter() {
            assert!(d.starts_with("tl-test-"), "refusing to clean up {d}");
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

/// Build the test golden through the API and copy it into the cache.
async fn build_golden_into_cache() {
    let win = std::env::var("LAB_WIN_ISO")
        .unwrap_or_else(|_| "/srv/testlab/iso/Windows11_Client_x64_en-us_26300.iso".to_owned());
    let virtio = std::env::var("LAB_VIRTIO_ISO")
        .unwrap_or_else(|_| "/srv/testlab/iso/virtio-win.iso".to_owned());
    let l = start("golden").await;
    for (id, path) in [(CATALOG_ID, &win), ("virtio-win", &virtio)] {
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
    let t = Instant::now();
    let job = api(
        &l.router,
        "POST",
        "/api/images/build",
        Some(json!({ "catalog_id": CATALOG_ID })),
    )
    .await;
    let job_id = job["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.router, &job_id, Duration::from_hours(3)).await;
    let log = std::fs::read_to_string(l.cleanup.dir.join(format!("images/logs/{job_id}.log")))
        .unwrap_or_default();
    eprintln!("--- build log ---\n{log}");
    assert_eq!(job["state"], "succeeded", "{job}");
    eprintln!(
        "golden built in {:.1} min",
        t.elapsed().as_secs_f64() / 60.0
    );
    let images = api(&l.router, "GET", "/api/images", None).await;
    let golden = images
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "golden" && i["catalog_id"] == CATALOG_ID)
        .unwrap()
        .clone();
    let dest = cached_golden();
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

/// Make the cached golden this labd's Windows 11 base image (building it first if needed).
/// The row isn't `managed`, so deleting it never removes the cached file.
async fn use_cached_golden(l: &Live) {
    if !cached_golden().is_file() {
        build_golden_into_cache().await;
    }
    let path = cached_golden();
    let size = std::fs::metadata(&path).unwrap().len();
    store::insert_image(
        &l.state.db,
        &ImageRecord {
            image: Image {
                id: uuid::Uuid::new_v4(),
                catalog_id: CATALOG_ID.into(),
                kind: ImageKind::Golden,
                name: "Windows 11 test golden".into(),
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

#[tokio::test]
#[ignore = "needs libvirt, 8 GB free RAM and the Windows 11 + virtio-win ISOs; ~30 minutes"]
async fn win11_test_golden() {
    if cached_golden().is_file() {
        eprintln!("already cached: {}", cached_golden().display());
        return;
    }
    build_golden_into_cache().await;
}

const CMD: &str = r"C:\Windows\System32\cmd.exe";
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
            .exec(vm, PS, &args, Some(Duration::from_secs(60)))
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

/// Create a machine and wait for its create job (which waits for the guest's new name).
async fn create(l: &Live, body: Value) -> (Value, f64) {
    let t = Instant::now();
    let v = api(&l.router, "POST", "/api/machines", Some(body)).await;
    let backend = v["machine"]["backend_ref"].as_str().unwrap().to_owned();
    assert!(backend.starts_with("tl-test-"), "{backend}");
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

/// Wait until explorer runs as `user` (signed in to a desktop), up to 15 minutes.
async fn wait_desktop(l: &Live, vm: &str, user: &str) {
    let start = Instant::now();
    loop {
        let who = guest_ps(
            l,
            vm,
            "(Get-Process explorer -IncludeUserName -ErrorAction SilentlyContinue | Select-Object -First 1).UserName",
            Duration::from_secs(600),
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
            start.elapsed() < Duration::from_mins(15),
            "no signed-in desktop: {who:?}"
        );
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
}

const MARKER_FILE: &str = r"C:\testlab-base-image-marker.txt";
const MARKER_KEY: &str = r"HKLM:\SOFTWARE\TestlabBaseImage";

#[tokio::test]
#[ignore = "needs libvirt, 16 GB free RAM, the cached test golden (or the ISOs); ~1 hour"]
async fn windows_machine_to_base_image() {
    let t0 = Instant::now();
    let l = start("base-image").await;
    use_cached_golden(&l).await;
    let with_agent = std::env::var("LAB_LIVE_AGENT").map_or(true, |v| v != "0");

    // 1. A Windows machine, changed in visible ways.
    let (src, secs) = create(
        &l,
        // The clean snapshot makes the create job wait until Windows has its new name.
        json!({ "name": "src", "os": "windows", "os_variant": CATALOG_ID, "size": "small",
                "take_clean_snapshot": true }),
    )
    .await;
    eprintln!("source machine ready in {:.1} min", secs / 60.0);
    let sid = src["id"].as_str().unwrap().to_owned();
    let svm = src["backend_ref"].as_str().unwrap().to_owned();
    let src_login = api(
        &l.router,
        "GET",
        &format!("/api/machines/{sid}/login"),
        None,
    )
    .await;
    let src_host = src_login["hostname"].as_str().unwrap().to_owned();
    wait_desktop(&l, &svm, src_login["username"].as_str().unwrap()).await;
    eprintln!(
        "source desktop signed in after {:.1} min",
        t0.elapsed().as_secs_f64() / 60.0
    );
    guest_ps(
        &l,
        &svm,
        &format!(
            "Set-Content -Path '{MARKER_FILE}' -Value 'made on the source'; \
             New-Item -Path '{MARKER_KEY}' -Force | Out-Null; \
             Set-ItemProperty -Path '{MARKER_KEY}' -Name Marker -Value 21; 'ok'"
        ),
        Duration::from_secs(300),
    )
    .await;

    // 2. The endpoint agent pack with an obviously fake tenant, to start on first boot.
    if with_agent {
        let p = api(
            &l.router,
            "POST",
            "/api/agent-profiles",
            Some(
                json!({ "name": "Fake tenant", "tenant": "tenant.example.invalid",
                         "code": "FAKE-CODE-0000" }),
            ),
        )
        .await;
        let t = Instant::now();
        let job = api(
            &l.router,
            "POST",
            &format!("/api/machines/{sid}/agent/install"),
            Some(json!({ "profile_id": p["id"], "start_on_first_boot": true })),
        )
        .await;
        let job = wait_job(
            &l.router,
            job["id"].as_str().unwrap(),
            Duration::from_mins(30),
        )
        .await;
        eprintln!(
            "agent install: {} in {:.1} min: {}",
            job["state"],
            t.elapsed().as_secs_f64() / 60.0,
            job["message"]
        );
        assert_eq!(job["state"], "succeeded", "{job}");
        let a = api(
            &l.router,
            "GET",
            &format!("/api/machines/{sid}/agent"),
            None,
        )
        .await;
        eprintln!("agent tab: {}", a["message"]);
        assert_eq!(a["starts_on_next_boot"], true, "{a}");
    }

    // 3. Make the base image while the machine runs.
    let t = Instant::now();
    let v = api(
        &l.router,
        "POST",
        &format!("/api/machines/{sid}/make-image"),
        Some(json!({ "name": "base-image live", "description": "marker file + key" })),
    )
    .await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(
        &l.router,
        v["job"]["id"].as_str().unwrap(),
        Duration::from_mins(90),
    )
    .await;
    let log = api(
        &l.router,
        "GET",
        &format!("/api/jobs/{}/log", v["job"]["id"].as_str().unwrap()),
        None,
    )
    .await;
    eprintln!("--- make-image log ---\n{log}");
    assert_eq!(job["state"], "succeeded", "{job}");
    eprintln!(
        "MAKE IMAGE took {:.1} min",
        t.elapsed().as_secs_f64() / 60.0
    );
    let images = api(&l.router, "GET", "/api/images", None).await;
    let img = images
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == iid.as_str())
        .unwrap()
        .clone();
    assert_eq!(img["state"], "ready", "{img}");
    let path = img["path"].as_str().unwrap().to_owned();
    let info = std::process::Command::new("qemu-img")
        .args(["info", "-U", "--output=json", &path])
        .output()
        .unwrap();
    let info: Value = serde_json::from_slice(&info.stdout).unwrap();
    assert!(
        info.get("backing-filename").is_none(),
        "independent image: {info}"
    );
    eprintln!(
        "image: {:.1} GB on disk, {} GB virtual",
        img["size_bytes"].as_f64().unwrap_or(0.0) / 1e9,
        info["virtual-size"].as_u64().unwrap_or(0) >> 30
    );

    // 4. The source machine is back as it was: running, same name, change still there.
    let m = api(&l.router, "GET", &format!("/api/machines/{sid}"), None).await;
    assert_eq!(m["state"], "running", "{m}");
    let host = guest_ps(&l, &svm, "hostname", Duration::from_secs(300)).await;
    assert_eq!(host.trim().to_ascii_uppercase(), src_host);
    let marker = guest_ps(
        &l,
        &svm,
        &format!("Get-Content '{MARKER_FILE}'"),
        Duration::from_secs(120),
    )
    .await;
    assert!(marker.contains("made on the source"));
    let snaps = api(
        &l.router,
        "GET",
        &format!("/api/machines/{sid}/snapshots"),
        None,
    )
    .await;
    assert!(!snaps.to_string().contains("before-base-image"), "{snaps}");
    // At most two Windows VMs at once: stop the source before the clone starts.
    let job = api(
        &l.router,
        "POST",
        &format!("/api/machines/{sid}/stop"),
        Some(json!({ "force": true })),
    )
    .await;
    wait_job(
        &l.router,
        job["id"].as_str().unwrap(),
        Duration::from_secs(300),
    )
    .await;

    // 5. A machine from the new image.
    let (c, secs) = create(
        &l,
        json!({ "name": "clone", "os": "windows", "os_variant": CATALOG_ID, "size": "small",
                "base_image_id": iid }),
    )
    .await;
    eprintln!(
        "CLONE from the custom image ready (signed in, renamed) in {:.1} min",
        secs / 60.0
    );
    let cid = c["id"].as_str().unwrap().to_owned();
    let cvm = c["backend_ref"].as_str().unwrap().to_owned();
    let login = api(
        &l.router,
        "GET",
        &format!("/api/machines/{cid}/login"),
        None,
    )
    .await;
    let host = guest_ps(&l, &cvm, "hostname", Duration::from_secs(600)).await;
    assert_eq!(
        host.trim().to_ascii_uppercase(),
        login["hostname"].as_str().unwrap()
    );
    assert_ne!(login["hostname"], src_login["hostname"]);
    let marker = guest_ps(
        &l,
        &cvm,
        &format!("Get-Content '{MARKER_FILE}'"),
        Duration::from_secs(120),
    )
    .await;
    assert!(marker.contains("made on the source"), "{marker}");
    let key = guest_ps(
        &l,
        &cvm,
        &format!("(Get-ItemProperty -Path '{MARKER_KEY}').Marker"),
        Duration::from_secs(120),
    )
    .await;
    assert_eq!(key.trim(), "21");
    // Signed in to a desktop as the clone's account (auto sign-in used the clone's password).
    let t = Instant::now();
    wait_desktop(&l, &cvm, login["username"].as_str().unwrap()).await;
    eprintln!(
        "clone desktop after {:.1} min more",
        t.elapsed().as_secs_f64() / 60.0
    );
    let spec_log = guest_ps(
        &l,
        &cvm,
        r"Get-Content C:\Windows\Temp\testlab-specialize.log",
        Duration::from_secs(60),
    )
    .await;
    eprintln!("--- clone specialize log ---\n{spec_log}");
    assert!(spec_log.contains("exists already"), "{spec_log}");
    // The account's password is the clone's own (not the source machine's).
    let check = format!(
        "Add-Type -AssemblyName System.DirectoryServices.AccountManagement; \
         $c = New-Object System.DirectoryServices.AccountManagement.PrincipalContext('Machine'); \
         'new:' + $c.ValidateCredentials('{}', '{}') + ' old:' + $c.ValidateCredentials('{}', '{}')",
        login["username"].as_str().unwrap(),
        login["password"].as_str().unwrap().replace('\'', "''"),
        src_login["username"].as_str().unwrap(),
        src_login["password"].as_str().unwrap().replace('\'', "''"),
    );
    let creds = guest_ps(&l, &cvm, &check, Duration::from_secs(60)).await;
    eprintln!("clone password check: {}", creds.trim());
    assert!(creds.contains("new:True"), "{creds}");
    assert!(creds.contains("old:False"), "{creds}");
    let ver = guest_ps(&l, &cvm, "cmd /c ver", Duration::from_secs(60)).await;
    eprintln!("guest agent works: {}", ver.trim());
    if with_agent {
        let ca = api(
            &l.router,
            "GET",
            &format!("/api/machines/{cid}/agent"),
            None,
        )
        .await;
        assert_eq!(ca["state"], "installed", "{ca}");
        let job = api(
            &l.router,
            "POST",
            &format!("/api/machines/{cid}/agent/check"),
            Some(json!({})),
        )
        .await;
        let job = wait_job(
            &l.router,
            job["id"].as_str().unwrap(),
            Duration::from_secs(300),
        )
        .await;
        eprintln!("clone agent check: {} {}", job["state"], job["message"]);
        let svc = guest_ps(
            &l,
            &cvm,
            "Get-Service | Where-Object { $_.DisplayName -like '*Acme*Agent*' } | ForEach-Object { \"$($_.DisplayName): $($_.Status)\" }",
            Duration::from_secs(60),
        )
        .await;
        eprintln!("clone endpoint agent services:\n{svc}");
        assert!(svc.contains("Acme"), "{svc}");
    }

    // 6. Clean up: the image can't go while the clone uses it.
    let (s, v) = call(&l.router, "DELETE", &format!("/api/images/{iid}"), None).await;
    assert_eq!(s, 409, "{v}");
    delete_machine(&l, &c).await;
    let (s, v) = call(&l.router, "DELETE", &format!("/api/images/{iid}"), None).await;
    assert_eq!(s, 204, "{v}");
    assert!(!std::path::Path::new(&path).exists());
    delete_machine(&l, &src).await;
    let _ = CMD;
    eprintln!("whole test: {:.1} min", t0.elapsed().as_secs_f64() / 60.0);
}
