//! Ubuntu Desktop 24.04 base image built on the Ubuntu Server cloud image
//! (`install: cloud_build`), against a real `ImageLibrary` with the `FakeProvider` standing in
//! for the build VM. Needs `xorriso` and `qemu-img` on the host; skips without them.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use lab_core::{ExecOutput, ImageKind, ImageState, JobState, MachineState};
use serde_json::json;

use super::images::{Lib, create, fake_golden};
use super::*;
use crate::catalog::Catalog;
use crate::images::{ImageLibrary, desktop, seed, store};

const DESKTOP: &str = "ubuntu-24.04-desktop";
const SERVER: &str = "ubuntu-24.04-server";

fn tools() -> bool {
    seed::xorriso_available()
        && std::process::Command::new("qemu-img")
            .arg("--version")
            .output()
            .is_ok()
}

async fn fast_lib() -> Lib {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let mut lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    lib.timeouts.poll = Duration::from_millis(20);
    lib.build_prefix = "tl-test-golden-".into();
    let app = test_app_custom(Arc::new(lib), move |c| c.data_dir = data).await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    Lib { app, dir }
}

/// The build VM's guest: the setup script ends with `exit_code`; generalizing writes the
/// VM's disk (a real, tiny qcow2, so the golden can be saved) and powers it off.
fn build_guest(l: &Lib, exit_code: Arc<AtomicI32>) {
    let provider = l.app.provider.clone();
    let data = l.dir.path().to_owned();
    *l.app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |vm, program, args| {
        let ok = |stdout: String| {
            Some(ExecOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        };
        if program == "/bin/cat" && args.first().map(String::as_str) == Some(seed::LINUX_SETUP_DONE)
        {
            return ok(format!("{}\n", exit_code.load(Ordering::SeqCst)));
        }
        if program == "/usr/bin/tail" {
            return ok(
                "+ apt install -y ubuntu-desktop-minimal\ntestlab desktop setup finished\n".into(),
            );
        }
        if program == "/bin/sh"
            && args
                .get(1)
                .is_some_and(|s| s.starts_with("# testlab: generalize"))
        {
            let dir = data.join("machines").join(vm);
            std::fs::create_dir_all(&dir).unwrap();
            let out = std::process::Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2"])
                .arg(dir.join("disk0.qcow2"))
                .arg("1M")
                .output()
                .unwrap();
            assert!(out.status.success());
            provider.set_state(vm, MachineState::Stopped);
            return ok("generalized\n".into());
        }
        None
    }));
}

#[tokio::test]
async fn desktop_catalog_entry_explains_what_it_needs() {
    let l = fast_lib().await;
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    let d = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == DESKTOP)
        .unwrap()
        .clone();
    assert_eq!(d["setup"], "build");
    assert_eq!(d["build_from"], SERVER);
    assert_eq!(d["available"], false);
    assert!(
        d["reason"].as_str().unwrap().contains(
            "download the Ubuntu Server 24.04 image and build the Ubuntu Desktop 24.04 base image"
        ),
        "{d}"
    );
    // Other entries don't say they're built on anything.
    let srv = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == SERVER)
        .unwrap();
    assert!(srv.get("build_from").is_none(), "{srv}");

    // Building before the server image is there: refused, with what to do.
    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": DESKTOP }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["hint"]
            .as_str()
            .unwrap()
            .contains("labctl image download ubuntu-24.04-server"),
        "{v}"
    );
    fake_golden(&l, SERVER).await;
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    let d = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == DESKTOP)
        .unwrap();
    assert_eq!(
        d["reason"],
        "An admin needs to build the Ubuntu Desktop 24.04 base image first."
    );
    // Members can't build.
    let (s, _) = post(
        &l.app,
        "/api/images/build",
        BOB,
        json!({ "catalog_id": DESKTOP }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn desktop_build_then_clones() {
    if !tools() {
        return;
    }
    let l = fast_lib().await;
    let server = fake_golden(&l, SERVER).await;
    let code = Arc::new(AtomicI32::new(0));
    build_guest(&l, code.clone());

    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": DESKTOP }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&l.app, v["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.steps.len(), desktop::STEPS.len());
    let execs = l.app.provider.execs.lock().unwrap().clone();
    let vm = execs.first().unwrap().0.clone();
    assert!(
        vm.starts_with("tl-test-golden-ubuntu-24-04-desktop-"),
        "{vm}"
    );
    assert!(l.app.provider.vm(&vm).is_none(), "the build VM is deleted");
    let golden = store::find_image(
        &l.app.state.db,
        DESKTOP,
        ImageKind::Golden,
        ImageState::Ready,
    )
    .await
    .unwrap()
    .expect("a ready golden");
    assert!(golden.built_from.is_some());
    let inputs = store::list_image_build_inputs(&l.app.state.db, golden.image.id)
        .await
        .unwrap();
    assert_eq!(inputs, vec![golden.built_from.unwrap()]);
    assert!(
        golden
            .image
            .path
            .contains("/images/golden/ubuntu-24.04-desktop-")
    );
    let meta = std::fs::metadata(&golden.image.path).unwrap();
    assert!(meta.permissions().readonly(), "goldens are read-only");
    assert!(server.is_file(), "the cloud image is untouched");
    let log =
        std::fs::read_to_string(l.dir.path().join(format!("images/logs/{}.log", job.id))).unwrap();
    assert!(log.contains("finished after"), "{log}");

    // Now it's creatable; too small a size is refused (catalog minimum: 4 GB).
    let (_, cat) = get(&l.app, "/api/catalog", BOB).await;
    let d = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == DESKTOP)
        .unwrap();
    assert_eq!(d["available"], true, "{d}");
    let (s, v) = post(
        &l.app,
        "/api/machines",
        BOB,
        json!({ "name": "desk", "os": "linux", "os_variant": DESKTOP, "size": "small" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    l.app.provider.guest_handler.lock().unwrap().take();
    let (m, job) = create(
        &l,
        BOB,
        json!({ "name": "desk", "os": "linux", "os_variant": DESKTOP, "size": "medium" }),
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
    assert_eq!(g.username, "labadmin");
    assert!(g.hostname.starts_with("desk-"));
    assert_eq!(g.image_id, Some(golden.image.id));
    let iso = std::fs::read(g.seed_path.unwrap()).unwrap();
    let text = String::from_utf8_lossy(&iso);
    assert!(text.contains("#cloud-config"));
    assert!(
        text.contains(&format!("hostname: \"{}\"", g.hostname)),
        "a new host name per clone"
    );
}

#[tokio::test]
async fn failed_desktop_setup_fails_the_build_and_removes_the_vm() {
    if !tools() {
        return;
    }
    let l = fast_lib().await;
    fake_golden(&l, SERVER).await;
    build_guest(&l, Arc::new(AtomicI32::new(100)));
    let (s, v) = post(
        &l.app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": DESKTOP }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&l.app, v["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.unwrap();
    assert!(
        err.message
            .contains("desktop setup script failed (exit code 100)"),
        "{err:?}"
    );
    assert!(err.hint.unwrap().contains("Ubuntu archive"));
    let vm = l
        .app
        .provider
        .execs
        .lock()
        .unwrap()
        .first()
        .unwrap()
        .0
        .clone();
    assert!(l.app.provider.vm(&vm).is_none(), "the build VM is deleted");
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let failed = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["catalog_id"] == DESKTOP)
        .unwrap();
    assert_eq!(failed["state"], "failed");
    // A failed desktop build must not count against the Ubuntu Server cloud image or block deleting it.
    let srv = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["catalog_id"] == SERVER)
        .unwrap();
    assert_eq!(srv["used_by"], 0, "{srv}");
    assert_eq!(srv["used_by_names"], json!([]), "{srv}");
    let srv_id = srv["id"].as_str().unwrap();
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{srv_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
}

#[tokio::test]
async fn desktop_create_polls_until_graphical_session_is_ready() {
    use std::sync::atomic::AtomicU32;

    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    let probes = Arc::new(AtomicU32::new(0));
    let probes_c = probes.clone();
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |_vm, program, args| {
        if program == "/bin/sh"
            && args.first().map(String::as_str) == Some("-c")
            && args.get(1).map(String::as_str) == Some(crate::guest::DESKTOP_READY_CMD)
        {
            let n = probes_c.fetch_add(1, Ordering::SeqCst) + 1;
            return Some(ExecOutput {
                // Ready on the third probe (0 = ready, 1 = still starting).
                exit_code: i32::from(n < 3),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));

    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "desk-poll",
            "os": "linux",
            "os_variant": DESKTOP,
            "size": "medium",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job_id = v["job"]["id"].as_str().unwrap();
    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(probes.load(Ordering::SeqCst), 3);

    let (_, logs) = get(&app, &format!("/api/jobs/{job_id}/log"), ALICE).await;
    let lines: Vec<&str> = logs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["message"].as_str())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Waiting for the desktop to load")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("Desktop session is ready")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn desktop_graphical_timeout_degrades_gracefully() {
    use std::sync::atomic::AtomicU32;

    let app = test_app_custom(Arc::new(crate::images::FakeImages), |c| {
        c.ready_timeout_secs = 1;
    })
    .await;
    get(&app, "/api/me", ALICE).await;

    let probes = Arc::new(AtomicU32::new(0));
    let probes_c = probes.clone();
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |_vm, program, args| {
        if program == "/bin/sh"
            && args.first().map(String::as_str) == Some("-c")
            && args.get(1).map(String::as_str) == Some(crate::guest::DESKTOP_READY_CMD)
        {
            probes_c.fetch_add(1, Ordering::SeqCst);
            return Some(ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));

    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "desk-timeout",
            "os": "linux",
            "os_variant": DESKTOP,
            "size": "medium",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job_id = v["job"]["id"].as_str().unwrap();
    let job = wait_job(&app, job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(probes.load(Ordering::SeqCst) >= 1);

    let (_, m) = get(
        &app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(m["state"], "running", "{m}");

    let (_, logs) = get(&app, &format!("/api/jobs/{job_id}/log"), ALICE).await;
    let lines: Vec<&str> = logs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["message"].as_str())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("desktop session didn't finish loading")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn server_linux_never_probes_graphical_session() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "srv-no-gui",
            "os": "linux",
            "os_variant": SERVER,
            "size": "small",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let id = v["machine"]["id"].as_str().unwrap();
    let (s, rv) = post(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{rv}");
    let rjob = wait_job(&app, rv["id"].as_str().unwrap()).await;
    assert_eq!(rjob.state, JobState::Succeeded, "{rjob:?}");

    let execs = app.provider.execs.lock().unwrap().clone();
    assert!(
        !execs
            .iter()
            .any(|(_, _, args)| args.iter().any(|a| a == crate::guest::DESKTOP_READY_CMD)),
        "Ubuntu Server must not run the desktop readiness probe: {execs:?}"
    );
}

#[tokio::test]
async fn desktop_reboot_waits_for_graphical_session() {
    use std::sync::atomic::AtomicU32;

    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "desk-reboot",
            "os": "linux",
            "os_variant": DESKTOP,
            "size": "medium",
            "take_clean_snapshot": false,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let probes = Arc::new(AtomicU32::new(0));
    let probes_c = probes.clone();
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |_vm, program, args| {
        if program == "/bin/sh"
            && args.first().map(String::as_str) == Some("-c")
            && args.get(1).map(String::as_str) == Some(crate::guest::DESKTOP_READY_CMD)
        {
            let n = probes_c.fetch_add(1, Ordering::SeqCst) + 1;
            return Some(ExecOutput {
                exit_code: i32::from(n < 2),
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        None
    }));

    let id = v["machine"]["id"].as_str().unwrap();
    let (s, rv) = post(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{rv}");
    let rjob_id = rv["id"].as_str().unwrap();
    let rjob = wait_job(&app, rjob_id).await;
    assert_eq!(rjob.state, JobState::Succeeded, "{rjob:?}");
    assert_eq!(probes.load(Ordering::SeqCst), 2);

    let (_, logs) = get(&app, &format!("/api/jobs/{rjob_id}/log"), ALICE).await;
    let lines: Vec<&str> = logs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|l| l["message"].as_str())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("Waiting for the desktop to load")),
        "{lines:?}"
    );
}
