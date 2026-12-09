//! Multi-instance isolation: several labds share one host; each only adopts and acts on its own machines.
//! The fake provider models the libvirt classes: ours, foreign (another instance's, never
//! listed), legacy (made before instance ids) and pre-existing.

use lab_core::{Ownership, Provider};

use super::*;
use crate::fake::FOREIGN_ERROR;

fn res() -> Resources {
    Resources {
        vcpus: 2,
        memory_mib: 2048,
        disk_gib: 20,
    }
}

async fn all_machines(app: &TestApp) -> Vec<Value> {
    let (_, list) = get(app, "/api/machines?all=true", ALICE).await;
    list.as_array().unwrap().clone()
}

fn assert_read_only(app: &TestApp) {
    for c in app.provider.calls() {
        let method = c.split(':').next().unwrap();
        assert!(!MUTATING_METHODS.contains(&method), "reconciler called {c}");
    }
}

#[tokio::test]
async fn health_reports_a_stable_instance_id() {
    let app = test_app().await;
    let (s, h) = call(&app, "GET", "/api/health", None, None).await;
    assert_eq!(s, StatusCode::OK);
    let id = h["instance_id"].as_str().expect("instance_id").to_owned();
    assert!(Uuid::parse_str(&id).is_ok(), "{h}");
    let (_, again) = call(&app, "GET", "/api/health", None, None).await;
    assert_eq!(again["instance_id"], id.as_str());
    assert_eq!(db::instance_id(&app.state.db).await.unwrap(), id);
}

#[tokio::test]
async fn ours_without_a_row_is_readopted() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    app.provider
        .add_ours("tl-alice-lost-1234", MachineState::Stopped, res());
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.imported, 1);
    let list = all_machines(&app).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["notes"], reconciler::READOPT_NOTE);
    assert_eq!(list[0]["imported"], false);
}

#[tokio::test]
async fn foreign_machines_are_never_imported_or_touched() {
    // Even with import_existing_vms on.
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    get(&app, "/api/me", ALICE).await;
    app.provider
        .add_foreign("tl-pilot-dev-win-f8e7", MachineState::Running, res());
    app.provider.clear_calls();
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r, reconciler::Report::default());
    assert!(all_machines(&app).await.is_empty());
    assert_read_only(&app);
    // Nothing on the provider will act on it.
    let p = &app.provider;
    let e = p.delete("tl-pilot-dev-win-f8e7").await.unwrap_err();
    assert!(e.to_string().contains(FOREIGN_ERROR), "{e}");
    assert!(p.start("tl-pilot-dev-win-f8e7").await.is_err());
    assert!(p.stop("tl-pilot-dev-win-f8e7", true).await.is_err());
    assert!(p.claim("tl-pilot-dev-win-f8e7").await.is_err());
    assert!(p.state("tl-pilot-dev-win-f8e7").await.is_err());
    assert_eq!(
        p.vm("tl-pilot-dev-win-f8e7").unwrap().state,
        MachineState::Running
    );
}

#[tokio::test]
async fn legacy_machine_labd_created_is_claimed_and_keeps_working() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "old").await;
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let id = m["id"].as_str().unwrap().to_owned();
    // As if created by a labd from before instance ids: no instance id on the VM.
    app.provider
        .set_ownership(&backend_ref, Ownership::Legacy, false);
    app.provider.set_state(&backend_ref, MachineState::Stopped);
    app.provider.clear_calls();

    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.claimed, 1);
    assert_eq!(r.updated, 1);
    assert_eq!(r.forgotten, 0);
    assert!(
        app.provider
            .calls()
            .contains(&format!("claim:{backend_ref}"))
    );
    assert_read_only(&app);
    assert_eq!(
        app.provider.vm(&backend_ref).unwrap().ownership,
        Ownership::Ours
    );
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "stopped");
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "machine.claim");

    // Claimed once; usable like any machine of ours afterwards.
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.claimed, 0);
    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");
}

#[tokio::test]
async fn legacy_machine_without_a_row_is_another_instances() {
    for import_existing in [false, true] {
        let app = test_app_custom(Arc::new(FakeImages), |c| {
            c.import_existing_vms = import_existing;
        })
        .await;
        get(&app, "/api/me", ALICE).await;
        app.provider
            .add_legacy("tl-bob-dev-clone-9a9a", MachineState::Running, res());
        app.provider.clear_calls();
        let r = reconciler::reconcile_once(&app.state).await.unwrap();
        assert_eq!(r, reconciler::Report::default());
        assert!(all_machines(&app).await.is_empty());
        assert!(!app.provider.calls().iter().any(|c| c.starts_with("claim")));
        assert_eq!(
            app.provider.vm("tl-bob-dev-clone-9a9a").unwrap().ownership,
            Ownership::Legacy
        );
    }
}

/// Regression: production must not adopt a dev instance's clone ("re-adopted" as a Testlab
/// machine missing from its DB). After the upgrade that ghost row is removed, and the clone
/// is not claimed (it isn't production's).
#[tokio::test]
async fn ghost_row_of_another_instances_legacy_machine_is_forgotten() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    // Legacy untagged `tl-` domains belong to pre-instance-id installs and can be re-adopted.
    app.provider
        .add_ours("tl-pilot-dev-win-f8e7", MachineState::Running, res());
    reconciler::reconcile_once(&app.state).await.unwrap();
    let ghost = all_machines(&app).await[0].clone();
    assert_eq!(ghost["notes"], reconciler::READOPT_NOTE);
    // Seen through the upgraded labd: it's a legacy domain this labd never created.
    app.provider
        .set_ownership("tl-pilot-dev-win-f8e7", Ownership::Legacy, false);
    app.provider.clear_calls();

    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.forgotten, 1);
    assert_eq!(r.claimed, 0);
    assert!(all_machines(&app).await.is_empty());
    assert!(!app.provider.calls().iter().any(|c| c.starts_with("claim")));
    assert_read_only(&app);
    let vm = app.provider.vm("tl-pilot-dev-win-f8e7").unwrap();
    assert_eq!(vm.ownership, Ownership::Legacy);
    assert_eq!(vm.state, MachineState::Running);
    let (_, audit) = get(&app, "/api/audit", ALICE).await;
    assert_eq!(audit[0]["action"], "machine.forget");
    assert_eq!(audit[0]["target_id"], ghost["id"]);

    // It stays out on later passes.
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r, reconciler::Report::default());
}

#[tokio::test]
async fn adopted_rows_whose_machine_vanished_are_forgotten() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    get(&app, "/api/me", ALICE).await;
    app.provider
        .add_ours("tl-alice-lost-1234", MachineState::Stopped, res());
    app.provider
        .add_existing("old-win10", MachineState::Stopped, res());
    reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(all_machines(&app).await.len(), 2);
    // Both deleted behind labd's back (e.g. by whoever really owned them).
    app.provider.delete("tl-alice-lost-1234").await.unwrap();
    app.provider.delete("old-win10").await.unwrap();
    let mut rx = app.state.events.subscribe();
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.forgotten, 2);
    assert_eq!(r.missing, 0);
    assert!(all_machines(&app).await.is_empty());
    let mut deleted = 0;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, crate::events::Event::MachineDeleted { .. }) {
            deleted += 1;
        }
    }
    assert_eq!(deleted, 2);
}

#[tokio::test]
async fn own_row_whose_machine_became_foreign_is_kept_but_untouchable() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "mine").await;
    let backend_ref = m["backend_ref"].as_str().unwrap().to_owned();
    let id = m["id"].as_str().unwrap().to_owned();
    // Someone else's labd stamped it (should never happen): labd created this row, so it is
    // kept, marked unknown, and nothing reaches the VM.
    app.provider
        .set_ownership(&backend_ref, Ownership::Ours, true);
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.missing, 1);
    assert_eq!(r.forgotten, 0);
    let (_, after) = get(&app, &format!("/api/machines/{id}"), ALICE).await;
    assert_eq!(after["state"], "unknown");
    let j = act(&app, &format!("/api/machines/{id}/start"), ALICE, json!({})).await;
    assert_eq!(j.state, JobState::Failed);
    assert!(app.provider.vm(&backend_ref).is_some());
}
