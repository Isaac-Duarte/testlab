//! Live storage and archiving test against the host's real libvirt: a `tl-test-*` linked clone is archived
//! (flattened + compressed), removed, restored (linked to its golden image again), and then
//! its whole data folder is moved with `migrate-storage` between two scratch folders; after
//! each step `qemu-img check` passes and the domain is defined and boots.
//!
//! Run with: `LAB_TEST_ROOT=/some/scratch cargo test -p labd --test storage_live -- --ignored`
//! (default root `/srv/controlup/test-scratch`; a root inside production data is refused).
//! Everything lives under `$LAB_TEST_ROOT/storage/` and is removed at the end, as is the
//! domain, even when an assertion fails.

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lab_core::{CreateSpec, MachineState, OsFamily, Provider, Resources, StorageKind};
use lab_libvirt::{LibvirtConfig, LibvirtProvider};
use labd::config::Config;
use labd::storage::migrate::{self, LibvirtDomains, Request};

const URI: &str = "qemu:///system";
const INSTANCE: &str = "storage-live-test";
const ALPINE_URL: &str =
    "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/alpine-3.25.0-x86_64-tiny-r0.qcow2";
const ALPINE_FILE: &str = "alpine-3.25.0-x86_64-tiny-r0.qcow2";

fn root() -> PathBuf {
    lab_libvirt::testing::live_test_root().join("storage")
}

fn alpine() -> PathBuf {
    let cache = lab_libvirt::testing::live_test_root().join("cache");
    let img = cache.join(ALPINE_FILE);
    if !img.exists() {
        std::fs::create_dir_all(&cache).unwrap();
        let part = cache.join(format!("{ALPINE_FILE}.part"));
        let st = std::process::Command::new("curl")
            .args(["-sSfL", "-o"])
            .arg(&part)
            .arg(ALPINE_URL)
            .status()
            .expect("curl");
        assert!(st.success(), "downloading {ALPINE_URL} failed");
        std::fs::rename(&part, &img).unwrap();
    }
    img
}

fn virsh(args: &[&str]) -> String {
    let o = std::process::Command::new("virsh")
        .args(["-c", URI])
        .args(args)
        .output()
        .expect("virsh");
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn qemu_img_check(f: &Path) {
    let o = std::process::Command::new("qemu-img")
        .args(["check", "-U"])
        .arg(f)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "qemu-img check {}: {}",
        f.display(),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn backing(f: &Path) -> Option<String> {
    lab_libvirt::storage::backing_of(f).unwrap().map(|(b, _)| b)
}

/// Removes the domain and the scratch folders, whatever happened.
struct Guard {
    name: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        assert!(
            self.name.starts_with("tl-test-"),
            "refusing to clean up {}",
            self.name
        );
        let _ = std::process::Command::new("virsh")
            .args(["-c", URI, "destroy", &self.name])
            .output();
        let _ = std::process::Command::new("virsh")
            .args([
                "-c",
                URI,
                "undefine",
                &self.name,
                "--nvram",
                "--tpm",
                "--snapshots-metadata",
            ])
            .output();
        let _ = std::fs::remove_dir_all(root());
    }
}

async fn provider(data: &Path) -> LibvirtProvider {
    let mut cfg = LibvirtConfig::new(data.join("machines"));
    cfg.instance_id = INSTANCE.into();
    LibvirtProvider::connect(URI, cfg).await.expect("libvirt")
}

async fn wait_state(p: &LibvirtProvider, name: &str, want: MachineState) {
    for _ in 0..60 {
        if p.state(name).await.unwrap() == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{name} never reached {want:?}");
}

/// Boot it (proves the definition and disk chain are usable), then power it off.
async fn boots(p: &LibvirtProvider, name: &str) {
    p.start(name).await.unwrap();
    wait_state(p, name, MachineState::Running).await;
    p.stop(name, true).await.unwrap();
    wait_state(p, name, MachineState::Stopped).await;
}

#[tokio::test]
#[ignore = "needs qemu:///system, qemu-img and the network (Alpine image)"]
async fn linked_clone_archive_restore_and_migrate_data_dir() {
    let base = alpine();
    let root = root();
    let _ = std::fs::remove_dir_all(&root);
    let (data1, data2, archive) = (root.join("data1"), root.join("data2"), root.join("archive"));
    let golden = data1.join("images/golden").join(ALPINE_FILE);
    std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
    std::fs::copy(&base, &golden).unwrap();
    let name = format!(
        "tl-test-storage-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let _guard = Guard { name: name.clone() };

    // A linked clone of the golden image.
    let p = provider(&data1).await;
    p.create(&CreateSpec {
        backend_name: name.clone(),
        os: OsFamily::Linux,
        os_variant: "integration-test".into(),
        resources: Resources {
            vcpus: 1,
            memory_mib: 512,
            disk_gib: 1,
        },
        base_image: Some(golden.to_string_lossy().into_owned()),
        install_media: vec![],
        network: String::new(),
    })
    .await
    .unwrap();
    boots(&p, &name).await;
    let mdir = data1.join("machines").join(&name);
    let overlay = mdir.join("disk0.qcow2");
    assert_eq!(backing(&overlay).as_deref(), Some(golden.to_str().unwrap()));

    // Archive: flattened + compressed, then the VM and its folder are gone.
    let need = p.export_size(&name).await.unwrap();
    assert!(need > 0);
    let export = p.export(&name, &archive, &|_| {}).await.unwrap();
    assert_eq!(export.base_image.as_deref(), Some(golden.to_str().unwrap()));
    for f in &export.files {
        let f = archive.join(f);
        qemu_img_check(&f);
        assert_eq!(backing(&f), None, "archived disk must be self-contained");
    }
    p.remove_exported(&name).await.unwrap();
    assert!(p.state(&name).await.is_err(), "domain removed");
    assert!(!mdir.exists(), "machine folder removed");

    // Restore, linked to the golden image again.
    let back = p
        .import_export(&archive, &export, Some(golden.to_str().unwrap()), &|_| {})
        .await
        .unwrap();
    assert_eq!(back, name);
    let overlay = mdir.join("disk0.qcow2");
    qemu_img_check(&overlay);
    assert_eq!(backing(&overlay).as_deref(), Some(golden.to_str().unwrap()));
    boots(&p, &name).await;
    let xml_before = virsh(&["dumpxml", "--inactive", &name]);
    assert!(xml_before.contains(INSTANCE), "{xml_before}");

    // Move the whole data folder.
    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("LABD_DATABASE_URL"))
        .unwrap_or_else(|_| {
            "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock".into()
        });
    let cfg_path = root.join("labd.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "# scratch config for the storage live test\nlisten = \"127.0.0.1:7659\"\ndata_dir = \"{}\"\ndatabase_url = \"{db_url}\"\nlibvirt_uri = \"{URI}\"\n",
            data1.display()
        ),
    )
    .unwrap();
    let cfg = Config::load(&cfg_path, true).unwrap();
    let db = labd::db::open(&cfg.database_url).await.unwrap();
    sqlx::query("INSERT INTO labd_instance (id, instance_id, created_at) VALUES (1, $1, '2026-12-08T00:00:00Z') ON CONFLICT (id) DO UPDATE SET instance_id = EXCLUDED.instance_id")
        .bind(INSTANCE)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO images (id, kind, catalog_id, name, path, managed, state, created_at) VALUES ('g1', 'golden', 'alpine', 'Alpine', $1, TRUE, 'ready', '2026-12-08T00:00:00Z') ON CONFLICT (id) DO UPDATE SET path = EXCLUDED.path")
        .bind(golden.to_string_lossy().into_owned())
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let domains = LibvirtDomains::connect(URI, INSTANCE, HashSet::from([name.clone()])).unwrap();
    let req = Request {
        config_path: cfg_path.clone(),
        kind: StorageKind::Data,
        to: data2.clone(),
        mount: None,
        dry_run: true,
    };
    let mut out = Vec::new();
    let plan = migrate::run(&req, &cfg, &labd::storage::fs::RealFs, &domains, &mut out)
        .await
        .unwrap();
    assert_eq!(
        plan.domains,
        vec![name.clone()],
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert!(!data2.exists());
    let req = Request {
        dry_run: false,
        ..req
    };
    let mut out = Vec::new();
    let r = migrate::run(&req, &cfg, &labd::storage::fs::RealFs, &domains, &mut out).await;
    let text = String::from_utf8_lossy(&out).into_owned();
    eprintln!("{text}");
    r.unwrap();

    let golden2 = data2.join("images/golden").join(ALPINE_FILE);
    let mdir2 = data2.join("machines").join(&name);
    let overlay2 = mdir2.join("disk0.qcow2");
    qemu_img_check(&overlay2);
    assert_eq!(
        backing(&overlay2).as_deref(),
        Some(golden2.to_str().unwrap())
    );
    let xml = virsh(&["dumpxml", "--inactive", &name]);
    assert!(xml.contains(mdir2.to_str().unwrap()), "{xml}");
    assert!(!xml.contains(data1.to_str().unwrap()), "{xml}");
    assert!(
        xml.contains(&format!("instance='{INSTANCE}'"))
            || xml.contains(&format!("instance=\"{INSTANCE}\"")),
        "instance kept: {xml}"
    );
    let toml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        toml.contains(&format!("data_dir = \"{}\"", data2.display())),
        "{toml}"
    );
    assert!(toml.starts_with("# scratch config"), "comments kept");
    let cfg2 = Config::load(&cfg_path, true).unwrap();
    let db = labd::db::open(&cfg2.database_url).await.unwrap();
    let (path,): (String,) = sqlx::query_as("SELECT path FROM images WHERE id = 'g1'")
        .fetch_one(&db)
        .await
        .unwrap();
    db.close().await;
    assert_eq!(path, golden2.to_string_lossy());
    assert!(overlay.exists(), "old copy kept until removed by hand");

    // It boots from the new place; then labd's own delete removes it.
    let p2 = provider(&data2).await;
    boots(&p2, &name).await;
    p2.delete(&name).await.unwrap();
    assert!(!mdir2.exists());
}
