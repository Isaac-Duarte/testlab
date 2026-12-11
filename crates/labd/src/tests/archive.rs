//! Archiving and restoring machines, storage locations and space checks (fake
//! provider; real files in a temp dir).

use std::path::{Path, PathBuf};

use super::*;
use crate::storage::fs::{Fs, MountEntry, RealFs};

/// The real filesystem, but reporting `free` bytes free everywhere.
pub(super) struct TightFs(pub(super) u64);

impl Fs for TightFs {
    fn is_dir(&self, p: &Path) -> bool {
        RealFs.is_dir(p)
    }
    fn exists(&self, p: &Path) -> bool {
        RealFs.exists(p)
    }
    fn dev(&self, p: &Path) -> Option<u64> {
        RealFs.dev(p)
    }
    fn statvfs(&self, p: &Path) -> Option<(u64, u64)> {
        RealFs.statvfs(p).map(|(t, _)| (t, self.0))
    }
    fn writable(&self, p: &Path) -> bool {
        RealFs.writable(p)
    }
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        RealFs.canonicalize(p)
    }
    fn mounts(&self) -> Option<Vec<MountEntry>> {
        RealFs.mounts()
    }
    fn read_to_string(&self, p: &Path) -> Option<String> {
        RealFs.read_to_string(p)
    }
    fn read_dir_names(&self, p: &Path) -> Vec<String> {
        RealFs.read_dir_names(p)
    }
    fn create_dir_all(&self, p: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(p)
    }
}

const TIB: u64 = 1 << 40;

async fn roomy_app() -> TestApp {
    let app = test_app().await;
    app.state.storage.replace_fs(Arc::new(TightFs(TIB)));
    app
}

#[tokio::test]
async fn archive_then_restore_round_trip() {
    let app = roomy_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "keeper").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        ALICE,
        json!({"name": "before"}),
    )
    .await;

    // Archive (it's running: the job stops it first).
    let j = act(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.kind, lab_core::JobKind::ArchiveMachine);
    assert_eq!(j.steps.len(), 4);
    assert!(app.provider.vm(&backend_ref).is_none(), "VM removed");
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "archived", "{m}");
    let dir = PathBuf::from(m["archive"]["path"].as_str().unwrap());
    assert!(
        dir.starts_with(app.state.config.archive_dir()),
        "{}",
        dir.display()
    );
    assert!(dir.join("manifest.json").is_file());
    assert!(dir.join("disk0.qcow2").is_file());
    assert_eq!(m["archive"]["snapshots"], json!(["before"]));
    let man = crate::services::archive::read_manifest(&dir).await.unwrap();
    assert_eq!(man.machine.name, "keeper");
    assert_eq!(man.snapshots.len(), 1);

    // Archived: not usable, no snapshots, a second archive is refused.
    let (s, v) = post(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("Restore"), "{v}");
    let (s, v) = get(&app, &format!("/api/machines/{id}/snapshots"), ALICE).await;
    assert_eq!((s, v), (StatusCode::OK, json!([])));
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // The reconciler leaves it alone although its VM is gone.
    crate::reconciler::reconcile_once(&app.state).await.unwrap();
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "archived");

    // Restore and start.
    let j = act(
        &app,
        &format!("/api/machines/{id}/restore"),
        ALICE,
        json!({"start": true}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(app.provider.vm(&backend_ref).is_some());
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "running", "{m}");
    assert!(m["archive"].is_null(), "{m}");
    assert!(!dir.exists(), "archive copy removed after restore");
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let actions: Vec<&str> = audit
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"machine.archive") && actions.contains(&"machine.restore"));
}

#[tokio::test]
async fn archived_machines_free_the_disk_quota_and_can_be_deleted() {
    let app = roomy_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", BOB).await;
    let m = create_ready(&app, BOB, "big").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let disk = m["resources"]["disk_gib"].as_u64().unwrap();
    // Bob's quota fits exactly one such machine.
    let bob = db::get_user_by_login(&app.state.db, BOB)
        .await
        .unwrap()
        .unwrap();
    let mut q = bob.quota.clone();
    q.max_disk_gib = disk;
    db::update_user(&app.state.db, bob.id, &bob.role, &q)
        .await
        .unwrap();
    let (s, v) = post(&app, "/api/machines", BOB, linux("second")).await;
    assert_eq!(s, StatusCode::CONFLICT, "over quota: {v}");

    // Carol (another member) can't archive Bob's machine.
    get(&app, "/api/me", CAROL).await;
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        CAROL,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let j = act(&app, &format!("/api/machines/{id}/archive"), BOB, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let (s, v) = post(&app, "/api/machines", BOB, linux("second")).await;
    assert_eq!(
        s,
        StatusCode::ACCEPTED,
        "archived machines don't count: {v}"
    );
    wait_job(&app, v["job"]["id"].as_str().unwrap()).await;

    // Restoring would go over the quota again.
    let (s, v) = post(&app, &format!("/api/machines/{id}/restore"), BOB, json!({})).await;
    assert_ne!(s, StatusCode::ACCEPTED, "{v}");
    assert!(v["message"].as_str().unwrap().contains("quota"), "{v}");

    // Deleting the archived machine removes its archive.
    let (_, m) = get(&app, &format!("/api/machines/{id}"), BOB).await;
    let dir = PathBuf::from(m["archive"]["path"].as_str().unwrap());
    assert!(dir.is_dir());
    let (s, j) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({"confirm_name": "big"})),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{j}");
    let j = wait_job(&app, j["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(!dir.exists());
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("discard_export:"))
    );
}

#[tokio::test]
async fn archive_refused_when_the_drive_is_missing_or_full() {
    // archive_dir on a "drive" whose mountpoint is just an empty folder (not mounted).
    let scratch = tempfile::tempdir().unwrap();
    let mnt = scratch.path().join("labstore");
    std::fs::create_dir(&mnt).unwrap();
    let (mnt2, arch) = (mnt.clone(), mnt.join("archive"));
    let app = test_app_custom(Arc::new(FakeImages), move |c| {
        c.archive_dir = Some(arch);
        c.archive_mount = Some(mnt2);
    })
    .await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "box").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    let msg = format!("{} {}", v["message"], v["hint"]);
    assert!(msg.contains(&mnt.display().to_string()), "{msg}");
    assert!(msg.contains("mount"), "{msg}");
    assert!(
        !mnt.join("archive").exists(),
        "never writes into an empty mountpoint"
    );
    // Nothing happened to the machine.
    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "running");

    // The host page shows it as unavailable.
    let (_, cap) = get(&app, "/api/host/capacity", ALICE).await;
    let arch = cap["storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == "archive")
        .unwrap()
        .clone();
    assert_eq!(arch["available"], false, "{arch}");

    // A full archive disk: refused before anything starts, saying needed vs free.
    let app = test_app().await;
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 30)));
    get(&app, "/api/me", ALICE).await;
    app.state.storage.replace_fs(Arc::new(TightFs(TIB)));
    let m = create_ready(&app, ALICE, "box").await;
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 30)));
    let id = m["id"].as_str().unwrap().to_owned();
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains("needs about") && msg.contains("only 1.1 GB is free"),
        "{msg}"
    );
    assert!(
        app.provider
            .vm(m["backend_ref"].as_str().unwrap())
            .is_some()
    );
}

#[tokio::test]
async fn new_machine_needs_room_on_the_data_disk() {
    let app = test_app().await;
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 30)));
    get(&app, "/api/me", ALICE).await;
    let (s, v) = post(&app, "/api/machines", ALICE, linux("tight")).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("data folder"),
        "{v}"
    );
}

/// Members never see host paths or `sudo` fixes for storage; they're told to ask an
/// admin. Admins still get the path and the exact command.
#[tokio::test]
async fn storage_problems_are_worded_for_members_without_host_paths() {
    let scratch = tempfile::tempdir().unwrap();
    let mnt = scratch.path().join("labstore");
    std::fs::create_dir(&mnt).unwrap();
    let (mnt2, arch) = (mnt.clone(), mnt.join("archive"));
    let app = test_app_custom(Arc::new(FakeImages), move |c| {
        c.archive_dir = Some(arch);
        c.archive_mount = Some(mnt2);
    })
    .await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let m = create_ready(&app, BOB, "box").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let shown = mnt.display().to_string();

    // Archiving, as the member who owns it.
    let (s, v) = post(&app, &format!("/api/machines/{id}/archive"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["message"], "The drive for the archive isn't connected");
    assert_eq!(v["hint"], "Ask an admin to connect it.");
    // The same for an admin: the path and the command.
    let (_, v) = post(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    let admin_msg = format!("{} {}", v["message"], v["hint"]);
    assert!(
        admin_msg.contains(&shown) && admin_msg.contains("sudo mount"),
        "{admin_msg}"
    );

    // The capacity report: no paths, devices or commands for members.
    let archive = |cap: &Value| {
        cap["storage"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["kind"] == "archive")
            .unwrap()
            .clone()
    };
    let (_, cap) = get(&app, "/api/host/capacity", BOB).await;
    let text = cap["storage"].to_string();
    assert!(!text.contains(&shown) && !text.contains("sudo"), "{text}");
    let a = archive(&cap);
    assert_eq!(a["path"], "");
    assert_eq!(a["available"], false);
    assert_eq!(a["hint"], "Ask an admin to connect it.");
    let (_, cap) = get(&app, "/api/host/capacity", ALICE).await;
    let a = archive(&cap);
    assert!(a["path"].as_str().unwrap().starts_with(&shown), "{a}");
    assert!(a["hint"].as_str().unwrap().contains("sudo mount"), "{a}");

    // A full disk: how much, but not where.
    let app = test_app().await;
    app.state.storage.replace_fs(Arc::new(TightFs(TIB)));
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let m = create_ready(&app, BOB, "box").await;
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 30)));
    let id = m["id"].as_str().unwrap().to_owned();
    let (s, v) = post(&app, &format!("/api/machines/{id}/archive"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains("Archiving box needs about")
            && msg.ends_with("free on the archive, but only 1.1 GB is free there"),
        "{msg}"
    );
    assert!(!msg.contains('/'), "{msg}");
    assert_eq!(v["hint"], "Ask an admin to free up space there.");
}

#[tokio::test]
async fn remove_exported_failure_preserves_written_archive() {
    let app = roomy_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "precious").await;
    let id = m["id"].as_str().unwrap().to_owned();

    // Simulate a node disconnect / backend error during remove_exported after export succeeded.
    *app.provider.fail_method.lock().unwrap() = Some((
        "remove_exported".into(),
        "node disconnected mid-remove".into(),
    ));

    let j = act(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    let err = j.error.as_ref().expect("failed job error");
    assert!(
        err.message.contains("Archive was saved"),
        "expected message mentioning archive saved, got: {err:?}"
    );
    assert!(
        err.hint.as_deref().is_some_and(|h| h.contains("preserved")),
        "expected hint mentioning archive preserved, got: {err:?}"
    );

    // Verify the archive directory, manifest.json, and disk0.qcow2 were NOT deleted.
    let machines_archive_dir = app.state.config.archive_dir().join("machines");
    let entries: Vec<PathBuf> = std::fs::read_dir(&machines_archive_dir)
        .expect("machines archive dir should exist")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected preserved archive dir in {}, found {entries:?}",
        machines_archive_dir.display()
    );
    assert!(entries[0].join("manifest.json").is_file());
    assert!(entries[0].join("disk0.qcow2").is_file());
}

#[tokio::test]
async fn remove_exported_not_found_completes_archive() {
    let app = roomy_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "already-gone").await;
    let id = m["id"].as_str().unwrap().to_owned();

    *app.provider.fail_method_error.lock().unwrap() = Some((
        "remove_exported".into(),
        lab_core::LabError::not_found("VM already removed"),
    ));

    let j = act(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    let (_, m) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(m["state"], "archived", "{m}");
    let dir = PathBuf::from(m["archive"]["path"].as_str().unwrap());
    assert!(dir.join("manifest.json").is_file());
    assert!(dir.join("disk0.qcow2").is_file());
}
