//! Live controller storage migration check: moves a scratch `data_dir` with `migrate-storage`,
//! verifying SHA-256 copy verification, PostgreSQL path rewriting, and `labd.toml` updates
//! without any local hypervisor coupling.
//!
//! Run with: `LAB_TEST_ROOT=/some/scratch cargo test -p labd --test storage_live -- --ignored`

#![expect(
    clippy::print_stderr,
    reason = "live integration tests log step progress to stderr"
)]

use std::path::PathBuf;

use lab_core::StorageKind;
use labd::config::Config;
use labd::storage::migrate::{self, NoDomains, Request};

const INSTANCE: &str = "storage-live-test";

fn live_test_root() -> PathBuf {
    let root = std::env::var("LAB_TEST_ROOT").map_or_else(
        |_| PathBuf::from("/srv/controlup/test-scratch"),
        PathBuf::from,
    );
    assert!(
        !root.starts_with("/var/lib/testlab"),
        "refusing live test root inside production data: {}",
        root.display()
    );
    root
}

fn root() -> PathBuf {
    live_test_root().join("storage")
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(root());
    }
}

#[tokio::test]
#[ignore = "needs writable scratch root and PostgreSQL test database"]
async fn migrate_controller_data_dir_end_to_end() {
    let _guard = Guard;
    let root = root();
    let _ = std::fs::remove_dir_all(&root);
    let data1 = root.join("data1");
    let data2 = root.join("data2");
    let golden_dir = data1.join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let golden = golden_dir.join("alpine-test.qcow2");
    std::fs::write(&golden, vec![0x55u8; 65_536]).unwrap();

    let db_url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("LABD_DATABASE_URL"))
        .unwrap_or_else(|_| {
            "postgres://testlab:testlab@localhost/testlab?host=/tmp/testlab-pg-sock".into()
        });
    let cfg_path = root.join("labd.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "# scratch config for the storage live test\nlisten = \"127.0.0.1:7659\"\ndata_dir = \"{}\"\ndatabase_url = \"{db_url}\"\n",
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

    let req = Request {
        config_path: cfg_path.clone(),
        kind: StorageKind::Data,
        to: data2.clone(),
        mount: None,
        dry_run: true,
    };
    let mut out = Vec::new();
    let _plan = migrate::run(&req, &cfg, &labd::storage::fs::RealFs, &NoDomains, &mut out)
        .await
        .unwrap();
    assert!(!data2.exists());

    let req = Request {
        dry_run: false,
        ..req
    };
    let mut out = Vec::new();
    let r = migrate::run(&req, &cfg, &labd::storage::fs::RealFs, &NoDomains, &mut out).await;
    let text = String::from_utf8_lossy(&out).into_owned();
    eprintln!("{text}");
    r.unwrap();

    let golden2 = data2.join("images/golden/alpine-test.qcow2");
    assert!(golden2.is_file());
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
    assert!(golden.exists(), "old copy kept until removed by hand");
}
