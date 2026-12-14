//! Lifecycle automation: expiry ("Deletes itself") and idle auto-stop. The clock is injected: the sweep
//! takes a [`Now`], and idle machines are made by moving their timestamps back, so nothing
//! here sleeps for hours.

use std::sync::atomic::Ordering;

use lab_core::{DomainSample, JobKind, Ownership};
use tokio::sync::Notify;

use super::*;
use labd::lifecycle::{self, EXPIRY_GRACE, Now};

const DAY: Duration = Duration::from_hours(24);
const MIN: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

fn id_of(m: &Value) -> Uuid {
    m["id"].as_str().unwrap().parse().unwrap()
}

async fn put(app: &TestApp, uri: &str, user: &str, body: Value) -> (StatusCode, Value) {
    call(app, "PUT", uri, Some(user), Some(body)).await
}

async fn put_ok(app: &TestApp, uri: &str, user: &str, body: Value) -> Value {
    let (s, v) = put(app, uri, user, body).await;
    assert_eq!(s, StatusCode::OK, "PUT {uri}: {v}");
    v
}

async fn patch_lifecycle(app: &TestApp, user: &str, body: Value) -> (StatusCode, Value) {
    call(app, "PATCH", "/api/host/lifecycle", Some(user), Some(body)).await
}

async fn act_ok(app: &TestApp, uri: &str, user: &str, body: Value) -> Job {
    let job = act(app, uri, user, body).await;
    assert_eq!(job.state, JobState::Succeeded, "{uri}: {job:?}");
    job
}

async fn create_expiring(app: &TestApp, user: &str, name: &str, days: Option<u32>) -> Value {
    let mut body = linux(name);
    body["expires_in_days"] = json!(days);
    create_machine_with(app, user, body).await
}

async fn machine(app: &TestApp, id: Uuid) -> Option<lab_core::Machine> {
    db::get_machine(&app.state.db, id).await.unwrap()
}

fn parse_rfc3339(s: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap()
}

fn set_sample(
    provider: &FakeProvider,
    backend: &str,
    cpu_time_ns: u64,
    mem_used: Option<u64>,
    mem_total: u64,
) {
    provider.set_domain_sample(
        backend,
        DomainSample {
            cpu_time_ns,
            vcpus: 2,
            memory_used_mib: mem_used,
            memory_total_mib: mem_total,
            disk_used_bytes: None,
        },
    );
}

async fn wait_machine_job(app: &TestApp, id: Uuid, kind: &str) -> Job {
    let jobs = get_ok(app, &format!("/api/jobs?machine_id={id}"), ALICE).await;
    let jid = jobs
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["kind"] == kind)
        .and_then(|j| j["id"].as_str())
        .unwrap_or_else(|| panic!("expected {kind} job in {jobs}"));
    let job = wait_job(app, jid).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    job
}

async fn backdate(app: &TestApp, id: Uuid, ago: Duration) {
    wait_idle(app, id).await;
    let at = db::now() - ago;
    sqlx::query("UPDATE machines SET last_activity_at = $2, state_changed_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(&app.state.db)
        .await
        .expect("backdate machine");
    let floor = at - time::Duration::days(1);
    if app.state.lifecycle.idle_floor() > floor {
        app.state.lifecycle.set_idle_floor(floor);
    }
}

async fn wait_idle(app: &TestApp, id: Uuid) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if !app.state.jobs.machine_busy(id) {
            let jobs = db::list_jobs(&app.state.db, Some(id), 10).await.unwrap();
            if !jobs
                .iter()
                .any(|j| matches!(j.state, JobState::Queued | JobState::Running))
            {
                let Some(m) = db::get_machine(&app.state.db, id).await.unwrap() else {
                    return;
                };
                if jobs
                    .iter()
                    .map(|j| j.updated_at)
                    .max()
                    .is_none_or(|ts| m.last_activity_at >= Some(ts))
                {
                    return;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "machine {id} stayed busy"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn audit_for(app: &TestApp, id: Uuid) -> Vec<Value> {
    get_ok(app, &format!("/api/audit?target_id={id}"), ALICE)
        .await
        .as_array()
        .unwrap()
        .clone()
}

async fn hold_busy(app: &TestApp, id: Uuid, owner: Uuid) -> Arc<Notify> {
    let go = Arc::new(Notify::new());
    let wait = go.clone();
    app.state
        .jobs
        .submit(
            JobKind::Snapshot,
            Some(id),
            owner,
            "holding",
            move |_| async move {
                wait.notified().await;
                Ok(())
            },
        )
        .await
        .unwrap();
    go
}

#[tokio::test]
async fn expiry_deletes_only_expired_ours_and_not_busy() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let alice_id: Uuid = user_id(&app, ALICE).await.parse().unwrap();
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 0 }),
    )
    .await;

    let exp = id_of(&create_expiring(&app, ALICE, "exp", Some(1)).await);
    let later = id_of(&create_expiring(&app, ALICE, "later", Some(3)).await);
    let never = id_of(&create_expiring(&app, ALICE, "never", None).await);
    let busy = id_of(&create_expiring(&app, ALICE, "busy", Some(1)).await);
    let legacy = create_expiring(&app, ALICE, "legacy", Some(1)).await;

    app.provider.add_existing(
        "pre-vm",
        MachineState::Running,
        Resources {
            vcpus: 1,
            memory_mib: 1024,
            disk_gib: 10,
        },
    );
    reconciler::reconcile_once(&app.state).await.unwrap();
    let imported = db::list_machines(&app.state.db)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.imported)
        .unwrap();
    db::set_machine_expiry(
        &app.state.db,
        imported.id,
        Some(db::now() + time::Duration::days(1)),
    )
    .await
    .unwrap();
    app.provider.set_ownership(
        legacy["backend_ref"].as_str().unwrap(),
        Ownership::Legacy,
        false,
    );
    let legacy = id_of(&legacy);
    let release = hold_busy(&app, busy, alice_id).await;

    let t = app.state.lifecycle.now().after(DAY + MIN);
    let r = lifecycle::sweep(&app.state, t).await.unwrap();
    assert!(r.deleted.is_empty(), "{r:?}");
    assert!(r.warned.contains(&exp) && r.warned.contains(&busy), "{r:?}");
    assert!(
        !r.warned.contains(&legacy) && !r.warned.contains(&imported.id),
        "{r:?}"
    );

    let r = lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + MIN))
        .await
        .unwrap();
    assert_eq!(r.deleted, vec![exp], "{r:?}");
    wait_idle(&app, exp).await;
    assert!(machine(&app, exp).await.is_none());
    for keep in [later, never, busy, legacy, imported.id] {
        assert!(machine(&app, keep).await.is_some());
    }
    let audit = get_ok(&app, "/api/audit", ALICE).await;
    let del = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.delete" && e["target_id"] == exp.to_string())
        .expect("audited");
    assert_eq!(del["user_login"], "system");
    assert_eq!(del["user_id"], Value::Null);
    assert_eq!(del["detail"]["reason"], "expired");
    assert_eq!(del["detail"]["name"], "exp");
    let jobs = db::list_jobs(&app.state.db, Some(exp), 10).await.unwrap();
    assert_eq!(jobs[0].kind, JobKind::DeleteMachine);
    assert_eq!(jobs[0].state, JobState::Succeeded);

    release.notify_one();
    wait_idle(&app, busy).await;
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + 2 * MIN))
            .await
            .unwrap()
            .deleted,
        vec![busy]
    );
}

#[tokio::test]
async fn expiry_waits_out_clock_jumps_and_fresh_dates() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 0 }),
    )
    .await;
    let m = id_of(&create_expiring(&app, ALICE, "jumpy", Some(1)).await);

    let t0 = app.state.lifecycle.now();
    let r = lifecycle::sweep(&app.state, t0).await.unwrap();
    assert!(!r.clock_jump && r.deleted.is_empty());

    let jumped = Now {
        wall: t0.wall + 2 * DAY,
        mono: t0.mono + MIN,
    };
    let r = lifecycle::sweep(&app.state, jumped).await.unwrap();
    assert!(r.clock_jump && r.deleted.is_empty(), "{r:?}");
    assert!(
        lifecycle::sweep(&app.state, jumped.after(5 * MIN))
            .await
            .unwrap()
            .deleted
            .is_empty()
    );
    assert_eq!(
        lifecycle::sweep(&app.state, jumped.after(EXPIRY_GRACE + MIN))
            .await
            .unwrap()
            .deleted,
        vec![m]
    );

    let m2 = id_of(&create_expiring(&app, ALICE, "fresh", None).await);
    db::set_machine_expiry(
        &app.state.db,
        m2,
        Some(db::now() - time::Duration::hours(1)),
    )
    .await
    .unwrap();
    let base = Now {
        wall: db::now(),
        mono: jumped.mono + EXPIRY_GRACE + 2 * MIN,
    };
    lifecycle::sweep(&app.state, base).await.unwrap();
    assert!(
        lifecycle::sweep(&app.state, base.after(5 * MIN))
            .await
            .unwrap()
            .deleted
            .is_empty()
    );
    assert_eq!(
        lifecycle::sweep(&app.state, base.after(EXPIRY_GRACE + MIN))
            .await
            .unwrap()
            .deleted,
        vec![m2]
    );
}

#[tokio::test]
async fn expiry_warning_once_per_date() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 0 }),
    )
    .await;
    let m = id_of(&create_expiring(&app, ALICE, "soon", Some(2)).await);
    let t = app.state.lifecycle.now();

    assert!(
        lifecycle::sweep(&app.state, t)
            .await
            .unwrap()
            .warned
            .is_empty()
    );
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(DAY + MIN))
            .await
            .unwrap()
            .warned,
        vec![m]
    );
    assert!(
        lifecycle::sweep(&app.state, t.after(DAY + 2 * MIN))
            .await
            .unwrap()
            .warned
            .is_empty()
    );
    let warnings: Vec<_> = audit_for(&app, m)
        .await
        .into_iter()
        .filter(|e| e["action"] == "machine.expiry_warning")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["user_login"], "system");
    assert!(warnings[0]["detail"]["expires_at"].is_string());

    put_ok(
        &app,
        &format!("/api/machines/{m}/expiry"),
        ALICE,
        json!({ "expires_in_days": 1 }),
    )
    .await;
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(DAY + 3 * MIN))
            .await
            .unwrap()
            .warned,
        vec![m]
    );
}

#[tokio::test]
async fn extend_clear_and_keep_running_permissions() {
    let app = test_app().await;
    seed_users(&app).await;
    let m = id_of(&create_expiring(&app, BOB, "bobs", Some(2)).await);
    patch_ok(
        &app,
        &format!("/api/machines/{m}"),
        BOB,
        json!({ "shared": true }),
    )
    .await;
    let uri = format!("/api/machines/{m}/expiry");
    let keep_uri = format!("/api/machines/{m}/keep-running");

    assert_eq!(
        put(&app, &uri, CAROL, json!({ "expires_in_days": 30 }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put(&app, &keep_uri, CAROL, json!({ "keep_running": true }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let before = db::now();
    let v = put_ok(&app, &uri, BOB, json!({ "expires_in_days": 7 })).await;
    let days = (parse_rfc3339(v["expires_at"].as_str().unwrap()) - before).whole_hours();
    assert!((7 * 24 - 1..=7 * 24).contains(&days), "{days}");
    for bad in [0, 366] {
        let (s, v) = put(&app, &uri, BOB, json!({ "expires_in_days": bad })).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_api_error(&v, "invalid");
    }
    assert_eq!(
        put_ok(&app, &uri, ALICE, json!({ "expires_in_days": null })).await["expires_at"],
        Value::Null
    );

    let v = put_ok(&app, &keep_uri, BOB, json!({ "keep_running": true })).await;
    assert_eq!(v["keep_running"], true);
    assert_eq!(v["idle_stop_at"], Value::Null);
    let v = put_ok(&app, &keep_uri, ALICE, json!({ "keep_running": false })).await;
    assert_eq!(v["keep_running"], false);
    assert!(v["idle_stop_at"].is_string(), "{v}");

    let audit = audit_for(&app, m).await;
    let actions: Vec<(&str, &str)> = audit
        .iter()
        .map(|e| {
            (
                e["action"].as_str().unwrap(),
                e["user_login"].as_str().unwrap(),
            )
        })
        .collect();
    for expected in [
        ("machine.expiry", BOB),
        ("machine.expiry", ALICE),
        ("machine.keep_running", BOB),
    ] {
        assert!(actions.contains(&expected), "{actions:?}");
    }
    let cleared = audit
        .iter()
        .find(|e| e["action"] == "machine.expiry" && e["user_login"] == ALICE)
        .unwrap();
    assert_eq!(cleared["detail"]["after"], Value::Null);
    assert!(cleared["detail"]["before"].is_string());
}

#[tokio::test]
async fn imported_machines_never_get_a_date() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    get(&app, "/api/me", ALICE).await;
    app.provider.add_existing(
        "old-vm",
        MachineState::Running,
        Resources {
            vcpus: 1,
            memory_mib: 1024,
            disk_gib: 10,
        },
    );
    reconciler::reconcile_once(&app.state).await.unwrap();
    let list = get_ok(&app, "/api/machines", ALICE).await;
    let m = &list[0];
    assert_eq!(m["imported"], true);
    assert_eq!(m["idle_stop_at"], Value::Null);
    assert_eq!(
        put(
            &app,
            &format!("/api/machines/{}/expiry", m["id"].as_str().unwrap()),
            ALICE,
            json!({ "expires_in_days": 3 })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn settings_switch_and_dry_run() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    assert_eq!(
        get_ok(&app, "/api/host/lifecycle", BOB).await,
        json!({ "expiry_enabled": true, "idle_stop_hours": 4, "idle_action": "hibernate" })
    );

    assert_eq!(
        patch_lifecycle(&app, BOB, json!({ "expiry_enabled": false }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 721 }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let v = patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "expiry_enabled": false, "idle_stop_hours": 0 }),
    )
    .await;
    assert_eq!(
        v,
        json!({ "expiry_enabled": false, "idle_stop_hours": 0, "idle_action": "hibernate" })
    );
    assert_eq!(
        get_ok(&app, "/api/host/lifecycle", BOB).await["expiry_enabled"],
        false
    );
    assert_eq!(
        db::get_setting::<bool>(&app.state.db, lifecycle::EXPIRY_KEY)
            .await
            .unwrap(),
        Some(false)
    );

    let audit = get_ok(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "host.lifecycle");
    assert_eq!(audit[0]["detail"]["expiry_enabled"]["before"], true);
    assert_eq!(audit[0]["detail"]["expiry_enabled"]["after"], false);
    assert_eq!(audit[0]["detail"]["idle_stop_hours"]["after"], 0);

    let m = id_of(&create_expiring(&app, ALICE, "kept", Some(1)).await);
    let t = app.state.lifecycle.now().after(DAY + MIN);
    lifecycle::sweep(&app.state, t).await.unwrap();
    let r = lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + MIN))
        .await
        .unwrap();
    assert!(r.deleted.is_empty() && r.warned.is_empty() && r.would_delete == vec![m]);

    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "expiry_enabled": true }),
    )
    .await;
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + 2 * MIN))
            .await
            .unwrap()
            .deleted,
        vec![m]
    );
}

#[tokio::test]
async fn idle_stop_after_the_set_hours() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_action": "stop" }),
    )
    .await;
    let m = id_of(&create_ready(&app, ALICE, "idler").await);
    let stopped_one = id_of(&create_ready(&app, ALICE, "already-off").await);
    act_ok(
        &app,
        &format!("/api/machines/{stopped_one}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;

    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(
        parse_rfc3339(v["idle_stop_at"].as_str().unwrap())
            - parse_rfc3339(v["last_activity_at"].as_str().unwrap()),
        time::Duration::hours(4)
    );

    let t = app.state.lifecycle.now();
    assert!(
        lifecycle::sweep(&app.state, t.after(3 * HOUR + 59 * MIN))
            .await
            .unwrap()
            .stopped
            .is_empty()
    );
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(4 * HOUR + MIN))
            .await
            .unwrap()
            .stopped,
        vec![m]
    );
    wait_idle(&app, m).await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);

    let audit = audit_for(&app, m).await;
    let stop = audit
        .iter()
        .find(|e| e["action"] == "machine.stop")
        .unwrap();
    assert_eq!(stop["user_login"], "system");
    assert_eq!(stop["detail"]["reason"], "idle");
    assert_eq!(stop["detail"]["idle_hours"], 4);

    assert_eq!(
        get_ok(&app, &format!("/api/machines/{m}"), ALICE).await["idle_stopped_hours"],
        4
    );
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{stopped_one}"), ALICE).await["idle_stopped_hours"],
        Value::Null
    );
    act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    wait_idle(&app, m).await;
    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "running");
    assert_eq!(v["idle_stopped_hours"], Value::Null);
    act_ok(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{m}"), ALICE).await["idle_stopped_hours"],
        Value::Null
    );

    let m2 = id_of(&create_ready(&app, ALICE, "idler-2").await);
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 0 }),
    )
    .await;
    assert!(
        lifecycle::sweep(&app.state, t.after(48 * HOUR))
            .await
            .unwrap()
            .stopped
            .is_empty()
    );
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{m2}"), ALICE).await["idle_stop_at"],
        Value::Null
    );
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 1 }),
    )
    .await;
    assert_eq!(
        lifecycle::sweep(&app.state, t.after(48 * HOUR + MIN))
            .await
            .unwrap()
            .stopped,
        vec![m2]
    );
}

#[tokio::test]
async fn each_idle_signal_keeps_it_running() {
    let app = test_app().await;
    let alice_id: Uuid = user_id(&app, ALICE).await.parse().unwrap();
    let m = id_of(&create_ready(&app, ALICE, "watched").await);
    let sweep_now = || async {
        lifecycle::sweep(&app.state, app.state.lifecycle.now())
            .await
            .unwrap()
    };

    backdate(&app, m, 5 * HOUR).await;
    let console = app.state.lifecycle.console_opened(m);
    assert_eq!(
        get_ok(&app, &format!("/api/machines/{m}"), ALICE).await["idle_stop_at"],
        Value::Null
    );
    assert!(sweep_now().await.hibernated.is_empty());
    drop(console);

    let release = hold_busy(&app, m, alice_id).await;
    assert!(sweep_now().await.hibernated.is_empty());
    release.notify_one();
    wait_idle(&app, m).await;
    let last = parse_rfc3339(
        get_ok(&app, &format!("/api/machines/{m}"), ALICE).await["last_activity_at"]
            .as_str()
            .unwrap(),
    );
    assert!(db::now() - last < time::Duration::minutes(1));
    assert!(sweep_now().await.hibernated.is_empty());

    backdate(&app, m, 5 * HOUR).await;
    patch_ok(
        &app,
        &format!("/api/machines/{m}"),
        ALICE,
        json!({ "notes": "busy" }),
    )
    .await;
    assert!(sweep_now().await.hibernated.is_empty());
    backdate(&app, m, 5 * HOUR).await;
    get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_ne!(
        post(&app, &format!("/api/machines/{m}/reboot"), BOB, json!({}))
            .await
            .0,
        StatusCode::ACCEPTED
    );

    db::set_keep_running(&app.state.db, m, true).await.unwrap();
    assert!(sweep_now().await.hibernated.is_empty());
    db::set_keep_running(&app.state.db, m, false).await.unwrap();

    let backend_ref = machine(&app, m).await.unwrap().backend_ref;
    app.provider
        .set_ownership(&backend_ref, Ownership::Legacy, false);
    assert!(sweep_now().await.hibernated.is_empty());
    app.provider
        .set_ownership(&backend_ref, Ownership::Ours, false);

    assert_eq!(sweep_now().await.hibernated, vec![m]);
}

#[tokio::test]
async fn idle_stop_powers_off_when_shutdown_hangs() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.stop_timeout_secs = 1).await;
    get(&app, "/api/me", ALICE).await;
    patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_action": "stop" }),
    )
    .await;
    let m = id_of(&create_ready(&app, ALICE, "stubborn").await);
    wait_idle(&app, m).await;
    app.provider.ignore_shutdown.store(true, Ordering::SeqCst);
    backdate(&app, m, 5 * HOUR).await;
    assert_eq!(
        lifecycle::sweep(&app.state, app.state.lifecycle.now())
            .await
            .unwrap()
            .stopped,
        vec![m]
    );
    let job = wait_machine_job(&app, m, "stop_machine").await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("powering it off")
    );
}

#[tokio::test]
async fn restart_does_not_stop_everything_at_once() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let a = id_of(&create_ready(&app, ALICE, "old-a").await);
    let b = id_of(&create_ready(&app, ALICE, "old-b").await);
    for id in [a, b] {
        let at = db::now() - time::Duration::hours(10);
        db::touch_machine(&app.state.db, id, at).await.unwrap();
        sqlx::query("UPDATE machines SET state_changed_at = $2 WHERE id = $1")
            .bind(id)
            .bind(at)
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    let t = app.state.lifecycle.now();
    let r = lifecycle::sweep(&app.state, t).await.unwrap();
    assert!(r.hibernated.is_empty() && r.stopped.is_empty());
    let at = parse_rfc3339(
        get_ok(&app, &format!("/api/machines/{a}"), ALICE).await["idle_stop_at"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(
        at,
        app.state.lifecycle.idle_floor() + time::Duration::hours(4)
    );

    let mut hibernated = lifecycle::sweep(&app.state, t.after(4 * HOUR + MIN))
        .await
        .unwrap()
        .hibernated;
    hibernated.sort();
    let mut want = vec![a, b];
    want.sort();
    assert_eq!(hibernated, want);
}

#[tokio::test]
async fn guest_cpu_activity_delays_idle_stop_and_quiet_guest_stops() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let busy = create_ready(&app, ALICE, "busy-vm").await;
    let quiet = create_ready(&app, ALICE, "quiet-vm").await;
    let (busy_id, quiet_id) = (id_of(&busy), id_of(&quiet));
    let (busy_ref, quiet_ref) = (
        busy["backend_ref"].as_str().unwrap().to_owned(),
        quiet["backend_ref"].as_str().unwrap().to_owned(),
    );

    let t0 = app.state.lifecycle.now();
    set_sample(&app.provider, &busy_ref, 1_000_000_000, Some(1024), 2048);
    set_sample(&app.provider, &quiet_ref, 1_000_000_000, Some(512), 2048);
    assert!(
        lifecycle::sweep(&app.state, t0)
            .await
            .unwrap()
            .hibernated
            .is_empty()
    );

    let t1 = t0.after(3 * HOUR);
    let three_h_ns = (3 * HOUR).as_nanos() as u64;
    let busy_cpu_1 = 1_000_000_000 + three_h_ns / 2;
    let quiet_cpu_1 = 1_000_000_000 + three_h_ns / 50;
    set_sample(&app.provider, &busy_ref, busy_cpu_1, Some(1536), 2048);
    set_sample(&app.provider, &quiet_ref, quiet_cpu_1, Some(512), 2048);
    assert!(
        lifecycle::sweep(&app.state, t1)
            .await
            .unwrap()
            .hibernated
            .is_empty()
    );

    let busy_stop_at = parse_rfc3339(
        get_ok(&app, &format!("/api/machines/{busy_id}"), ALICE).await["idle_stop_at"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(busy_stop_at, t1.wall + time::Duration::hours(4));

    let t2 = t0.after(4 * HOUR + MIN);
    set_sample(&app.provider, &busy_ref, busy_cpu_1, Some(1024), 2048);
    set_sample(&app.provider, &quiet_ref, quiet_cpu_1, Some(512), 2048);
    assert_eq!(
        lifecycle::sweep(&app.state, t2).await.unwrap().hibernated,
        vec![quiet_id]
    );
    wait_idle(&app, quiet_id).await;
    assert_eq!(
        machine(&app, busy_id).await.unwrap().state,
        MachineState::Running
    );

    assert_eq!(
        lifecycle::sweep(&app.state, t1.after(4 * HOUR + MIN))
            .await
            .unwrap()
            .hibernated,
        vec![busy_id]
    );
    wait_idle(&app, busy_id).await;
    assert_eq!(
        machine(&app, busy_id).await.unwrap().state,
        MachineState::Hibernated
    );
}

#[tokio::test]
async fn api_machines_attaches_live_stats_for_running_and_omits_for_stopped() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let running = create_ready(&app, ALICE, "stats-run").await;
    let stopped = create_ready(&app, ALICE, "stats-off").await;
    let (running_id, stopped_id) = (id_of(&running), id_of(&stopped));
    let (running_ref, stopped_ref) = (
        running["backend_ref"].as_str().unwrap().to_owned(),
        stopped["backend_ref"].as_str().unwrap().to_owned(),
    );

    act_ok(
        &app,
        &format!("/api/machines/{stopped_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    for m in get_ok(&app, "/api/machines", ALICE)
        .await
        .as_array()
        .unwrap()
    {
        assert!(m.get("stats").is_none(), "{m}");
    }

    let t0 = app.state.lifecycle.now();
    set_sample(
        &app.provider,
        &running_ref,
        10_000_000_000,
        Some(1500),
        4096,
    );
    set_sample(&app.provider, &stopped_ref, 10_000_000_000, Some(500), 4096);
    lifecycle::sample_stats(&app.state, t0).await.unwrap();

    set_sample(
        &app.provider,
        &running_ref,
        25_000_000_000,
        Some(2048),
        4096,
    );
    lifecycle::sample_stats(&app.state, t0.after(Duration::from_secs(15)))
        .await
        .unwrap();

    let list = get_ok(&app, "/api/machines", ALICE).await;
    let items = list.as_array().unwrap();
    let run_item = items
        .iter()
        .find(|m| m["id"] == running_id.to_string())
        .unwrap();
    let stop_item = items
        .iter()
        .find(|m| m["id"] == stopped_id.to_string())
        .unwrap();
    assert!(
        (run_item["stats"]["cpu_pct"].as_f64().unwrap() - 50.0).abs() < 1e-3,
        "{run_item}"
    );
    assert_eq!(run_item["stats"]["memory_used_mib"], 2048);
    assert_eq!(run_item["stats"]["memory_total_mib"], 4096);
    assert!(stop_item.get("stats").is_none());

    act_ok(
        &app,
        &format!("/api/machines/{running_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert!(
        get_ok(&app, &format!("/api/machines/{running_id}"), ALICE)
            .await
            .get("stats")
            .is_none()
    );
    assert!(app.state.lifecycle.stats_for(running_id).is_none());
}

#[tokio::test]
async fn cpu_counter_reset_after_reboot_resets_baseline_safely() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "reboot-vm").await;
    let id = id_of(&m);
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();

    let t0 = app.state.lifecycle.now();
    set_sample(&app.provider, &backend_ref, 50_000_000_000, None, 2048);
    lifecycle::sweep(&app.state, t0).await.unwrap();

    let t1 = t0.after(MIN);
    set_sample(&app.provider, &backend_ref, 1_000_000_000, None, 2048);
    lifecycle::sweep(&app.state, t1).await.unwrap();
    assert!(app.state.lifecycle.guest_activity_at(id).is_none());
    assert!(app.state.lifecycle.stats_for(id).is_none());

    let t2 = t1.after(MIN);
    set_sample(&app.provider, &backend_ref, 25_000_000_000, None, 2048);
    lifecycle::sweep(&app.state, t2).await.unwrap();
    assert_eq!(app.state.lifecycle.guest_activity_at(id), Some(t2.wall));
    let stats = app.state.lifecycle.stats_for(id).unwrap();
    assert!((stats.cpu_pct - 20.0).abs() < 1e-3, "{stats:?}");
    assert_eq!(stats.memory_used_mib, None);
    assert_eq!(stats.memory_total_mib, 2048);
}

#[tokio::test]
async fn hibernate_resume_discard_and_guards() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let m = id_of(&create_ready(&app, ALICE, "hib-box").await);

    assert_eq!(
        post(
            &app,
            &format!("/api/machines/{m}/hibernate"),
            BOB,
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    patch_ok(
        &app,
        &format!("/api/machines/{m}"),
        ALICE,
        json!({ "shared": true }),
    )
    .await;
    put_ok(
        &app,
        &format!("/api/machines/{m}/network"),
        ALICE,
        json!({ "mode": "offline" }),
    )
    .await;

    let job = act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(job.kind, JobKind::Hibernate);
    let rec = machine(&app, m).await.unwrap();
    assert_eq!(rec.state, MachineState::Hibernated);
    assert!(rec.ip_address.is_none());
    assert!(
        audit_for(&app, m)
            .await
            .iter()
            .any(|e| e["action"] == "machine.hibernate" && e["user_login"] == BOB)
    );

    // Idempotent hibernate + conflict guards while hibernated.
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(
        machine(&app, m).await.unwrap().state,
        MachineState::Hibernated
    );
    for (suffix, body) in [
        ("stop", json!({ "force": false })),
        (
            "snapshots",
            json!({ "name": "while-hib", "description": "" }),
        ),
        ("resize", json!({ "vcpus": 4 })),
    ] {
        assert_eq!(
            post(&app, &format!("/api/machines/{m}/{suffix}"), ALICE, body)
                .await
                .0,
            StatusCode::CONFLICT
        );
    }

    // Resume reapplies network condition.
    app.provider.clear_calls();
    act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("apply_network:"))
    );

    // Hibernate -> Force stop discards saved state -> Stopped; hibernating stopped fails.
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);
    assert_eq!(
        post(
            &app,
            &format!("/api/machines/{m}/hibernate"),
            ALICE,
            json!({})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // Reverting a hibernated machine to an existing snapshot succeeds.
    act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "before-hib", "description": "" }),
    )
    .await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots/before-hib/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);

    // Deleting a hibernated machine succeeds cleanly.
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{m}"),
        Some(ALICE),
        Some(json!({ "confirm_name": "hib-box" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(
        wait_job(&app, v["id"].as_str().unwrap()).await.state,
        JobState::Succeeded
    );
    assert!(machine(&app, m).await.is_none());
}

#[tokio::test]
async fn hibernated_frees_running_quota_and_checks_admission_on_resume() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let bob_id = user_id(&app, BOB).await;
    patch_ok(&app, &format!("/api/users/{bob_id}"), ALICE, json!({ "quota": { "max_vcpus": 2, "max_memory_mib": 2048, "max_disk_gib": 60, "max_running": 1 } })).await;

    let m1 = id_of(&create_ready(&app, BOB, "bob-1").await);
    assert_eq!(
        post(&app, "/api/machines", BOB, linux("bob-2")).await.0,
        StatusCode::CONFLICT
    );

    act_ok(
        &app,
        &format!("/api/machines/{m1}/hibernate"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(
        machine(&app, m1).await.unwrap().state,
        MachineState::Hibernated
    );

    let m2 = id_of(&create_ready(&app, BOB, "bob-2").await);
    assert_eq!(
        post(&app, &format!("/api/machines/{m1}/start"), BOB, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );

    act_ok(
        &app,
        &format!("/api/machines/{m2}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    app.probe.set_available(1024);
    assert_eq!(
        post(&app, &format!("/api/machines/{m1}/start"), BOB, json!({}))
            .await
            .0,
        StatusCode::CONFLICT
    );

    app.probe.set_available(48 * 1024);
    act_ok(&app, &format!("/api/machines/{m1}/start"), BOB, json!({})).await;
    assert_eq!(
        machine(&app, m1).await.unwrap().state,
        MachineState::Running
    );
}

#[tokio::test]
async fn idle_hibernate_after_configured_hours() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    let v = patch_ok(
        &app,
        "/api/host/lifecycle",
        ALICE,
        json!({ "idle_stop_hours": 2, "idle_action": "hibernate" }),
    )
    .await;
    assert_eq!(
        v,
        json!({ "expiry_enabled": true, "idle_stop_hours": 2, "idle_action": "hibernate" })
    );
    assert_eq!(
        db::get_setting::<lab_core::IdleAction>(&app.state.db, lifecycle::IDLE_ACTION_KEY)
            .await
            .unwrap(),
        Some(lab_core::IdleAction::Hibernate)
    );
    lifecycle::init(&app.state).await.unwrap();
    assert_eq!(
        app.state.lifecycle.settings().idle_action,
        lab_core::IdleAction::Hibernate
    );

    let m = id_of(&create_ready(&app, ALICE, "idle-hib").await);
    let t = app.state.lifecycle.now();
    let r = lifecycle::sweep(&app.state, t.after(HOUR + 59 * MIN))
        .await
        .unwrap();
    assert!(r.hibernated.is_empty() && r.stopped.is_empty());

    let r = lifecycle::sweep(&app.state, t.after(2 * HOUR + MIN))
        .await
        .unwrap();
    assert_eq!(r.hibernated, vec![m]);
    assert!(r.stopped.is_empty());
    wait_idle(&app, m).await;

    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "hibernated");
    assert_eq!(v["idle_stopped_hours"], 2);

    let audit = audit_for(&app, m).await;
    let hib = audit
        .iter()
        .find(|e| e["action"] == "machine.hibernate")
        .unwrap();
    assert_eq!(hib["user_login"], "system");
    assert_eq!(hib["detail"]["reason"], "idle");
    assert_eq!(hib["detail"]["idle_hours"], 2);

    act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "running");
    assert_eq!(v["idle_stopped_hours"], Value::Null);
}

#[tokio::test]
async fn initial_migration_defaults_idle_action_to_hibernate_and_preserves_admin_stop() {
    let tdb = db::TestDb::create().await.unwrap();
    assert_eq!(
        db::get_setting::<lab_core::IdleAction>(&tdb, lifecycle::IDLE_ACTION_KEY)
            .await
            .unwrap(),
        Some(lab_core::IdleAction::Hibernate)
    );
    db::set_setting_by(
        &tdb,
        lifecycle::IDLE_ACTION_KEY,
        &lab_core::IdleAction::Stop,
        ALICE,
    )
    .await
    .unwrap();
    db::MIGRATOR.run(&*tdb).await.unwrap();
    assert_eq!(
        db::get_setting::<lab_core::IdleAction>(&tdb, lifecycle::IDLE_ACTION_KEY)
            .await
            .unwrap(),
        Some(lab_core::IdleAction::Stop)
    );
}

#[tokio::test]
async fn idle_hibernate_falls_back_to_stop_on_unsupported() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = id_of(&create_ready(&app, ALICE, "tart-idle").await);
    wait_idle(&app, m).await;

    *app.provider.fail_method_error.lock().unwrap() = Some((
        "hibernate".into(),
        lab_core::LabError::unsupported("Hibernating a machine"),
    ));
    backdate(&app, m, 5 * HOUR).await;
    assert_eq!(
        lifecycle::sweep(&app.state, app.state.lifecycle.now())
            .await
            .unwrap()
            .hibernated,
        vec![m]
    );

    let job = wait_machine_job(&app, m, "hibernate").await;
    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "stopped");
    assert_eq!(v["idle_stopped_hours"], 4);
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("stopping it instead")
    );

    let audit = audit_for(&app, m).await;
    assert!(!audit.iter().any(|e| e["action"] == "machine.hibernate"));
    let stop = audit
        .iter()
        .find(|e| e["action"] == "machine.stop")
        .expect("machine.stop audit");
    assert_eq!(stop["user_login"], "system");
    assert_eq!(stop["detail"]["reason"], "idle");
    assert_eq!(stop["detail"]["idle_hours"], 4);
    assert_eq!(stop["detail"]["force"], false);
    assert_eq!(stop["detail"]["fallback_from"], "hibernate");
    assert_eq!(stop["detail"]["fallback_reason"], "unsupported");
}

#[tokio::test]
async fn idle_hibernate_falls_back_to_force_stop_on_capacity_and_hanging_shutdown() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.stop_timeout_secs = 1).await;
    get(&app, "/api/me", ALICE).await;
    let m = id_of(&create_ready(&app, ALICE, "disk-full-idle").await);
    wait_idle(&app, m).await;

    *app.provider.fail_method_error.lock().unwrap() = Some((
        "hibernate".into(),
        lab_core::LabError::Capacity {
            message: "not enough disk space to hibernate 'disk-full-idle'".into(),
            hint: Some("Free space under /var/lib/libvirt/qemu/save.".into()),
        },
    ));
    app.provider.ignore_shutdown.store(true, Ordering::SeqCst);
    backdate(&app, m, 5 * HOUR).await;
    assert_eq!(
        lifecycle::sweep(&app.state, app.state.lifecycle.now())
            .await
            .unwrap()
            .hibernated,
        vec![m]
    );

    let job = wait_machine_job(&app, m, "hibernate").await;
    let v = get_ok(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "stopped");
    assert_eq!(v["idle_stopped_hours"], 4);
    let log_str = get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
        .await
        .to_string();
    assert!(
        log_str.contains("stopping it instead") && log_str.contains("powering it off"),
        "{log_str}"
    );

    let audit = audit_for(&app, m).await;
    assert!(!audit.iter().any(|e| e["action"] == "machine.hibernate"));
    let stop = audit
        .iter()
        .find(|e| e["action"] == "machine.stop")
        .expect("machine.stop audit");
    assert_eq!(stop["user_login"], "system");
    assert_eq!(stop["detail"]["reason"], "idle");
    assert_eq!(stop["detail"]["force"], true);
    assert_eq!(stop["detail"]["fallback_from"], "hibernate");
    assert_eq!(stop["detail"]["fallback_reason"], "capacity");
}

#[tokio::test]
async fn resume_from_hibernation_syncs_guest_clock_and_cold_start_does_not() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let created = create_ready(&app, ALICE, "clock-box").await;
    let m = id_of(&created);
    let backend_ref = created["backend_ref"].as_str().unwrap().to_owned();

    // Cold start from Stopped must NOT call sync_time.
    act_ok(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    app.provider.clear_calls();
    act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("sync_time:"))
    );

    // Resume from Hibernated MUST call sync_time.
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    app.provider.clear_calls();
    let job = act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}"))
    );
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("Synced guest clock")
    );

    // sync_time failure on resume is non-fatal and logged.
    act_ok(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    app.provider.clear_calls();
    *app.provider.fail_method.lock().unwrap() = Some((
        "sync_time".into(),
        "guest agent did not respond in time".into(),
    ));
    let job = act_ok(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}"))
    );
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("Couldn't sync guest clock")
    );

    // Best-effort path when ready_timeout_secs == 0.
    let fast_app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 0).await;
    get(&fast_app, "/api/me", ALICE).await;
    let fast = create_ready(&fast_app, ALICE, "fast-clock").await;
    let fm = id_of(&fast);
    let fast_ref = fast["backend_ref"].as_str().unwrap().to_owned();
    act_ok(
        &fast_app,
        &format!("/api/machines/{fm}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    fast_app.provider.clear_calls();
    act_ok(
        &fast_app,
        &format!("/api/machines/{fm}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert!(
        fast_app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{fast_ref}"))
    );
}

#[tokio::test]
async fn revert_live_snapshot_syncs_guest_clock_and_offline_snapshot_does_not() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let created = create_ready(&app, ALICE, "revert-clock").await;
    let m = id_of(&created);
    let backend_ref = created["backend_ref"].as_str().unwrap().to_owned();

    act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "live-snap", "description": "taken while running" }),
    )
    .await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "cold-snap", "description": "taken while stopped" }),
    )
    .await;

    // Offline revert leaves Stopped and must NOT call sync_time.
    app.provider.clear_calls();
    act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots/cold-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("sync_time:"))
    );

    // Live revert brings Running and MUST call sync_time.
    app.provider.clear_calls();
    let job = act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots/live-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}"))
    );
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("Synced guest clock")
    );

    // sync_time failure on live revert is non-fatal and logged.
    app.provider.clear_calls();
    *app.provider.fail_method.lock().unwrap() = Some((
        "sync_time".into(),
        "guest agent did not respond in time".into(),
    ));
    let job = act_ok(
        &app,
        &format!("/api/machines/{m}/snapshots/live-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}"))
    );
    assert!(
        get_ok(&app, &format!("/api/jobs/{}/log", job.id), ALICE)
            .await
            .to_string()
            .contains("Couldn't sync guest clock after revert")
    );
    *app.provider.fail_method.lock().unwrap() = None;

    // Best-effort path when ready_timeout_secs == 0.
    let fast_app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 0).await;
    get(&fast_app, "/api/me", ALICE).await;
    let fast = create_ready(&fast_app, ALICE, "fast-revert-clock").await;
    let fm = id_of(&fast);
    let fast_ref = fast["backend_ref"].as_str().unwrap().to_owned();
    act_ok(
        &fast_app,
        &format!("/api/machines/{fm}/snapshots"),
        ALICE,
        json!({ "name": "fast-live", "description": "taken while running" }),
    )
    .await;
    fast_app.provider.clear_calls();
    act_ok(
        &fast_app,
        &format!("/api/machines/{fm}/snapshots/fast-live/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert!(
        fast_app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{fast_ref}"))
    );
}
