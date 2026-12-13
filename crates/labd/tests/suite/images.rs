//! Catalog, image library, clone seeds and guest logins, against a real `ImageLibrary` on a
//! temp folder with the `FakeProvider`. Seed discs need `xorriso`; those tests skip without it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use lab_core::{
    ConsoleEndpoint, ConsoleProtocol, ConsoleScope, Image, ImageKind, ImageState, JobState,
};
use serde_json::json;
use uuid::Uuid;

use super::*;
use labd::catalog::Catalog;
use labd::images::ImageLibrary;
use labd::images::store::{self, ImageRecord};

pub(super) struct Lib {
    pub(super) app: TestApp,
    pub(super) dir: tempfile::TempDir,
}

async fn lib_app_with_policy(catalog: Catalog, allow_private_downloads: bool) -> Lib {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let lib = ImageLibrary::new(catalog, data.clone());
    let app = test_app_custom(Arc::new(lib), move |c| {
        c.data_dir = data;
        c.allow_private_downloads = allow_private_downloads;
    })
    .await;
    get(&app, "/api/me", ALICE).await; // first user = admin
    get(&app, "/api/me", BOB).await;
    Lib { app, dir }
}

async fn lib_app_with(catalog: Catalog) -> Lib {
    lib_app_with_policy(catalog, false).await
}

pub(super) async fn lib_app() -> Lib {
    lib_app_with(Catalog::embedded().clone()).await
}

fn os_entry<'a>(cat: &'a Value, id: &str) -> &'a Value {
    cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == id)
        .unwrap_or_else(|| panic!("{id} not in {cat}"))
}

/// Pretend a golden image for `catalog_id` is ready (a small file standing in for the qcow2).
pub(super) async fn fake_golden(l: &Lib, catalog_id: &str) -> PathBuf {
    let dir = l.dir.path().join("images/golden");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{catalog_id}.qcow2"));
    std::fs::write(&path, b"golden").unwrap();
    store::insert_image(
        &l.app.state.db,
        &ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: catalog_id.into(),
                kind: ImageKind::Golden,
                name: catalog_id.into(),
                path: path.to_string_lossy().into(),
                state: ImageState::Ready,
                size_bytes: Some(6),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    path
}

#[tokio::test]
async fn catalog_explains_what_is_missing() {
    let l = lib_app().await;
    let (s, cat) = get(&l.app, "/api/catalog", BOB).await;
    assert_eq!(s, StatusCode::OK);
    let win = os_entry(&cat, "win11-24h2");
    assert_eq!(win["available"], false);
    assert_eq!(win["os"], "windows");
    assert!(
        win["reason"]
            .as_str()
            .unwrap()
            .contains("add the Windows 11 installer ISO and build the base image"),
        "{win}"
    );
    let ubu = os_entry(&cat, "ubuntu-24.04-server");
    assert!(
        ubu["reason"].as_str().unwrap().contains("download"),
        "{ubu}"
    );
    assert_eq!(os_entry(&cat, "macos-26")["available"], false);
    assert!(
        os_entry(&cat, "macos-26")["reason"]
            .as_str()
            .unwrap()
            .contains("Mac node"),
        "{}",
        os_entry(&cat, "macos-26")
    );
    let presets = cat["presets"].as_array().unwrap();
    assert_eq!(presets.len(), 9);
    assert!(presets.iter().any(|p| p["id"] == "medium"
        && p["os"] == "windows"
        && p["memory_mib"] == 8192
        && p["disk_gib"] == 80));
    assert!(presets.iter().any(|p| p["id"] == "medium"
        && p["os"] == "mac_os"
        && p["vcpus"] == 6
        && p["memory_mib"] == 12288
        && p["disk_gib"] == 64));

    // Creating is refused up front with the same reason.
    let (s, v) = post(
        &l.app,
        "/api/machines",
        BOB,
        json!({ "name": "w", "os": "windows", "os_variant": "win11-24h2", "size": "medium" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("installer ISO"), "{v}");

    fake_golden(&l, "win11-24h2").await;
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    let win = os_entry(&cat, "win11-24h2");
    assert_eq!(win["available"], true);
    assert!(win.get("reason").is_none(), "{win}");
}

#[tokio::test]
async fn catalog_says_how_each_base_image_is_made() {
    let l = lib_app().await;
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    let win = os_entry(&cat, "win11-24h2");
    assert_eq!(win["setup"], "build");
    assert_eq!(win["variant"], "Pro");
    assert_eq!(win["needs"], json!(["virtio-win"]));
    assert_eq!(win["downloadable"], false);
    assert!(
        win["source_page"]
            .as_str()
            .unwrap()
            .starts_with("https://www.microsoft.com/"),
        "{win}"
    );
    assert!(win["build_minutes"].as_u64().unwrap() >= 15, "{win}");
    let ubu = os_entry(&cat, "ubuntu-24.04-server");
    assert_eq!(ubu["setup"], "download");
    assert_eq!(ubu["downloadable"], true);
    assert_eq!(ubu["source_page"], Value::Null);
    // Tart entries use remote OCI images and don't have a local Linux image setup step.
    assert_eq!(os_entry(&cat, "macos-26")["setup"], "manual");
    let media = cat["media"].as_array().unwrap();
    assert!(
        media
            .iter()
            .any(|m| m["id"] == "virtio-win" && m["downloadable"] == true),
        "{cat}"
    );
}

#[tokio::test]
async fn register_hashes_a_host_file_and_never_deletes_it() {
    let l = lib_app().await;
    let iso = l.dir.path().join("virtio-win.iso");
    std::fs::write(&iso, b"hello").unwrap();
    let body = json!({ "catalog_id": "virtio-win", "path": iso.to_string_lossy() });

    // Members can't; relative paths and unknown ids are refused.
    let (s, _) = post(&l.app, "/api/images/register", BOB, body.clone()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = post(
        &l.app,
        "/api/images/register",
        ALICE,
        json!({ "catalog_id": "virtio-win", "path": "x.iso" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["hint"].as_str().unwrap().contains("full path"), "{v}");
    let (s, v) = post(
        &l.app,
        "/api/images/register",
        ALICE,
        json!({ "catalog_id": "nope", "path": "/x" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    let job = act(&l.app, "/api/images/register", ALICE, body.clone()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, imgs) = get(&l.app, "/api/images", BOB).await;
    let img = &imgs[0];
    assert_eq!(img["state"], "ready");
    assert_eq!(img["kind"], "iso");
    assert_eq!(img["managed"], false);
    assert_eq!(
        img["sha256"],
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    // A second ready copy is refused.
    let (s, _) = post(&l.app, "/api/images/register", ALICE, body).await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Deleting forgets it but leaves the host file alone.
    let id = img["id"].as_str().unwrap();
    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{id}"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    assert!(iso.exists());
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert!(imgs.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn build_needs_iso_and_drivers_and_explains() {
    let l = lib_app().await;
    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": "win11-24h2" }),
    )
    .await;
    if !require_host_tool("xorriso") {
        assert!(v["hint"].as_str().expect("hint").contains("xorriso"), "{v}");
        return;
    }
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("installer ISO"),
        "{v}"
    );
    assert!(v["hint"].as_str().unwrap().contains("Images page"), "{v}");

    let iso = l.dir.path().join("win.iso");
    std::fs::write(&iso, b"win").unwrap();
    let j = act(
        &l.app,
        "/api/images/register",
        ALICE,
        json!({ "catalog_id": "win11-24h2", "path": iso.to_string_lossy() }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded);
    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": "win11-24h2" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("virtio-win"), "{v}");
    assert!(
        v["hint"].as_str().unwrap().contains("virtio-win")
            && v["hint"].as_str().unwrap().contains("Images page"),
        "{v}"
    );

    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    assert!(
        os_entry(&cat, "win11-24h2")["reason"]
            .as_str()
            .unwrap()
            .contains("build the Windows 11 base image")
    );

    // Tart OCI entries don't need a local build.
    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": "macos-26" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

pub(super) async fn create(l: &Lib, user: &str, body: Value) -> (Value, Job) {
    let (s, v) = post(&l.app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    // The create job waits (for the clean snapshot) until the guest reports its new name.
    let id: Uuid = v["machine"]["id"]
        .as_str()
        .expect("machine id")
        .parse()
        .expect("uuid");
    let mut saw_guest = false;
    for _ in 0..200 {
        if let Some(g) = store::get_guest(&l.app.state.db, &l.app.state.secrets, id)
            .await
            .expect("get_guest")
        {
            l.app.provider.hostnames.lock().expect("lock").insert(
                v["machine"]["backend_ref"]
                    .as_str()
                    .expect("backend_ref")
                    .to_owned(),
                g.hostname.to_ascii_lowercase(),
            );
            saw_guest = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        saw_guest,
        "timed out waiting for guest record for machine {id}"
    );
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    (v["machine"].clone(), job)
}

#[tokio::test]
async fn clones_get_a_seed_a_login_and_rdp_credentials() {
    if !require_host_tool("xorriso") {
        return;
    }
    let l = lib_app().await;
    let golden = fake_golden(&l, "win11-24h2").await;
    let (m, job) = create(
        &l,
        BOB,
        json!({ "name": "win-a", "os": "windows", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let id = m["id"].as_str().unwrap();
    let mid: Uuid = id.parse().unwrap();
    let g = store::get_guest(&l.app.state.db, &l.app.state.secrets, mid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g.username, "labadmin");
    assert_eq!(g.password.len(), 16);
    assert!(g.hostname.starts_with("WIN-A-"), "{}", g.hostname);
    assert!(
        !format!("{g:?}").contains(&g.password),
        "Debug must redact the password"
    );
    let seed_path = PathBuf::from(g.seed_path.clone().unwrap());
    assert!(seed_path.starts_with(l.dir.path().join("seeds")));
    let iso = std::fs::read(&seed_path).unwrap();
    assert!(
        find(&iso, g.password.as_bytes()),
        "unattend with the password is on the seed"
    );
    assert!(
        find(&iso, b"HKLM:\\SYSTEM\\Setup' -Name UnattendFile"),
        "the specialize script (run by the golden's bootstrap) is on the seed"
    );

    // Login: the owner and admins see it (audited); others only once it's shared.
    let (s, login) = get(&l.app, &format!("/api/machines/{id}/login"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(login["password"], g.password.as_str());
    assert_eq!(login["hostname"], g.hostname.as_str());
    let (s, _) = get(&l.app, &format!("/api/machines/{id}/login"), ALICE).await;
    assert_eq!(s, StatusCode::OK);
    get(&l.app, "/api/me", CAROL).await;
    let (s, v) = get(&l.app, &format!("/api/machines/{id}/login"), CAROL).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{s} {v}");
    assert!(!v.to_string().contains(&g.password));
    // Once shared with the team, anyone who can use it can see the login (still audited).
    let (s, v) = super::call(
        &l.app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = get(&l.app, &format!("/api/machines/{id}/login"), CAROL).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["password"], g.password.as_str());
    let (_, audit) = get(&l.app, &format!("/api/audit?target_id={id}"), ALICE).await;
    assert!(audit.to_string().contains("machine.login.reveal"));
    assert!(
        !audit.to_string().contains(&g.password),
        "no secrets in the audit log"
    );
    // Nothing else hands out the password.
    for uri in [
        format!("/api/machines/{id}"),
        "/api/machines".into(),
        format!("/api/jobs/{}", job.id),
        format!("/api/jobs/{}/log", job.id),
    ] {
        let (_, v) = get(&l.app, &uri, BOB).await;
        assert!(
            !v.to_string().contains(&g.password),
            "{uri} leaks the password"
        );
    }

    // Windows console: RDP with the guest's account when the guest has an address.
    *l.app.provider.consoles.lock().unwrap() = Some(vec![
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: "127.0.0.1".into(),
            port: 5900,
            password: Some("vncpw".into()),
            username: None,
        },
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Rdp,
            scope: ConsoleScope::GuestNetwork,
            host: "192.168.122.9".into(),
            port: 3389,
            password: None,
            username: None,
        },
    ]);
    let (s, v) = post(
        &l.app,
        &format!("/api/machines/{id}/console"),
        BOB,
        json!({ "width": 800, "height": 600, "dpi": 96 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["protocol"], "rdp");
    assert!(!v.to_string().contains(&g.password));

    // The golden can't be deleted while the clone exists; afterwards it can, and the seed goes.
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let gid = imgs[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(imgs[0]["used_by"], 1);
    // Also includes the machine name so the UI can identify it.
    assert_eq!(imgs[0]["used_by_names"], json!(["win-a"]), "{imgs}");
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{gid}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["message"].as_str().unwrap().contains("win-a"), "{v}");
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("Delete those machines first")
    );
    let j = act_delete(&l, id, "win-a").await;
    assert_eq!(j.state, JobState::Succeeded);
    assert!(!seed_path.exists(), "seed removed with the machine");
    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{gid}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!golden.exists(), "managed golden file deleted");
}

async fn act_delete(l: &Lib, id: &str, name: &str) -> Job {
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "confirm_name": name })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_job(&l.app, v["id"].as_str().unwrap()).await
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test]
async fn linux_clones_get_a_cloud_init_seed() {
    if !require_host_tool("xorriso") {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "ubuntu-24.04-server").await;
    let (m, job) = create(
        &l,
        BOB,
        json!({ "name": "srv", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let g = store::get_guest(
        &l.app.state.db,
        &l.app.state.secrets,
        m["id"].as_str().unwrap().parse().unwrap(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(g.hostname.starts_with("srv-"));
    let iso = std::fs::read(g.seed_path.unwrap()).unwrap();
    assert!(find(&iso, b"#cloud-config"));
    assert!(find(&iso, b"qemu-guest-agent"));
    assert!(find(&iso, b"cidata") || find(&iso, b"CIDATA"));
    // A Windows variant under a Linux family is refused.
    let (s, _) = post(
        &l.app,
        "/api/machines",
        BOB,
        json!({ "name": "x", "os": "linux", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn reconciler_ignores_golden_build_vms() {
    let l = lib_app().await;
    l.app.provider.add_existing(
        "tl-golden-win11-24h2-ab12",
        MachineState::Running,
        Resources {
            vcpus: 4,
            memory_mib: 8192,
            disk_gib: 64,
        },
    );
    // Managed (tl- prefix) but a build VM: never adopted.
    reconciler::reconcile_once(&l.app.state).await.unwrap();
    let (_, list) = get(&l.app, "/api/machines?all=true", ALICE).await;
    assert!(list.as_array().unwrap().is_empty(), "{list}");
}

// ---------- downloads, against a local HTTP server ----------

async fn serve(dir: &Path) -> (String, AbortOnDrop) {
    use axum::routing::get as route_get;
    let d = dir.to_owned();
    let app = axum::Router::new().route(
        "/{file}",
        route_get(
            move |axum::extract::Path(f): axum::extract::Path<String>,
                  headers: axum::http::HeaderMap| {
                let d = d.clone();
                async move {
                    let bytes = std::fs::read(d.join(&f)).unwrap_or_default();
                    // Honour "Range: bytes=N-" so resume can be tested.
                    if let Some(r) = headers.get("range").and_then(|v| v.to_str().ok())
                        && let Some(n) = r
                            .strip_prefix("bytes=")
                            .and_then(|s| s.trim_end_matches('-').parse::<usize>().ok())
                    {
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            bytes[n.min(bytes.len())..].to_vec(),
                        );
                    }
                    (StatusCode::OK, bytes)
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test file server");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), AbortOnDrop(task))
}

fn download_catalog(base: &str) -> Catalog {
    Catalog::parse(&format!(
        "[[os]]
id = \"tiny-linux\"
os = \"linux\"
name = \"Tiny Linux\"
install = \"cloud_init\"
source = {{ url = \"{base}/tiny.img\", file = \"tiny.img\", sha256_url = \"{base}/SUMS\" }}
min = {{ vcpus = 1, memory_mib = 512, disk_gib = 8 }}
minutes = 1

[[media]]
id = \"drivers\"
name = \"Driver disc\"
source = {{ url = \"{base}/drivers.iso\", file = \"drivers.iso\", sha256 = \"{bad}\" }}
",
        bad = "0".repeat(64)
    ))
    .unwrap()
}

#[tokio::test]
async fn downloads_verify_resume_and_explain_mismatches() {
    let www = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(www.path().join("tiny.img"), &body).unwrap();
    std::fs::write(www.path().join("drivers.iso"), b"drivers").unwrap();
    let sha = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&body))
    };
    std::fs::write(
        www.path().join("SUMS"),
        format!("{} *other\n{sha} *tiny.img\n", "1".repeat(64)),
    )
    .unwrap();
    let (base, _server) = serve(www.path()).await;
    let l = lib_app_with_policy(download_catalog(&base), true).await;

    // A partial file from an earlier, interrupted attempt is resumed.
    let golden_dir = l.dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    std::fs::write(golden_dir.join("tiny.img.part"), &body[..100_000]).unwrap();

    let (s, v) = post(
        &l.app,
        "/api/images/download",
        BOB,
        json!({ "catalog_id": "tiny-linux" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let job = act(
        &l.app,
        "/api/images/download",
        ALICE,
        json!({ "catalog_id": "tiny-linux" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(job.message.contains("checksum matches"), "{}", job.message);
    let path = golden_dir.join("tiny.img");
    assert_eq!(std::fs::read(&path).unwrap(), body);
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions())
            & 0o777,
        0o444,
        "golden is read-only"
    );
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(imgs[0]["kind"], "golden");
    assert_eq!(imgs[0]["sha256"], sha.as_str());
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    assert_eq!(os_entry(&cat, "tiny-linux")["available"], true);
    // Already there.
    let (s, _) = post(
        &l.app,
        "/api/images/download",
        ALICE,
        json!({ "catalog_id": "tiny-linux" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // A wrong checksum fails the job with a plain explanation, and removes the damaged file.
    let job = act(
        &l.app,
        "/api/images/download",
        ALICE,
        json!({ "catalog_id": "drivers" }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.unwrap();
    assert!(err.message.contains("checksum"), "{}", err.message);
    assert!(err.hint.unwrap().contains("Start the download again"));
    assert!(!l.dir.path().join("images/iso/drivers.iso").exists());
    assert!(!l.dir.path().join("images/iso/drivers.iso.part").exists());
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let failed = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["catalog_id"] == "drivers")
        .unwrap();
    assert_eq!(failed["state"], "failed");
    // A failed image can be deleted and the download retried.
    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{}", failed["id"].as_str().unwrap()),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[test]
fn guest_credentials_only_fill_guest_protocols() {
    let mut eps = vec![
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: "127.0.0.1".into(),
            port: 5900,
            password: Some("v".into()),
            username: None,
        },
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Rdp,
            scope: ConsoleScope::GuestNetwork,
            host: "10.0.0.2".into(),
            port: 3389,
            password: None,
            username: None,
        },
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Ssh,
            scope: ConsoleScope::GuestNetwork,
            host: "10.0.0.2".into(),
            port: 22,
            password: None,
            username: Some("root".into()),
        },
    ];
    labd::api::console::add_guest_credentials(&mut eps, "labadmin", "pw");
    assert_eq!(eps[0].username, None);
    assert_eq!(eps[0].password.as_deref(), Some("v"));
    assert_eq!(
        (eps[1].username.as_deref(), eps[1].password.as_deref()),
        (Some("labadmin"), Some("pw"))
    );
    assert_eq!(
        eps[2].username.as_deref(),
        Some("root"),
        "explicit credentials win"
    );
}

async fn insert_ready_iso(l: &Lib, catalog_id: &str, name: &str, filename: &str) -> Uuid {
    let dir = l.dir.path().join("images/iso");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(filename);
    std::fs::write(&path, b"iso").unwrap();
    let id = Uuid::new_v4();
    store::insert_image(
        &l.app.state.db,
        &ImageRecord {
            image: Image {
                id,
                catalog_id: catalog_id.into(),
                kind: ImageKind::Iso,
                name: name.into(),
                path: path.to_string_lossy().into(),
                state: ImageState::Ready,
                size_bytes: Some(3),
                sha256: None,
                managed: false,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    id
}

fn find_img(imgs: &Value, id: Uuid) -> &Value {
    let id_str = id.to_string();
    imgs.as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id_str)
        .unwrap_or_else(|| panic!("image {id_str} not found in {imgs}"))
}

#[tokio::test]
async fn build_inputs_track_virtio_and_exclude_failed_builds() {
    let l = lib_app().await;
    let win11_iso = insert_ready_iso(&l, "win11-24h2", "Windows 11", "win11.iso").await;
    let win10_iso = insert_ready_iso(&l, "win10-22h2", "Windows 10", "win10.iso").await;
    let virtio_iso = insert_ready_iso(
        &l,
        "virtio-win",
        "virtio-win drivers and guest tools",
        "virtio-win.iso",
    )
    .await;

    // 1. A pending Windows 11 build counts against BOTH the installer ISO and virtio-win,
    //    and blocks deleting either with 409 Conflict.
    let win11_golden = Uuid::new_v4();
    store::insert_image_with_inputs(
        &l.app.state.db,
        &ImageRecord {
            image: Image {
                id: win11_golden,
                catalog_id: "win11-24h2".into(),
                kind: ImageKind::Golden,
                name: "Windows 11 base image".into(),
                path: String::new(),
                state: ImageState::Pending,
                size_bytes: None,
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: Some(win11_iso),
        },
        &[win11_iso, virtio_iso],
    )
    .await
    .unwrap();

    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, win11_iso)["used_by"], 1);
    assert_eq!(
        find_img(&imgs, win11_iso)["used_by_names"],
        json!(["Windows 11 base image"])
    );
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 1);
    assert_eq!(
        find_img(&imgs, virtio_iso)["used_by_names"],
        json!(["Windows 11 base image"])
    );
    assert_eq!(find_img(&imgs, win10_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, win10_iso)["used_by_names"], json!([]));

    for iso_id in [win11_iso, virtio_iso] {
        let (s, v) = call(
            &l.app,
            "DELETE",
            &format!("/api/images/{iso_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("Windows 11 base image"),
            "{v}"
        );
    }

    // 2. Once ready, both ISOs still report used_by == 1 and remain delete-protected.
    store::set_image_result(
        &l.app.state.db,
        win11_golden,
        ImageState::Ready,
        Some(1024),
        None,
        None,
    )
    .await
    .unwrap();
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, win11_iso)["used_by"], 1);
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 1);
    for iso_id in [win11_iso, virtio_iso] {
        let (s, v) = call(
            &l.app,
            "DELETE",
            &format!("/api/images/{iso_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
    }

    // 3. A second Windows base image sharing virtio-win increments virtio-win to 2
    //    while each installer ISO remains at 1.
    let win10_golden = Uuid::new_v4();
    store::insert_image_with_inputs(
        &l.app.state.db,
        &ImageRecord {
            image: Image {
                id: win10_golden,
                catalog_id: "win10-22h2".into(),
                kind: ImageKind::Golden,
                name: "Windows 10 base image".into(),
                path: String::new(),
                state: ImageState::Ready,
                size_bytes: Some(1024),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: Some(win10_iso),
        },
        &[win10_iso, virtio_iso],
    )
    .await
    .unwrap();

    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 2);
    assert_eq!(
        find_img(&imgs, virtio_iso)["used_by_names"],
        json!(["Windows 10 base image", "Windows 11 base image"])
    );
    assert_eq!(find_img(&imgs, win11_iso)["used_by"], 1);
    assert_eq!(
        find_img(&imgs, win11_iso)["used_by_names"],
        json!(["Windows 11 base image"])
    );
    assert_eq!(find_img(&imgs, win10_iso)["used_by"], 1);
    assert_eq!(
        find_img(&imgs, win10_iso)["used_by_names"],
        json!(["Windows 10 base image"])
    );

    // 4. Failed builds are excluded from used_by, used_by_names, and delete blockers.
    store::set_image_result(
        &l.app.state.db,
        win11_golden,
        ImageState::Failed,
        None,
        None,
        Some("simulated failure"),
    )
    .await
    .unwrap();

    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, win11_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, win11_iso)["used_by_names"], json!([]));
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 1);
    assert_eq!(
        find_img(&imgs, virtio_iso)["used_by_names"],
        json!(["Windows 10 base image"])
    );

    // Deleting the win11 installer ISO now succeeds even though the failed golden row remains.
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{win11_iso}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");

    // Failing the win10 golden image frees both win10_iso and virtio_iso for deletion.
    store::set_image_result(
        &l.app.state.db,
        win10_golden,
        ImageState::Failed,
        None,
        None,
        Some("simulated failure"),
    )
    .await
    .unwrap();
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, win10_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, win10_iso)["used_by_names"], json!([]));
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, virtio_iso)["used_by_names"], json!([]));
    for iso_id in [win10_iso, virtio_iso] {
        let (s, v) = call(
            &l.app,
            "DELETE",
            &format!("/api/images/{iso_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    }
}

#[tokio::test]
async fn start_build_persists_all_windows_inputs_and_frees_them_on_failure() {
    if !require_host_tool("xorriso") {
        return;
    }
    let l = lib_app().await;
    l.app.state.storage.replace_fs(Arc::new(TightFs(1 << 40)));
    let win11_iso = insert_ready_iso(&l, "win11-24h2", "Windows 11", "win11.iso").await;
    let virtio_iso = insert_ready_iso(
        &l,
        "virtio-win",
        "virtio-win drivers and guest tools",
        "virtio-win.iso",
    )
    .await;

    // Force provider.create to fail immediately so the Windows build transitions to failed.
    *l.app.provider.fail_next.lock().unwrap() = Some("simulated build failure".into());
    let job = act(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": "win11-24h2" }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");

    // start_build persisted both installer ISO and virtio-win in image_build_inputs.
    let golden = store::find_image(
        &l.app.state.db,
        "win11-24h2",
        ImageKind::Golden,
        ImageState::Failed,
    )
    .await
    .unwrap()
    .expect("failed golden row");
    let inputs = store::list_image_build_inputs(&l.app.state.db, golden.image.id)
        .await
        .unwrap();
    assert!(
        inputs.contains(&win11_iso),
        "missing installer ISO: {inputs:?}"
    );
    assert!(
        inputs.contains(&virtio_iso),
        "missing virtio-win: {inputs:?}"
    );
    assert_eq!(inputs.len(), 2, "{inputs:?}");

    // Because the build failed, neither ISO reports used_by > 0 and both can be deleted.
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(find_img(&imgs, win11_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, win11_iso)["used_by_names"], json!([]));
    assert_eq!(find_img(&imgs, virtio_iso)["used_by"], 0);
    assert_eq!(find_img(&imgs, virtio_iso)["used_by_names"], json!([]));
    for iso_id in [win11_iso, virtio_iso] {
        let (s, v) = call(
            &l.app,
            "DELETE",
            &format!("/api/images/{iso_id}"),
            Some(ALICE),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    }
}
