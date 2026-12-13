//! Integration tests for custom ISOs, Boot from ISO, optical media attach/eject,
//! and generic `MakeImage` (`Auto` / `Raw` stopped & running) + raw base image cloning.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{
    BaseImageBootMode, DiskBus, Image, ImageKind, ImageState, JobKind, JobState, MachineState,
    OsFamily, TokenScope,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::images::{Lib, lib_app};
use super::*;
use labd::auth::CompositeAuth;
use labd::images::store;
use labd::state::{AppState, Deps};

async fn find_ready_image(l: &Lib, id: &str) -> Value {
    let (s, imgs) = get(&l.app, "/api/images", ALICE).await;
    assert_eq!(s, StatusCode::OK, "{imgs}");
    let img = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("image {id} not found in {imgs}"));
    assert_eq!(img["state"], "ready", "{img}");
    img
}

async fn create_bearer_router(
    app: &TestApp,
    user_id: Uuid,
    name: &str,
    scopes: &[TokenScope],
) -> (axum::Router, String) {
    let (_, raw_token) = db::create_token(&app.state.db, user_id, name, scopes, None, None)
        .await
        .unwrap();
    let bearer_state = AppState::try_new(Deps {
        config: app.state.config.clone(),
        db: app.state.db.clone(),
        nodes: app.state.nodes.clone(),
        auth: Arc::new(CompositeAuth::new(app.state.db.clone(), None)),
        probe: app.probe.clone(),
        images: app.state.images.clone(),
        secrets: app.state.secrets.clone(),
    })
    .unwrap();
    (labd::app(bearer_state), raw_token)
}

async fn send_bearer(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        b.body(Body::from(v.to_string())).unwrap()
    } else {
        b.body(Body::empty()).unwrap()
    };
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

async fn upload_custom_iso(
    app: &TestApp,
    user: &str,
    name: &str,
    os: &str,
    description: &str,
    bytes: &[u8],
) -> Value {
    let sha = hex::encode(Sha256::digest(bytes));
    let (s, start) = post(
        app,
        "/api/images/uploads",
        user,
        json!({
            "purpose": "iso",
            "size_bytes": bytes.len(),
            "sha256": sha,
            "os": os,
            "name": name,
            "description": description,
            "file_name": "custom-installer.iso",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "start upload failed: {start}");
    let upload_id = start["upload_id"].as_str().unwrap();

    let patch_req = Request::builder()
        .method("PATCH")
        .uri(format!("/api/images/uploads/{upload_id}?offset=0"))
        .header(TEST_USER_HEADER, user)
        .header("X-Chunk-Sha256", &sha)
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    let patch_resp = app.router.clone().oneshot(patch_req).await.unwrap();
    assert_eq!(patch_resp.status(), StatusCode::NO_CONTENT);

    let (s, done) = post(
        app,
        &format!("/api/images/uploads/{upload_id}/complete"),
        user,
        json!({ "sha256": sha, "parts": [] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "complete upload failed: {done}");
    done
}

#[tokio::test]
async fn custom_iso_upload_register_edit_auth_and_delete_protection() {
    let l = lib_app().await;
    let (_, alice) = get(&l.app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    get(&l.app, "/api/me", BOB).await;

    // 1. Non-admin member cannot upload or register a custom ISO (403).
    let (s, err) = post(
        &l.app,
        "/api/images/uploads",
        BOB,
        json!({
            "purpose": "iso",
            "size_bytes": 16,
            "os": "linux",
            "name": "Member ISO",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");

    let iso_file = l.dir.path().join("host-fedora.iso");
    std::fs::write(&iso_file, b"fake-fedora-iso-payload").unwrap();
    let (s, err) = post(
        &l.app,
        "/api/images/register",
        BOB,
        json!({
            "path": iso_file.to_string_lossy(),
            "name": "Member Host ISO",
            "os": "linux",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");

    // 2. Even an admin Bearer token with all scopes is blocked on human-only upload/register routes (403).
    let (bearer_router, admin_tok) = create_bearer_router(
        &l.app,
        alice_id,
        "admin-all",
        &[
            TokenScope::Read,
            TokenScope::Vm,
            TokenScope::Packs,
            TokenScope::Guest,
        ],
    )
    .await;
    let (s, err) = send_bearer(
        &bearer_router,
        "POST",
        "/api/images/uploads",
        &admin_tok,
        Some(json!({
            "purpose": "iso",
            "size_bytes": 16,
            "os": "linux",
            "name": "Token ISO",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");
    let (s, err) = send_bearer(
        &bearer_router,
        "POST",
        "/api/images/register",
        &admin_tok,
        Some(json!({
            "path": iso_file.to_string_lossy(),
            "name": "Token Host ISO",
            "os": "linux",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{err}");

    // 3. Human admin uploads a custom ISO via chunked upload.
    let uploaded = upload_custom_iso(
        &l.app,
        ALICE,
        "Fedora 42 Live",
        "linux",
        "x86_64 workstation ISO",
        b"fedora-42-live-iso-bytes-0123456789",
    )
    .await;
    let up_id = uploaded["id"].as_str().unwrap().to_owned();
    assert_eq!(uploaded["catalog_id"], "custom");
    assert_eq!(uploaded["kind"], "iso");
    assert_eq!(uploaded["state"], "ready");
    assert_eq!(uploaded["managed"], true);
    assert_eq!(uploaded["custom_iso"]["os"], "linux");
    assert_eq!(
        uploaded["custom_iso"]["description"],
        "x86_64 workstation ISO"
    );

    // 4. Human admin registers a second custom ISO by host path (managed == false).
    let (s, reg_job) = post(
        &l.app,
        "/api/images/register",
        ALICE,
        json!({
            "path": iso_file.to_string_lossy(),
            "name": "Host Fedora ISO",
            "os": "linux",
            "description": "Mounted on host disk",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{reg_job}");
    let job = wait_job(&l.app, reg_job["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");

    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let reg_img = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "Host Fedora ISO")
        .expect("registered custom ISO listed");
    let reg_id = reg_img["id"].as_str().unwrap().to_owned();
    assert_eq!(reg_img["catalog_id"], "custom");
    assert_eq!(reg_img["kind"], "iso");
    assert_eq!(reg_img["managed"], false);
    assert_eq!(reg_img["state"], "ready");
    assert_eq!(reg_img["custom_iso"]["os"], "linux");

    // 5. Case-insensitive uniqueness within custom ISOs blocks duplicate name,
    //    while PATCH updates name, description, and OS family.
    let (s, err) = call(
        &l.app,
        "PATCH",
        &format!("/api/images/{reg_id}"),
        Some(ALICE),
        Some(json!({ "name": "fedora 42 live" })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["field"], "name");

    let (s, patched) = call(
        &l.app,
        "PATCH",
        &format!("/api/images/{reg_id}"),
        Some(ALICE),
        Some(json!({
            "name": "Win11 Custom ISO",
            "description": "Updated description",
            "os": "windows",
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "Win11 Custom ISO");
    assert_eq!(patched["custom_iso"]["description"], "Updated description");
    assert_eq!(patched["custom_iso"]["os"], "windows");

    // Non-admin and Bearer tokens cannot PATCH or DELETE custom ISOs (403).
    let (s, _) = call(
        &l.app,
        "PATCH",
        &format!("/api/images/{reg_id}"),
        Some(BOB),
        Some(json!({ "name": "Bob Rename" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send_bearer(
        &bearer_router,
        "DELETE",
        &format!("/api/images/{reg_id}"),
        &admin_tok,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // 6. Custom ISO can share a display name with a custom base image (kind-scoped uniqueness).
    let golden_path = l.dir.path().join("images/golden/shared-name.qcow2");
    std::fs::create_dir_all(golden_path.parent().unwrap()).unwrap();
    std::fs::write(&golden_path, b"qcow2").unwrap();
    store::insert_image(
        &l.app.state.db,
        &store::ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "custom".into(),
                kind: ImageKind::Golden,
                name: "Fedora 42 Live".into(),
                path: golden_path.to_string_lossy().into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(5),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: Some(lab_core::CustomImageInfo {
                    description: "Same display name as ISO".into(),
                    os: OsFamily::Linux,
                    created_by: alice_id,
                    created_by_login: ALICE.into(),
                    source_machine_id: Uuid::new_v4(),
                    source_machine_name: "src".into(),
                    disk_gib: 20,
                    boot_mode: BaseImageBootMode::Raw,
                    hardware: None,
                }),
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .expect("custom base image and custom ISO may share display name");

    // 7. Deleting an unused custom ISO works; deleting a mounted ISO returns 409 until ejected.
    let (s, created) = post(
        &l.app,
        "/api/machines",
        BOB,
        json!({
            "name": "iso-lock-vm",
            "os": "linux",
            "size": "small",
            "iso_image_id": up_id,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let mjob = wait_job(&l.app, created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(mjob.state, JobState::Succeeded, "{mjob:?}");
    let mid = created["machine"]["id"].as_str().unwrap();

    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let mounted = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == up_id)
        .unwrap();
    assert_eq!(mounted["used_by"], 1);
    assert_eq!(mounted["used_by_names"], json!(["iso-lock-vm"]));

    let (s, err) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{up_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    // Eject the ISO, then delete succeeds (204).
    let (s, ejected) = post(
        &l.app,
        &format!("/api/machines/{mid}/media/eject"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ejected}");
    assert!(
        ejected.get("attached_media").is_none(),
        "empty attached_media is omitted: {ejected}"
    );

    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{up_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Unused host-registered ISO deletes without touching the host file.
    let (s, _) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{reg_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(
        iso_file.exists(),
        "deleting unmanaged host-registered ISO must not remove host file"
    );
}

#[tokio::test]
async fn iso_boot_hardware_defaults_validation_media_endpoints_and_token_scopes() {
    let l = lib_app().await;
    let (_, alice) = get(&l.app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();

    let lin_iso =
        upload_custom_iso(&l.app, ALICE, "Debian 13 Netinst", "linux", "", b"deb-iso").await;
    let lin_iso_id = lin_iso["id"].as_str().unwrap();

    let win_iso =
        upload_custom_iso(&l.app, ALICE, "Windows 11 LTSC", "windows", "", b"win-iso").await;
    let win_iso_id = win_iso["id"].as_str().unwrap();

    // Seed a ready virtio-win catalog ISO so Windows ISO boot auto-attaches it on sdb.
    let virtio_path = l.dir.path().join("images/iso/virtio-win.iso");
    std::fs::create_dir_all(virtio_path.parent().unwrap()).unwrap();
    std::fs::write(&virtio_path, b"virtio-win-bytes").unwrap();
    let virtio_id = Uuid::new_v4();
    store::insert_image(
        &l.app.state.db,
        &store::ImageRecord {
            image: Image {
                id: virtio_id,
                catalog_id: "virtio-win".into(),
                kind: ImageKind::Iso,
                name: "virtio-win drivers".into(),
                path: virtio_path.to_string_lossy().into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(16),
                sha256: Some(hex::encode(Sha256::digest(b"virtio-win-bytes"))),
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: vec![],
                required_node_labels: vec![],
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();

    // Validation rejections (400): macOS, non-empty packs, mutually exclusive iso + base_image_id.
    for bad in [
        json!({ "name": "bad-mac", "os": "macos", "size": "small", "iso_image_id": lin_iso_id }),
        json!({
            "name": "bad-packs",
            "os": "linux",
            "size": "small",
            "iso_image_id": lin_iso_id,
            "packs": [Uuid::new_v4()],
        }),
        json!({
            "name": "bad-both",
            "os": "linux",
            "size": "small",
            "iso_image_id": lin_iso_id,
            "base_image_id": Uuid::new_v4(),
        }),
    ] {
        let (s, err) = post(&l.app, "/api/machines", ALICE, bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{err}");
    }

    // 1. Linux ISO boot: Virtio default, no Secure Boot / TPM, 2-step create, no clean snapshot, 404 login.
    let (s, lin_created) = post(
        &l.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "deb-install",
            "os": "linux",
            "size": "small",
            "iso_image_id": lin_iso_id,
            "take_clean_snapshot": true,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{lin_created}");
    let lin_job = wait_job(&l.app, lin_created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(lin_job.state, JobState::Succeeded, "{lin_job:?}");
    assert_eq!(lin_job.steps.len(), 2, "ISO boot must use 2-step create");

    let lin_id = lin_created["machine"]["id"].as_str().unwrap();
    let (s, lin_m) = get(&l.app, &format!("/api/machines/{lin_id}"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{lin_m}");
    assert_eq!(lin_m["state"], "running");
    assert_eq!(lin_m["iso_boot"], true);
    assert_eq!(lin_m["os_variant"], "custom-iso");
    assert_eq!(lin_m["hardware"]["disk_bus"], "virtio");
    assert_eq!(lin_m["hardware"]["secure_boot"], false);
    assert_eq!(lin_m["hardware"]["tpm"], false);
    assert_eq!(lin_m["attached_media"].as_array().unwrap().len(), 1);
    assert_eq!(lin_m["attached_media"][0]["target_dev"], "sda");
    assert_eq!(lin_m["attached_media"][0]["image_id"], lin_iso_id);

    // No clean snapshot taken for ISO-booted VMs, and login returns 404.
    let (_, snaps) = get(&l.app, &format!("/api/machines/{lin_id}/snapshots"), ALICE).await;
    assert_eq!(snaps.as_array().unwrap().len(), 0);
    let (s, _) = get(&l.app, &format!("/api/machines/{lin_id}/login"), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // 2. Windows ISO boot: SATA + Secure Boot + TPM + auto-attached virtio-win on sdb.
    let (s, win_created) = post(
        &l.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-install",
            "os": "windows",
            "size": "medium",
            "iso_image_id": win_iso_id,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{win_created}");
    let win_job = wait_job(&l.app, win_created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(win_job.state, JobState::Succeeded, "{win_job:?}");

    let win_id = win_created["machine"]["id"].as_str().unwrap();
    let (_, win_m) = get(&l.app, &format!("/api/machines/{win_id}"), ALICE).await;
    assert_eq!(win_m["hardware"]["disk_bus"], "sata");
    assert_eq!(win_m["hardware"]["secure_boot"], true);
    assert_eq!(win_m["hardware"]["tpm"], true);
    let win_media = win_m["attached_media"].as_array().unwrap();
    assert_eq!(win_media.len(), 2, "{win_m}");
    // Primary OS disk uses `sda` on SATA bus, so optical drives start at `sdb` and `sdc`.
    assert_eq!(win_media[0]["target_dev"], "sdb");
    assert_eq!(win_media[0]["image_id"], win_iso_id);
    assert_eq!(win_media[1]["target_dev"], "sdc");
    assert_eq!(win_media[1]["image_id"], virtio_id.to_string());

    // 3. Token scopes on optical media endpoints:
    //    lab:read can GET /media (200) but cannot attach/eject (403);
    //    lab:vm can attach (202 UpdateMedia job) and eject (200 Machine).
    let (read_router, read_tok) =
        create_bearer_router(&l.app, alice_id, "read-only", &[TokenScope::Read]).await;
    let (vm_router, vm_tok) = create_bearer_router(
        &l.app,
        alice_id,
        "vm-scope",
        &[TokenScope::Read, TokenScope::Vm],
    )
    .await;

    let (s, media_list) = send_bearer(
        &read_router,
        "GET",
        &format!("/api/machines/{lin_id}/media"),
        &read_tok,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{media_list}");
    assert_eq!(media_list.as_array().unwrap().len(), 1);

    let (s, _) = send_bearer(
        &read_router,
        "POST",
        &format!("/api/machines/{lin_id}/media"),
        &read_tok,
        Some(json!({ "image_id": virtio_id })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send_bearer(
        &read_router,
        "POST",
        &format!("/api/machines/{lin_id}/media/eject"),
        &read_tok,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Attach/swap via lab:vm token -> 202 UpdateMedia job.
    let (s, attach_job) = send_bearer(
        &vm_router,
        "POST",
        &format!("/api/machines/{lin_id}/media"),
        &vm_tok,
        Some(json!({ "image_id": virtio_id, "target_dev": "sda" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{attach_job}");
    assert_eq!(attach_job["kind"], "update_media");
    let done = wait_job(&l.app, attach_job["id"].as_str().unwrap()).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(done.kind, JobKind::UpdateMedia);

    let (_, after_swap) = get(&l.app, &format!("/api/machines/{lin_id}/media"), ALICE).await;
    assert_eq!(after_swap.as_array().unwrap().len(), 1);
    assert_eq!(after_swap[0]["image_id"], virtio_id.to_string());

    // Eject via lab:vm token -> 200 Machine with empty attached_media.
    let (s, ejected_m) = send_bearer(
        &vm_router,
        "POST",
        &format!("/api/machines/{lin_id}/media/eject"),
        &vm_tok,
        Some(json!({ "target_dev": "sda" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{ejected_m}");
    assert!(
        ejected_m.get("attached_media").is_none(),
        "empty attached_media is omitted: {ejected_m}"
    );
}

#[tokio::test]
async fn generic_make_image_raw_stopped_and_running_and_raw_base_clone() {
    let l = lib_app().await;
    get(&l.app, "/api/me", ALICE).await;

    let iso = upload_custom_iso(&l.app, ALICE, "Arch Linux 2026", "linux", "", b"arch-iso").await;
    let iso_id = iso["id"].as_str().unwrap();

    // Create an ISO-booted Linux VM with explicit SATA + Secure Boot hardware config.
    let (s, created) = post(
        &l.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "arch-gold-src",
            "os": "linux",
            "size": "small",
            "iso_image_id": iso_id,
            "disk_bus": "sata",
            "secure_boot": true,
            "tpm": true,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    assert_eq!(
        wait_job(&l.app, created["job"]["id"].as_str().unwrap())
            .await
            .state,
        JobState::Succeeded
    );
    let src_id = created["machine"]["id"].as_str().unwrap().to_owned();
    let src_ref = created["machine"]["backend_ref"]
        .as_str()
        .unwrap()
        .to_owned();

    // Eject ISO after "installation".
    let (s, _) = post(
        &l.app,
        &format!("/api/machines/{src_id}/media/eject"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // 1. MakeImage on a RUNNING ISO-booted VM with mode: "auto" resolves to Raw (5-step running flow)
    //    and leaves the source machine Running with no leftover safety snapshot.
    l.app.provider.clear_calls();
    let (s, resp_run) = post(
        &l.app,
        &format!("/api/machines/{src_id}/make-image"),
        ALICE,
        json!({
            "name": "Arch Raw Running",
            "description": "Captured while running",
            "mode": "auto",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp_run}");
    let run_job = wait_job(&l.app, resp_run["job"]["id"].as_str().unwrap()).await;
    assert_eq!(run_job.state, JobState::Succeeded, "{run_job:?}");
    assert_eq!(
        run_job.steps.len(),
        5,
        "running raw make-image must use 5-step safety-snapshot flow"
    );
    let raw_run_id = resp_run["image"]["id"].as_str().unwrap().to_owned();
    let img_run = find_ready_image(&l, &raw_run_id).await;
    assert_eq!(img_run["catalog_id"], "custom");
    assert_eq!(img_run["custom"]["boot_mode"], "raw");
    assert_eq!(img_run["custom"]["hardware"]["disk_bus"], "sata");
    assert_eq!(img_run["custom"]["hardware"]["secure_boot"], true);
    assert_eq!(img_run["custom"]["hardware"]["tpm"], true);

    let (_, src_after_run) = get(&l.app, &format!("/api/machines/{src_id}"), ALICE).await;
    assert_eq!(src_after_run["state"], "running");
    assert!(
        l.app.provider.vm(&src_ref).unwrap().snapshots.is_empty(),
        "safety snapshot must be cleaned up after running raw capture"
    );

    // 2. Stop the source VM and capture with mode: "raw" -> 2-step stopped flatten (no safety snapshot).
    let stop_job = act(
        &l.app,
        &format!("/api/machines/{src_id}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    assert_eq!(stop_job.state, JobState::Succeeded);

    l.app.provider.clear_calls();
    let (s, resp_stop) = post(
        &l.app,
        &format!("/api/machines/{src_id}/make-image"),
        ALICE,
        json!({
            "name": "Arch Raw Stopped",
            "description": "Captured while stopped",
            "mode": "raw",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{resp_stop}");
    let stop_make_job = wait_job(&l.app, resp_stop["job"]["id"].as_str().unwrap()).await;
    assert_eq!(
        stop_make_job.state,
        JobState::Succeeded,
        "{stop_make_job:?}"
    );
    assert_eq!(
        stop_make_job.steps.len(),
        2,
        "stopped raw make-image must use 2-step direct flatten"
    );
    assert!(
        !l.app
            .provider
            .calls()
            .iter()
            .any(|c| c.starts_with("snapshot:") || c.starts_with("revert:")),
        "stopped raw make-image must not snapshot or revert: {:?}",
        l.app.provider.calls()
    );
    let raw_stop_id = resp_stop["image"]["id"].as_str().unwrap().to_owned();
    let img_stop = find_ready_image(&l, &raw_stop_id).await;
    assert_eq!(img_stop["custom"]["boot_mode"], "raw");

    // 3. Create a new machine from the Raw custom base image (omitting os_variant):
    //    inherits hardware config, takes cold clean snapshot before start, skips wait_ready,
    //    and tracks `used_by == 1` via `machines.base_image_id` (blocking image delete).
    let (s, clone_created) = post(
        &l.app,
        "/api/machines",
        ALICE,
        json!({
            "name": "arch-from-raw",
            "os": "linux",
            "size": "small",
            "base_image_id": raw_stop_id,
            "take_clean_snapshot": true,
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{clone_created}");
    let clone_job = wait_job(&l.app, clone_created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(clone_job.state, JobState::Succeeded, "{clone_job:?}");

    let clone_id = clone_created["machine"]["id"].as_str().unwrap();
    let (_, clone_m) = get(&l.app, &format!("/api/machines/{clone_id}"), ALICE).await;
    assert_eq!(clone_m["state"], "running");
    assert_eq!(clone_m["iso_boot"], false);
    assert_eq!(clone_m["hardware"]["disk_bus"], "sata");
    assert_eq!(clone_m["hardware"]["secure_boot"], true);
    assert_eq!(clone_m["hardware"]["tpm"], true);

    let (_, snaps) = get(
        &l.app,
        &format!("/api/machines/{clone_id}/snapshots"),
        ALICE,
    )
    .await;
    assert!(
        snaps
            .as_array()
            .unwrap()
            .iter()
            .any(|sn| sn["name"] == "clean"),
        "raw base image clone must take cold clean snapshot when requested: {snaps}"
    );

    // Base image `used_by` reflects the raw-boot clone and blocks DELETE with 409 Conflict.
    let (_, imgs) = get(&l.app, "/api/images", ALICE).await;
    let used_raw = imgs
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == raw_stop_id)
        .unwrap();
    assert_eq!(used_raw["used_by"], 1, "{used_raw}");
    assert_eq!(used_raw["used_by_names"], json!(["arch-from-raw"]));
    let (s, err) = call(
        &l.app,
        "DELETE",
        &format!("/api/images/{raw_stop_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");

    // Ensure DiskBus/MachineState imports used for exhaustive type verification.
    let _ = (DiskBus::Sata, MachineState::Stopped);
}
