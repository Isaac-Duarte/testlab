//! Lifecycle automation: expiry ("Deletes itself") and idle auto-stop. The clock is injected: the sweep
//! takes a [`Now`], and idle machines are made by moving their timestamps back, so nothing
//! here sleeps for hours.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lab_core::{JobKind, JobState, MachineState, Ownership};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::*;
use labd::images::FakeImages;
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

async fn patch_lifecycle(app: &TestApp, user: &str, body: Value) -> (StatusCode, Value) {
    call(app, "PATCH", "/api/host/lifecycle", Some(user), Some(body)).await
}

/// A running machine created with `expires_in_days`.
async fn create_expiring(app: &TestApp, user: &str, name: &str, days: Option<u32>) -> Value {
    let mut body = linux(name);
    body["expires_in_days"] = json!(days);
    let (s, v) = post(app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    v["machine"].clone()
}

async fn machine(app: &TestApp, id: Uuid) -> Option<lab_core::Machine> {
    db::get_machine(&app.state.db, id).await.unwrap()
}

fn parse_rfc3339(s: &str) -> time::OffsetDateTime {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap()
}

/// Pretend `id` has had no activity (and labd has been up) for `ago`.
async fn backdate(app: &TestApp, id: Uuid, ago: Duration) {
    // Ensure any just-finished job (e.g. `create_ready`) has committed its post-job
    // `db::touch_machine` write so it cannot race and overwrite our backdated timestamp.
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
            let jobs = db::list_jobs(&app.state.db, Some(id), 10)
                .await
                .expect("list jobs");
            let has_open = jobs
                .iter()
                .any(|j| matches!(j.state, JobState::Queued | JobState::Running));
            if !has_open {
                let Some(m) = db::get_machine(&app.state.db, id)
                    .await
                    .expect("get machine")
                else {
                    return;
                };
                // `JobRunner` calls `db::touch_machine(mid, done.updated_at)` right after writing
                // the job's terminal state; wait until that touch lands so callers like `backdate`
                // never race with it.
                let latest_job_ts = jobs.iter().map(|j| j.updated_at).max();
                if latest_job_ts.is_none_or(|ts| m.last_activity_at >= Some(ts)) {
                    return;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "machine {id} stayed busy or post-job touch did not settle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn audit_for(app: &TestApp, id: Uuid) -> Vec<Value> {
    let (_, v) = get(app, &format!("/api/audit?target_id={id}"), ALICE).await;
    v.as_array().unwrap().clone()
}

/// A job that keeps `id` busy until the returned notify is poked.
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
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    // Idle stop off: this test is about expiry only.
    let (s, _) = patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 0 })).await;
    assert_eq!(s, StatusCode::OK);

    let exp = id_of(&create_expiring(&app, ALICE, "exp", Some(1)).await);
    let later = id_of(&create_expiring(&app, ALICE, "later", Some(3)).await);
    let never = id_of(&create_expiring(&app, ALICE, "never", None).await);
    let busy = id_of(&create_expiring(&app, ALICE, "busy", Some(1)).await);
    let legacy = create_expiring(&app, ALICE, "legacy", Some(1)).await;
    // An imported (pre-existing) VM with a date: never deleted.
    app.provider.add_existing(
        "pre-vm",
        MachineState::Running,
        lab_core::Resources {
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
    // A machine this labd made but can't claim (yet): listed as legacy, so not ours.
    app.provider.set_ownership(
        legacy["backend_ref"].as_str().unwrap(),
        Ownership::Legacy,
        false,
    );
    let legacy = id_of(&legacy);
    let release = hold_busy(&app, busy, alice_id).await;

    let t = app.state.lifecycle.now().after(DAY + MIN);
    let r = lifecycle::sweep(&app.state, t).await.unwrap();
    assert!(r.deleted.is_empty(), "grace period first: {r:?}");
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
    assert!(
        machine(&app, exp).await.is_none(),
        "deleted through the delete job"
    );
    for keep in [later, never, busy, legacy, imported.id] {
        assert!(machine(&app, keep).await.is_some());
    }
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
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

    // Once its job is done, the busy one goes too.
    release.notify_one();
    wait_idle(&app, busy).await;
    let r = lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + 2 * MIN))
        .await
        .unwrap();
    assert_eq!(r.deleted, vec![busy], "{r:?}");
}

#[tokio::test]
async fn expiry_waits_out_clock_jumps_and_fresh_dates() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 0 })).await;
    let m = id_of(&create_expiring(&app, ALICE, "jumpy", Some(1)).await);

    let t0 = app.state.lifecycle.now();
    let r = lifecycle::sweep(&app.state, t0).await.unwrap();
    assert!(!r.clock_jump && r.deleted.is_empty());
    // The wall clock leaps two days in one minute: nothing is deleted, the waits restart.
    let jumped = Now {
        wall: t0.wall + 2 * DAY,
        mono: t0.mono + MIN,
    };
    let r = lifecycle::sweep(&app.state, jumped).await.unwrap();
    assert!(r.clock_jump, "{r:?}");
    assert!(r.deleted.is_empty(), "{r:?}");
    let r = lifecycle::sweep(&app.state, jumped.after(5 * MIN))
        .await
        .unwrap();
    assert!(r.deleted.is_empty(), "still inside the grace period: {r:?}");
    let r = lifecycle::sweep(&app.state, jumped.after(EXPIRY_GRACE + MIN))
        .await
        .unwrap();
    assert_eq!(r.deleted, vec![m], "{r:?}");

    // A date that is already past but was set just now isn't acted on until it's had the
    // grace period, even when the monotonic wait is over.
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
    // (The first pass after a gap in calls reads as a jump; that's fine: it only waits.)
    lifecycle::sweep(&app.state, base).await.unwrap();
    let r = lifecycle::sweep(&app.state, base.after(5 * MIN))
        .await
        .unwrap();
    assert!(r.deleted.is_empty(), "{r:?}");
    let r = lifecycle::sweep(&app.state, base.after(EXPIRY_GRACE + MIN))
        .await
        .unwrap();
    assert_eq!(r.deleted, vec![m2], "{r:?}");
}

#[tokio::test]
async fn expiry_warning_once_per_date() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 0 })).await;
    let m = id_of(&create_expiring(&app, ALICE, "soon", Some(2)).await);
    let t = app.state.lifecycle.now();

    let r = lifecycle::sweep(&app.state, t).await.unwrap();
    assert!(r.warned.is_empty(), "two days away: no warning yet");
    let r = lifecycle::sweep(&app.state, t.after(DAY + MIN))
        .await
        .unwrap();
    assert_eq!(r.warned, vec![m]);
    let r = lifecycle::sweep(&app.state, t.after(DAY + 2 * MIN))
        .await
        .unwrap();
    assert!(r.warned.is_empty(), "only once");
    let warnings: Vec<_> = audit_for(&app, m)
        .await
        .into_iter()
        .filter(|e| e["action"] == "machine.expiry_warning")
        .collect();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["user_login"], "system");
    assert!(warnings[0]["detail"]["expires_at"].is_string());

    // A new date may be warned about again.
    let (s, _) = put(
        &app,
        &format!("/api/machines/{m}/expiry"),
        ALICE,
        json!({ "expires_in_days": 1 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let r = lifecycle::sweep(&app.state, t.after(DAY + 3 * MIN))
        .await
        .unwrap();
    assert_eq!(r.warned, vec![m]);
}

#[tokio::test]
async fn extend_clear_and_keep_running_permissions() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", BOB).await;
    get(&app, "/api/me", CAROL).await;
    let m = id_of(&create_expiring(&app, BOB, "bobs", Some(2)).await);
    // Shared with the team: Carol may use it, but not change its expiry or Keep running.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{m}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let uri = format!("/api/machines/{m}/expiry");

    let (s, v) = put(&app, &uri, CAROL, json!({ "expires_in_days": 30 })).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = put(
        &app,
        &format!("/api/machines/{m}/keep-running"),
        CAROL,
        json!({ "keep_running": true }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    let before = db::now();
    let (s, v) = put(&app, &uri, BOB, json!({ "expires_in_days": 7 })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let at = parse_rfc3339(v["expires_at"].as_str().unwrap());
    let days = (at - before).whole_hours();
    assert!((7 * 24 - 1..=7 * 24).contains(&days), "{days}");
    for bad in [0, 366] {
        let (s, v) = put(&app, &uri, BOB, json!({ "expires_in_days": bad })).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_api_error(&v, "invalid");
    }
    // An admin clears it.
    let (s, v) = put(&app, &uri, ALICE, json!({ "expires_in_days": null })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["expires_at"], Value::Null);

    let (s, v) = put(
        &app,
        &format!("/api/machines/{m}/keep-running"),
        BOB,
        json!({ "keep_running": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["keep_running"], true);
    assert_eq!(v["idle_stop_at"], Value::Null);
    let (s, v) = put(
        &app,
        &format!("/api/machines/{m}/keep-running"),
        ALICE,
        json!({ "keep_running": false }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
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
    assert!(actions.contains(&("machine.expiry", BOB)), "{actions:?}");
    assert!(actions.contains(&("machine.expiry", ALICE)), "{actions:?}");
    assert!(
        actions.contains(&("machine.keep_running", BOB)),
        "{actions:?}"
    );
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
        lab_core::Resources {
            vcpus: 1,
            memory_mib: 1024,
            disk_gib: 10,
        },
    );
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let m = &list[0];
    assert_eq!(m["imported"], true);
    assert_eq!(m["idle_stop_at"], Value::Null, "never idle-stopped either");
    let (s, v) = put(
        &app,
        &format!("/api/machines/{}/expiry", m["id"].as_str().unwrap()),
        ALICE,
        json!({ "expires_in_days": 3 }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test]
async fn settings_switch_and_dry_run() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    let (s, v) = get(&app, "/api/host/lifecycle", BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        json!({ "expiry_enabled": true, "idle_stop_hours": 4, "idle_action": "hibernate" }),
        "defaults"
    );

    let (s, v) = patch_lifecycle(&app, BOB, json!({ "expiry_enabled": false })).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 721 })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = patch_lifecycle(
        &app,
        ALICE,
        json!({ "expiry_enabled": false, "idle_stop_hours": 0 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({ "expiry_enabled": false, "idle_stop_hours": 0, "idle_action": "hibernate" })
    );
    let (_, v) = get(&app, "/api/host/lifecycle", BOB).await;
    assert_eq!(v["expiry_enabled"], false);
    // Kept in the database, so a restarted labd loads it.
    let stored: Option<bool> = db::get_setting(&app.state.db, lifecycle::EXPIRY_KEY)
        .await
        .unwrap();
    assert_eq!(stored, Some(false));
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "host.lifecycle");
    assert_eq!(audit[0]["detail"]["expiry_enabled"]["before"], true);
    assert_eq!(audit[0]["detail"]["expiry_enabled"]["after"], false);
    assert_eq!(audit[0]["detail"]["idle_stop_hours"]["after"], 0);

    // Off: an expired machine is kept (dry run), however long it waits.
    let m = id_of(&create_expiring(&app, ALICE, "kept", Some(1)).await);
    let t = app.state.lifecycle.now().after(DAY + MIN);
    lifecycle::sweep(&app.state, t).await.unwrap();
    let r = lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + MIN))
        .await
        .unwrap();
    assert!(r.deleted.is_empty());
    assert_eq!(r.would_delete, vec![m]);
    assert!(r.warned.is_empty(), "no warning while it's off");
    // On again: deleted on the next pass.
    patch_lifecycle(&app, ALICE, json!({ "expiry_enabled": true })).await;
    let r = lifecycle::sweep(&app.state, t.after(EXPIRY_GRACE + 2 * MIN))
        .await
        .unwrap();
    assert_eq!(r.deleted, vec![m]);
}

#[tokio::test]
async fn idle_stop_after_the_set_hours() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (s, v) = patch_lifecycle(&app, ALICE, json!({ "idle_action": "stop" })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let m = id_of(&create_ready(&app, ALICE, "idler").await);
    let stopped_one = id_of(&create_ready(&app, ALICE, "already-off").await);
    act(
        &app,
        &format!("/api/machines/{stopped_one}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;

    // The countdown is on the machine.
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    let stop_at = parse_rfc3339(v["idle_stop_at"].as_str().unwrap());
    let since = parse_rfc3339(v["last_activity_at"].as_str().unwrap());
    assert_eq!(stop_at - since, time::Duration::hours(4));

    let t = app.state.lifecycle.now();
    let r = lifecycle::sweep(&app.state, t.after(3 * HOUR + 59 * MIN))
        .await
        .unwrap();
    assert!(r.stopped.is_empty(), "{r:?}");
    let r = lifecycle::sweep(&app.state, t.after(4 * HOUR + MIN))
        .await
        .unwrap();
    assert_eq!(r.stopped, vec![m], "{r:?}");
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
    // The machine records why it was stopped until its state changes again; a machine
    // someone stopped doesn't.
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["idle_stopped_hours"], 4, "{v}");
    let (_, v) = get(&app, &format!("/api/machines/{stopped_one}"), ALICE).await;
    assert_eq!(v["idle_stopped_hours"], Value::Null, "{v}");
    act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    wait_idle(&app, m).await;
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "running", "{v}");
    assert_eq!(v["idle_stopped_hours"], Value::Null, "{v}");
    act(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(
        v["idle_stopped_hours"],
        Value::Null,
        "stopped by a person: {v}"
    );

    // Another setting is used as soon as it's saved; 0 = off.
    let m2 = id_of(&create_ready(&app, ALICE, "idler-2").await);
    patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 0 })).await;
    let r = lifecycle::sweep(&app.state, t.after(48 * HOUR))
        .await
        .unwrap();
    assert!(r.stopped.is_empty(), "{r:?}");
    let (_, v) = get(&app, &format!("/api/machines/{m2}"), ALICE).await;
    assert_eq!(v["idle_stop_at"], Value::Null);
    patch_lifecycle(&app, ALICE, json!({ "idle_stop_hours": 1 })).await;
    let r = lifecycle::sweep(&app.state, t.after(48 * HOUR + MIN))
        .await
        .unwrap();
    assert_eq!(r.stopped, vec![m2], "{r:?}");
}

#[tokio::test]
async fn each_idle_signal_keeps_it_running() {
    let app = test_app().await;
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    let m = id_of(&create_ready(&app, ALICE, "watched").await);
    let sweep_now = || async {
        lifecycle::sweep(&app.state, app.state.lifecycle.now())
            .await
            .unwrap()
    };

    // 1. An open console session.
    backdate(&app, m, 5 * HOUR).await;
    let console = app.state.lifecycle.console_opened(m);
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(
        v["idle_stop_at"],
        Value::Null,
        "no countdown while a console is open"
    );
    assert!(sweep_now().await.hibernated.is_empty());
    drop(console);

    // 2. A running job.
    let release = hold_busy(&app, m, alice_id).await;
    assert!(sweep_now().await.hibernated.is_empty());
    release.notify_one();
    wait_idle(&app, m).await;
    // ...and its end counts as activity.
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    let last = parse_rfc3339(v["last_activity_at"].as_str().unwrap());
    assert!(db::now() - last < time::Duration::minutes(1));
    assert!(sweep_now().await.hibernated.is_empty());

    // 3. An API action on it (here: editing its notes).
    backdate(&app, m, 5 * HOUR).await;
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{m}"),
        Some(ALICE),
        Some(json!({ "notes": "busy" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(sweep_now().await.hibernated.is_empty());
    // A failed or read-only request isn't activity.
    backdate(&app, m, 5 * HOUR).await;
    get(&app, &format!("/api/machines/{m}"), ALICE).await;
    let (s, _) = post(&app, &format!("/api/machines/{m}/reboot"), BOB, json!({})).await;
    assert_ne!(s, StatusCode::ACCEPTED);

    // 4. Keep running.
    db::set_keep_running(&app.state.db, m, true).await.unwrap();
    assert!(sweep_now().await.hibernated.is_empty());
    db::set_keep_running(&app.state.db, m, false).await.unwrap();

    // 5. Not ours (a legacy VM this labd can't claim, say): never touched.
    let backend_ref = machine(&app, m).await.unwrap().backend_ref;
    app.provider
        .set_ownership(&backend_ref, Ownership::Legacy, false);
    assert!(sweep_now().await.hibernated.is_empty());
    app.provider
        .set_ownership(&backend_ref, Ownership::Ours, false);

    // With none of them, it hibernates (the default idle action).
    assert_eq!(sweep_now().await.hibernated, vec![m]);
}

#[tokio::test]
async fn idle_stop_powers_off_when_shutdown_hangs() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.stop_timeout_secs = 1).await;
    get(&app, "/api/me", ALICE).await;
    let (s, v) = patch_lifecycle(&app, ALICE, json!({ "idle_action": "stop" })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let m = id_of(&create_ready(&app, ALICE, "stubborn").await);
    wait_idle(&app, m).await;
    app.provider.ignore_shutdown.store(true, Ordering::SeqCst);
    backdate(&app, m, 5 * HOUR).await;
    let r = lifecycle::sweep(&app.state, app.state.lifecycle.now())
        .await
        .unwrap();
    assert_eq!(r.stopped, vec![m]);
    let (_, jobs) = get(&app, &format!("/api/jobs?machine_id={m}"), ALICE).await;
    let stop_job_id = jobs
        .as_array()
        .expect("jobs array")
        .iter()
        .find(|j| j["kind"] == "stop_machine")
        .and_then(|j| j["id"].as_str())
        .unwrap_or_else(|| panic!("expected stop job in {jobs}"));
    let job = wait_job(&app, stop_job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);
    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(log.to_string().contains("powering it off"), "{log}");
}

#[tokio::test]
async fn restart_does_not_stop_everything_at_once() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let a = id_of(&create_ready(&app, ALICE, "old-a").await);
    let b = id_of(&create_ready(&app, ALICE, "old-b").await);
    // Both last used ten hours ago, but this labd (a fresh start) has only just come up.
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
    assert!(
        r.hibernated.is_empty() && r.stopped.is_empty(),
        "idle time starts at labd's start: {r:?}"
    );
    let (_, v) = get(&app, &format!("/api/machines/{a}"), ALICE).await;
    let at = parse_rfc3339(v["idle_stop_at"].as_str().unwrap());
    assert_eq!(
        at,
        app.state.lifecycle.idle_floor() + time::Duration::hours(4)
    );
    let r = lifecycle::sweep(&app.state, t.after(4 * HOUR + MIN))
        .await
        .unwrap();
    let mut hibernated = r.hibernated;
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
    let busy_id = id_of(&busy);
    let quiet_id = id_of(&quiet);
    let busy_ref = busy["backend_ref"].as_str().unwrap().to_owned();
    let quiet_ref = quiet["backend_ref"].as_str().unwrap().to_owned();

    let t0 = app.state.lifecycle.now();
    // Initial baseline at t0 (2 vCPUs, 2048 MiB total).
    app.provider.set_domain_sample(
        &busy_ref,
        lab_core::DomainSample {
            cpu_time_ns: 1_000_000_000,
            vcpus: 2,
            memory_used_mib: Some(1024),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    app.provider.set_domain_sample(
        &quiet_ref,
        lab_core::DomainSample {
            cpu_time_ns: 1_000_000_000,
            vcpus: 2,
            memory_used_mib: Some(512),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    let r = lifecycle::sweep(&app.state, t0).await.unwrap();
    assert!(r.hibernated.is_empty(), "{r:?}");

    // 3 hours later: busy-vm runs at 25% average across 2 vCPUs (= 0.5 cores * 3h),
    // quiet-vm runs at 1% average (< 5% threshold).
    let t1 = t0.after(3 * HOUR);
    let three_h_ns = (3 * HOUR).as_nanos() as u64;
    // 25% across 2 vCPUs => delta_cpu = 0.25 * 2 * three_h_ns
    let busy_cpu_1 = 1_000_000_000 + three_h_ns / 2;
    // 1% across 2 vCPUs => delta_cpu = 0.01 * 2 * three_h_ns
    let quiet_cpu_1 = 1_000_000_000 + three_h_ns / 50;
    app.provider.set_domain_sample(
        &busy_ref,
        lab_core::DomainSample {
            cpu_time_ns: busy_cpu_1,
            vcpus: 2,
            memory_used_mib: Some(1536),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    app.provider.set_domain_sample(
        &quiet_ref,
        lab_core::DomainSample {
            cpu_time_ns: quiet_cpu_1,
            vcpus: 2,
            memory_used_mib: Some(512),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    let r = lifecycle::sweep(&app.state, t1).await.unwrap();
    assert!(r.hibernated.is_empty(), "{r:?}");

    // busy-vm's idle_stop_at was pushed forward to t1 + 4h; quiet-vm's was not.
    let (_, busy_json) = get(&app, &format!("/api/machines/{busy_id}"), ALICE).await;
    let busy_stop_at = parse_rfc3339(busy_json["idle_stop_at"].as_str().unwrap());
    assert_eq!(busy_stop_at, t1.wall + time::Duration::hours(4));

    // At t0 + 4h 1m: both are quiet over the last 1h 1m, so quiet-vm hibernates while busy-vm
    // still has ~3h left from t1!
    let t2 = t0.after(4 * HOUR + MIN);
    app.provider.set_domain_sample(
        &busy_ref,
        lab_core::DomainSample {
            cpu_time_ns: busy_cpu_1,
            vcpus: 2,
            memory_used_mib: Some(1024),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    app.provider.set_domain_sample(
        &quiet_ref,
        lab_core::DomainSample {
            cpu_time_ns: quiet_cpu_1,
            vcpus: 2,
            memory_used_mib: Some(512),
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    let r = lifecycle::sweep(&app.state, t2).await.unwrap();
    assert_eq!(r.hibernated, vec![quiet_id], "{r:?}");
    wait_idle(&app, quiet_id).await;
    assert_eq!(
        machine(&app, busy_id).await.unwrap().state,
        MachineState::Running
    );

    // Once busy-vm stays quiet for 4 hours past t1, it hibernates too.
    let t3 = t1.after(4 * HOUR + MIN);
    let r = lifecycle::sweep(&app.state, t3).await.unwrap();
    assert_eq!(r.hibernated, vec![busy_id], "{r:?}");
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
    let running_id = id_of(&running);
    let stopped_id = id_of(&stopped);
    let running_ref = running["backend_ref"].as_str().unwrap().to_owned();
    let stopped_ref = stopped["backend_ref"].as_str().unwrap().to_owned();

    act(
        &app,
        &format!("/api/machines/{stopped_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;

    // Before sampling, stats is omitted from JSON.
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    for m in list.as_array().unwrap() {
        assert!(m.get("stats").is_none(), "no stats yet: {m}");
    }

    let t0 = app.state.lifecycle.now();
    app.provider.set_domain_sample(
        &running_ref,
        lab_core::DomainSample {
            cpu_time_ns: 10_000_000_000,
            vcpus: 2,
            memory_used_mib: Some(1500),
            memory_total_mib: 4096,
            disk_used_bytes: None,
        },
    );
    app.provider.set_domain_sample(
        &stopped_ref,
        lab_core::DomainSample {
            cpu_time_ns: 10_000_000_000,
            vcpus: 2,
            memory_used_mib: Some(500),
            memory_total_mib: 4096,
            disk_used_bytes: None,
        },
    );
    lifecycle::sample_stats(&app.state, t0).await.unwrap();

    // 15s later: 15s CPU across 2 vCPUs = 50.0%
    let t1 = t0.after(Duration::from_secs(15));
    app.provider.set_domain_sample(
        &running_ref,
        lab_core::DomainSample {
            cpu_time_ns: 25_000_000_000,
            vcpus: 2,
            memory_used_mib: Some(2048),
            memory_total_mib: 4096,
            disk_used_bytes: None,
        },
    );
    lifecycle::sample_stats(&app.state, t1).await.unwrap();

    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let items = list.as_array().unwrap();
    let run_item = items
        .iter()
        .find(|m| m["id"] == running_id.to_string())
        .unwrap();
    let stop_item = items
        .iter()
        .find(|m| m["id"] == stopped_id.to_string())
        .unwrap();
    let cpu = run_item["stats"]["cpu_pct"].as_f64().unwrap();
    assert!((cpu - 50.0).abs() < 1e-3, "{run_item}");
    assert_eq!(run_item["stats"]["memory_used_mib"], 2048);
    assert_eq!(run_item["stats"]["memory_total_mib"], 4096);
    assert!(stop_item.get("stats").is_none(), "{stop_item}");

    // Stopping the running machine clears its cached stats and omits stats from API.
    act(
        &app,
        &format!("/api/machines/{running_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    let (_, after_stop) = get(&app, &format!("/api/machines/{running_id}"), ALICE).await;
    assert!(after_stop.get("stats").is_none(), "{after_stop}");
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
    app.provider.set_domain_sample(
        &backend_ref,
        lab_core::DomainSample {
            cpu_time_ns: 50_000_000_000,
            vcpus: 2,
            memory_used_mib: None,
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    lifecycle::sweep(&app.state, t0).await.unwrap();

    // 1 minute later, counter went backwards (VM rebooted).
    let t1 = t0.after(MIN);
    app.provider.set_domain_sample(
        &backend_ref,
        lab_core::DomainSample {
            cpu_time_ns: 1_000_000_000,
            vcpus: 2,
            memory_used_mib: None,
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
    lifecycle::sweep(&app.state, t1).await.unwrap();
    // Reboot reset did NOT falsely record guest activity or produce a bogus CPU%.
    assert!(app.state.lifecycle.guest_activity_at(id).is_none());
    assert!(app.state.lifecycle.stats_for(id).is_none());

    // Next sample 1 minute later with 20% CPU across 2 vCPUs (= 24s CPU time in 60s):
    // baseline was reset cleanly so CPU% is accurate and guest activity is recorded.
    let t2 = t1.after(MIN);
    app.provider.set_domain_sample(
        &backend_ref,
        lab_core::DomainSample {
            cpu_time_ns: 25_000_000_000,
            vcpus: 2,
            memory_used_mib: None,
            memory_total_mib: 2048,
            disk_used_bytes: None,
        },
    );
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

    // Non-owner cannot hibernate an unshared machine.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // Sharing lets BOB hibernate it (same RBAC as stop).
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{m}"),
        Some(ALICE),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Set a non-normal network condition so we can verify resume reapplies it.
    let (s, _) = put(
        &app,
        &format!("/api/machines/{m}/network"),
        ALICE,
        json!({ "mode": "offline" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Hibernate running machine.
    let job = act(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(job.kind, lab_core::JobKind::Hibernate);
    assert_eq!(job.state, JobState::Succeeded);
    let rec = machine(&app, m).await.unwrap();
    assert_eq!(rec.state, MachineState::Hibernated);
    assert!(rec.ip_address.is_none());

    // Audit log recorded machine.hibernate by BOB.
    let audit = audit_for(&app, m).await;
    assert!(
        audit
            .iter()
            .any(|e| e["action"] == "machine.hibernate" && e["user_login"] == BOB),
        "{audit:?}"
    );

    // Idempotent when already hibernated.
    let job = act(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(
        machine(&app, m).await.unwrap().state,
        MachineState::Hibernated
    );

    // Graceful stop (force: false) refuses hibernated machine with clear hint.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": false }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Snapshot creation and resize are refused while hibernated.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "while-hib", "description": "" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{m}/resize"),
        ALICE,
        json!({ "vcpus": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Resume via Start restores Running state and reapplies network condition.
    app.provider.clear_calls();
    let job = act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    let calls = app.provider.calls();
    assert!(
        calls.iter().any(|c| c.starts_with("apply_network:")),
        "expected network condition reapply on resume: {calls:?}"
    );

    // Hibernate again, then Force stop discards saved state -> Stopped.
    act(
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

    let job = act(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);

    // Hibernating a stopped machine is rejected with 409 Conflict.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Reverting a hibernated machine to an existing snapshot succeeds.
    act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    let job = act(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "before-hib", "description": "" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    act(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    let job = act(
        &app,
        &format!("/api/machines/{m}/snapshots/before-hib/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);

    // Deleting a hibernated machine succeeds cleanly.
    act(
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
    let job = wait_job(&app, v["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert!(machine(&app, m).await.is_none());
}

#[tokio::test]
async fn hibernated_frees_running_quota_and_checks_admission_on_resume() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (_, bob) = get(&app, "/api/me", BOB).await;
    let bob_id = bob["id"].as_str().unwrap();

    // Give BOB quota for 1 running machine (2 vCPUs, 2 GiB RAM) and 60 GiB disk.
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/users/{bob_id}"),
        Some(ALICE),
        Some(json!({
            "quota": {
                "max_vcpus": 2,
                "max_memory_mib": 2048,
                "max_disk_gib": 60,
                "max_running": 1
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // BOB creates first small Linux VM (2 vCPU, 2 GiB RAM, 24 GiB disk).
    let m1 = id_of(&create_ready(&app, BOB, "bob-1").await);

    // Second VM fails running quota while bob-1 is running.
    let (s, v) = post(
        &app,
        "/api/machines",
        BOB,
        json!({
            "name": "bob-2",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Hibernate bob-1: frees running quota (vCPU, RAM, max_running), keeps 24 GiB disk quota.
    act(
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

    // Now bob-2 fits! (Total disk = 48 <= 60 GiB, running = 1 <= 1).
    let m2 = id_of(&create_ready(&app, BOB, "bob-2").await);

    // Resuming bob-1 while bob-2 is running fails running quota.
    let (s, v) = post(&app, &format!("/api/machines/{m1}/start"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Stop bob-2, but drop host available RAM so host admission blocks resuming bob-1.
    act(
        &app,
        &format!("/api/machines/{m2}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    app.probe.set_available(1024);
    let (s, v) = post(&app, &format!("/api/machines/{m1}/start"), BOB, json!({})).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Restore host RAM: bob-1 resumes cleanly.
    app.probe.set_available(48 * 1024);
    let job = act(&app, &format!("/api/machines/{m1}/start"), BOB, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(
        machine(&app, m1).await.unwrap().state,
        MachineState::Running
    );
}

#[tokio::test]
async fn idle_hibernate_after_configured_hours() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;

    // Switch idle_action to hibernate and verify persistence + audit + reload.
    let (s, v) = patch_lifecycle(
        &app,
        ALICE,
        json!({ "idle_stop_hours": 2, "idle_action": "hibernate" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({ "expiry_enabled": true, "idle_stop_hours": 2, "idle_action": "hibernate" })
    );
    let stored: Option<lab_core::IdleAction> =
        db::get_setting(&app.state.db, lifecycle::IDLE_ACTION_KEY)
            .await
            .unwrap();
    assert_eq!(stored, Some(lab_core::IdleAction::Hibernate));
    lifecycle::init(&app.state).await.unwrap();
    assert_eq!(
        app.state.lifecycle.settings().idle_action,
        lab_core::IdleAction::Hibernate
    );

    let m = id_of(&create_ready(&app, ALICE, "idle-hib").await);
    let t = app.state.lifecycle.now();

    // Still active before 2 hours.
    let r = lifecycle::sweep(&app.state, t.after(HOUR + 59 * MIN))
        .await
        .unwrap();
    assert!(r.hibernated.is_empty(), "{r:?}");
    assert!(r.stopped.is_empty(), "{r:?}");

    // Past 2 hours: sweep hibernates it instead of stopping it.
    let r = lifecycle::sweep(&app.state, t.after(2 * HOUR + MIN))
        .await
        .unwrap();
    assert_eq!(r.hibernated, vec![m], "{r:?}");
    assert!(r.stopped.is_empty(), "{r:?}");
    wait_idle(&app, m).await;

    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "hibernated", "{v}");
    assert_eq!(v["idle_stopped_hours"], 2, "{v}");

    // System audit log recorded machine.hibernate with reason = idle.
    let audit = audit_for(&app, m).await;
    let hib = audit
        .iter()
        .find(|e| e["action"] == "machine.hibernate")
        .unwrap();
    assert_eq!(hib["user_login"], "system");
    assert_eq!(hib["detail"]["reason"], "idle");
    assert_eq!(hib["detail"]["idle_hours"], 2);

    // Resuming clears idle_stopped_hours.
    act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "running", "{v}");
    assert_eq!(v["idle_stopped_hours"], Value::Null, "{v}");
}

#[tokio::test]
async fn initial_migration_defaults_idle_action_to_hibernate_and_preserves_admin_stop() {
    let tdb = db::TestDb::create().await.unwrap();
    let initial: Option<lab_core::IdleAction> = db::get_setting(&tdb, lifecycle::IDLE_ACTION_KEY)
        .await
        .unwrap();
    assert_eq!(initial, Some(lab_core::IdleAction::Hibernate));

    // Re-running migrations preserves explicit admin choice of Stop.
    db::set_setting_by(
        &tdb,
        lifecycle::IDLE_ACTION_KEY,
        &lab_core::IdleAction::Stop,
        ALICE,
    )
    .await
    .unwrap();
    db::MIGRATOR.run(&*tdb).await.unwrap();
    let after: Option<lab_core::IdleAction> = db::get_setting(&tdb, lifecycle::IDLE_ACTION_KEY)
        .await
        .unwrap();
    assert_eq!(after, Some(lab_core::IdleAction::Stop));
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
    let r = lifecycle::sweep(&app.state, app.state.lifecycle.now())
        .await
        .unwrap();
    assert_eq!(r.hibernated, vec![m], "{r:?}");

    let (_, jobs) = get(&app, &format!("/api/jobs?machine_id={m}"), ALICE).await;
    let hib_job_id = jobs
        .as_array()
        .expect("jobs array")
        .iter()
        .find(|j| j["kind"] == "hibernate")
        .and_then(|j| j["id"].as_str())
        .unwrap_or_else(|| panic!("expected hibernate job in {jobs}"));
    let job = wait_job(&app, hib_job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "stopped", "{v}");
    assert_eq!(v["idle_stopped_hours"], 4, "{v}");

    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(
        log.to_string().contains("stopping it instead"),
        "expected fallback note in job log: {log}"
    );

    let audit = audit_for(&app, m).await;
    assert!(
        !audit.iter().any(|e| e["action"] == "machine.hibernate"),
        "must not record machine.hibernate when it fell back to stop: {audit:?}"
    );
    let stop = audit
        .iter()
        .find(|e| e["action"] == "machine.stop")
        .expect("expected machine.stop audit entry");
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
    let r = lifecycle::sweep(&app.state, app.state.lifecycle.now())
        .await
        .unwrap();
    assert_eq!(r.hibernated, vec![m], "{r:?}");

    let (_, jobs) = get(&app, &format!("/api/jobs?machine_id={m}"), ALICE).await;
    let hib_job_id = jobs
        .as_array()
        .expect("jobs array")
        .iter()
        .find(|j| j["kind"] == "hibernate")
        .and_then(|j| j["id"].as_str())
        .unwrap_or_else(|| panic!("expected hibernate job in {jobs}"));
    let job = wait_job(&app, hib_job_id).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let (_, v) = get(&app, &format!("/api/machines/{m}"), ALICE).await;
    assert_eq!(v["state"], "stopped", "{v}");
    assert_eq!(v["idle_stopped_hours"], 4, "{v}");

    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    let log_str = log.to_string();
    assert!(log_str.contains("stopping it instead"), "{log_str}");
    assert!(log_str.contains("powering it off"), "{log_str}");

    let audit = audit_for(&app, m).await;
    assert!(!audit.iter().any(|e| e["action"] == "machine.hibernate"));
    let stop = audit
        .iter()
        .find(|e| e["action"] == "machine.stop")
        .expect("expected machine.stop audit entry");
    assert_eq!(stop["user_login"], "system");
    assert_eq!(stop["detail"]["reason"], "idle");
    assert_eq!(stop["detail"]["force"], true);
    assert_eq!(stop["detail"]["fallback_from"], "hibernate");
    assert_eq!(stop["detail"]["fallback_reason"], "capacity");
}

#[tokio::test]
async fn resume_from_hibernation_syncs_guest_clock_and_cold_start_does_not() {
    // 1. Standard path (ready_timeout_secs > 0, waits for guest agent).
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let created = create_ready(&app, ALICE, "clock-box").await;
    let m = id_of(&created);
    let backend_ref = created["backend_ref"].as_str().unwrap().to_owned();

    // Cold start from Stopped must NOT call sync_time.
    act(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    app.provider.clear_calls();
    let job = act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("sync_time:")),
        "cold start must not call sync_time: {:?}",
        app.provider.calls()
    );

    // Resume from Hibernated MUST call sync_time.
    act(
        &app,
        &format!("/api/machines/{m}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    app.provider.clear_calls();
    let job = act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}")),
        "resume must call sync_time: {:?}",
        app.provider.calls()
    );
    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(log.to_string().contains("Synced guest clock"), "{log}");

    // If sync_time fails on resume, the start job still succeeds (non-fatal) and logs it.
    act(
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
    let job = act(&app, &format!("/api/machines/{m}/start"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}")),
        "resume must attempt sync_time: {:?}",
        app.provider.calls()
    );
    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(
        log.to_string().contains("Couldn't sync guest clock"),
        "{log}"
    );

    // 2. Best-effort path when ready_timeout_secs == 0.
    let fast_app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 0).await;
    get(&fast_app, "/api/me", ALICE).await;
    let fast = create_ready(&fast_app, ALICE, "fast-clock").await;
    let fm = id_of(&fast);
    let fast_ref = fast["backend_ref"].as_str().unwrap().to_owned();
    act(
        &fast_app,
        &format!("/api/machines/{fm}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    fast_app.provider.clear_calls();
    let job = act(
        &fast_app,
        &format!("/api/machines/{fm}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        fast_app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{fast_ref}")),
        "best-effort resume with ready_timeout_secs=0 must call sync_time: {:?}",
        fast_app.provider.calls()
    );
}

#[tokio::test]
async fn revert_live_snapshot_syncs_guest_clock_and_offline_snapshot_does_not() {
    // 1. Standard path (ready_timeout_secs > 0, waits briefly for guest agent).
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let created = create_ready(&app, ALICE, "revert-clock").await;
    let m = id_of(&created);
    let backend_ref = created["backend_ref"].as_str().unwrap().to_owned();

    // Take a live snapshot while Running.
    let live_snap = act(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "live-snap", "description": "taken while running" }),
    )
    .await;
    assert_eq!(live_snap.state, JobState::Succeeded, "{live_snap:?}");

    // Stop the VM and take an offline snapshot while Stopped.
    let stop = act(
        &app,
        &format!("/api/machines/{m}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop.state, JobState::Succeeded, "{stop:?}");
    let cold_snap = act(
        &app,
        &format!("/api/machines/{m}/snapshots"),
        ALICE,
        json!({ "name": "cold-snap", "description": "taken while stopped" }),
    )
    .await;
    assert_eq!(cold_snap.state, JobState::Succeeded, "{cold_snap:?}");

    // Reverting the offline snapshot leaves the VM Stopped and must NOT call sync_time.
    app.provider.clear_calls();
    let job = act(
        &app,
        &format!("/api/machines/{m}/snapshots/cold-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Stopped);
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("sync_time:")),
        "reverting a Stopped snapshot must not call sync_time: {:?}",
        app.provider.calls()
    );

    // Reverting the live snapshot brings the VM Running and MUST call sync_time.
    app.provider.clear_calls();
    let job = act(
        &app,
        &format!("/api/machines/{m}/snapshots/live-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}")),
        "reverting a Running snapshot must call sync_time: {:?}",
        app.provider.calls()
    );
    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(log.to_string().contains("Synced guest clock"), "{log}");

    // If sync_time fails on live revert, the revert job still succeeds (non-fatal) and logs it.
    app.provider.clear_calls();
    *app.provider.fail_method.lock().unwrap() = Some((
        "sync_time".into(),
        "guest agent did not respond in time".into(),
    ));
    let job = act(
        &app,
        &format!("/api/machines/{m}/snapshots/live-snap/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(machine(&app, m).await.unwrap().state, MachineState::Running);
    assert!(
        app.provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{backend_ref}")),
        "live revert must attempt sync_time: {:?}",
        app.provider.calls()
    );
    let (_, log) = get(&app, &format!("/api/jobs/{}/log", job.id), ALICE).await;
    assert!(
        log.to_string()
            .contains("Couldn't sync guest clock after revert"),
        "{log}"
    );
    *app.provider.fail_method.lock().unwrap() = None;

    // 2. Best-effort path when ready_timeout_secs == 0.
    let fast_app = test_app_custom(Arc::new(FakeImages), |c| c.ready_timeout_secs = 0).await;
    get(&fast_app, "/api/me", ALICE).await;
    let fast = create_ready(&fast_app, ALICE, "fast-revert-clock").await;
    let fm = id_of(&fast);
    let fast_ref = fast["backend_ref"].as_str().unwrap().to_owned();
    let snap = act(
        &fast_app,
        &format!("/api/machines/{fm}/snapshots"),
        ALICE,
        json!({ "name": "fast-live", "description": "taken while running" }),
    )
    .await;
    assert_eq!(snap.state, JobState::Succeeded, "{snap:?}");
    fast_app.provider.clear_calls();
    let job = act(
        &fast_app,
        &format!("/api/machines/{fm}/snapshots/fast-live/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        fast_app
            .provider
            .calls()
            .iter()
            .any(|c| c == &format!("sync_time:{fast_ref}")),
        "best-effort live revert with ready_timeout_secs=0 must call sync_time: {:?}",
        fast_app.provider.calls()
    );
}
