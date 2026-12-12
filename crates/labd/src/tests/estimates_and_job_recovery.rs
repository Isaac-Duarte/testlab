//! Job duration estimates, build heartbeats, guest-agent readiness waits, and status recovery.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use lab_core::{ExecOutput, LabError};

use super::images::{create, fake_golden, lib_app};
use super::*;

/// Like `wait_job`, for jobs that take a few seconds (the guest-agent waits poll every 3 s).
async fn wait_long(app: &TestApp, id: &str) -> Job {
    let id: Uuid = id.parse().unwrap();
    let start = Instant::now();
    loop {
        let j = db::get_job(&app.state.db, id).await.unwrap().unwrap();
        if matches!(
            j.state,
            JobState::Succeeded | JobState::Failed | JobState::Cancelled
        ) {
            return j;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "job {id} didn't finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn audit_actions(app: &TestApp) -> Vec<String> {
    let (_, audit) = get(app, "/api/audit", ALICE).await;
    audit
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap().to_owned())
        .collect()
}

async fn job_log(app: &TestApp, id: Uuid) -> Vec<String> {
    db::job_log(&app.state.db, id, 500)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.message)
        .collect()
}

// ---------- 1. the Windows build says what it waits for; OpenSSH is optional ----------

/// QA: 43 silent minutes on "BEGIN OpenSSH Server". The build VM's guest here: the setup
/// script sits in the OpenSSH step for a while, then gives up on it; sysprep powers off.
#[tokio::test]
async fn windows_build_heartbeats_and_finishes_without_openssh() {
    if !require_host_tool("xorriso") || !require_host_tool("qemu-img") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let mut lib =
        crate::images::ImageLibrary::new(crate::catalog::Catalog::embedded().clone(), data.clone());
    lib.timeouts.poll = Duration::from_millis(20);
    lib.timeouts.heartbeat = Duration::from_millis(60);
    lib.timeouts.boot_key_interval = Duration::ZERO;
    lib.build_prefix = "tl-test-golden-".into();
    let data2 = data.clone();
    let app = test_app_custom(Arc::new(lib), move |c| c.data_dir = data2).await;
    get(&app, "/api/me", ALICE).await;
    // The temp dir's disk may be small; the build checks for ~50 GB free.
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 40)));
    for (id, file) in [("win11-24h2", "win.iso"), ("virtio-win", "virtio.iso")] {
        let p = data.join(file);
        std::fs::write(&p, id).unwrap();
        let j = act(
            &app,
            "/api/images/register",
            ALICE,
            json!({ "catalog_id": id, "path": p.to_string_lossy() }),
        )
        .await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    }
    let setup_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let provider = app.provider.clone();
    let data3 = data.clone();
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |vm, program, args| {
        let ok = |stdout: &str| {
            Some(ExecOutput {
                exit_code: 0,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        };
        let no = || {
            Some(ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "The system cannot find the file specified.".into(),
            })
        };
        // Deterministically stay in the OpenSSH step for 12 setup polls (guaranteeing heartbeat
        // ticks regardless of CPU speed) before finishing without OpenSSH.
        let joined = args.join(" ");
        if program.ends_with("cmd.exe") && joined.contains("testlab-setup.done") {
            let polls = setup_polls.fetch_add(1, Ordering::SeqCst) + 1;
            return if polls >= 12 { ok("done\r\n") } else { no() };
        }
        let done = setup_polls.load(Ordering::SeqCst) >= 12;
        if program.ends_with("cmd.exe") && joined.contains("testlab-setup.log") {
            let mut log = "2026-12-09 10:00:00Z Testlab setup starting\r\n\
                           2026-12-09 10:00:01Z BEGIN QEMU guest agent\r\n\
                           2026-12-09 10:00:02Z OK QEMU guest agent\r\n\
                           2026-12-09 10:00:03Z BEGIN OpenSSH Server\r\n"
                .to_owned();
            if done {
                log.push_str("2026-12-09 10:30:03Z FAILED OpenSSH Server : not installed within 30 minutes (Windows downloads it from Microsoft)\r\n2026-12-09 10:30:04Z Testlab setup finished\r\n");
            }
            return ok(&log);
        }
        if program.ends_with("cmd.exe") && joined == "/c ver" {
            return ok("Microsoft Windows [Version 10.0.26100]\r\n");
        }
        if crate::fake::decode_powershell(args).is_some_and(|s| s.contains("/generalize")) {
            let d = data3.join("machines").join(vm);
            std::fs::create_dir_all(&d).unwrap();
            let out = std::process::Command::new("qemu-img")
                .args(["create", "-q", "-f", "qcow2"])
                .arg(d.join("disk0.qcow2"))
                .arg("1M")
                .output()
                .unwrap();
            assert!(out.status.success());
            provider.set_state(vm, MachineState::Stopped);
            return ok("sysprep started\r\n");
        }
        None
    }));
    let (s, v) = post(
        &app,
        "/api/images/build",
        ALICE,
        json!({ "catalog_id": "win11-24h2" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let j = wait_long(&app, v["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(
        j.message,
        "Windows 11 golden image is ready, without OpenSSH Server"
    );
    let log = job_log(&app, j.id).await;
    assert!(
        log.iter()
            .any(|l| l
                == "Still installing OpenSSH Server (Windows downloads it from Microsoft): 1 min"),
        "{log:?}"
    );
    assert!(
        log.iter().any(|l| l.starts_with(
            "Warning: OpenSSH Server isn't in this image (not installed within 30 minutes"
        )),
        "{log:?}"
    );
    assert!(
        !log.iter().any(|l| l.contains("Some setup steps failed")),
        "{log:?}"
    );
    let data = data.to_string_lossy().to_string();
    assert!(!log.iter().any(|l| l.contains(&data)), "host path: {log:?}");
    let sent = app.provider.sent_keys.lock().unwrap().clone();
    assert!(!sent.is_empty(), "expected boot-prompt key presses");
    for (_, codes) in &sent {
        assert_eq!(
            codes.as_slice(),
            &[lab_core::keymap::code::DOWN],
            "Windows golden build must send DOWN (108), not Enter/Space/Esc"
        );
        assert!(!codes.contains(&lab_core::keymap::code::ENTER));
        assert!(!codes.contains(&lab_core::keymap::code::SPACE));
        assert!(!codes.contains(&lab_core::keymap::code::ESC));
    }
    // The image is ready and usable.
    let (_, images) = get(&app, "/api/images", ALICE).await;
    assert!(
        images
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "golden" && i["state"] == "ready"),
        "{images}"
    );
}

// ---------- 5. no audit entry for a request that failed ----------

/// QA: under a DB lock, `POST /machines/{id}/stop` answered 500 but a `machine.stop` audit
/// row existed (the audit was written before the job). Now: no job, no entry.
#[tokio::test]
async fn a_stop_that_fails_to_submit_leaves_no_audit_entry() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "locked").await;
    let id = m["id"].as_str().unwrap();
    // Writing the job fails like a locked database would.
    sqlx::query(
        "CREATE FUNCTION fail_no_jobs() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'database is locked' USING ERRCODE = '55P03'; END; $$",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER no_jobs BEFORE INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION fail_no_jobs()",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let before = audit_actions(&app).await;
    for action in ["stop", "reboot"] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/{action}"),
            ALICE,
            json!({}),
        )
        .await;
        assert!(!s.is_success(), "{action}: {s} {v}");
    }
    assert_eq!(
        audit_actions(&app).await,
        before,
        "no entry for failed requests"
    );
}

/// Once the job is submitted the request succeeds, even if the audit write then fails
/// (it is logged instead): the user never sees an error for work that goes ahead.
#[tokio::test]
async fn a_submitted_job_succeeds_even_if_its_audit_write_fails() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "noaudit").await;
    let id = m["id"].as_str().unwrap();
    sqlx::query(
        "CREATE FUNCTION fail_no_audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'database is locked' USING ERRCODE = '55P03'; END; $$",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER no_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_no_audit()")
        .execute(&app.state.db)
        .await
        .unwrap();
    let j = act(&app, &format!("/api/machines/{id}/stop"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");
    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        ALICE,
        json!({ "name": "s1", "description": "" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

/// The audit entry still comes before what the job records (the job waits for it).
#[tokio::test]
async fn audit_entries_stay_in_order() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "order").await;
    let id = m["id"].as_str().unwrap();
    act(&app, &format!("/api/machines/{id}/stop"), ALICE, json!({})).await;
    act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    act(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    let actions = audit_actions(&app).await;
    assert_eq!(
        &actions[..4],
        [
            "machine.reboot",
            "machine.start",
            "machine.stop",
            "machine.create"
        ]
    );
}

// ---------- 2. restart waits for the guest agent; Check status during a boot ----------

/// The guest's uptime answers: `None` while the agent is down (as during a reboot).
fn uptime_guest(
    app: &TestApp,
    answers: Arc<std::sync::Mutex<Vec<Option<u64>>>>,
    probes: Arc<AtomicU32>,
) {
    *app.provider.guest_handler.lock().unwrap() = Some(Arc::new(move |_vm, program, args| {
        let is_uptime = (program == "/bin/cat"
            && args.first().map(String::as_str) == Some("/proc/uptime"))
            || args.iter().any(|a| a.contains("LastBootUpTime"));
        if !is_uptime {
            return None;
        }
        probes.fetch_add(1, Ordering::SeqCst);
        let mut a = answers.lock().unwrap();
        let next = if a.len() > 1 { a.remove(0) } else { a[0] };
        Some(match next {
            Some(s) => ExecOutput {
                exit_code: 0,
                stdout: format!("{s}.25 3.00\n"),
                stderr: String::new(),
            },
            // The fake can't fail an exec from a handler; a non-zero exit reads the same.
            None => ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "guest agent is not connected".into(),
            },
        })
    }));
}

#[tokio::test]
async fn restart_succeeds_once_the_guest_agent_answers_from_the_new_boot() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "reboot").await;
    let id = m["id"].as_str().unwrap();
    // Up for a day; then the agent is gone for a while; then a fresh boot answers.
    let answers = Arc::new(std::sync::Mutex::new(vec![
        Some(86_400),
        Some(86_400),
        None,
        Some(2),
    ]));
    let probes = Arc::new(AtomicU32::new(0));
    uptime_guest(&app, answers, probes.clone());
    let t = Instant::now();
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let j = wait_long(&app, v["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(j.message.contains("restarted"), "{}", j.message);
    // The old boot's answer didn't count: it waited for the new one.
    assert!(probes.load(Ordering::SeqCst) >= 4, "{probes:?}");
    assert!(t.elapsed() >= crate::guest::POLL, "{:?}", t.elapsed());
}

#[tokio::test]
async fn restart_without_a_guest_agent_is_quick() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "noagent").await;
    let id = m["id"].as_str().expect("machine id");
    let probes = Arc::new(AtomicU32::new(0));
    uptime_guest(
        &app,
        Arc::new(std::sync::Mutex::new(vec![None])),
        probes.clone(),
    );
    let j = act(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(j.message.contains("is rebooting"), "{}", j.message);
    assert_eq!(
        probes.load(Ordering::SeqCst),
        1,
        "without a guest agent, reboot must not enter the wait-for-boot poll loop"
    );
}

#[tokio::test]
async fn restart_that_never_comes_back_fails_with_a_clear_message() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 1).await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "stuck").await;
    let id = m["id"].as_str().unwrap();
    uptime_guest(
        &app,
        Arc::new(std::sync::Mutex::new(vec![Some(86_400), None])),
        Arc::default(),
    );
    let (_, v) = post(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    let j = wait_long(&app, v["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    let e = j.error.unwrap();
    assert!(e.message.contains("didn't answer"), "{e:?}");
    assert_eq!(
        e.hint.as_deref(),
        Some("Open its console to see where it is.")
    );
}

/// QA: Check status right after Restart said "Install the QEMU guest agent". Right after a
/// boot it says Windows (here Linux) is still starting.
#[tokio::test]
async fn no_guest_agent_right_after_a_boot_means_still_starting() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "booting").await;
    let id: Uuid = m["id"].as_str().unwrap().parse().unwrap();
    let mm = db::get_machine(&app.state.db, id).await.unwrap().unwrap();
    let no_agent = || {
        LabError::backend(
            "the QEMU guest agent is not running in this VM (Guest agent is not connected)",
            Some(lab_core::agent::AGENT_HINT),
        )
    };
    // Just created (a create job a moment ago).
    let e = crate::guest::explain_no_agent(&app.state, &mm, no_agent()).await;
    assert_eq!(
        e.to_string(),
        "Linux is still starting, so the guest agent isn't answering yet"
    );
    assert_eq!(e.hint(), Some("Try again in a minute."));
    // Other errors pass through.
    let e =
        crate::guest::explain_no_agent(&app.state, &mm, LabError::backend("disk full", None)).await;
    assert_eq!(e.to_string(), "backend error: disk full");

    // Long after its last boot, and not cloned from a Testlab image: the install hint stays.
    sqlx::query("UPDATE jobs SET updated_at = '2020-01-01T00:00:00Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE machines SET state_changed_at = '2020-01-01T00:00:00Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let mm = db::get_machine(&app.state.db, id).await.unwrap().unwrap();
    let e = crate::guest::explain_no_agent(&app.state, &mm, no_agent()).await;
    assert_eq!(e.hint(), Some(lab_core::agent::AGENT_HINT));
}

/// Through the API: the Check status job's error.
#[tokio::test]
async fn check_status_right_after_restart_says_try_again() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "check").await;
    let id = m["id"].as_str().unwrap();
    act(
        &app,
        &format!("/api/machines/{id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    // Seed a software pack so check endpoint can execute against the guest.
    let (s, pack_v) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "health-probe",
                "name": "Health Probe",
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "install": { "script": "exit 0" },
                        "health_check": { "script": "exit 0" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{pack_v}");
    let pack_id = pack_v["id"].as_str().unwrap();
    *app.provider.fail_method.lock().unwrap() = Some((
        "exec".into(),
        "the QEMU guest agent is not running in this VM (Guest agent is not connected)".into(),
    ));
    let j = act(
        &app,
        &format!("/api/machines/{id}/packs/{pack_id}/check"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    let e = j.error.unwrap();
    assert!(e.message.contains("is still starting"), "{e:?}");
    assert_eq!(e.hint.as_deref(), Some("Try again in a minute."));
}

// ---------- 6. estimates from this host's history ----------

#[tokio::test]
async fn estimates_come_from_history_else_the_catalog() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let os = |cat: &Value, id: &str| {
        cat["os"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == id)
            .cloned()
            .unwrap()
    };
    let (_, cat) = get(&app, "/api/catalog", ALICE).await;
    let ubuntu = os(&cat, "ubuntu-24.04-server");
    assert_eq!(ubuntu["snapshot"]["source"], "catalog", "{ubuntu}");
    assert_eq!(ubuntu["snapshot"]["seconds"], 20);
    assert_eq!(ubuntu["ready"]["source"], "catalog");
    assert_eq!(
        ubuntu["ready"]["seconds"].as_u64().unwrap(),
        ubuntu["minutes"].as_u64().unwrap() * 60
    );
    let win = os(&cat, "win11-24h2");
    assert_eq!(win["build"]["source"], "catalog", "{win}");
    assert_eq!(win["make_image"]["source"], "catalog");

    // Creating a machine always waits for first-boot readiness, so its time becomes history.
    let m = create_ready(&app, ALICE, "est").await;
    let id = m["id"].as_str().unwrap();

    // A snapshot ran on this host: its own time is the estimate now.
    let (_, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        ALICE,
        json!({ "name": "s1", "description": "" }),
    )
    .await;
    wait_job(&app, v["id"].as_str().unwrap()).await;
    let (_, cat) = get(&app, "/api/catalog", ALICE).await;
    let ubuntu = os(&cat, "ubuntu-24.04-server");
    assert_eq!(ubuntu["snapshot"]["source"], "history", "{ubuntu}");
    assert_eq!(ubuntu["snapshot"]["runs"], 1);
    assert_eq!(ubuntu["ready"]["source"], "history", "{ubuntu}");
    assert_eq!(ubuntu["ready"]["runs"], 1);

    // Real durations: the median of the recent runs.
    for s in [360, 300, 420] {
        crate::estimates::record(
            &app.state.db,
            crate::estimates::CREATE,
            "ubuntu-24.04-desktop",
            s,
        )
        .await
        .unwrap();
    }
    let (_, cat) = get(&app, "/api/catalog", ALICE).await;
    let desktop = os(&cat, "ubuntu-24.04-desktop");
    assert_eq!(desktop["ready"]["seconds"], 360, "{desktop}");
    assert_eq!(desktop["ready"]["source"], "history");
}

#[tokio::test]
async fn a_create_that_waits_until_ready_is_timed() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let mut body = linux("timed");
    body["take_clean_snapshot"] = json!(true);
    let (s, v) = post(&app, "/api/machines", ALICE, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let j = wait_long(&app, v["job"]["id"].as_str().expect("job id")).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    // Poll until the post-job timing write commits instead of using a fixed sleep.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let runs = loop {
        let e = crate::estimates::from_history(
            &app.state.db,
            crate::estimates::CREATE,
            "ubuntu-24.04-server",
        )
        .await
        .expect("from_history");
        if let Some(est) = e {
            break est.runs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for create timing history row"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(runs, 1);
}

// ---------- 4. make-image progress; 3. clean snapshot of a clone with the agent ----------

#[tokio::test]
async fn make_image_log_has_percentages_and_no_host_paths() {
    if !require_host_tool("xorriso") {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let (w, job) = create(
        &l,
        BOB,
        json!({ "name": "src", "os": "windows", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (s, v) = post(
        &l.app,
        &format!("/api/machines/{}/make-image", w["id"].as_str().unwrap()),
        BOB,
        json!({ "name": "Img", "description": "" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let j = wait_long(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let log = job_log(&l.app, j.id).await;
    let data = l.dir.path().to_string_lossy().to_string();
    for line in &log {
        assert!(!line.contains(&data), "a host path in the job log: {line}");
    }
    assert!(
        log.iter().any(|x| x == "Saved the base image (0.0 GB)"),
        "{log:?}"
    );
}

/// QA: ~33 identical "Saving the base image" lines. Progress is a percentage in the job's
/// message every second; the log gets a line per 10%.
#[tokio::test]
async fn copy_progress_is_a_throttled_percentage() {
    let app = test_app().await;
    let (_, me) = get(&app, "/api/me", ALICE).await;
    let user: Uuid = me["id"].as_str().unwrap().parse().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let db2 = app.state.db.clone();
    let job = app
        .state
        .jobs
        .submit_with_steps(
            lab_core::JobKind::MakeImage,
            None,
            user,
            "Waiting",
            vec!["Saving the base image".to_owned()],
            move |ctx| async move {
                ctx.step(0, None).await?;
                let (report, reporting) = crate::services::archive::reporter(&ctx, 0, 1);
                // Emit rapid bursts separated by deterministic DB-observed ticks so we verify
                // both 1s message throttling and 10%-bucket log deduplication without a 4.05s loop.
                for (burst, want_pct) in [
                    (&[0.10f32, 0.12, 0.15][..], 15u32),
                    (&[0.32, 0.35, 0.38][..], 38),
                    (&[0.70, 0.72, 0.75][..], 75),
                ] {
                    for &p in burst {
                        report(p);
                    }
                    let want_msg = format!("Saving the base image ({want_pct}%)");
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        if let Ok(Some(j)) = db::get_job(&db2, ctx.id()).await {
                            let msg = j.message;
                            seen2.lock().expect("lock seen").push(msg.clone());
                            if msg == want_msg {
                                break;
                            }
                        }
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "timed out waiting for throttled message {want_msg}"
                        );
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                reporting.finish().await;
                Ok(())
            },
        )
        .await
        .unwrap();
    let j = wait_long(&app, &job.id.to_string()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let log = job_log(&app, j.id).await;
    let saving: Vec<&String> = log
        .iter()
        .filter(|x| x.starts_with("Saving the base image"))
        .collect();
    // The step itself, then at most one line per 10%.
    assert!(saving.len() <= 11, "{log:?}");
    assert!(saving.len() >= 3, "{log:?}");
    let pct: Vec<&&String> = saving.iter().filter(|x| x.ends_with('%')).collect();
    assert!(!pct.is_empty(), "{log:?}");
    let mut uniq = pct.clone();
    uniq.dedup();
    assert_eq!(uniq.len(), pct.len(), "no repeated lines: {log:?}");
    // The message (what the UI shows) carried the percentage.
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .any(|m| m.starts_with("Saving the base image (") && m.ends_with("%)")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_clone_of_an_image_with_baked_packs_says_clean_has_them() {
    if !require_host_tool("xorriso") {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let (w, _) = create(
        &l,
        BOB,
        json!({ "name": "w", "os": "windows", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    let mid: Uuid = w["id"].as_str().unwrap().parse().unwrap();
    let (s, pack_v) = post(
        &l.app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "baked-tool",
                "name": "Baked Tool",
                "os": {
                    "windows": {
                        "mode": "automatic",
                        "shell": "powershell",
                        "install": { "script": "exit 0" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{pack_v}");
    let pack_id: Uuid = pack_v["id"].as_str().unwrap().parse().unwrap();
    crate::packs::store::upsert_machine_pack(
        &l.app.state.db,
        &crate::packs::store::UpsertMachinePack {
            machine_id: mid,
            pack_id,
            profile_id: None,
            state: lab_core::HealthState::Installed,
            healthy: true,
            deferred_start: false,
            version: Some("9.9.9".to_owned()),
            summary: Some("Installed".to_owned()),
            health: None,
            options: std::collections::BTreeMap::new(),
            installed_at: Some(db::now()),
            checked_at: Some(db::now()),
        },
    )
    .await
    .unwrap();
    let (_, v) = post(
        &l.app,
        &format!("/api/machines/{mid}/make-image"),
        BOB,
        json!({ "name": "With pack", "description": "" }),
    )
    .await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_long(&l.app, v["job"]["id"].as_str().unwrap()).await;

    let clean_of = |m: &Value| {
        let backend = m["backend_ref"].as_str().unwrap().to_owned();
        l.app
            .provider
            .vm(&backend)
            .unwrap()
            .snapshots
            .into_iter()
            .find(|s| s.name == "clean")
            .unwrap()
    };
    // From the image with baked packs: clean has them.
    let (c, job) = create(
        &l,
        BOB,
        json!({ "name": "c", "os": "windows", "os_variant": "win11-24h2", "size": "small",
                "base_image_id": iid, "take_clean_snapshot": true }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        clean_of(&c).description,
        crate::services::machines::CLEAN_DESCRIPTION_WITH_BAKED_PACKS
    );
    let (_, ps) = get(
        &l.app,
        &format!("/api/machines/{}/packs", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(ps[0]["in_clean_snapshot"], true, "{ps}");
    // Reset to clean keeps the baked pack.
    let j = act(
        &l.app,
        &format!(
            "/api/machines/{}/snapshots/clean/revert",
            c["id"].as_str().unwrap()
        ),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let (_, after) = get(
        &l.app,
        &format!("/api/machines/{}", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(after["packs"][0]["state"], "installed", "{after}");

    // From the catalog image: clean has no baked packs.
    let (d, _) = create(
        &l,
        BOB,
        json!({ "name": "d", "os": "windows", "os_variant": "win11-24h2", "size": "small",
                "take_clean_snapshot": true }),
    )
    .await;
    assert_eq!(
        clean_of(&d).description,
        crate::services::machines::CLEAN_DESCRIPTION
    );
    let (_, ps) = get(
        &l.app,
        &format!("/api/machines/{}/packs", d["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(ps.as_array().unwrap().len(), 0, "{ps}");
}
