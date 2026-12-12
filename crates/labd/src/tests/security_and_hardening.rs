//! Security and hardening regression tests.

use super::*;

async fn users(app: &TestApp) {
    for u in [ALICE, BOB] {
        get(app, "/api/me", u).await;
    }
}

async fn user_id(app: &TestApp, login: &str) -> String {
    let (_, me) = get(app, "/api/me", login).await;
    me["id"].as_str().unwrap().to_owned()
}

async fn set_running_quota(app: &TestApp, login: &str, running: u32) {
    let id = user_id(app, login).await;
    let (s, v) = call(
        app,
        "PATCH",
        &format!("/api/users/{id}"),
        Some(ALICE),
        Some(json!({"quota": {"max_vcpus": 64, "max_memory_mib": 262_144, "max_disk_gib": 4000, "max_running": running}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

fn with_clean(name: &str) -> Value {
    let mut v = linux(name);
    v["take_clean_snapshot"] = json!(true);
    v
}

// ---------- 1. the clean snapshot can't be deleted through the API ----------

#[tokio::test]
async fn clean_snapshot_cannot_be_deleted_by_anyone() {
    let app = test_app().await;
    users(&app).await;
    let (s, v) = post(&app, "/api/machines", BOB, with_clean("box")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let id = v["machine"]["id"].as_str().unwrap();
    // Neither the owner nor an admin.
    for who in [BOB, ALICE] {
        let (s, v) = call(
            &app,
            "DELETE",
            &format!("/api/machines/{id}/snapshots/clean"),
            Some(who),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{who}: {v}");
        assert_api_error(&v, "invalid");
        assert!(
            v["message"].as_str().unwrap().contains("Reset to clean"),
            "{v}"
        );
    }
    let backend = get(&app, &format!("/api/machines/{id}"), BOB).await.1["backend_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        app.provider
            .vm(&backend)
            .unwrap()
            .snapshots
            .iter()
            .any(|s| s.name == "clean")
    );
    // Other snapshots still can be.
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        json!({ "name": "extra", "description": "" }),
    )
    .await;
    let (s, v) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{id}/snapshots/extra"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

// ---------- 2. going back to a running snapshot is a start ----------

#[tokio::test]
async fn revert_that_starts_a_stopped_machine_checks_ram_and_quota() {
    let app = test_app().await;
    users(&app).await;
    let m = create_ready(&app, BOB, "box").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let backend = m["backend_ref"].as_str().unwrap().to_owned();
    let snap = |name: &str| json!({ "name": name, "description": "" });
    // "warm" while running, "cold" while stopped.
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        snap("warm"),
    )
    .await;
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({"force": true}),
    )
    .await;
    act(
        &app,
        &format!("/api/machines/{id}/snapshots"),
        BOB,
        snap("cold"),
    )
    .await;

    // Not enough RAM: refused like Start, and nothing changes.
    app.probe.set_available(16_384 + 1024);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    assert!(
        v["hint"].as_str().unwrap().contains("Free at least 1 GiB"),
        "{v}"
    );
    assert_eq!(
        app.provider.vm(&backend).unwrap().state,
        MachineState::Stopped
    );
    // A snapshot of the stopped machine doesn't start it: no RAM needed.
    let job = act(
        &app,
        &format!("/api/machines/{id}/snapshots/cold/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        app.provider.vm(&backend).unwrap().state,
        MachineState::Stopped
    );

    // Over the running-machines quota: refused with the usual words.
    app.probe.set_available(98_304);
    set_running_quota(&app, BOB, 1).await;
    create_ready(&app, BOB, "other").await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("you already have 1 running machine(s), the limit is 1"),
        "{v}"
    );
    // An admin is exempt from quotas (RAM admission still applies, and there's room).
    let job = act(
        &app,
        &format!("/api/machines/{id}/snapshots/warm/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, after) = get(&app, &format!("/api/machines/{id}"), BOB).await;
    assert_eq!(after["state"], "running");
}

// ---------- 3. the catalog's minimum sizes ----------

#[tokio::test]
async fn catalog_minimum_sizes_are_enforced_and_listed() {
    let app = test_app().await;
    users(&app).await;
    let tiny = json!({ "name": "tiny-win", "os": "windows", "os_variant": "win11-24h2", "size": "custom",
        "resources": { "vcpus": 1, "memory_mib": 512, "disk_gib": 8 }, "take_clean_snapshot": false });
    let (s, v) = post(&app, "/api/machines", BOB, tiny).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(
        v["message"],
        "Windows 11 needs at least 2 vCPUs, 4 GiB of memory and 64 GiB of disk (asked for 1 vCPU, 512 MiB and 8 GiB)"
    );
    assert!(v["hint"].as_str().unwrap().contains("bigger size"), "{v}");
    // A preset that meets it, and one exactly at the minimum, are fine.
    let at_min = json!({ "name": "min-win", "os": "windows", "os_variant": "win11-24h2", "size": "custom",
        "resources": { "vcpus": 2, "memory_mib": 4096, "disk_gib": 64 }, "take_clean_snapshot": false });
    let (s, v) = post(&app, "/api/machines", BOB, at_min).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    // Presets are checked too: Ubuntu Desktop wants 4 GiB, Small Linux has 2.
    let mut small_desktop = linux("desk");
    small_desktop["os_variant"] = json!("ubuntu-24.04-desktop");
    let (s, v) = post(&app, "/api/machines", BOB, small_desktop).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // The catalog tells the wizard.
    let (_, cat) = get(&app, "/api/catalog", BOB).await;
    let win = cat["os"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "win11-24h2")
        .unwrap();
    assert_eq!(
        win["min"],
        json!({ "vcpus": 2, "memory_mib": 4096, "disk_gib": 64 })
    );
}

// ---------- 4 + 5. team defaults: audit retention (pruned) and the default quota ----------

async fn audit_at(app: &TestApp, action: &str, days_ago: i64) {
    sqlx::query(
        "INSERT INTO audit_log (at, user_id, user_login, action, target_kind, target_id, detail_json)
         VALUES ($1, NULL, 'labd', $2, 'machine', NULL, '{}')",
    )
    .bind(db::fmt_ts(db::now() - time::Duration::days(days_ago)))
    .bind(action)
    .execute(&app.state.db)
    .await
    .unwrap();
}

async fn audit_actions(app: &TestApp) -> Vec<String> {
    let (_, v) = get(app, "/api/audit?limit=1000", ALICE).await;
    v.as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap().to_owned())
        .collect()
}

async fn patch_team(app: &TestApp, user: &str, body: Value) -> (StatusCode, Value) {
    call(app, "PATCH", "/api/team/settings", Some(user), Some(body)).await
}

#[tokio::test]
async fn audit_log_is_pruned_after_the_retention() {
    let app = test_app().await;
    users(&app).await;
    audit_at(&app, "old.400", 400).await;
    audit_at(&app, "old.300", 300).await;
    audit_at(&app, "old.40", 40).await;
    // Default: a year.
    let (_, s) = get(&app, "/api/team/settings", BOB).await;
    assert_eq!(s["audit_retention_days"], 365);
    let r = crate::lifecycle::sweep(&app.state, app.state.lifecycle.now())
        .await
        .unwrap();
    assert_eq!(r.audit_pruned, 1);
    let left = audit_actions(&app).await;
    assert!(!left.contains(&"old.400".to_owned()), "{left:?}");
    assert!(left.contains(&"old.300".to_owned()) && left.contains(&"old.40".to_owned()));

    // Shorter: 30 days. Members can't change it; the change is audited.
    let (s, v) = patch_team(&app, BOB, json!({ "audit_retention_days": 30 })).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = patch_team(&app, ALICE, json!({ "audit_retention_days": 7 })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("between 30 and 3650 days")
    );
    let (s, v) = patch_team(&app, ALICE, json!({ "audit_retention_days": 30 })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["audit_retention_days"], 30);
    let r = crate::lifecycle::sweep(&app.state, app.state.lifecycle.now())
        .await
        .unwrap();
    assert_eq!(r.audit_pruned, 2);
    let left = audit_actions(&app).await;
    assert_eq!(left[0], "team.settings", "{left:?}");
    assert!(!left.iter().any(|a| a.starts_with("old.")), "{left:?}");
}

#[tokio::test]
async fn admins_change_the_default_quota_for_new_members() {
    let app = test_app().await;
    users(&app).await;
    let q =
        json!({ "max_vcpus": 6, "max_memory_mib": 12288, "max_disk_gib": 150, "max_running": 2 });
    let (s, v) = patch_team(&app, BOB, json!({ "default_quota": q })).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let huge =
        json!({ "max_vcpus": 99999, "max_memory_mib": 1, "max_disk_gib": 1, "max_running": 1 });
    let (s, v) = patch_team(&app, ALICE, json!({ "default_quota": huge })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = patch_team(&app, ALICE, json!({ "default_quota": q })).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["default_quota"], q);
    // New people get it; Bob (already here) keeps his.
    let (_, carol) = get(&app, "/api/me", CAROL).await;
    assert_eq!(carol["quota"], q);
    let (_, bob) = get(&app, "/api/me", BOB).await;
    assert_eq!(bob["quota"]["max_running"], 3);
    // Audited with before and after.
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    let e = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == "team.settings")
        .unwrap();
    assert_eq!(e["detail"]["default_quota"]["after"], q);
    assert_eq!(e["detail"]["default_quota"]["before"]["max_running"], 3);
    assert!(e["detail"].get("audit_retention_days").is_none(), "{e}");
}

// ---------- 9. every audit action labd writes has words in the UI ----------

/// The action of every `audit(` call in labd's source (and of `audited_job(` and
/// `audit_submitted(`): the first string literal after it that looks like
/// `thing.verb`.
fn audit_actions_in(dir: &std::path::Path, out: &mut std::collections::BTreeSet<String>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "tests") {
                audit_actions_in(&p, out);
            }
            continue;
        }
        if p.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        let src = std::fs::read_to_string(&p).unwrap();
        for call in ["audit(", "audited_job(", "audit_submitted("] {
            for (i, _) in src.match_indices(call) {
                let after = &src[i + call.len()..];
                let mut window = &after[..after.len().min(600)];
                // String literals in order: the first that looks like an action.
                while let Some(start) = window.find('"') {
                    let rest = &window[start + 1..];
                    let Some(end) = rest.find('"') else { break };
                    let lit = &rest[..end];
                    let looks_like_action = lit.contains('.')
                        && lit.split('.').all(|w| {
                            !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                        });
                    if looks_like_action {
                        out.insert(lit.to_owned());
                        break;
                    }
                    window = &rest[end + 1..];
                }
            }
        }
    }
}

#[test]
fn audit_actions_all_have_words() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut actions = std::collections::BTreeSet::new();
    audit_actions_in(&root.join("src"), &mut actions);
    // Sanity: the scan finds the ones we know about.
    for a in [
        "machine.create",
        "snapshot.revert",
        "team.settings",
        "console.close",
    ] {
        assert!(actions.contains(a), "the scan missed {a}: {actions:?}");
    }
    let audit_root = root.join("../../web/src/lib/domain");
    let mut ts = std::fs::read_to_string(audit_root.join("audit.ts")).unwrap();
    let audit_dir = audit_root.join("audit");
    if audit_dir.is_dir() {
        for entry in std::fs::read_dir(&audit_dir).unwrap() {
            let path = entry.unwrap().path();
            let is_source = path.extension().is_some_and(|ext| ext == "ts")
                && !path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".test.ts"));
            if is_source {
                ts.push('\n');
                ts.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }
    let missing: Vec<&String> = actions
        .iter()
        .filter(|a| !ts.contains(&format!("case '{a}':")))
        .collect();
    assert!(
        missing.is_empty(),
        "audit actions without words in web/src/lib/domain/audit/ (they'd show raw on the Team page): {missing:?}"
    );
}
