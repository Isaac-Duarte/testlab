//! Job submission cancel-safety and SQLite write-lock contention regression tests.

use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Instant;

use lab_core::JobKind;
use sqlx::{Connection, Executor, PgConnection};

use super::*;

async fn alice_id(app: &TestApp) -> Uuid {
    let (_, me) = get(app, "/api/me", ALICE).await;
    me["id"].as_str().unwrap().parse().unwrap()
}

/// Another connection holding an `ACCESS EXCLUSIVE` lock on `jobs` and `settings` until
/// [`WriteLock::release`]: simulates severe lock contention on PostgreSQL.
struct WriteLock(PgConnection);

impl WriteLock {
    async fn take(app: &TestApp) -> Self {
        let opts = db::connect_options(&app.state.config.database_url).unwrap();
        let mut conn = PgConnection::connect_with(&opts).await.unwrap();
        conn.execute("BEGIN").await.unwrap();
        conn.execute("LOCK TABLE jobs, settings IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        Self(conn)
    }

    async fn release(mut self) {
        self.0.execute("COMMIT").await.unwrap();
        self.0.close().await.unwrap();
    }
}

/// Wait until nothing is active on `machine` any more; then every job on it must have
/// finished (none left queued or running). Panics if the machine stays busy.
async fn settle(app: &TestApp, machine: Uuid) -> Vec<Job> {
    let start = Instant::now();
    while app.state.jobs.machine_busy(machine) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the machine is still busy: a job was left half-submitted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The runner frees the machine just before it records the final state (so a client
    // that sees "succeeded" can act at once): give that last write a moment, within the
    // same limit, before calling a job abandoned.
    loop {
        let jobs = db::list_jobs(&app.state.db, Some(machine), 50)
            .await
            .unwrap();
        let open = jobs
            .iter()
            .find(|j| matches!(j.state, JobState::Queued | JobState::Running));
        match open {
            None => return jobs,
            Some(j) => assert!(
                start.elapsed() < Duration::from_secs(10),
                "a job was left {:?} with nothing working on it: {j:?}",
                j.state
            ),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn counting_work(
    runs: &Arc<AtomicUsize>,
) -> impl FnOnce(
    crate::jobs::JobCtx,
) -> std::pin::Pin<Box<dyn Future<Output = lab_core::LabResult<()>> + Send>>
+ Send
+ 'static {
    let runs = runs.clone();
    move |ctx| {
        Box::pin(async move {
            ctx.update("Working", Some(0.5)).await?;
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

// ---------- 1. a dropped submit never strands a job (the production incident) ----------

/// Production: deleting an archived machine while the database was slow. `INSERT INTO jobs`
/// took 24 s; the client gave up first, axum dropped the handler mid-insert, the insert
/// still landed (SQLite runs it on its own thread), and nothing ever spawned the job: the
/// row stayed queued, with no log line, and the machine was busy until labd restarted.
#[tokio::test]
async fn submit_dropped_during_a_slow_insert_still_runs_the_job() {
    let app = test_app().await;
    let user = alice_id(&app).await;
    let machine = Uuid::new_v4();
    let runs = Arc::new(AtomicUsize::new(0));

    let lock = WriteLock::take(&app).await;
    let submit = app.state.jobs.submit(
        JobKind::DeleteMachine,
        Some(machine),
        user,
        "Waiting to delete it",
        counting_work(&runs),
    );
    // The client gives up while the INSERT waits for the lock.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), submit)
            .await
            .is_err()
    );
    lock.release().await;

    let jobs = settle(&app, machine).await;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].state, JobState::Succeeded, "{jobs:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let log = db::job_log(&app.state.db, jobs[0].id, 50).await.unwrap();
    assert_eq!(log.first().unwrap().message, "Waiting to delete it");
}

/// The same, dropping the submit after each of its first polls: whichever await it is
/// dropped at, the job either never existed or ran, and the machine is free afterwards.
#[tokio::test]
async fn submit_dropped_at_any_await_leaves_nothing_behind() {
    let app = test_app().await;
    let user = alice_id(&app).await;
    for polls in 1..=8 {
        let machine = Uuid::new_v4();
        let runs = Arc::new(AtomicUsize::new(0));
        {
            let submit = app.state.jobs.submit(
                JobKind::StopMachine,
                Some(machine),
                user,
                "Waiting to stop it",
                counting_work(&runs),
            );
            let mut submit = std::pin::pin!(submit);
            for _ in 0..polls {
                let done = poll_fn(|cx| Poll::Ready(submit.as_mut().poll(cx).is_ready())).await;
                if done {
                    break;
                }
                // Let the statement in flight finish, so the next poll moves on to the
                // next await.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Dropped here.
        }
        let jobs = settle(&app, machine).await;
        for j in &jobs {
            assert_eq!(j.state, JobState::Succeeded, "after {polls} polls: {j:?}");
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            jobs.len(),
            "after {polls} polls"
        );
    }
}

/// The HTTP path: a DELETE whose client goes away while the database is slow still
/// deletes the machine and writes its audit entry (the handler runs to completion).
#[tokio::test]
async fn delete_request_dropped_by_its_client_still_finishes() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "gone-soon").await;
    let id: Uuid = m["id"].as_str().unwrap().parse().unwrap();

    let uri = format!("/api/machines/{id}");
    let lock = WriteLock::take(&app).await;
    let req = call(
        &app,
        "DELETE",
        &uri,
        Some(ALICE),
        Some(json!({ "confirm_name": "gone-soon" })),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), req)
            .await
            .is_err()
    );
    lock.release().await;

    let jobs = settle(&app, id).await;
    assert!(
        jobs.iter()
            .any(|j| j.kind == JobKind::DeleteMachine && j.state == JobState::Succeeded),
        "{jobs:?}"
    );
    assert!(db::get_machine(&app.state.db, id).await.unwrap().is_none());
    // The audit entry comes after the submit in the handler: written too.
    let start = Instant::now();
    loop {
        let audit = db::list_audit(&app.state.db, Some(&id.to_string()), 20)
            .await
            .unwrap();
        if audit.iter().any(|a| a.action == "machine.delete") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "no machine.delete audit entry: {audit:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------- 2. the escape hatch: a job nothing works on is failed and freed ----------

#[tokio::test]
async fn orphaned_job_is_failed_and_its_machine_freed() {
    let app = test_app().await;
    let user = alice_id(&app).await;
    let machine = Uuid::new_v4();
    let job = app
        .state
        .jobs
        .submit(
            JobKind::RebootMachine,
            Some(machine),
            user,
            "Waiting to reboot it",
            |_ctx| async move { panic!("a bug in a job") },
        )
        .await
        .unwrap();
    // The panic ends the job's task without freeing the machine.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(app.state.jobs.machine_busy(machine));
    // Nothing else is reaped meanwhile.
    let freed = app.state.jobs.reap_orphans().await;
    assert_eq!(freed, vec![job.id]);
    assert!(!app.state.jobs.machine_busy(machine));
    let j = db::get_job(&app.state.db, job.id).await.unwrap().unwrap();
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    assert_eq!(j.error.unwrap().code, "interrupted");
    let log = db::job_log(&app.state.db, job.id, 50).await.unwrap();
    assert_eq!(log.last().unwrap().message, "Failed: stopped unexpectedly");
    // A healthy running job is never reaped.
    let slow = app
        .state
        .jobs
        .submit(
            JobKind::StopMachine,
            Some(machine),
            user,
            "Slow",
            |_ctx| async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(())
            },
        )
        .await
        .unwrap();
    assert!(app.state.jobs.reap_orphans().await.is_empty());
    let j = wait_job(&app, &slow.id.to_string()).await;
    assert_eq!(j.state, JobState::Succeeded);
}

// ---------- 3. PostgreSQL runtime check ----------

#[tokio::test]
async fn database_runs_on_postgres_17_with_consolidated_schema() {
    let app = test_app().await;
    let db = &app.state.db;
    let version_num: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(
        version_num >= 170_000,
        "expected PostgreSQL 17+, got server_version_num={version_num}"
    );
    let node_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE id = 'local')")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(node_exists, "local node row must be seeded");
}

/// Production: a `CreateMachine` job failed with "database is locked" because another write
/// held the lock (in a slow fsync) for more than the 5 s busy timeout. Now it waits.
#[tokio::test]
async fn a_job_waits_out_a_slow_writer_instead_of_failing() {
    let app = test_app().await;
    let user = alice_id(&app).await;
    let job = app
        .state
        .jobs
        .submit(
            JobKind::CreateMachine,
            None,
            user,
            "Waiting",
            |ctx| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                ctx.update("Creating it", Some(0.5)).await
            },
        )
        .await
        .unwrap();
    let lock = WriteLock::take(&app).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    lock.release().await;
    let j = wait_job(&app, &job.id.to_string()).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

/// While a long job runs (a slow backend create), labd's own writes stay fast: no
/// transaction or connection is held across the backend call.
#[tokio::test]
async fn writes_stay_fast_while_a_long_job_runs() {
    let app = test_app().await;
    create_ready(&app, ALICE, "busy-one").await;
    *app.provider.create_delay.lock().unwrap() = Duration::from_secs(3);
    let (s, v) = post(&app, "/api/machines", ALICE, linux("slow-one")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job_id = v["job"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut worst = Duration::ZERO;
    for i in 0..100 {
        let t = Instant::now();
        db::audit(
            &app.state.db,
            None,
            "test.write",
            "test",
            None,
            json!({ "i": i }),
        )
        .await
        .unwrap();
        db::append_job_log(&app.state.db, Uuid::new_v4(), db::now(), "line")
            .await
            .unwrap();
        if i % 20 == 0 {
            reconciler::reconcile_once(&app.state).await.unwrap();
        }
        worst = worst.max(t.elapsed());
    }
    let running = db::get_job(&app.state.db, job_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        running.state,
        JobState::Running,
        "the long job ran throughout"
    );
    assert!(worst < Duration::from_millis(500), "a write took {worst:?}");
    let j = wait_job(&app, &job_id).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

/// The audit retention pass deletes in small batches (each its own short write).
#[tokio::test]
async fn audit_prune_deletes_in_batches() {
    let app = test_app().await;
    let old = db::fmt_ts(db::now() - time::Duration::days(400));
    let n = db::AUDIT_PRUNE_BATCH * 2 + 7;
    for i in 0..n {
        sqlx::query(
            "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
             VALUES ($1, NULL, 'system', 'old', 'test', NULL, $2)",
        )
        .bind(&old)
        .bind(i.to_string())
        .execute(&app.state.db)
        .await
        .unwrap();
    }
    db::audit(&app.state.db, None, "new", "test", None, json!({}))
        .await
        .unwrap();
    let pruned = crate::api::team::prune_audit(&app.state.db, db::now())
        .await
        .unwrap();
    assert_eq!(pruned, n as u64);
    let left = db::list_audit(&app.state.db, None, 10).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].action, "new");
}

// ---------- 4. a busy database: 503 with a retry hint, and passes back off ----------

/// Production: a delete answered 500 "Something went wrong inside labd" after exactly the
/// busy timeout. A busy database is a 503 that says what happened and when to retry.
#[tokio::test]
async fn busy_database_is_a_503_with_a_retry_hint() {
    use axum::response::IntoResponse;

    let app = test_app().await;
    let lock = WriteLock::take(&app).await;
    // A connection with a short lock_timeout triggers PostgreSQL SQLSTATE 55P03 (lock_not_available).
    let opts = db::connect_options(&app.state.config.database_url).unwrap();
    let mut conn = PgConnection::connect_with(&opts).await.unwrap();
    conn.execute("SET lock_timeout = '50ms'").await.unwrap();
    let err =
        sqlx::query("INSERT INTO settings (key, value_json, updated_at) VALUES ('x', '1', 'now')")
            .execute(&mut conn)
            .await
            .unwrap_err();
    conn.close().await.unwrap();
    lock.release().await;
    let err = crate::error::internal(err);
    assert!(crate::error::is_db_busy(&err), "{err:?}");

    // PoolTimedOut also maps to 503 db_busy.
    assert!(crate::error::is_db_busy(&crate::error::internal(
        sqlx::Error::PoolTimedOut
    )));

    let resp = crate::error::AppError::from(err).into_response();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()["retry-after"], "30");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_api_error(&v, "db_busy");
    assert!(v["hint"].as_str().unwrap().contains("Try again"), "{v}");

    // Anything else stays a 500.
    let other = crate::error::internal(std::io::Error::other("disk on fire"));
    assert!(!crate::error::is_db_busy(&other));
    let resp = crate::error::AppError::from(other).into_response();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn busy_backoff_doubles_up_to_its_cap_and_resets() {
    let mut b =
        crate::error::BusyBackoff::new("test", Duration::from_secs(10), Duration::from_secs(300));
    let busy = lab_core::LabError::Other("busy".into());
    let waits: Vec<u64> = (0..6).map(|_| b.busy(&busy).as_secs()).collect();
    assert_eq!(waits, [20, 40, 80, 160, 300, 300]);
    assert_eq!(b.streak(), 6);
    assert_eq!(b.ok(), Duration::from_secs(10));
    assert_eq!(b.streak(), 0);
}
