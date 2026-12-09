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

    // 3. Windows shell mode (powershell.exe -NoProfile -NonInteractive -Command)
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
            "OUT:{}:-NoProfile|-NonInteractive|-Command|Get-Service | Select-Object -First 1",
            crate::images::golden::POWERSHELL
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
            && p == crate::images::golden::POWERSHELL
            && a.starts_with(&[
                "-NoProfile".into(),
                "-NonInteractive".into(),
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
    let cap = crate::api::guest::MAX_EXEC_OUTPUT_BYTES;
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
    assert!(bytes.starts_with(lab_libvirt::screenshot::PNG_MAGIC));

    // Admin -> 200
    let (s, ct, _, bytes) =
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(ALICE)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert!(bytes.starts_with(lab_libvirt::screenshot::PNG_MAGIC));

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
    let oversize = vec![0x42u8; crate::api::guest::MAX_FILE_BYTES + 1];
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
    for bad_max in [0u32, (crate::api::guest::MAX_FILE_BYTES as u32) + 1] {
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
}
