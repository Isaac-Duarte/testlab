//! Integration tests for VM resource resizing (`POST /api/machines/{id}/resize`)
//! and pending guest disk expansion on start.

use std::sync::Arc;

use axum::http::StatusCode;
use lab_core::{ExecOutput, JobKind, JobState, MachineState, Resources};
use serde_json::json;
use uuid::Uuid;

use super::{ALICE, BOB, CAROL, act, assert_api_error, call, create_ready, get, post, wait_job};
use crate::db;
use crate::images::store::{GuestRecord, insert_guest};
use crate::reconciler;
use crate::test_support::*;

async fn register_guest(app: &TestApp, machine_id: Uuid, hostname: &str) {
    insert_guest(
        &app.state.db,
        &app.state.secrets,
        &GuestRecord {
            machine_id,
            image_id: None,
            hostname: hostname.to_owned(),
            username: "labuser".to_owned(),
            password: "secret".to_owned(),
            seed_path: None,
        },
    )
    .await
    .unwrap();
}

async fn stop_ready(app: &TestApp, user: &str, id: &str) {
    let j = act(
        app,
        &format!("/api/machines/{id}/stop"),
        user,
        json!({ "force": false }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

#[tokio::test]
async fn stopped_resize_updates_cpu_ram_disk_and_audits() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "resize-stopped").await;
    let id = m["id"].as_str().unwrap();
    let uuid: Uuid = id.parse().unwrap();
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let orig_vcpus = m["resources"]["vcpus"].as_u64().unwrap();
    let orig_mem = m["resources"]["memory_mib"].as_u64().unwrap();
    let orig_disk = m["resources"]["disk_gib"].as_u64().unwrap();

    stop_ready(&app, ALICE, id).await;

    // CPU + RAM only: disk_expand_pending must stay false.
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": orig_vcpus + 2, "memory_mib": orig_mem + 2048 }),
    )
    .await;
    assert_eq!(j.kind, JobKind::ResizeMachine);
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.steps, vec!["Resizing machine"]);
    assert!(
        !db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap()
    );

    let (_, updated) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(updated["state"], "stopped");
    assert_eq!(updated["resources"]["vcpus"], orig_vcpus + 2);
    assert_eq!(updated["resources"]["memory_mib"], orig_mem + 2048);
    assert_eq!(updated["resources"]["disk_gib"], orig_disk);
    let vm = app.provider.vm(&backend_ref).unwrap();
    assert_eq!(u64::from(vm.resources.vcpus), orig_vcpus + 2);
    assert_eq!(vm.resources.memory_mib, orig_mem + 2048);
    assert_eq!(vm.resources.disk_gib, orig_disk);

    // Grow disk while stopped (even with restart: true, a stopped VM stays stopped).
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "disk_gib": orig_disk + 20, "restart": true }),
    )
    .await;
    assert_eq!(j.kind, JobKind::ResizeMachine);
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(j.steps, vec!["Resizing machine"]);
    assert!(
        db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap()
    );

    let (_, grown) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(grown["state"], "stopped");
    assert_eq!(grown["resources"]["disk_gib"], orig_disk + 20);
    assert_eq!(
        app.provider.vm(&backend_ref).unwrap().resources.disk_gib,
        orig_disk + 20
    );

    // Check audit entry contains from/to/restart.
    let (_, audit) = get(&app, &format!("/api/audit?target_id={id}"), ALICE).await;
    let entry = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.resize")
        .expect("machine.resize audit entry");
    assert_eq!(entry["detail"]["from"]["disk_gib"], orig_disk);
    assert_eq!(entry["detail"]["to"]["disk_gib"], orig_disk + 20);
    assert_eq!(entry["detail"]["restart"], true);
}

#[tokio::test]
async fn running_machine_requires_restart_and_runs_full_sequence() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "resize-running").await;
    let id = m["id"].as_str().unwrap();
    let uuid: Uuid = id.parse().unwrap();
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let orig_disk = m["resources"]["disk_gib"].as_u64().unwrap();
    register_guest(&app, uuid, "resize-running").await;

    // Refused without restart: true.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    assert!(v["hint"].as_str().unwrap().contains("restart: true"), "{v}");

    // Allowed with restart: true + disk grow -> stop, resize, start, expand disk.
    app.provider.clear_calls();
    app.provider.execs.lock().unwrap().clear();
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4, "memory_mib": 4096, "disk_gib": orig_disk + 15, "restart": true }),
    )
    .await;
    assert_eq!(j.kind, JobKind::ResizeMachine);
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert_eq!(
        j.steps,
        vec![
            "Stopping machine",
            "Resizing machine",
            "Starting machine",
            "Expanding disk",
        ]
    );

    // Verify stop -> resize -> start ordering on provider.
    let calls = app.provider.calls();
    let stop_idx = calls
        .iter()
        .position(|c| c == &format!("stop:{backend_ref}"))
        .expect("stop call");
    let resize_idx = calls
        .iter()
        .position(|c| c == &format!("resize:{backend_ref}"))
        .expect("resize call");
    let start_idx = calls
        .iter()
        .position(|c| c == &format!("start:{backend_ref}"))
        .expect("start call");
    assert!(
        stop_idx < resize_idx && resize_idx < start_idx,
        "unexpected call order: {calls:?}"
    );

    // Guest expand script was executed and disk_expand_pending was cleared.
    let execs = app.provider.execs.lock().unwrap().clone();
    assert!(
        execs.iter().any(|(r, prog, args)| r == &backend_ref
            && prog == "/bin/sh"
            && args.iter().any(|a| a.contains("findmnt -n -o SOURCE /"))),
        "expected linux expand exec, got {execs:?}"
    );
    assert!(
        !db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap()
    );

    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "running");
    assert_eq!(after["resources"]["vcpus"], 4);
    assert_eq!(after["resources"]["memory_mib"], 4096);
    assert_eq!(after["resources"]["disk_gib"], orig_disk + 15);
}

#[tokio::test]
async fn validation_rejects_noop_shrink_bounds_minimum_and_unknown_fields() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "resize-validate").await;
    let id = m["id"].as_str().unwrap();
    let orig_vcpus = m["resources"]["vcpus"].as_u64().unwrap();
    let orig_mem = m["resources"]["memory_mib"].as_u64().unwrap();
    let orig_disk = m["resources"]["disk_gib"].as_u64().unwrap();
    stop_ready(&app, ALICE, id).await;

    // Empty body / identical values -> 400 Nothing to change.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert!(v["message"].as_str().unwrap().contains("Nothing to change"));

    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": orig_vcpus, "memory_mib": orig_mem, "disk_gib": orig_disk }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");

    // Unknown field rejected via deny_unknown_fields.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4, "bogus": true }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");

    // Disk shrink -> 400 on field disk_gib.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "disk_gib": orig_disk - 5 }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(v["field"], "disk_gib", "{v}");

    // Out-of-bounds vcpus, memory_mib, disk_gib.
    for (body, field) in [
        (json!({ "vcpus": 0 }), "vcpus"),
        (json!({ "vcpus": 65 }), "vcpus"),
        (json!({ "memory_mib": 256 }), "memory_mib"),
        (json!({ "memory_mib": 300_000 }), "memory_mib"),
        (json!({ "disk_gib": 4 }), "disk_gib"),
        (json!({ "disk_gib": 5000 }), "disk_gib"),
    ] {
        let (s, v) = post(&app, &format!("/api/machines/{id}/resize"), ALICE, body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{field}: {v}");
        assert_api_error(&v, "invalid");
        assert_eq!(v["field"], field, "{v}");
    }

    // Below catalog minimum for ubuntu-24.04-server (min memory_mib = 1024, bounds allow 512).
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "memory_mib": 512 }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert!(
        v["message"].as_str().unwrap().contains("needs at least"),
        "{v}"
    );
}

#[tokio::test]
async fn quotas_enforced_for_disk_grow_and_running_restart() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    let (_, bob) = get(&app, "/api/me", BOB).await;
    let bob_id = bob["id"].as_str().unwrap();

    // Give Bob a tight quota: 4 vCPUs, 4096 MiB RAM, 40 GiB disk, 2 running.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{bob_id}"),
        Some(ALICE),
        Some(json!({
            "quota": {
                "max_vcpus": 4,
                "max_memory_mib": 4096,
                "max_disk_gib": 40,
                "max_running": 2
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Bob creates a small Linux VM (2 vCPUs, 2048 MiB, 25 GiB).
    let m = create_ready(&app, BOB, "bob-box").await;
    let id = m["id"].as_str().unwrap();

    // Running resize+restart exceeding Bob's running vCPU quota (6 > 4) -> 409 capacity.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        BOB,
        json!({ "vcpus": 6, "restart": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");

    // Running resize+restart exceeding Bob's running RAM quota (6144 > 4096) -> 409 capacity.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        BOB,
        json!({ "memory_mib": 6144, "restart": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");

    // Disk grow exceeding Bob's disk quota (50 > 40) -> 409 capacity (even when stopped).
    stop_ready(&app, BOB, id).await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        BOB,
        json!({ "disk_gib": 50 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");

    // Growing within disk quota (40 <= 40) succeeds.
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        BOB,
        json!({ "disk_gib": 40 }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    // Admin is exempt from Bob's quota and can resize Bob's machine beyond it.
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "disk_gib": 60 }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

#[tokio::test]
async fn host_ram_admission_checks_delta_on_resize_restart() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "ram-check").await;
    let id = m["id"].as_str().unwrap();
    // Small Linux VM uses 2048 MiB. Reserve is 16384 MiB.
    // Set available RAM to 16384 + 2048 = 18432 MiB (2048 MiB usable beyond reserve).
    app.probe.set_available(18_432);

    // Asking for 6144 MiB needs +4096 MiB delta > 2048 MiB usable -> 409 capacity.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "memory_mib": 6144, "restart": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");

    // Asking for 4096 MiB needs +2048 MiB delta <= 2048 MiB usable -> succeeds!
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "memory_mib": 4096, "restart": true }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    // Even with zero usable RAM left, shrinking RAM or changing only vCPUs succeeds.
    app.probe.set_available(16_384);
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4, "memory_mib": 2048, "restart": true }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

#[tokio::test]
async fn access_control_and_imported_machines_refused() {
    let app = test_app_custom(Arc::new(crate::images::FakeImages), |cfg| {
        cfg.import_existing_vms = true;
    })
    .await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", BOB).await; // member
    get(&app, "/api/me", CAROL).await; // member

    // Bob creates a machine and shares it with the team.
    let m = create_ready(&app, BOB, "shared-box").await;
    let id = m["id"].as_str().unwrap();
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    stop_ready(&app, BOB, id).await;

    // Carol (non-owner member) is refused even though the machine is shared.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        CAROL,
        json!({ "vcpus": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    // Admin (Alice) can resize Bob's machine.
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4 }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    // Imported (unmanaged) VM is refused with 403 forbidden even for admins.
    app.provider.add_existing(
        "legacy-handbuilt",
        MachineState::Stopped,
        Resources {
            vcpus: 2,
            memory_mib: 2048,
            disk_gib: 20,
        },
    );
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (_, list) = get(&app, "/api/machines", ALICE).await;
    let imp = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["backend_ref"] == "legacy-handbuilt")
        .expect("imported machine");
    let imp_id = imp["id"].as_str().unwrap();

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imp_id}/resize"),
        ALICE,
        json!({ "vcpus": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");
}

#[tokio::test]
async fn stopped_disk_grow_sets_pending_and_expands_on_subsequent_start() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "deferred-expand").await;
    let id = m["id"].as_str().unwrap();
    let uuid: Uuid = id.parse().unwrap();
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let orig_disk = m["resources"]["disk_gib"].as_u64().unwrap();
    register_guest(&app, uuid, "deferred-expand").await;

    stop_ready(&app, ALICE, id).await;

    // Grow disk while stopped -> sets disk_expand_pending = true and does NOT exec anything.
    app.provider.execs.lock().unwrap().clear();
    let j = act(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "disk_gib": orig_disk + 10 }),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(
        db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap()
    );
    assert!(app.provider.execs.lock().unwrap().is_empty());

    // First start: simulate guest expand failing (non-zero exit) -> start STILL succeeds,
    // and disk_expand_pending stays true so it retries next boot.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        if prog == "/bin/sh" && args.iter().any(|a| a.contains("findmnt -n -o SOURCE /")) {
            return Some(ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "growpart temporarily unavailable".into(),
            });
        }
        None
    }));

    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    assert!(
        db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap(),
        "pending flag should remain set after failed best-effort expand"
    );

    // Stop and start again with expand succeeding -> flag is cleared!
    stop_ready(&app, ALICE, id).await;
    *app.provider.exec_handler.lock().unwrap() = None;
    app.provider.execs.lock().unwrap().clear();

    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
    let execs = app.provider.execs.lock().unwrap().clone();
    assert!(
        execs.iter().any(|(r, prog, args)| r == &backend_ref
            && prog == "/bin/sh"
            && args.iter().any(|a| a.contains("findmnt -n -o SOURCE /"))),
        "expected linux expand exec on start, got {execs:?}"
    );
    assert!(
        !db::get_disk_expand_pending(&app.state.db, uuid)
            .await
            .unwrap(),
        "pending flag should be cleared after successful expand"
    );
}

#[tokio::test]
async fn resize_restart_timeout_on_stop_restores_state_and_hints_force_stop() {
    let app = test_app_custom(Arc::new(crate::images::FakeImages), |cfg| {
        cfg.stop_timeout_secs = 1;
    })
    .await;
    let m = create_ready(&app, ALICE, "stuck-guest").await;
    let id = m["id"].as_str().unwrap();

    app.provider
        .ignore_shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/resize"),
        ALICE,
        json!({ "vcpus": 4, "restart": true }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let j = wait_job(&app, v["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Failed, "{j:?}");
    assert_eq!(
        j.error.as_ref().and_then(|e| e.hint.as_deref()),
        Some(crate::services::machines::FORCE_STOP_HINT)
    );

    // Machine state restored to running and original resources intact.
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "running");
    assert_eq!(after["resources"], m["resources"]);
}
