//! Guest-interaction API tests: `exec`, `screenshot`, `files/push`, and `files/pull`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::ExecOutput;

use super::*;

async fn users(app: &TestApp) {
    for u in [ALICE, BOB, CAROL] {
        get(app, "/api/me", u).await;
    }
}

async fn get_bytes(
    app: &TestApp,
    uri: &str,
    user: Option<&str>,
) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(u) = user {
        req = req.header(TEST_USER_HEADER, u);
    }
    let resp = app
        .router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let cache_control = resp
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, content_type, cache_control, bytes)
}

async fn create_windows_ready(app: &TestApp, user: &str, name: &str) -> Value {
    let body = json!({
        "name": name,
        "os": "windows",
        "os_variant": "win11-24h2",
        "size": "medium",
        "take_clean_snapshot": false
    });
    let (s, v) = post(app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, m) = get(
        app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        user,
    )
    .await;
    m
}

async fn make_imported_running(app: &TestApp) -> String {
    get(app, "/api/me", ALICE).await;
    app.provider.add_existing(
        "hand-made-vm",
        MachineState::Running,
        Resources {
            vcpus: 2,
            memory_mib: 4096,
            disk_gib: 32,
        },
    );
    let r = reconciler::reconcile_once(&app.state).await.unwrap();
    assert_eq!(r.imported, 1);
    let (_, list) = get(app, "/api/machines", ALICE).await;
    list.as_array()
        .unwrap()
        .iter()
        .find(|m| m["backend_ref"] == "hand-made-vm")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

// ---------- exec ----------

#[tokio::test]
async fn exec_direct_and_shell_modes_on_linux_and_windows() {
    let app = test_app().await;
    users(&app).await;

    let linux_vm = create_ready(&app, BOB, "lin-box").await;
    let lin_id = linux_vm["id"].as_str().unwrap();
    let lin_ref = linux_vm["backend_ref"].as_str().unwrap().to_owned();

    let win_vm = create_windows_ready(&app, BOB, "win-box").await;
    let win_id = win_vm["id"].as_str().unwrap();
    let win_ref = win_vm["backend_ref"].as_str().unwrap().to_owned();

    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        Some(ExecOutput {
            exit_code: 7,
            stdout: format!("OUT:{prog}:{}", args.join("|")),
            stderr: "warn".into(),
        })
    }));

    // 1. Direct args (shell: false default)
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/exec"),
        BOB,
        json!({ "command": "/usr/bin/env", "args": ["FOO=1", "uname", "-a"] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["exit_code"], 7);
    assert_eq!(v["stdout"], "OUT:/usr/bin/env:FOO=1|uname|-a");
    assert_eq!(v["stderr"], "warn");
    assert_eq!(v["truncated"], false);

    // 2. Linux shell mode (sh -lc)
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/exec"),
        BOB,
        json!({ "command": "echo hi | tr a-z A-Z", "shell": true, "timeout_secs": 30 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["stdout"], "OUT:/bin/sh:-lc|echo hi | tr a-z A-Z");

    // 3. Windows shell mode (powershell.exe -NoProfile -NonInteractive -OutputFormat Text -Command)
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "Get-Service | Select-Object -First 1", "shell": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["stdout"],
        format!(
            "OUT:{}:-NoProfile|-NonInteractive|-OutputFormat|Text|-Command|{}Get-Service | Select-Object -First 1",
            labd::images::golden::POWERSHELL,
            labd::services::guest::session::POWERSHELL_CLEAN_PRELUDE,
        )
    );

    let recorded = app.provider.execs.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .any(|(b, p, a)| b == &lin_ref && p == "/bin/sh" && a[0] == "-lc")
    );
    assert!(recorded.iter().any(|(b, p, a)| {
        b == &win_ref
            && p == labd::images::golden::POWERSHELL
            && a.starts_with(&[
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-OutputFormat".into(),
                "Text".into(),
                "-Command".into(),
            ])
    }));
}

#[tokio::test]
async fn exec_truncates_large_output_and_validates_inputs() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "trunc-box").await;
    let id = vm["id"].as_str().unwrap();

    // Validation errors
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        BOB,
        json!({ "command": "   " }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(v["field"], "command");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        BOB,
        json!({ "command": "echo hi", "shell": true, "args": ["extra"] }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(v["field"], "args");

    for bad_timeout in [0u32, 601u32] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/exec"),
            BOB,
            json!({ "command": "true", "timeout_secs": bad_timeout }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_timeout}: {v}");
        assert_api_error(&v, "invalid");
        assert_eq!(v["field"], "timeout_secs");
    }

    // Large output with multi-byte UTF-8 straddling the 256 KiB boundary.
    let cap = labd::api::guest::MAX_EXEC_OUTPUT_BYTES;
    let mut big_out = "a".repeat(cap - 1);
    big_out.push('é'); // 2 bytes across boundary
    big_out.push_str("tail");
    let big_err = "e".repeat(cap + 50);
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_, _| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: big_out.clone(),
            stderr: big_err.clone(),
        })
    }));

    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        BOB,
        json!({ "command": "/bin/cat", "timeout_secs": 600 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["truncated"], true);
    assert_eq!(v["stdout"].as_str().unwrap().len(), cap - 1);
    assert_eq!(v["stderr"].as_str().unwrap().len(), cap);
}

#[tokio::test]
async fn exec_audits_redacted_command_and_enforces_permissions_and_state() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "perm-box").await;
    let id = vm["id"].as_str().unwrap();

    // Unauthenticated -> 401
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/machines/{id}/exec"),
        None,
        Some(json!({ "command": "id" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");

    // Unshared other member (Carol) -> 403
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        CAROL,
        json!({ "command": "id" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // Admin (Alice) -> 200
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        ALICE,
        json!({ "command": "curl --password supersecret TOKEN=xyz123 https://x", "shell": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Audit entry recorded and redacted!
    let (_, audit) = get(&app, "/api/audit?limit=50", ALICE).await;
    let entry = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.exec")
        .expect("machine.exec audit entry");
    assert_eq!(entry["target_id"], id);
    assert_eq!(entry["detail"]["name"], "perm-box");
    let preview = entry["detail"]["command"].as_str().unwrap();
    assert!(!preview.contains("supersecret"), "secret leaked: {preview}");
    assert!(!preview.contains("xyz123"), "token leaked: {preview}");
    assert!(preview.contains("--password [REDACTED]"), "{preview}");
    assert!(preview.contains("TOKEN=[REDACTED]"), "{preview}");

    // Share machine -> Carol now succeeds
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        CAROL,
        json!({ "command": "whoami" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // Stop machine -> 409 Conflict
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/exec"),
        BOB,
        json!({ "command": "whoami" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    assert!(
        v["message"].as_str().unwrap().contains("must be running"),
        "{v}"
    );
}

// ---------- screenshot ----------

#[tokio::test]
async fn screenshot_returns_png_and_enforces_permissions_and_state() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "shot-box").await;
    let id = vm["id"].as_str().unwrap();

    // Unauthenticated -> 401
    let (s, _, _, _) = get_bytes(&app, &format!("/api/machines/{id}/screenshot"), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Unshared other member -> 403
    let (s, _, _, _) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(CAROL)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Owner -> 200 image/png with valid PNG signature
    let (s, ct, cc, bytes) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(BOB)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(cc.as_deref(), Some("no-store"));
    assert!(bytes.starts_with(lab_core::png::PNG_MAGIC));

    // Admin -> 200
    let (s, ct, _, bytes) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(ALICE)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert!(bytes.starts_with(lab_core::png::PNG_MAGIC));

    // Share -> Carol gets 200
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, ct, _, _) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(CAROL)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));

    // Stopped -> 409
    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    let (s, _, _, body) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(BOB)).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_api_error(&v, "conflict");
}

// ---------- files/push & files/pull ----------

#[tokio::test]
async fn files_push_and_pull_roundtrip_truncation_validation_and_audit() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "file-box").await;
    let id = vm["id"].as_str().unwrap();

    let payload: Vec<u8> = vec![0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff, b'h', b'i', b'\n'];
    let b64 = B64.encode(&payload);

    // Push -> 204
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/push"),
        BOB,
        json!({ "path": "/tmp/blob.bin", "content_base64": b64 }),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");

    // Pull full -> 200 with exact bytes
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/pull"),
        BOB,
        json!({ "path": "/tmp/blob.bin" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["size_bytes"], payload.len() as u64);
    assert_eq!(v["truncated"], false);
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        payload
    );

    // Pull truncated with max_bytes = 4
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/pull"),
        BOB,
        json!({ "path": "/tmp/blob.bin", "max_bytes": 4 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["size_bytes"], payload.len() as u64);
    assert_eq!(v["truncated"], true);
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        &payload[..4]
    );

    // Validation failures
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/push"),
        BOB,
        json!({ "path": "/tmp/x", "content_base64": "!!!not-base64!!!" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(v["field"], "content_base64");

    for bad_path in ["", "   ", "/tmp/dir/", "C:\\Temp\\", "/tmp/a\0b"] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/files/push"),
            BOB,
            json!({ "path": bad_path, "content_base64": B64.encode(b"ok") }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "path={bad_path:?}: {v}");
        assert_api_error(&v, "invalid");
        assert_eq!(v["field"], "path");
    }

    // Oversize push (> 16 MiB decoded)
    let oversize = vec![0x42u8; labd::api::guest::MAX_FILE_BYTES + 1];
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/push"),
        BOB,
        json!({ "path": "/tmp/huge.bin", "content_base64": B64.encode(&oversize) }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_api_error(&v, "invalid");
    assert_eq!(v["field"], "content_base64");

    // Invalid max_bytes on pull
    for bad_max in [0u32, (labd::api::guest::MAX_FILE_BYTES as u32) + 1] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/files/pull"),
            BOB,
            json!({ "path": "/tmp/blob.bin", "max_bytes": bad_max }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "max_bytes={bad_max}: {v}");
        assert_api_error(&v, "invalid");
        assert_eq!(v["field"], "max_bytes");
    }

    // Permissions: Carol forbidden before share, allowed after
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/files/pull"),
        CAROL,
        json!({ "path": "/tmp/blob.bin" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/files/push"),
        CAROL,
        json!({ "path": "/tmp/c.txt", "content_base64": B64.encode(b"no") }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/files/push"),
        CAROL,
        json!({ "path": "/tmp/c.txt", "content_base64": B64.encode(b"yes") }),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/files/pull"),
        ALICE,
        json!({ "path": "/tmp/c.txt" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        b"yes"
    );

    // Audit entries verified
    let (_, audit) = get(&app, "/api/audit?limit=50", ALICE).await;
    let rows = audit.as_array().unwrap();
    let push_row = rows
        .iter()
        .find(|e| e["action"] == "machine.file_push" && e["detail"]["path"] == "/tmp/blob.bin")
        .expect("machine.file_push audit entry");
    assert_eq!(push_row["detail"]["size_bytes"], payload.len() as u64);
    assert_eq!(push_row["detail"]["name"], "file-box");

    let pull_row = rows
        .iter()
        .find(|e| {
            e["action"] == "machine.file_pull"
                && e["detail"]["path"] == "/tmp/blob.bin"
                && e["detail"]["truncated"] == true
        })
        .expect("machine.file_pull audit entry");
    assert_eq!(pull_row["detail"]["size_bytes"], payload.len() as u64);
}

// ---------- imported VM refusal across all four guest-ops endpoints ----------

#[tokio::test]
async fn imported_machines_refuse_all_guest_operations() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let imported_id = make_imported_running(&app).await;

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/exec"),
        ALICE,
        json!({ "command": "id" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let (s, _, _, body) = get_bytes(
        &app,
        &format!("/api/machines/{imported_id}/screenshot"),
        Some(ALICE),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_api_error(&v, "forbidden");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/files/push"),
        ALICE,
        json!({ "path": "/tmp/x", "content_base64": B64.encode(b"hi") }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/files/pull"),
        ALICE,
        json!({ "path": "/tmp/x" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/keys"),
        ALICE,
        json!({ "keys": ["Enter"] }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    let (s, v) = post(
        &app,
        &format!("/api/machines/{imported_id}/mouse"),
        ALICE,
        json!({ "action": "click", "x": 10, "y": 10, "screen_width": 800, "screen_height": 600 }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");
}

// ---------- POST /api/machines/{id}/unlock & /keys ----------

async fn seed_guest_password(app: &TestApp, machine_id: &str, password: &str) {
    let id = machine_id.parse::<uuid::Uuid>().unwrap();
    labd::images::store::insert_guest(
        &app.state.db,
        &app.state.secrets,
        &labd::images::store::GuestRecord {
            machine_id: id,
            image_id: None,
            hostname: "test-host".into(),
            username: "labadmin".into(),
            password: password.into(),
            seed_path: None,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn guest_unlock_windows_already_unlocked_tscon_and_send_key() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = test_app().await;
    users(&app).await;
    let m = create_windows_ready(&app, ALICE, "win-unlock-1").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let secret_pw = "SecretPass42";
    seed_guest_password(&app, &id, secret_pw).await;

    // 1. Already unlocked -> no keys sent.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_prog, _args| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: "EXPLORER=1;LOGONUI=0;DISC=\n".into(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "already_unlocked");
    assert!(app.provider.sent_keys.lock().unwrap().is_empty());

    // 2. Disconnected RDP session -> tscon reattaches without sending keys.
    let step = Arc::new(AtomicUsize::new(0));
    let step_c = step.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, args| {
        if prog.ends_with("tscon.exe") {
            assert_eq!(args, &["2", "/dest:console"]);
            step_c.store(1, Ordering::SeqCst);
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        let stdout = if step_c.load(Ordering::SeqCst) == 0 {
            "EXPLORER=1;LOGONUI=1;DISC=2\n"
        } else {
            "EXPLORER=1;LOGONUI=0;DISC=\n"
        };
        Some(ExecOutput {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "tscon");
    assert!(app.provider.sent_keys.lock().unwrap().is_empty());

    // 3. Locked fresh boot -> send_key types password and unlocks; never leaks password.
    let probes = Arc::new(AtomicUsize::new(0));
    let probes_c = probes.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, _args| {
        let n = probes_c.fetch_add(1, Ordering::SeqCst);
        let stdout = if n == 0 {
            "EXPLORER=0;LOGONUI=1;DISC=\n"
        } else {
            "EXPLORER=1;LOGONUI=0;DISC=\n"
        };
        Some(ExecOutput {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "send_key");
    assert!(!v.to_string().contains(secret_pw));

    let sent = app.provider.sent_keys.lock().unwrap().clone();
    // Expect Ctrl+Alt+Del, Space, Ctrl+A, Backspace, 12 password chars, Enter = 17 events.
    assert_eq!(sent.len(), 4 + secret_pw.len() + 1);
    assert_eq!(
        sent[0].1,
        vec![
            lab_core::keymap::code::LEFTCTRL,
            lab_core::keymap::code::LEFTALT,
            lab_core::keymap::code::DELETE,
        ]
    );
    assert_eq!(sent.last().unwrap().1, vec![lab_core::keymap::code::ENTER]);

    // Audit entries must record machine.unlock and never contain the password.
    let (_, audit) = get(&app, "/api/audit?limit=50", ALICE).await;
    assert!(!audit.to_string().contains(secret_pw));
    assert!(
        audit
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["action"] == "machine.unlock" && e["detail"]["method"] == "send_key")
    );
}

#[tokio::test]
async fn guest_unlock_linux_loginctl_and_send_key() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = test_app().await;
    users(&app).await;
    let m = create_ready(&app, ALICE, "lin-unlock-1").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let secret_pw = "LinuxSecret9";
    seed_guest_password(&app, &id, secret_pw).await;

    // 1. Locked session -> loginctl unlock-sessions succeeds without send_key.
    let unlocked_flag = Arc::new(AtomicUsize::new(0));
    let u_c = unlocked_flag.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
        if args.iter().any(|a| a.contains("loginctl unlock-sessions")) {
            u_c.store(1, Ordering::SeqCst);
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        let stdout = if u_c.load(Ordering::SeqCst) == 0 {
            "UNLOCKED=0;LOCKED=1;GREETER=0\n"
        } else {
            "UNLOCKED=1;LOCKED=0;GREETER=0\n"
        };
        Some(ExecOutput {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "loginctl");
    assert!(app.provider.sent_keys.lock().unwrap().is_empty());

    // 2. Greeter screen -> loginctl alone isn't enough, falls back to send_key.
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_c = polls.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
        if args.iter().any(|a| a.contains("loginctl unlock-sessions")) {
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        // First 2 probes (initial + after loginctl) show greeter; poll after send_key shows unlocked.
        let n = polls_c.fetch_add(1, Ordering::SeqCst);
        let stdout = if n < 2 {
            "UNLOCKED=0;LOCKED=0;GREETER=1\n"
        } else {
            "UNLOCKED=1;LOCKED=0;GREETER=0\n"
        };
        Some(ExecOutput {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/unlock"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "send_key");
    assert!(!v.to_string().contains(secret_pw));
    assert!(!app.provider.sent_keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn guest_send_keys_validation_execution_and_audit_redaction() {
    let app = test_app().await;
    users(&app).await;
    let m = create_windows_ready(&app, ALICE, "keys-box").await;
    let id = m["id"].as_str().unwrap().to_owned();

    // Valid chords + text
    let secret_text = "SuperSecretText!";
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/keys"),
        ALICE,
        json!({
            "keys": ["Ctrl+Alt+Delete", "Win+R"],
            "text": secret_text,
            "delay_ms": 10
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["events_sent"], 2 + secret_text.len());

    let sent = app.provider.sent_keys.lock().unwrap().clone();
    assert_eq!(sent.len(), 2 + secret_text.len());
    assert_eq!(
        sent[0].1,
        vec![
            lab_core::keymap::code::LEFTCTRL,
            lab_core::keymap::code::LEFTALT,
            lab_core::keymap::code::DELETE,
        ]
    );
    assert_eq!(
        sent[1].1,
        vec![lab_core::keymap::code::LEFTMETA, lab_core::keymap::code::R]
    );

    // Audit log records counts only — never raw text or key names.
    let (_, audit) = get(&app, "/api/audit?limit=20", ALICE).await;
    let audit_str = audit.to_string();
    assert!(!audit_str.contains(secret_text));
    assert!(!audit_str.contains("Win+R"));
    let row = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.send_keys")
        .expect("machine.send_keys audit entry");
    assert_eq!(row["detail"]["key_count"], 2);
    assert_eq!(row["detail"]["text_len"], secret_text.len());
    assert_eq!(row["detail"]["events_sent"], 2 + secret_text.len());

    // Validation rejections -> 400
    for bad in [
        json!({}),
        json!({ "keys": [], "text": "" }),
        json!({ "keys": ["NotARealKey"] }),
        json!({ "text": "café" }),
        json!({ "keys": ["Enter"], "delay_ms": 501 }),
        json!({ "keys": vec!["Enter"; 65] }),
        json!({ "text": "a".repeat(257) }),
    ] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/keys"),
            ALICE,
            bad.clone(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "payload={bad}: {v}");
    }
}

#[tokio::test]
async fn guest_mouse_all_actions_validation_and_audit() {
    use lab_core::{MouseButton, MouseInputEvent};

    let app = test_app().await;
    users(&app).await;
    let m = create_windows_ready(&app, ALICE, "mouse-box").await;
    let id = m["id"].as_str().unwrap().to_owned();

    // Configure a 1280x800 PNG so auto-detection returns realistic dimensions.
    let png = lab_core::png::encode_rgb8_png(1280, 800, &vec![0u8; 1280 * 800 * 3]).unwrap();
    *app.provider.screenshot_bytes.lock().unwrap() = Some(png);

    // 1. Click with auto-detected screen dimensions.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/mouse"),
        ALICE,
        json!({ "action": "click", "x": 640, "y": 400 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["action"], "click");
    assert_eq!(v["x"], 640);
    assert_eq!(v["y"], 400);
    assert_eq!(v["screen_width"], 1280);
    assert_eq!(v["screen_height"], 800);
    {
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert!(matches!(sent[0].1[0], MouseInputEvent::AbsMove { .. }));
        assert_eq!(
            sent[1].1,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: true,
            }]
        );
        assert_eq!(
            sent[2].1,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false,
            }]
        );
        sent.clear();
    }

    // 2. Double-click, right-click, middle-click, move.
    for (action, expected_batches) in [
        ("double_click", 5usize),
        ("right_click", 3),
        ("middle_click", 3),
        ("move", 1),
    ] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/mouse"),
            ALICE,
            json!({
                "action": action,
                "x": 100,
                "y": 200,
                "screen_width": 1280,
                "screen_height": 800
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "action={action}: {v}");
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), expected_batches, "action={action}");
        sent.clear();
    }

    // 3. Drag from (0, 0) to (1279, 799) -> AbsMove(0,0), Left down, 10 interpolated moves ending at (32767, 32767), Left up.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/mouse"),
        ALICE,
        json!({
            "action": "drag",
            "x": 0,
            "y": 0,
            "to_x": 1279,
            "to_y": 799,
            "screen_width": 1280,
            "screen_height": 800
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    {
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), 13);
        assert_eq!(sent[0].1, vec![MouseInputEvent::AbsMove { x: 0, y: 0 }]);
        assert_eq!(
            sent[11].1,
            vec![MouseInputEvent::AbsMove {
                x: lab_core::mouse::TABLET_MAX,
                y: lab_core::mouse::TABLET_MAX,
            }]
        );
        assert_eq!(
            sent[12].1,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false,
            }]
        );
        sent.clear();
    }

    // 4. Scroll down (-3 ticks) and up (+2 ticks).
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/mouse"),
        ALICE,
        json!({
            "action": "scroll",
            "x": 500,
            "y": 400,
            "scroll_delta": -3,
            "screen_width": 1280,
            "screen_height": 800
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    {
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        // 1 move + 3 wheel-down pulses.
        assert_eq!(sent.len(), 4);
        assert_eq!(
            sent[1].1,
            vec![
                MouseInputEvent::Button {
                    button: MouseButton::WheelDown,
                    down: true,
                },
                MouseInputEvent::Button {
                    button: MouseButton::WheelDown,
                    down: false,
                },
            ]
        );
        sent.clear();
    }

    // 5. Audit log recorded machine.mouse.
    let (_, audit) = get(&app, "/api/audit?limit=30", ALICE).await;
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.mouse"
            && e["detail"]["action"] == "scroll"
            && e["detail"]["x"] == 500
            && e["detail"]["y"] == 400
    }));

    // 6. Validation errors -> 400.
    for bad in [
        json!({ "action": "click", "x": 1280, "y": 10, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "click", "x": 10, "y": 800, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "click", "x": 10, "y": 10, "screen_width": 1280 }),
        json!({ "action": "click", "x": 0, "y": 0, "screen_width": 0, "screen_height": 800 }),
        json!({ "action": "drag", "x": 10, "y": 10, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "drag", "x": 10, "y": 10, "to_x": 1280, "to_y": 10, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "scroll", "x": 10, "y": 10, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "scroll", "x": 10, "y": 10, "scroll_delta": 0, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "scroll", "x": 10, "y": 10, "scroll_delta": 21, "screen_width": 1280, "screen_height": 800 }),
        json!({ "action": "scroll", "x": 10, "y": 10, "scroll_delta": -21, "screen_width": 1280, "screen_height": 800 }),
    ] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/mouse"),
            ALICE,
            bad.clone(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "payload={bad}: {v}");
    }
}

#[tokio::test]
async fn wait_guest_readiness_reboot_timeout_and_permissions() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    users(&app).await;

    let vm = create_ready(&app, BOB, "wait-box").await;
    let id = vm["id"].as_str().unwrap();

    // 1. Immediate ready with empty JSON body.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ready"], true);
    assert!(v["elapsed_ms"].is_u64());

    // 2. wait_for_reboot=true waits for guest_ping to drop (`false`) then recover (`true`).
    {
        let mut q = app.provider.ping_responses.lock().unwrap();
        q.extend([true, true, false, false, true]);
    }
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        BOB,
        json!({ "timeout_secs": 10, "wait_for_reboot": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ready"], true);
    assert!(
        app.provider.ping_responses.lock().unwrap().is_empty(),
        "must consume the drop + recovery pings"
    );

    // 3. Timeout returns 200 OK with ready=false (never 502).
    {
        let mut q = app.provider.ping_responses.lock().unwrap();
        q.extend(std::iter::repeat_n(false, 400));
    }
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        BOB,
        json!({ "timeout_secs": 1 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["ready"], false);
    app.provider.ping_responses.lock().unwrap().clear();

    // 4. Validation + permission + imported + stopped checks.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        BOB,
        json!({ "timeout_secs": 0 }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "timeout_secs");

    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        CAROL,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let imported_id = make_imported_running(&app).await;
    let (s, _) = post(
        &app,
        &format!("/api/machines/{imported_id}/wait-guest"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    act(&app, &format!("/api/machines/{id}/stop"), BOB, json!({})).await;
    let (s, _) = post(
        &app,
        &format!("/api/machines/{id}/wait-guest"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
}

#[tokio::test]
async fn exec_shell_cmd_clean_ps_stderr_os_validation_and_interactive() {
    let app = test_app().await;
    users(&app).await;

    let lin = create_ready(&app, BOB, "ix-lin").await;
    let lin_id = lin["id"].as_str().unwrap();
    let win = create_windows_ready(&app, BOB, "ix-win").await;
    let win_id = win["id"].as_str().unwrap();

    // 1. OS/shell validation rejects incompatible combinations with 400.
    for (id, bad_shell) in [(lin_id, "cmd"), (lin_id, "powershell"), (win_id, "sh")] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/exec"),
            BOB,
            json!({ "command": "whoami", "shell": bad_shell }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_shell}: {v}");
        assert_eq!(v["field"], "shell");
    }

    // 2. Windows shell="cmd" invokes cmd.exe /d /s /c directly.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: format!("{prog}|{}", args.join("|")),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "quser", "shell": "cmd" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["stdout"],
        format!("{}|/d|/s|/c|quser", labd::services::guest::session::CMD_EXE)
    );

    // 3. Windows PowerShell cleans CLIXML + NativeCommandError boilerplate from stderr.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: 1,
            stdout: String::new(),
            stderr: "#< CLIXML\r\n<Objs Version=\"1.1.0.1\">\
<S S=\"Error\">quser.exe : No User exists for *_x000D__x000A_</S>\
<S S=\"Error\">At line:1 char:1_x000D__x000A_</S>\
<S S=\"Error\">+ quser.exe_x000D__x000A_</S>\
<S S=\"Error\">+ ~~~~~~~~~_x000D__x000A_</S>\
<S S=\"Error\">    + CategoryInfo          : NotSpecified: (No User exists for *:String) [], RemoteException_x000D__x000A_</S>\
<S S=\"Error\">    + FullyQualifiedErrorId : NativeCommandError_x000D__x000A_</S>\
</Objs>"
                .into(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "quser.exe", "shell": "powershell" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["stderr"], "quser.exe : No User exists for *\n");

    // 4. Windows interactive=true: active session stages BOM-prefixed .ps1 via push_file,
    //    executes via -File (not -EncodedCommand), and returns decoded stdout/stderr/exit_code.
    let provider_for_exec = Arc::clone(&app.provider);
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, args| {
        assert_eq!(prog, labd::images::golden::POWERSHELL);
        assert!(
            !args.iter().any(|a| a == "-EncodedCommand"),
            "Windows interactive execution must stage via -File, not -EncodedCommand: {args:?}"
        );
        let file_idx = args.iter().position(|a| a == "-File").expect("-File flag");
        let staged_path = args.get(file_idx + 1).expect("staged wrapper path");
        assert!(
            staged_path.starts_with(r"C:\Windows\Temp\testlab-ix-")
                && staged_path.ends_with("-wrap.ps1"),
            "unexpected staged wrapper path: {staged_path}"
        );
        let raw = provider_for_exec
            .guest_files
            .lock()
            .unwrap()
            .get(staged_path)
            .cloned()
            .expect("staged wrapper script must be pushed before exec");
        assert!(
            raw.starts_with(labd::services::guest::session::UTF8_BOM),
            "staged .ps1 must start with UTF-8 BOM"
        );
        let decoded = std::str::from_utf8(&raw[3..]).expect("valid UTF-8 wrapper");
        assert!(decoded.contains("New-ScheduledTaskPrincipal"));
        let payload = json!({
            "timed_out": false,
            "exit_code": 0,
            "stdout_b64": B64.encode("desktop-ok\n"),
            "stderr_b64": B64.encode(""),
        });
        Some(ExecOutput {
            exit_code: 0,
            stdout: format!(
                "{}{payload}\n",
                labd::services::guest::session::WIN_IX_RESULT_PREFIX
            ),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "Get-Process explorer", "shell": "powershell", "interactive": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "desktop-ok\n");

    // Audit entry records both `shell` and `interactive`.
    let (_, audit) = get(&app, "/api/audit?limit=10", ALICE).await;
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.exec"
            && e["detail"]["shell"] == "powershell"
            && e["detail"]["interactive"] == true
    }));

    // 5. Windows & Linux interactive=true return 409 Conflict with unlock hint when no session active.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: labd::services::guest::session::NO_SESSION_EXIT_CODE,
            stdout: format!("{}\n", labd::services::guest::session::NO_SESSION_MARKER),
            stderr: String::new(),
        })
    }));
    for (id, sh) in [(win_id, "powershell"), (lin_id, "sh")] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{id}/exec"),
            BOB,
            json!({ "command": "whoami", "shell": sh, "interactive": true }),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{sh}: {v}");
        assert!(v["hint"].as_str().unwrap().contains("guest_unlock"), "{v}");
    }
}

#[tokio::test]
async fn screenshot_crop_grid_headers_and_validation() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "grid-box").await;
    let id = vm["id"].as_str().unwrap();

    let src = lab_core::png::encode_rgb8_png(400, 300, &vec![20u8; 400 * 300 * 3]).unwrap();
    *app.provider.screenshot_bytes.lock().unwrap() = Some(src);

    let req = Request::get(format!(
        "/api/machines/{id}/screenshot?grid=true&x=100&y=50&w=200&h=150"
    ))
    .header(TEST_USER_HEADER, BOB)
    .body(Body::empty())
    .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-image-width"], "200");
    assert_eq!(resp.headers()["x-image-height"], "150");
    assert_eq!(resp.headers()["x-full-width"], "400");
    assert_eq!(resp.headers()["x-full-height"], "300");
    assert_eq!(resp.headers()["x-crop-x"], "100");
    assert_eq!(resp.headers()["x-crop-y"], "50");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(lab_core::mouse::png_dimensions(&bytes), Some((200, 150)));

    // Partial crop params, zero dimension, and out-of-bounds crop return 400.
    for bad_q in [
        "x=10&y=10",
        "x=0&y=0&w=0&h=10",
        "x=0&y=0&w=10&h=0",
        "x=350&y=0&w=100&h=10",
        "x=0&y=250&w=10&h=100",
    ] {
        let req = Request::get(format!("/api/machines/{id}/screenshot?{bad_q}"))
            .header(TEST_USER_HEADER, BOB)
            .body(Body::empty())
            .unwrap();
        let resp = app.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad_q}");
    }
}

#[tokio::test]
async fn screenshot_preview_suppresses_trajectory_while_explicit_capture_records_it() {
    let app = test_app().await;
    users(&app).await;
    let vm = create_ready(&app, BOB, "preview-traj-box").await;
    let id = vm["id"].as_str().unwrap();

    let src = lab_core::png::encode_rgb8_png(320, 200, &vec![40u8; 320 * 200 * 3]).unwrap();
    *app.provider.screenshot_bytes.lock().unwrap() = Some(src.clone());

    // 1. Background UI preview (`?preview=true`) succeeds without emitting a trajectory event.
    let (s, ct, _, bytes) = get_bytes(
        &app,
        &format!("/api/machines/{id}/screenshot?preview=true"),
        Some(BOB),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(lab_core::mouse::png_dimensions(&bytes), Some((320, 200)));

    let (s, traj) = get(&app, &format!("/api/machines/{id}/trajectory"), BOB).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    assert!(
        traj.as_array().unwrap().is_empty(),
        "preview=true must not append a guest_screenshot trajectory event: {traj}"
    );

    // 2. Preview error path (`?preview=true` with invalid PNG bytes) also suppresses trajectory.
    *app.provider.screenshot_bytes.lock().unwrap() = Some(b"not-a-valid-png".to_vec());
    let (s, _, _, _) = get_bytes(
        &app,
        &format!("/api/machines/{id}/screenshot?preview=true"),
        Some(BOB),
    )
    .await;
    assert_ne!(s, StatusCode::OK);

    let (s, traj) = get(&app, &format!("/api/machines/{id}/trajectory"), BOB).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    assert!(
        traj.as_array().unwrap().is_empty(),
        "preview=true errors must not append a guest_screenshot trajectory event: {traj}"
    );

    // 3. Explicit capture (without `preview=true`) appends a `guest_screenshot` trajectory event.
    *app.provider.screenshot_bytes.lock().unwrap() = Some(src);
    let (s, _, _, _) = get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(BOB)).await;
    assert_eq!(s, StatusCode::OK);

    let (s, traj) = get(&app, &format!("/api/machines/{id}/trajectory"), BOB).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    let events = traj.as_array().unwrap();
    assert_eq!(events.len(), 1, "expected 1 trajectory event: {traj}");
    assert_eq!(events[0]["tool"], "guest_screenshot");
    assert!(events[0]["error"].is_null());

    // 4. Explicit `?preview=false` also records a `guest_screenshot` trajectory event.
    let (s, _, _, _) = get_bytes(
        &app,
        &format!("/api/machines/{id}/screenshot?preview=false"),
        Some(BOB),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, traj) = get(&app, &format!("/api/machines/{id}/trajectory"), BOB).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    assert_eq!(traj.as_array().unwrap().len(), 2, "{traj}");
}

#[tokio::test]
async fn ui_tree_and_clipboard_enforce_validation_audit_privacy_and_isolation() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    users(&app).await;

    let win = create_windows_ready(&app, BOB, "ui-win").await;
    let win_id = win["id"].as_str().unwrap();
    let lin = create_ready(&app, BOB, "ui-lin").await;
    let lin_id = lin["id"].as_str().unwrap();
    let imported_id = make_imported_running(&app).await;

    // 1. UI tree on Windows parses structured JSON, clamps max_elements, and does not leak UI text in audit.
    let ui_json = json!({
        "windows": [{
            "title": "Secret Internal Window",
            "class_name": "Notepad",
            "process_name": "notepad",
            "x": 100, "y": 50, "width": 800, "height": 600,
            "center_x": 500, "center_y": 350,
            "active": true
        }],
        "elements": [
            { "name": "OK", "control_type": "Button", "automation_id": "btnOk", "x": 120, "y": 400, "width": 80, "height": 30, "center_x": 160, "center_y": 415, "enabled": true },
            { "name": "Cancel", "control_type": "Button", "automation_id": "btnCancel", "x": 220, "y": 400, "width": 80, "height": 30, "center_x": 260, "center_y": 415, "enabled": true }
        ],
        "truncated": false
    });
    let ui_out = format!("{}{ui_json}\n", labd::api::guest::UITREE_JSON_PREFIX);
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, _args| {
        if prog == labd::images::golden::POWERSHELL {
            let wrap = json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": B64.encode(&ui_out),
                "stderr_b64": "",
            });
            return Some(ExecOutput {
                exit_code: 0,
                stdout: format!(
                    "{}{wrap}\n",
                    labd::services::guest::session::WIN_IX_RESULT_PREFIX
                ),
                stderr: String::new(),
            });
        }
        Some(ExecOutput {
            exit_code: 0,
            stdout: ui_out.clone(),
            stderr: String::new(),
        })
    }));

    // Request max_elements=1 -> server enforces clamp & sets truncated=true.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/ui-tree"),
        BOB,
        json!({ "window": "Notepad", "max_depth": 99, "max_elements": 1 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["windows"].as_array().unwrap().len(), 1);
    assert_eq!(v["elements"].as_array().unwrap().len(), 1);
    assert_eq!(v["elements"][0]["center_x"], 160);
    assert_eq!(v["truncated"], true);

    // Linux ui-tree works identically via interactive runner.
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/ui-tree"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["elements"].as_array().unwrap().len(), 2);

    // 2. Clipboard set + paste sends Ctrl+V and NEVER logs clipboard text in audit.
    let secret_clip = "SUPER_SECRET_CLIPBOARD_TOKEN_98765";
    let clip_get_out = format!(
        "{}{}\n",
        labd::api::guest::CLIPBOARD_B64_PREFIX,
        B64.encode(secret_clip)
    );
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, _args| {
        if prog == labd::images::golden::POWERSHELL {
            let wrap = json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": B64.encode(&clip_get_out),
                "stderr_b64": "",
            });
            return Some(ExecOutput {
                exit_code: 0,
                stdout: format!(
                    "{}{wrap}\n",
                    labd::services::guest::session::WIN_IX_RESULT_PREFIX
                ),
                stderr: String::new(),
            });
        }
        Some(ExecOutput {
            exit_code: 0,
            stdout: clip_get_out.clone(),
            stderr: String::new(),
        })
    }));

    app.provider.sent_keys.lock().unwrap().clear();
    let (s, v) = post(
        &app,
        &format!("/api/machines/{win_id}/clipboard"),
        BOB,
        json!({ "action": "set", "text": secret_clip, "paste": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["action"], "set");
    assert!(v["text"].is_null());
    assert_eq!(v["pasted"], true);
    let keys = app.provider.sent_keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 1);
    assert_eq!(
        keys[0].1,
        vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V]
    );

    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/clipboard"),
        BOB,
        json!({ "action": "get" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["action"], "get");
    assert_eq!(v["text"], secret_clip);
    assert_eq!(v["pasted"], false);

    // Verify audit log contains metadata ONLY — never clipboard text or window titles.
    let (_, audit) = get(&app, "/api/audit?limit=30", ALICE).await;
    let audit_str = audit.to_string();
    assert!(
        !audit_str.contains(secret_clip),
        "clipboard text leaked in audit!"
    );
    assert!(
        !audit_str.contains("Secret Internal Window"),
        "UI tree window title leaked in audit!"
    );
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.clipboard"
            && e["detail"]["action"] == "set"
            && e["detail"]["text_len"] == secret_clip.len()
            && e["detail"]["pasted"] == true
    }));
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.ui_tree"
            && e["detail"]["window_count"] == 1
            && e["detail"]["element_count"] == 1
            && e["detail"]["truncated"] == true
    }));

    // 3. Clipboard validation (missing text, > 64 KiB, paste on get, text on get) -> 400.
    let oversized = "x".repeat(labd::api::guest::MAX_CLIPBOARD_BYTES + 1);
    for bad in [
        json!({ "action": "set" }),
        json!({ "action": "set", "text": oversized }),
        json!({ "action": "get", "paste": true }),
        json!({ "action": "get", "text": "nope" }),
    ] {
        let (s, v) = post(
            &app,
            &format!("/api/machines/{win_id}/clipboard"),
            BOB,
            bad.clone(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    }

    // 4. Imported VMs refused for both ui-tree and clipboard.
    for path in ["ui-tree", "clipboard"] {
        let body = if path == "clipboard" {
            json!({ "action": "get" })
        } else {
            json!({})
        };
        let (s, _) = post(
            &app,
            &format!("/api/machines/{imported_id}/{path}"),
            ALICE,
            body,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn hitl_pause_blocks_mouse_until_human_cookie_resume_and_rejects_bearer() {
    use axum::http::header;
    use lab_core::TokenScope;

    let env = composite_test_app(Arc::new(FakeImages), |c| {
        c.auth.cloudflare_access = None;
        c.auth.local.enabled = true;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;
    let state = &env.app.state;
    let db_pool = &state.db;
    let router = &env.app.router;

    let (alice, _) = db::upsert_user(db_pool, ALICE, "Alice").await.unwrap();
    let (_, raw_session) = db::create_session(db_pool, alice.id, time::Duration::hours(1))
        .await
        .unwrap();
    let (_, raw_token) = db::create_token(
        db_pool,
        alice.id,
        "cua-bot",
        &[TokenScope::Read, TokenScope::Vm, TokenScope::Guest],
        None,
        None,
    )
    .await
    .unwrap();
    let cookie_hdr = format!(
        "{}={raw_session}",
        labd::auth_local::INSECURE_LAN_SESSION_COOKIE_NAME
    );

    let call_cookie = |method: &'static str, uri: String, body: Option<Value>| {
        let router = router.clone();
        let cookie_hdr = cookie_hdr.clone();
        async move {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, cookie_hdr);
            let req = match body {
                Some(b) => req
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(b.to_string())),
                None => req.body(Body::empty()),
            }
            .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, v)
        }
    };

    let call_bearer = |method: &'static str, uri: String, body: Option<Value>| {
        let router = router.clone();
        let raw_token = raw_token.clone();
        async move { bearer_call(&router, method, &uri, &raw_token, body).await }
    };

    // 1. Create a running machine via Bearer token.
    let (s, created) = call_bearer(
        "POST",
        "/api/machines".into(),
        Some(json!({
            "name": "hitl-box",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let jid: Uuid = created["job"]["id"]
        .as_str()
        .expect("job id")
        .parse()
        .expect("uuid");
    let mid = created["machine"]["id"]
        .as_str()
        .expect("machine id")
        .to_owned();
    let mid_uuid: Uuid = mid.parse().expect("machine uuid");
    wait_job_ok(&state.db, jid).await;

    // Record a UI-tree epoch so we can verify HITL resume invalidates stale refs.
    let mut ref_map = std::collections::HashMap::new();
    ref_map.insert(
        "e1".to_owned(),
        labd::services::guest::ui_tree::epoch::ElementBounds {
            x: 100,
            y: 100,
            width: 80,
            height: 30,
            center_x: 140,
            center_y: 115,
        },
    );
    let epoch_before = state.ui_epochs.record_snapshot(mid_uuid, ref_map);

    // 2. Before HITL pause, POST /mouse succeeds and appends a trajectory event.
    let (s, v) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        Some(json!({
            "action": "click",
            "x": 100,
            "y": 100,
            "screen_width": 1280,
            "screen_height": 800,
            "intent": "Click sign-in button"
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    // 3. Agent requests human takeover -> machine is paused.
    let (s, approval) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/hitl/request"),
        Some(json!({ "reason": "MFA challenge requires human approval" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{approval}");
    let approval_id = approval["id"].as_str().unwrap().to_owned();
    assert_eq!(approval["console_url"], format!("/machines/{mid}"));

    // 4. While paused, POST /mouse is rejected with 409 Conflict (`hitl_paused`).
    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        Some(json!({
            "action": "click",
            "x": 120,
            "y": 120,
            "screen_width": 1280,
            "screen_height": 800
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err.to_string().contains("hitl_paused"),
        "expected hitl_paused in {err}"
    );

    // 5. Bearer token receives 403 Forbidden on human-only /takeover and /resume (ADR-0006).
    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bearer takeover: {err}");
    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
        Some(json!({ "approved": true })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "bearer resume: {err}");

    // 6. Human browser cookie succeeds on /takeover and /resume, invalidating prior UI epochs.
    let (s, v) = call_cookie(
        "POST",
        format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "cookie takeover: {v}");
    let (s, v) = call_cookie(
        "POST",
        format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
        Some(json!({ "approved": true, "note": "Completed MFA" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "cookie resume: {v}");
    assert_eq!(v["status"], "approved");

    // 7. Prior target_ref epoch was invalidated on HITL resume -> 409 stale_ref.
    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        Some(json!({
            "action": "click",
            "x": 0,
            "y": 0,
            "target_ref": "e1",
            "epoch": epoch_before
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(
        err.to_string().contains("stale_ref"),
        "expected stale_ref after HITL resume: {err}"
    );

    // 8. Normal POST /mouse succeeds again after resume, and trajectory recorded the workflow.
    let (s, v) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        Some(json!({
            "action": "click",
            "x": 200,
            "y": 200,
            "screen_width": 1280,
            "screen_height": 800,
            "intent": "Continue after MFA"
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let (s, traj) = call_bearer("GET", format!("/api/machines/{mid}/trajectory"), None).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    let events = traj.as_array().unwrap();
    let tools: Vec<&str> = events.iter().filter_map(|e| e["tool"].as_str()).collect();
    assert!(tools.contains(&"guest_mouse"), "{tools:?}");
    assert!(tools.contains(&"guest_request_human"), "{tools:?}");
    assert!(tools.contains(&"hitl_takeover"), "{tools:?}");
    assert!(tools.contains(&"hitl_resume"), "{tools:?}");
}

#[tokio::test]
async fn clipboard_and_verify_runbook_never_echo_malformed_secret_bodies() {
    let app = test_app().await;
    users(&app).await;
    let m = create_windows_ready(&app, ALICE, "no-echo-vm").await;
    let id = m["id"].as_str().unwrap();

    for (path, sentinel, raw_body) in [
        (
            format!("/api/machines/{id}/clipboard"),
            "SUPER-SECRET-CLIPBOARD-9999",
            r#"{"action":"set","text":"SUPER-SECRET-CLIPBOARD-9999", INVALID_JSON"#,
        ),
        (
            format!("/api/machines/{id}/verify-runbook"),
            "SUPER-SECRET-VERIFY-8888",
            r#"{"runbook_slug":"check","params":{"token":"SUPER-SECRET-VERIFY-8888"}, INVALID_JSON"#,
        ),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(&path)
            .header("x-test-user", ALICE)
            .header("content-type", "application/json")
            .body(Body::from(raw_body))
            .unwrap();
        let resp = app.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{path}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(sentinel),
            "malformed JSON error on {path} must never echo secret payload: {text}"
        );
    }
}

#[tokio::test]
async fn guest_act_type_supports_unicode_auto_and_clipboard_modes_on_windows_and_linux() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let app = test_app().await;
    users(&app).await;
    let win = create_windows_ready(&app, BOB, "act-unicode-win").await;
    let win_id = win["id"].as_str().unwrap();
    let lin = create_ready(&app, BOB, "act-unicode-lin").await;
    let lin_id = lin["id"].as_str().unwrap();

    let exec_calls = Arc::new(AtomicUsize::new(0));
    let exec_calls_cb = Arc::clone(&exec_calls);
    let prior_clip = format!(
        "{}{}\n",
        labd::api::guest::CLIPBOARD_B64_PREFIX,
        B64.encode("prior-clip-value")
    );
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, _args| {
        exec_calls_cb.fetch_add(1, Ordering::SeqCst);
        if prog == labd::images::golden::POWERSHELL {
            let wrap = json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": B64.encode(&prior_clip),
                "stderr_b64": "",
            });
            return Some(ExecOutput {
                exit_code: 0,
                stdout: format!(
                    "{}{wrap}\n",
                    labd::services::guest::session::WIN_IX_RESULT_PREFIX
                ),
                stderr: String::new(),
            });
        }
        Some(ExecOutput {
            exit_code: 0,
            stdout: prior_clip.clone(),
            stderr: String::new(),
        })
    }));

    let unicode_payload = "café 日本語 🚀";

    // 1. Trailing `type` with `unicode_mode: "auto"` + Unicode on Windows & Linux:
    //    swaps clipboard, sends Ctrl+V via worker execute_guest_act (with screenshot), restores prior clipboard.
    for mid in [win_id, lin_id] {
        app.provider.sent_keys.lock().unwrap().clear();
        exec_calls.store(0, Ordering::SeqCst);
        let (s, v) = post(
            &app,
            &format!("/api/machines/{mid}/act"),
            BOB,
            json!({
                "steps": [
                    { "action": "key", "keys": ["Return"] },
                    { "action": "type", "text": unicode_payload, "unicode_mode": "auto" }
                ],
                "include_screenshot": true
            }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{mid}: {v}");
        assert_eq!(v["steps_executed"], 2, "{v}");
        assert!(v["failed_step"].is_null(), "{v}");
        assert!(
            v["screenshot_base64"]
                .as_str()
                .is_some_and(|b| !b.is_empty())
        );
        // Two interactive execs: swap (read prior + write unicode) and restore prior clipboard.
        assert_eq!(exec_calls.load(Ordering::SeqCst), 2, "{mid}");
        let keys: Vec<Vec<u32>> = app
            .provider
            .sent_keys
            .lock()
            .unwrap()
            .iter()
            .map(|(_, k)| k.clone())
            .collect();
        assert_eq!(
            keys,
            vec![
                vec![lab_core::keymap::code::ENTER],
                vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V],
            ],
            "{mid}"
        );
    }

    // 2. Intermediate `type` with `unicode_mode: "clipboard"` followed by `key("Return")` on Linux.
    app.provider.sent_keys.lock().unwrap().clear();
    exec_calls.store(0, Ordering::SeqCst);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/act"),
        BOB,
        json!({
            "steps": [
                { "action": "key", "keys": ["Tab"] },
                { "action": "type", "text": "clip-middle-🚀", "unicode_mode": "clipboard" },
                { "action": "key", "keys": ["Return"] }
            ]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["steps_executed"], 3, "{v}");
    assert!(v["failed_step"].is_null(), "{v}");
    assert_eq!(exec_calls.load(Ordering::SeqCst), 2);
    let keys: Vec<Vec<u32>> = app
        .provider
        .sent_keys
        .lock()
        .unwrap()
        .iter()
        .map(|(_, k)| k.clone())
        .collect();
    assert_eq!(
        keys,
        vec![
            vec![lab_core::keymap::code::TAB],
            vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V],
            vec![lab_core::keymap::code::ENTER],
        ]
    );

    // 3. Short ASCII with `unicode_mode: "auto"` stays on the direct keycode fast path (0 clipboard execs).
    app.provider.sent_keys.lock().unwrap().clear();
    exec_calls.store(0, Ordering::SeqCst);
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/act"),
        BOB,
        json!({
            "steps": [
                { "action": "type", "text": "hi", "unicode_mode": "auto" }
            ]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["steps_executed"], 1, "{v}");
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);

    // 4. Mid-batch clipboard failure fails fast with accurate global step index and optional screenshot.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_prog, _args| {
        Some(ExecOutput {
            exit_code: 127,
            stdout: String::new(),
            stderr: String::new(),
        })
    }));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{lin_id}/act"),
        BOB,
        json!({
            "steps": [
                { "action": "key", "keys": ["Return"] },
                { "action": "type", "text": unicode_payload, "unicode_mode": "clipboard" },
                { "action": "key", "keys": ["Return"] }
            ],
            "include_screenshot": true
        }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["steps_executed"], 1, "{v}");
    assert_eq!(v["failed_step"], 1, "{v}");
    assert!(v["error"].as_str().is_some_and(|e| e.contains("Clipboard")));
    assert!(
        v["screenshot_base64"]
            .as_str()
            .is_some_and(|b| !b.is_empty())
    );

    // 5. Typed Unicode text must NEVER leak into audit records.
    let (_, audit) = get(&app, "/api/audit?limit=30", ALICE).await;
    let audit_str = audit.to_string();
    assert!(
        !audit_str.contains(unicode_payload),
        "unicode text leaked in audit!"
    );
    assert!(
        !audit_str.contains("clip-middle-"),
        "clipboard text leaked in audit!"
    );
}
