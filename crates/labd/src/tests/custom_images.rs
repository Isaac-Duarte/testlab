//! WP-21: base images made from machines, against a real `ImageLibrary` on a temp folder
//! with the FakeProvider (sysprep = the fake VM switches itself off). Clones need seed discs,
//! so these tests skip without `xorriso`.

use axum::http::StatusCode;
use lab_core::{JobState, MachineState};
use serde_json::{Value, json};
use uuid::Uuid;

use super::images::{Lib, create, fake_golden, lib_app};
use super::*;
use crate::images::custom::SAFETY_SNAPSHOT;
use crate::images::{seed, store};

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
    // The system's minimum size applies as for a fresh install (WP-23).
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
    fake_golden(&l, "ubuntu-24.04-server").await;
    let (lin, job) = create(
        &l,
        BOB,
        json!({ "name": "lin", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small" }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (s, v) = make(&l, BOB, lin["id"].as_str().unwrap(), "lin").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("Linux"), "{v}");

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
    use lab_core::Provider as _;
    l.app
        .provider
        .snapshot(vm, SAFETY_SNAPSHOT, "left over")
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
        .filter_map(|e| e.ok())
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
async fn the_agent_in_an_image_comes_with_its_clones() {
    if !seed::xorriso_available() {
        return;
    }
    let l = lib_app().await;
    fake_golden(&l, "win11-24h2").await;
    let w = windows(&l, BOB, "w").await;
    let mid: Uuid = w["id"].as_str().unwrap().parse().unwrap();
    let profile = Uuid::new_v4();
    db::set_agent_profile(&l.app.state.db, mid, Some(profile))
        .await
        .unwrap();
    db::set_agent_state(
        &l.app.state.db,
        mid,
        lab_core::AgentState::Installed,
        Some(Some("2.18.1")),
    )
    .await
    .unwrap();
    let (_, v) = make(&l, BOB, &mid.to_string(), "With agent").await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["custom"]["agent_profile_id"], profile.to_string());
    assert_eq!(img["custom"]["agent_version"], "2.18.1");
    // Installed without Start on first boot (or restarted since): the image says the agent
    // already started on the source, and its clones don't promise a first-boot registration.
    assert_eq!(img["custom"]["agent_first_boot"], false, "{img}");
    let (c, _) = create(
        &l,
        BOB,
        json!({ "name": "c", "os": "windows", "os_variant": "win11-24h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    let c = machine(&l, c["id"].as_str().unwrap()).await;
    assert_eq!(c["agent_state"], "installed", "{c}");
    let (_, a) = get(
        &l.app,
        &format!("/api/machines/{}/agent", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert_eq!(a["version"], "2.18.1");
    assert!(a["message"].as_str().unwrap().contains("With agent"), "{a}");
    assert!(
        a["message"]
            .as_str()
            .unwrap()
            .contains("had already started on w"),
        "{a}"
    );

    // Start on first boot, not restarted: the image (and its clones) say so.
    crate::agent::set_start_on_boot(&l.app.state.db, mid, true)
        .await
        .unwrap();
    let (_, v) = make(&l, BOB, &mid.to_string(), "First boot").await;
    let iid = v["image"]["id"].as_str().unwrap().to_owned();
    wait_job(&l.app, v["job"]["id"].as_str().unwrap()).await;
    let img = image(&l, &iid).await.unwrap();
    assert_eq!(img["custom"]["agent_first_boot"], true, "{img}");
    let (c, _) = create(
        &l,
        BOB,
        json!({ "name": "c2", "os": "windows", "os_variant": "win11-24h2", "size": "small", "base_image_id": iid }),
    )
    .await;
    let (_, a) = get(
        &l.app,
        &format!("/api/machines/{}/agent", c["id"].as_str().unwrap()),
        BOB,
    )
    .await;
    assert!(a["message"].as_str().unwrap().contains("first boot"), "{a}");

    // Restarting the source after a first-boot install starts the agent: a later image
    // no longer claims first boot.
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
    assert_eq!(img["custom"]["agent_first_boot"], false, "{img}");
}
