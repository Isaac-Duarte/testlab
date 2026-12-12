//! Custom base images made from machines, against a real `ImageLibrary` on a temp folder
//! with the `FakeProvider` (sysprep = the fake VM switches itself off). Clones need seed discs,
//! so these tests skip without `xorriso`.

use axum::http::StatusCode;
use lab_core::{JobState, MachineState};
use serde_json::{Value, json};
use uuid::Uuid;

use super::images::{Lib, create, fake_golden, lib_app};
use super::*;
use crate::images::custom::{LINUX_GENERALIZE_MARKER, LINUX_MAKE_STEPS, SAFETY_SNAPSHOT};
use crate::images::{seed, store};

async fn linux_vm(l: &Lib, user: &str, name: &str, variant: &str, size: &str) -> Value {
    let (m, job) = create(
        l,
        user,
        json!({ "name": name, "os": "linux", "os_variant": variant, "size": size }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    m
}

async fn windows(l: &Lib, user: &str, name: &str) -> Value {
    let (m, job) = create(
        l,
        user,
        json!({ "name": name, "os": "windows", "os_variant": "win11-24h2", "size": "small" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    m
}

async fn make(l: &Lib, user: &str, mid: &str, name: &str) -> (StatusCode, Value) {
    post(
        &l.app,
        &format!("/api/machines/{mid}/make-image"),
        user,
        json!({ "name": name, "description": "Office + agent" }),
    )
    .await
}

async fn image(l: &Lib, id: &str) -> Option<Value> {
    let (_, list) = get(&l.app, "/api/images", BOB).await;
    list.as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .cloned()
}

async fn machine(l: &Lib, id: &str) -> Value {
    get(&l.app, &format!("/api/machines/{id}"), BOB).await.1
}

#[tokio::test]
async fn owner_makes_an_image_everyone_uses_it_and_it_outlives_its_parent() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    get(&l.app, "/api/me", CAROL).await;
    let golden_path = fake_golden(&l, "win11-24h2").await;
    let src = windows(&l, BOB, "office").await;
    let mid = src["id"].as_str().unwrap();
    let vm = src["backend_ref"].as_str().unwrap();
    assert_eq!(machine(&l, mid).await["state"], "running");

    // Someone else can't, even an admin-less member with the machine shared.
    let (s, v) = make(&l, CAROL, mid, "Carol's").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    l.app.provider.clear_calls();
    let (s, v) = make(&l, BOB, mid, "Win11 + Office").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["image"]["state"], "pending");
    assert_eq!(v["job"]["kind"], "make_image");
    assert_eq!(v["job"]["machine_id"], mid);
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["state"], "ready", "{img}");
    assert_eq!(img["kind"], "golden");
    assert_eq!(img["catalog_id"], "win11-24h2");
    assert_eq!(img["name"], "Win11 + Office");
    assert_eq!(img["custom"]["description"], "Office + agent");
    assert_eq!(img["custom"]["created_by_login"], BOB);
    assert_eq!(img["custom"]["source_machine_name"], "office");
    assert_eq!(img["custom"]["os"], "windows");
    let path = std::path::PathBuf::from(img["path"].as_str().unwrap());
    assert!(
        path.starts_with(l.dir.path().join("images/golden")),
        "{path:?}"
    );
    assert!(std::fs::metadata(&path).unwrap().permissions().readonly());

    // The machine is back as it was: running, no leftover snapshot.
    let calls: Vec<String> = l
        .app
        .provider
        .calls()
        .into_iter()
        .filter(|c| {
            ["snapshot:", "flatten_disk:", "revert:", "delete_snapshot:"]
                .iter()
                .any(|p| c.starts_with(p))
        })
        .collect();
    assert_eq!(
        calls,
        [
            format!("snapshot:{vm}"),
            format!("flatten_disk:{vm}"),
            format!("revert:{vm}"),
            format!("delete_snapshot:{vm}")
        ]
    );
    assert_eq!(machine(&l, mid).await["state"], "running");
    let (_, snaps) = get(&l.app, &format!("/api/machines/{mid}/snapshots"), BOB).await;
    assert!(!snaps.to_string().contains(SAFETY_SNAPSHOT), "{snaps}");
    let (_, audit) = get(&l.app, "/api/audit", ALICE).await;
    assert!(
        audit.to_string().contains("image.create_from_machine"),
        "{audit}"
    );

    // The catalog stays the catalog: Windows 11 is still its own golden.
    let cat_golden = store::find_image(
        &l.app.state.db,
        "win11-24h2",
        lab_core::ImageKind::Golden,
        lab_core::ImageState::Ready,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cat_golden.image.path, golden_path.to_string_lossy());

    // Everyone can use it; the clone gets at least the source's disk.
    let (c, job) = create(
        &l,
        CAROL,
        json!({ "name": "from-office", "os": "windows", "os_variant": "win11-24h2",
                "size": "custom", "resources": { "vcpus": 2, "memory_mib": 4096, "disk_gib": 64 },
                "base_image_id": iid }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let cid: Uuid = c["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(c["resources"]["disk_gib"], src["resources"]["disk_gib"]);
    let g = store::get_guest(&l.app.state.db, &l.app.state.secrets, cid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g.image_id.unwrap().to_string(), iid);
    assert_eq!(g.username, "labadmin");
    assert_eq!(image(&l, &iid).await.unwrap()["used_by"], 1);

    // Wrong OS for the image is refused.
    let (s, v) = post(
        &l.app,
        "/api/machines",
        CAROL,
        json!({ "name": "x", "os": "windows", "os_variant": "win10-22h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // The system's minimum size applies as for a fresh install.
    let (s, v) = post(
        &l.app,
        "/api/machines",
        CAROL,
        json!({ "name": "tiny", "os": "windows", "os_variant": "win11-24h2", "size": "custom",
                "resources": { "vcpus": 2, "memory_mib": 4096, "disk_gib": 20 }, "base_image_id": iid }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("at least"), "{v}");

    // Only its creator or an admin may rename or delete it; never while machines use it.
    let uri = format!("/api/images/{iid}");
    let (s, v) = call(
        &l.app,
        "PATCH",
        &uri,
        Some(CAROL),
        Some(json!({ "name": "mine" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = call(
        &l.app,
        "PATCH",
        &uri,
        Some(BOB),
        Some(json!({ "description": "v2" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["custom"]["description"], "v2");
    let (s, v) = call(&l.app, "DELETE", &uri, Some(CAROL), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    let (s, v) = call(&l.app, "DELETE", &uri, Some(BOB), None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("from-office"),
        "{v}"
    );
    // Members can't delete catalog images.
    let gid = cat_golden.image.id;
    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{gid}"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Independent of its parent: with the source machine gone, the catalog golden can be
    // deleted while the custom image (and its clone) stay.
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/machines/{mid}"),
        Some(BOB),
        Some(json!({ "confirm_name": "office" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_job(&l.app, v["id"].as_str().unwrap()).await;
    let (s, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{gid}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    assert!(image(&l, &iid).await.is_some());
    // Making machines from it needs no catalog image.
    let (_, job) = create(
        &l,
        BOB,
        json!({ "name": "again", "os": "windows", "os_variant": "win11-24h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    // Once nothing uses it, its creator deletes it with its file.
    for (id, name, who) in [(c["id"].as_str().unwrap().to_owned(), "from-office", CAROL)] {
        let (_, v) = call(
            &l.app,
            "DELETE",
            &format!("/api/machines/{id}"),
            Some(who),
            Some(json!({ "confirm_name": name })),
        )
        .await;
        wait_job(&l.app, v["id"].as_str().unwrap()).await;
    }
    let (_, list) = get(&l.app, "/api/machines", BOB).await;
    let again = list
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "again")
        .unwrap()
        .clone();
    let (_, v) = call(
        &l.app,
        "DELETE",
        &format!("/api/machines/{}", again["id"].as_str().unwrap()),
        Some(BOB),
        Some(json!({ "confirm_name": "again" })),
    )
    .await;
    wait_job(&l.app, v["id"].as_str().unwrap()).await;
    let (s, v) = call(&l.app, "DELETE", &uri, Some(BOB), None).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    assert!(!path.exists());
}

#[tokio::test]
async fn refusals_explain_themselves() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;

    // Imported machines (not created in Testlab) are refused.
    let imported_id = Uuid::new_v4();
    let (_, alice) = get(&l.app, "/api/me", ALICE).await;
    db::insert_machine(
        &l.app.state.db,
        &lab_core::Machine {
            id: imported_id,
            name: "foreign-box".into(),
            owner_id: alice["id"].as_str().unwrap().parse().unwrap(),
            owner_login: ALICE.into(),
            os: lab_core::OsFamily::Linux,
            os_variant: "imported".into(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: db::LOCAL_NODE_ID.into(),
            node_name: "Local host".into(),
            backend_ref: "foreign-box".into(),
            state: MachineState::Running,
            resources: Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 24,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: false,
            imported: true,
            created_at: db::now(),
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: db::now(),
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::normal(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
        },
    )
    .await
    .unwrap();
    let (s, v) = make(&l, ALICE, &imported_id.to_string(), "from-imported").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("wasn't created"),
        "{v}"
    );

    let w = windows(&l, BOB, "w").await;
    let mid = w["id"].as_str().unwrap();
    let (s, v) = make(&l, BOB, mid, "  ").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = make(&l, BOB, mid, "Same").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let (s, v) = make(&l, BOB, mid, "same").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("already"), "{v}");

    // A leftover safety snapshot (from an interrupted attempt) must be dealt with first.
    let vm = w["backend_ref"].as_str().unwrap();
    lab_core::SnapshotProvider::snapshot(&*l.app.provider, vm, SAFETY_SNAPSHOT, "left over")
        .await
        .unwrap();
    let (s, v) = make(&l, BOB, mid, "Other").await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains(SAFETY_SNAPSHOT),
        "{v}"
    );
}

#[tokio::test]
async fn a_stopped_machine_is_started_for_sysprep_and_stopped_again() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let w = windows(&l, BOB, "w").await;
    let mid = w["id"].as_str().unwrap();
    let vm = w["backend_ref"].as_str().unwrap().to_owned();
    let job = act(&l.app, &format!("/api/machines/{mid}/stop"), BOB, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    l.app.provider.clear_calls();
    let (s, v) = make(&l, BOB, mid, "From stopped").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(l.app.provider.calls().contains(&format!("start:{vm}")));
    assert_eq!(l.app.provider.vm(&vm).unwrap().state, MachineState::Stopped);
    assert_eq!(machine(&l, mid).await["state"], "stopped");
}

#[tokio::test]
async fn a_failure_puts_the_machine_back_and_leaves_no_image() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let w = windows(&l, BOB, "w").await;
    let mid = w["id"].as_str().unwrap();
    let vm = w["backend_ref"].as_str().unwrap().to_owned();
    *l.app.provider.fail_method.lock().unwrap() = Some(("flatten_disk".into(), "disk full".into()));
    let (s, v) = make(&l, BOB, mid, "Broken").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    assert!(job.error.unwrap().message.contains("disk full"));
    assert!(image(&l, &iid).await.is_none(), "the image row is removed");
    let fake = l.app.provider.vm(&vm).unwrap();
    assert_eq!(
        fake.state,
        MachineState::Running,
        "reverted to the running snapshot"
    );
    assert!(fake.snapshots.iter().all(|s| s.name != SAFETY_SNAPSHOT));
    assert_eq!(machine(&l, mid).await["state"], "running");
    let golden_dir = l.dir.path().join("images/golden");
    let left: Vec<_> = std::fs::read_dir(&golden_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("custom-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test]
async fn cancel_puts_the_machine_back() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let w = windows(&l, BOB, "w").await;
    let mid = w["id"].as_str().unwrap();
    let vm = w["backend_ref"].as_str().unwrap().to_owned();
    *l.app.provider.op_delay.lock().unwrap() = std::time::Duration::from_millis(300);
    let (s, v) = make(&l, BOB, mid, "Cancelled").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let jid = v["job"]["id"].as_str().unwrap();
    // Cancel once the safety snapshot exists.
    for _ in 0..100 {
        if l.app
            .provider
            .vm(&vm)
            .unwrap()
            .snapshots
            .iter()
            .any(|s| s.name == SAFETY_SNAPSHOT)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (s, _) = post(&l.app, &format!("/api/jobs/{jid}/cancel"), BOB, json!({})).await;
    assert!(s.is_success(), "{s}");
    let job = wait_job(&l.app, jid).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");
    // Cleanup finishes in the background.
    for _ in 0..200 {
        let fake = l.app.provider.vm(&vm).unwrap();
        if image(&l, &iid).await.is_none()
            && fake.snapshots.iter().all(|s| s.name != SAFETY_SNAPSHOT)
        {
            assert_eq!(fake.state, MachineState::Running);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("not cleaned up after cancel");
}

#[tokio::test]
async fn baked_packs_in_an_image_come_with_its_clones() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let w = windows(&l, BOB, "w").await;
    let mid: Uuid = w["id"].as_str().unwrap().parse().unwrap();

    // Seed a software pack + profile + installed machine_pack on `w`.
    let (s, pack_v) = post(
        &l.app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "sample-agent",
                "name": "Sample Agent",
                "os": {
                    "windows": {
                        "mode": "automatic",
                        "shell": "powershell",
                        "install": { "script": "exit 0" },
                        "health_check": { "script": "exit 0" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{pack_v}");
    let pack_id: Uuid = pack_v["id"].as_str().unwrap().parse().unwrap();
    let (s, prof_v) = post(
        &l.app,
        "/api/pack-profiles",
        ALICE,
        json!({ "pack_id": pack_id, "name": "Prod" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{prof_v}");
    let profile: Uuid = prof_v["id"].as_str().unwrap().parse().unwrap();

    crate::packs::store::upsert_machine_pack(
        &l.app.state.db,
        &crate::packs::store::UpsertMachinePack {
            machine_id: mid,
            pack_id,
            profile_id: Some(profile),
            state: lab_core::HealthState::Installed,
            healthy: true,
            deferred_start: false,
            version: Some("2.18.1".to_owned()),
            summary: Some("Installed".to_owned()),
            health: None,
            options: std::collections::BTreeMap::new(),
            installed_at: Some(db::now()),
            checked_at: Some(db::now()),
        },
    )
    .await
    .unwrap();

    let (_, v) = make(&l, BOB, &mid.to_string(), "With pack").await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let img = image(&l, &iid).await.unwrap();
    let baked = img["baked_packs"].as_array().unwrap();
    assert_eq!(baked.len(), 1, "{img}");
    assert_eq!(baked[0]["pack_id"], pack_id.to_string());
    assert_eq!(baked[0]["profile_id"], profile.to_string());
    assert_eq!(baked[0]["version"], "2.18.1");
    assert_eq!(baked[0]["ready_for_clones"], false, "{img}");

    let (c, _) = create(
        &l,
        BOB,
        json!({ "name": "c", "os": "windows", "os_variant": "win11-24h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    let c = machine(&l, c["id"].as_str().unwrap()).await;
    assert_eq!(c["packs"][0]["state"], "installed", "{c}");
    let (_, ps) = get(
        &l.app,
        &format!("/api/machines/{}/packs", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(ps[0]["version"], "2.18.1", "{ps}");
    assert_eq!(ps[0]["deferred_start"], false, "{ps}");

    // Deferred start (not restarted): the image (and its clones) preserve deferred_start = true.
    crate::packs::store::upsert_machine_pack(
        &l.app.state.db,
        &crate::packs::store::UpsertMachinePack {
            machine_id: mid,
            pack_id,
            profile_id: Some(profile),
            state: lab_core::HealthState::Installed,
            healthy: true,
            deferred_start: true,
            version: Some("2.18.1".to_owned()),
            summary: Some("Installed".to_owned()),
            health: None,
            options: std::collections::BTreeMap::new(),
            installed_at: Some(db::now()),
            checked_at: Some(db::now()),
        },
    )
    .await
    .unwrap();
    let (_, v) = make(&l, BOB, &mid.to_string(), "First boot").await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["baked_packs"][0]["ready_for_clones"], true, "{img}");
    let (c, _) = create(
        &l,
        BOB,
        json!({ "name": "c2", "os": "windows", "os_variant": "win11-24h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    let (_, ps) = get(
        &l.app,
        &format!("/api/machines/{}/packs", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert!(
        ps[0]["summary"].as_str().unwrap().contains("first boot"),
        "{ps}"
    );

    // Restarting the source clears deferred_start: a later image records deferred_start = false.
    let job = act(
        &l.app,
        &format!("/api/machines/{mid}/reboot"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, v) = make(&l, BOB, &mid.to_string(), "After restart").await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["baked_packs"][0]["ready_for_clones"], false, "{img}");
}

#[tokio::test]
async fn linux_server_and_desktop_make_image_and_clone_with_cloud_init_seed() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    get(&l.app, "/api/me", CAROL).await;
    fake_golden(&l, "ubuntu-24.04-server").await;
    fake_golden(&l, "ubuntu-24.04-desktop").await;

    for (variant, size, src_name, img_name, clone_name) in [
        (
            "ubuntu-24.04-server",
            "small",
            "srv-dev",
            "Ubuntu Server + Docker",
            "srv-clone",
        ),
        (
            "ubuntu-24.04-desktop",
            "medium",
            "desk-dev",
            "Ubuntu Desktop + IDE",
            "desk-clone",
        ),
    ] {
        let src = linux_vm(&l, BOB, src_name, variant, size).await;
        let mid = src["id"].as_str().unwrap();
        let vm = src["backend_ref"].as_str().unwrap();
        assert_eq!(machine(&l, mid).await["state"], "running");

        // Someone else can't make a base image from Bob's machine.
        let (s, v) = make(&l, CAROL, mid, "Carol's Linux").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

        l.app.provider.clear_calls();
        l.app.provider.execs.lock().unwrap().clear();
        let (s, v) = make(&l, BOB, mid, img_name).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        assert_eq!(v["image"]["state"], "pending");
        assert_eq!(v["job"]["kind"], "make_image");
        assert_eq!(
            v["job"]["steps"].as_array().unwrap().len(),
            LINUX_MAKE_STEPS.len()
        );
        let iid = v["image"]["id"].as_str().unwrap().to_owned();
        let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
        assert_eq!(job.state, JobState::Succeeded, "{job:?}");

        // Generalization script ran inside the Linux guest via /bin/sh -c.
        let execs = l.app.provider.execs.lock().unwrap().clone();
        let generalize_exec = execs
            .iter()
            .find(|(target, prog, args)| {
                target == vm
                    && prog == "/bin/sh"
                    && args
                        .get(1)
                        .is_some_and(|s| s.starts_with(LINUX_GENERALIZE_MARKER))
            })
            .expect("Linux generalization script must run via guest agent");
        let script = &generalize_exec.2[1];
        assert!(script.contains("cloud-init clean --logs --seed"));
        assert!(script.contains(": > /etc/machine-id"));
        assert!(script.contains("rm -f /etc/ssh/ssh_host_*"));
        assert!(script.contains("sync"));

        // Safety snapshot -> flatten -> revert -> delete_snapshot, machine back running.
        let calls: Vec<String> = l
            .app
            .provider
            .calls()
            .into_iter()
            .filter(|c| {
                ["snapshot:", "flatten_disk:", "revert:", "delete_snapshot:"]
                    .iter()
                    .any(|p| c.starts_with(p))
            })
            .collect();
        assert_eq!(
            calls,
            [
                format!("snapshot:{vm}"),
                format!("flatten_disk:{vm}"),
                format!("revert:{vm}"),
                format!("delete_snapshot:{vm}")
            ]
        );
        assert_eq!(machine(&l, mid).await["state"], "running");
        let (_, snaps) = get(&l.app, &format!("/api/machines/{mid}/snapshots"), BOB).await;
        assert!(!snaps.to_string().contains(SAFETY_SNAPSHOT), "{snaps}");

        // Image metadata preserves os = linux and os_variant (server vs desktop).
        let img = image(&l, &iid).await.unwrap();
        assert_eq!(img["state"], "ready", "{img}");
        assert_eq!(img["catalog_id"], variant);
        assert_eq!(img["custom"]["os"], "linux");
        assert_eq!(img["custom"]["source_machine_name"], src_name);
        let path = std::path::PathBuf::from(img["path"].as_str().unwrap());
        assert!(path.starts_with(l.dir.path().join("images/golden")));
        assert!(std::fs::metadata(&path).unwrap().permissions().readonly());

        // Job log never leaks host paths.
        let (_, log) = get(&l.app, &format!("/api/jobs/{}/log", job.id), BOB).await;
        let data = l.dir.path().to_string_lossy().to_string();
        assert!(!log.to_string().contains(&data), "host path leaked: {log}");

        // Clone from the custom Linux base image gets a cloud-init seed ISO with chpasswd.
        let (clone, job) = create(
            &l,
            CAROL,
            json!({
                "name": clone_name,
                "os": "linux",
                "os_variant": variant,
                "size": size,
                "base_image_id": iid
            }),
        )
        .await;
        assert_eq!(job.state, JobState::Succeeded, "{job:?}");
        assert_eq!(clone["os"], "linux");
        assert_eq!(clone["os_variant"], variant);
        let cid: Uuid = clone["id"].as_str().unwrap().parse().unwrap();
        let g = store::get_guest(&l.app.state.db, &l.app.state.secrets, cid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(g.image_id.unwrap().to_string(), iid);
        assert_eq!(g.username, "labadmin");
        let iso = std::fs::read(g.seed_path.unwrap()).unwrap();
        let text = String::from_utf8_lossy(&iso);
        assert!(text.contains("#cloud-config"));
        assert!(text.contains(&format!("hostname: \"{}\"", g.hostname)));
        assert!(text.contains("chpasswd:"));
        assert!(text.contains(&g.password));
        assert_eq!(image(&l, &iid).await.unwrap()["used_by"], 1);
    }
}

#[tokio::test]
async fn a_stopped_linux_machine_is_started_generalized_and_stopped_again() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "ubuntu-24.04-server").await;
    let src = linux_vm(&l, BOB, "srv-stopped", "ubuntu-24.04-server", "small").await;
    let mid = src["id"].as_str().unwrap();
    let vm = src["backend_ref"].as_str().unwrap().to_owned();
    let job = act(&l.app, &format!("/api/machines/{mid}/stop"), BOB, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    l.app.provider.clear_calls();
    let (s, v) = make(&l, BOB, mid, "Linux from stopped").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(l.app.provider.calls().contains(&format!("start:{vm}")));
    assert_eq!(l.app.provider.vm(&vm).unwrap().state, MachineState::Stopped);
    assert_eq!(machine(&l, mid).await["state"], "stopped");
}

#[tokio::test]
async fn linux_failure_and_cancel_put_the_machine_back() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "ubuntu-24.04-server").await;
    let src = linux_vm(&l, BOB, "srv-fail", "ubuntu-24.04-server", "small").await;
    let mid = src["id"].as_str().unwrap();
    let vm = src["backend_ref"].as_str().unwrap().to_owned();

    // 1. Failure during generalization reverts the machine and cleans up the image row.
    *l.app.provider.exec_handler.lock().unwrap() = Some(std::sync::Arc::new(|prog, args| {
        if prog == "/bin/sh"
            && args
                .get(1)
                .is_some_and(|s| s.starts_with(LINUX_GENERALIZE_MARKER))
        {
            return Some(lab_core::ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "cloud-init: command not found\n".into(),
            });
        }
        None
    }));
    let (s, v) = make(&l, BOB, mid, "Broken Linux").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    assert!(
        job.error
            .unwrap()
            .message
            .contains("cloud-init: command not found")
    );
    assert!(image(&l, &iid).await.is_none());
    let fake = l.app.provider.vm(&vm).unwrap();
    assert_eq!(fake.state, MachineState::Running);
    assert!(fake.snapshots.iter().all(|s| s.name != SAFETY_SNAPSHOT));
    assert_eq!(machine(&l, mid).await["state"], "running");

    // 2. Cancellation after safety snapshot reverts the machine and deletes the snapshot.
    l.app.provider.exec_handler.lock().unwrap().take();
    *l.app.provider.op_delay.lock().unwrap() = std::time::Duration::from_millis(300);
    let (s, v) = make(&l, BOB, mid, "Cancelled Linux").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let jid = v["job"]["id"].as_str().unwrap();
    for _ in 0..100 {
        if l.app
            .provider
            .vm(&vm)
            .unwrap()
            .snapshots
            .iter()
            .any(|s| s.name == SAFETY_SNAPSHOT)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (s, _) = post(&l.app, &format!("/api/jobs/{jid}/cancel"), BOB, json!({})).await;
    assert!(s.is_success(), "{s}");
    let job = wait_job(&l.app, jid).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");
    for _ in 0..200 {
        let fake = l.app.provider.vm(&vm).unwrap();
        if image(&l, &iid).await.is_none()
            && fake.snapshots.iter().all(|s| s.name != SAFETY_SNAPSHOT)
        {
            assert_eq!(fake.state, MachineState::Running);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("Linux machine not cleaned up after cancel");
}

#[tokio::test]
async fn linux_pack_pre_image_generalize_runs_and_marks_generalized() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "ubuntu-24.04-server").await;
    let src = linux_vm(&l, BOB, "srv-pack", "ubuntu-24.04-server", "small").await;
    let mid: Uuid = src["id"].as_str().unwrap().parse().unwrap();

    let (s, pack_v) = post(
        &l.app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "linux-svc",
                "name": "Linux Service",
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "install": { "script": "exit 0" },
                        "pre_image_generalize": { "script": "echo GENERALIZE_MARKER_OK" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{pack_v}");
    let pack_id: Uuid = pack_v["id"].as_str().unwrap().parse().unwrap();
    let (s, prof_v) = post(
        &l.app,
        "/api/pack-profiles",
        ALICE,
        json!({ "pack_id": pack_id, "name": "LinuxProd" }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{prof_v}");
    let profile: Uuid = prof_v["id"].as_str().unwrap().parse().unwrap();

    crate::packs::store::upsert_machine_pack(
        &l.app.state.db,
        &crate::packs::store::UpsertMachinePack {
            machine_id: mid,
            pack_id,
            profile_id: Some(profile),
            state: lab_core::HealthState::Installed,
            healthy: true,
            deferred_start: false,
            version: Some("3.1.0".to_owned()),
            summary: Some("Running".to_owned()),
            health: None,
            options: std::collections::BTreeMap::new(),
            installed_at: Some(db::now()),
            checked_at: Some(db::now()),
        },
    )
    .await
    .unwrap();

    let (s, v) = make(&l, BOB, &mid.to_string(), "Ubuntu + Pack").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    let job = wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["baked_packs"][0]["pack_id"], pack_id.to_string());
    assert_eq!(img["baked_packs"][0]["profile_id"], profile.to_string());
    assert_eq!(img["baked_packs"][0]["version"], "3.1.0");
    assert_eq!(img["baked_packs"][0]["ready_for_clones"], true, "{img}");

    let (c, job) = create(
        &l,
        BOB,
        json!({
            "name": "srv-pack-clone",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "base_image_id": iid
        }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, ps) = get(
        &l.app,
        &format!("/api/machines/{}/packs", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(ps[0]["version"], "3.1.0", "{ps}");
    assert!(
        ps[0]["summary"].as_str().unwrap().contains("first boot"),
        "{ps}"
    );
}
