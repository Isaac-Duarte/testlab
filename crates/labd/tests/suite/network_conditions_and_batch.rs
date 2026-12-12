//! Per-machine network conditions and bulk machine creation (fake provider).

use super::*;
use lab_core::NetworkPlan;

/// A test labd that can apply slow networks (a configured tc stands in for `CAP_NET_ADMIN`).
async fn app() -> TestApp {
    let app = test_app_custom(Arc::new(FakeImages), |c| {
        c.tc_command = vec!["/bin/true".into()];
    })
    .await;
    for u in [ALICE, BOB, CAROL] {
        get(&app, "/api/me", u).await;
    }
    app
}

async fn put_net(app: &TestApp, id: &str, user: &str, body: Value) -> (StatusCode, Value) {
    call(
        app,
        "PUT",
        &format!("/api/machines/{id}/network"),
        Some(user),
        Some(body),
    )
    .await
}

fn id_of(m: &Value) -> String {
    m["id"].as_str().unwrap().to_owned()
}

fn backend(m: &Value) -> String {
    m["backend_ref"].as_str().unwrap().to_owned()
}

fn net(app: &TestApp, m: &Value) -> NetworkPlan {
    app.provider.vm(&backend(m)).unwrap().net
}

fn applies(app: &TestApp, m: &Value) -> usize {
    let b = backend(m);
    app.provider
        .calls()
        .iter()
        .filter(|c| **c == format!("apply_network:{b}"))
        .count()
}

async fn audit_actions(app: &TestApp, id: &str) -> Vec<Value> {
    let (_, a) = get(app, &format!("/api/audit?target_id={id}"), ALICE).await;
    a.as_array().unwrap().clone()
}

#[tokio::test]
async fn options_list_presets_limits_and_availability() {
    let app = app().await;
    let (s, o) = get(&app, "/api/network-conditions", BOB).await;
    assert_eq!(s, StatusCode::OK, "{o}");
    let ids: Vec<&str> = o["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.starts_with(&["slow_wan", "lossy", "satellite"]),
        "{ids:?}"
    );
    assert_eq!(o["limits"]["max_delay_ms"], 5000);
    for k in ["offline", "isolated", "slow"] {
        assert_eq!(o[k]["available"], true, "{k}: {o}");
    }
}

#[tokio::test]
async fn slow_needs_cap_net_admin_with_the_default_tc() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    // Simulate a worker node that reported `net_slow_tc = false` (no CAP_NET_ADMIN).
    let local = app.state.nodes.get(db::LOCAL_NODE_ID).unwrap();
    let mut caps = local.capabilities();
    caps.net_slow_tc = false;
    local.set_local_capabilities(caps);

    let m = create_ready(&app, ALICE, "box").await;
    let (_, o) = get(&app, "/api/network-conditions", ALICE).await;
    assert_eq!(o["slow"]["available"], false, "{o}");
    assert!(
        o["slow"]["reason"]
            .as_str()
            .unwrap()
            .contains("CAP_NET_ADMIN")
    );
    assert_eq!(o["offline"]["available"], true);
    let (s, v) = put_net(
        &app,
        &id_of(&m),
        ALICE,
        json!({"mode": "slow", "preset": "lossy"}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("CAP_NET_ADMIN"), "{v}");
    // Nothing was changed or stored.
    assert_eq!(applies(&app, &m), 0);
    let (_, m) = get(&app, &format!("/api/machines/{}", id_of(&m)), ALICE).await;
    assert_eq!(m["network_condition"]["mode"], "normal");
}

#[tokio::test]
async fn conditions_apply_live_persist_and_are_audited() {
    let app = app().await;
    let m = create_ready(&app, BOB, "agent-box").await;
    let id = id_of(&m);
    assert_eq!(m["network_condition"]["mode"], "normal");
    assert_eq!(net(&app, &m), NetworkPlan::normal());
    // A normal machine is left alone when it's created and started.
    assert_eq!(applies(&app, &m), 0);

    // Offline, at once, no restart.
    let (s, v) = put_net(&app, &id, BOB, json!({"mode": "offline"})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["network_condition"]["mode"], "offline");
    assert_eq!(v["network_error"], Value::Null);
    assert!(!net(&app, &m).link_up);
    assert_eq!(
        app.provider.vm(&backend(&m)).unwrap().state,
        MachineState::Running
    );

    // Slow from a preset: the preset's values are stored and applied.
    let (s, v) = put_net(
        &app,
        &id,
        BOB,
        json!({"mode": "slow", "preset": "slow_wan"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["network_condition"]["shaping"]["delay_ms"], 300);
    assert_eq!(v["network_condition"]["shaping"]["rate_kbit"], 2000);
    let p = net(&app, &m);
    assert!(p.link_up);
    assert_eq!(p.shaping.as_ref().unwrap().delay_ms, 300);

    // Stored: a fresh read has it.
    let (_, again) = get(&app, &format!("/api/machines/{id}"), CAROL).await;
    assert_eq!(again["network_condition"], v["network_condition"]);

    // Audited with before and after.
    let audit = audit_actions(&app, &id).await;
    let net_entries: Vec<&Value> = audit
        .iter()
        .filter(|e| e["action"] == "machine.network")
        .collect();
    assert_eq!(net_entries.len(), 2, "{audit:?}");
    assert_eq!(net_entries[0]["detail"]["before"], "Offline");
    assert_eq!(
        net_entries[0]["detail"]["after"],
        "Slow WAN (300 ms ±20 ms, 2 Mbit/s)"
    );
    assert_eq!(net_entries[0]["user_login"], BOB);
    // Setting the same again changes nothing in the audit log.
    put_net(
        &app,
        &id,
        BOB,
        json!({"mode": "slow", "preset": "slow_wan"}),
    )
    .await;
    assert_eq!(
        audit_actions(&app, &id)
            .await
            .iter()
            .filter(|e| e["action"] == "machine.network")
            .count(),
        2
    );

    // Survives stop + start (applied again on the new boot) and restart.
    let before = applies(&app, &m);
    let j = act(&app, &format!("/api/machines/{id}/stop"), BOB, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded);
    let j = act(&app, &format!("/api/machines/{id}/start"), BOB, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(applies(&app, &m), before + 1);
    let log = db::job_log(&app.state.db, j.id, 100).await.unwrap();
    assert!(
        log.iter()
            .any(|l| l.message.starts_with("Network: Slow WAN")),
        "{log:?}"
    );
    let j = act(&app, &format!("/api/machines/{id}/reboot"), BOB, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded);
    assert_eq!(applies(&app, &m), before + 2);
    assert_eq!(net(&app, &m).shaping.as_ref().unwrap().delay_ms, 300);

    // Custom values; then back to normal clears everything.
    let (s, v) = put_net(
        &app,
        &id,
        BOB,
        json!({"mode": "slow", "shaping": {"delay_ms": 120, "jitter_ms": 0, "loss_pct": 2.5}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["network_condition"]["preset"], Value::Null);
    assert_eq!(net(&app, &m).shaping.as_ref().unwrap().loss_pct, 2.5);
    let (s, v) = put_net(&app, &id, BOB, json!({"mode": "normal"})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(net(&app, &m), NetworkPlan::normal());
}

#[tokio::test]
async fn reapplied_after_revert_and_when_the_device_changes() {
    let app = app().await;
    let m = create_ready(&app, BOB, "rev").await;
    let id = id_of(&m);
    let snap = act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        json!({"name": "before", "description": ""}),
    )
    .await;
    assert_eq!(snap.state, JobState::Succeeded);
    put_net(&app, &id, BOB, json!({"mode": "offline"})).await;
    let before = applies(&app, &m);
    let j = act(
        &app,
        &format!("/api/machines/{id}/snapshots/before/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(applies(&app, &m), before + 1);
    assert!(!net(&app, &m).link_up);

    // Started outside Testlab (new device): the background pass applies it again, once.
    let b = backend(&m);
    lab_core::Provider::stop(&*app.provider, &b, true)
        .await
        .unwrap();
    lab_core::Provider::start(&*app.provider, &b).await.unwrap();
    let before = applies(&app, &m);
    assert_eq!(labd::netcond::reapply_drifted(&app.state).await.unwrap(), 1);
    assert_eq!(applies(&app, &m), before + 1);
    assert_eq!(labd::netcond::reapply_drifted(&app.state).await.unwrap(), 0);
}

#[tokio::test]
async fn created_with_a_condition_gets_it_once_set_up() {
    let app = app().await;
    let mut body = linux("offline-from-start");
    body["take_clean_snapshot"] = json!(true);
    body["network_condition"] = json!({"mode": "offline"});
    let (s, v) = post(&app, "/api/machines", BOB, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["machine"]["network_condition"]["mode"], "offline");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let m = v["machine"].clone();
    assert!(!net(&app, &m).link_up);
    // After the clean snapshot: "clean" was taken on the normal network.
    let calls = app.provider.calls();
    let b = backend(&m);
    let snap = calls
        .iter()
        .position(|c| *c == format!("snapshot:{b}"))
        .unwrap();
    let apply = calls
        .iter()
        .position(|c| *c == format!("apply_network:{b}"))
        .unwrap();
    assert!(snap < apply, "{calls:?}");

    // Invalid conditions are refused before anything is created.
    let mut bad = linux("bad-net");
    bad["network_condition"] = json!({"mode": "slow", "preset": "nope"});
    let (s, v) = post(&app, "/api/machines", BOB, bad).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "network_condition");
}

#[tokio::test]
async fn bad_values_are_refused_with_their_field() {
    let app = app().await;
    let m = create_ready(&app, BOB, "vals").await;
    let id = id_of(&m);
    for (body, field) in [
        (json!({"mode": "slow", "preset": "nope"}), "preset"),
        (
            json!({"mode": "slow", "shaping": {"delay_ms": 9000}}),
            "shaping.delay_ms",
        ),
        (
            json!({"mode": "slow", "shaping": {"delay_ms": 10, "jitter_ms": 50}}),
            "shaping.jitter_ms",
        ),
        (
            json!({"mode": "slow", "shaping": {"delay_ms": 0, "loss_pct": 80}}),
            "shaping.loss_pct",
        ),
        (
            json!({"mode": "slow", "shaping": {"delay_ms": 0, "rate_kbit": 10}}),
            "shaping.rate_kbit",
        ),
        (json!({"mode": "isolated", "group": "has space"}), "group"),
    ] {
        let (s, v) = put_net(&app, &id, BOB, body.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert_eq!(v["field"], field, "{body}: {v}");
    }
    let (s, v) = put_net(&app, &id, BOB, json!({"mode": "slow"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, _) = put_net(&app, &id, BOB, json!({"mode": "weird"})).await;
    assert!(s.is_client_error());
    assert_eq!(applies(&app, &m), 0);
}

#[tokio::test]
async fn who_may_change_it() {
    let app = app().await;
    let m = create_ready(&app, BOB, "perm").await;
    let id = id_of(&m);
    // Carol (member, not shared): no. Alice (admin): yes.
    let (s, v) = put_net(&app, &id, CAROL, json!({"mode": "offline"})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(applies(&app, &m), 0);
    let (s, _) = put_net(&app, &id, ALICE, json!({"mode": "offline"})).await;
    assert_eq!(s, StatusCode::OK);
    // Shared: anyone who can use it.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({"shared": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = put_net(&app, &id, CAROL, json!({"mode": "normal"})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // Signed out: no.
    let (s, _) = call(
        &app,
        "PUT",
        &format!("/api/machines/{id}/network"),
        None,
        Some(json!({"mode": "offline"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn imported_machines_are_never_touched() {
    let app = test_app_custom(Arc::new(FakeImages), |c| {
        c.import_existing_vms = true;
        c.tc_command = vec!["/bin/true".into()];
    })
    .await;
    app.provider.add_existing(
        "win11-legacy",
        MachineState::Running,
        Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
    );
    get(&app, "/api/me", ALICE).await;
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let win = list.as_array().unwrap()[0].clone();
    assert_eq!(win["imported"], true);
    app.provider.clear_calls();
    let (s, v) = put_net(&app, &id_of(&win), ALICE, json!({"mode": "offline"})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("apply_network")),
        "{:?}",
        app.provider.calls()
    );
    // Not even by the background pass.
    labd::netcond::reapply_drifted(&app.state).await.unwrap();
    assert!(
        !app.provider
            .calls()
            .iter()
            .any(|c| c.starts_with("apply_network")),
        "{:?}",
        app.provider.calls()
    );
}

#[tokio::test]
async fn isolated_groups_follow_their_members() {
    let app = app().await;
    let a = create_ready(&app, BOB, "iso-a").await;
    let b = create_ready(&app, BOB, "iso-b").await;
    let c = create_ready(&app, CAROL, "iso-c").await;
    let mac = |m: &Value| labd::fake::FakeProvider::fake_mac(&backend(m));
    let peers = |m: &Value| {
        let mut p = net(&app, m).isolate_peers.unwrap_or_default();
        p.sort();
        p
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    put_net(&app, &id_of(&a), BOB, json!({"mode": "isolated"})).await;
    assert_eq!(peers(&a), vec![mac(&a)]);
    // b joins Bob's group: both know each other (a was updated when b joined).
    put_net(&app, &id_of(&b), BOB, json!({"mode": "isolated"})).await;
    assert_eq!(peers(&a), sorted(vec![mac(&a), mac(&b)]));
    assert_eq!(peers(&b), sorted(vec![mac(&a), mac(&b)]));
    // Carol's isolated machine (no group) is in her own group, not Bob's.
    put_net(&app, &id_of(&c), CAROL, json!({"mode": "isolated"})).await;
    assert_eq!(peers(&c), vec![mac(&c)]);
    assert_eq!(peers(&a).len(), 2);
    // A named group crosses owners.
    put_net(
        &app,
        &id_of(&c),
        CAROL,
        json!({"mode": "isolated", "group": "lab1"}),
    )
    .await;
    put_net(
        &app,
        &id_of(&b),
        BOB,
        json!({"mode": "isolated", "group": "LAB1"}),
    )
    .await;
    assert_eq!(peers(&c), sorted(vec![mac(&b), mac(&c)]));
    assert_eq!(peers(&b), sorted(vec![mac(&b), mac(&c)]));
    assert_eq!(peers(&a), vec![mac(&a)], "b left Bob's own group");
    // Deleting a member updates the rest.
    let j = call(
        &app,
        "DELETE",
        &format!("/api/machines/{}", id_of(&b)),
        Some(BOB),
        Some(json!({"confirm_name": "iso-b"})),
    )
    .await;
    wait_job(&app, j.1["id"].as_str().unwrap()).await;
    assert_eq!(peers(&c), vec![mac(&c)]);
}

// ---------- bulk create ----------

fn batch(name: &str, count: u32) -> Value {
    json!({ "machine": linux(name), "count": count })
}

async fn names_of(app: &TestApp) -> Vec<String> {
    let (_, l) = get(app, "/api/machines", ALICE).await;
    let mut n: Vec<String> = l
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect();
    n.sort();
    n
}

#[tokio::test]
async fn bulk_create_names_jobs_and_audit() {
    let app = app().await;
    let mut body = batch("web", 3);
    body["machine"]["network_condition"] = json!({"mode": "slow", "preset": "lossy"});
    let (s, v) = post(&app, "/api/machines/batch", BOB, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let ms = v["machines"].as_array().unwrap();
    assert_eq!(ms.len(), 3);
    for (i, c) in ms.iter().enumerate() {
        assert_eq!(c["machine"]["name"], format!("web-{}", i + 1));
        assert_eq!(c["job"]["kind"], "create_machine");
        assert_eq!(
            c["job"]["message"],
            format!("Waiting to create web-{}", i + 1)
        );
        let j = wait_job(&app, c["job"]["id"].as_str().unwrap()).await;
        assert_eq!(j.state, JobState::Succeeded, "{j:?}");
        assert_eq!(net(&app, &c["machine"]).shaping.unwrap().loss_pct, 5.0);
        let audit = audit_actions(&app, c["machine"]["id"].as_str().unwrap()).await;
        let create = audit
            .iter()
            .find(|e| e["action"] == "machine.create")
            .unwrap();
        assert_eq!(create["detail"]["batch"]["index"], i + 1);
        assert_eq!(create["detail"]["batch"]["count"], 3);
        assert_eq!(create["detail"]["name"], format!("web-{}", i + 1));
    }
    assert_eq!(names_of(&app).await, ["web-1", "web-2", "web-3"]);

    // A taken name refuses the whole batch.
    let (s, v) = post(&app, "/api/machines/batch", BOB, batch("web", 4)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("web-1, web-2, web-3"),
        "{v}"
    );
    assert_eq!(v["field"], "machine.name");
    assert_eq!(names_of(&app).await.len(), 3);
    // Bounds.
    for n in [0, 1, 11] {
        let (s, v) = post(&app, "/api/machines/batch", BOB, batch("x", n)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{n}: {v}");
        assert_eq!(v["field"], "count");
    }
    // Room for the suffix.
    let (s, v) = post(&app, "/api/machines/batch", BOB, batch(&"n".repeat(46), 10)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("45 characters"), "{v}");
}

#[tokio::test]
async fn bulk_create_checks_quota_for_the_whole_batch() {
    let app = app().await;
    // Bob (member, default quota: 3 running): 5 don't fit, and nothing is created.
    let (s, v) = post(&app, "/api/machines/batch", BOB, batch("q", 5)).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    let msg = v["message"].as_str().unwrap();
    assert!(msg.contains("only 3 of 5 machines fit"), "{msg}");
    assert!(
        v["hint"].as_str().unwrap().starts_with("Create 3 instead."),
        "{v}"
    );
    assert!(names_of(&app).await.is_empty());
    // One running already: 2 fit.
    create_ready(&app, BOB, "one").await;
    let (_, v) = post(&app, "/api/machines/batch", BOB, batch("q", 3)).await;
    assert!(
        v["message"].as_str().unwrap().contains("only 2 of 3"),
        "{v}"
    );
    // Disk quota (400 GiB): 24 GiB each with a custom disk of 150 GiB: 2 fit.
    let mut big = batch("disk", 3);
    big["machine"]["size"] = json!("custom");
    big["machine"]["resources"] = json!({"vcpus": 1, "memory_mib": 1024, "disk_gib": 150});
    let (s, v) = post(&app, "/api/machines/batch", BOB, big).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(msg.contains("only 2 of 3") && msg.contains("disk"), "{msg}");
    // Admins have no quota: 5 is fine for Alice.
    let (s, v) = post(&app, "/api/machines/batch", ALICE, batch("adm", 5)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

#[tokio::test]
async fn bulk_create_checks_host_ram_for_the_whole_batch() {
    let app = app().await;
    // 16 GiB reserved; room for two 2 GiB machines and a bit.
    app.probe.set_available(16_384 + 2 * 2048 + 1000);
    let (s, v) = post(&app, "/api/machines/batch", ALICE, batch("ram", 4)).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    let msg = v["message"].as_str().unwrap();
    assert!(
        msg.contains("only 2 of 4 machines fit") && msg.contains("RAM"),
        "{msg}"
    );
    assert!(names_of(&app).await.is_empty());
    let (s, v) = post(&app, "/api/machines/batch", ALICE, batch("ram", 2)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

#[tokio::test]
async fn bulk_create_runs_a_few_at_a_time_and_leaves_workers_free() {
    use std::sync::atomic::Ordering;

    let app = app().await; // job_workers = 4: a batch runs 2 at a time
    let other = create_ready(&app, ALICE, "other").await;
    app.provider.peak_creates.store(0, Ordering::SeqCst);

    // Hold batch `create()` calls at a deterministic barrier instead of racing a wall-clock delay.
    let barrier = FakeBarrier::new();
    *app.provider.create_gate.lock().expect("lock gate") = Some(barrier.clone());

    let (s, v) = post(&app, "/api/machines/batch", ALICE, batch("b", 6)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let ids: Vec<Uuid> = v["machines"]
        .as_array()
        .expect("machines array")
        .iter()
        .map(|c| {
            c["job"]["id"]
                .as_str()
                .expect("job id")
                .parse()
                .expect("job uuid")
        })
        .collect();

    // Exactly 2 batch workers enter `create()` concurrently (half of job_workers = 4).
    barrier.wait_entered(2, Duration::from_secs(5)).await;
    assert_eq!(
        app.provider.active_creates.load(Ordering::SeqCst),
        2,
        "at most half the workers should run batch creates concurrently"
    );

    // Meanwhile another job still gets a free worker straight away while the batch is blocked.
    let j = act(
        &app,
        &format!("/api/machines/{}/stop", id_of(&other)),
        ALICE,
        json!({"force": true}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded);
    assert_eq!(
        app.provider.peak_creates.load(Ordering::SeqCst),
        2,
        "batch must never exceed 2 concurrent creates"
    );

    // Release the barrier and wait deterministically (with bounded timeout) for every batch job.
    *app.provider.create_gate.lock().expect("lock gate") = None;
    barrier.release();
    for id in &ids {
        wait_job_ok(&app.state.db, *id).await;
    }
    assert_eq!(
        app.provider.peak_creates.load(Ordering::SeqCst),
        2,
        "at most half the workers"
    );
    assert_eq!(names_of(&app).await.len(), 7);
}

#[tokio::test]
async fn create_batch_and_put_network_reject_preset_with_custom_shaping() {
    let app = app().await;
    let ambiguous = json!({
        "mode": "slow",
        "preset": "slow_wan",
        "shaping": { "delay_ms": 100 }
    });

    // POST /api/machines rejects preset + shaping with 400.
    let (s, v) = post(
        &app,
        "/api/machines",
        BOB,
        json!({
            "name": "bad-net-single",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "network_condition": ambiguous
        }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["code"], "invalid");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("Specify either 'preset' or custom shaping parameters, not both."),
        "{v}"
    );

    // POST /api/machines/batch rejects preset + shaping with 400.
    let (s, v) = post(
        &app,
        "/api/machines/batch",
        BOB,
        json!({
            "machine": {
                "name": "bad-net-batch",
                "os": "linux",
                "os_variant": "ubuntu-24.04-server",
                "size": "small",
                "network_condition": ambiguous
            },
            "count": 2
        }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["code"], "invalid");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("Specify either 'preset' or custom shaping parameters, not both."),
        "{v}"
    );

    // PUT /api/machines/{id}/network also rejects preset + shaping with 400.
    let m = create_ready(&app, BOB, "net-target").await;
    let (s, v) = put_net(&app, &id_of(&m), BOB, ambiguous).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["code"], "invalid");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("Specify either 'preset' or custom shaping parameters, not both."),
        "{v}"
    );
}
