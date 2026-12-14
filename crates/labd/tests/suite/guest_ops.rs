//! Guest-interaction API tests: `exec`, `screenshot`, `files/push`, and `files/pull`.

use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{ExecOutput, MouseButton, MouseInputEvent};

use super::*;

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
    assert_eq!(
        reconciler::reconcile_once(&app.state)
            .await
            .unwrap()
            .imported,
        1
    );
    let list = get_ok(app, "/api/machines", ALICE).await;
    list.as_array()
        .unwrap()
        .iter()
        .find(|m| m["backend_ref"] == "hand-made-vm")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn seed_guest_password(app: &TestApp, machine_id: &str, password: &str) {
    labd::images::store::insert_guest(
        &app.state.db,
        &app.state.secrets,
        &labd::images::store::GuestRecord {
            machine_id: machine_id.parse().unwrap(),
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

fn set_ix_output(provider: &FakeProvider, out: String, counter: Option<Arc<AtomicUsize>>) {
    *provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, _args| {
        if let Some(c) = &counter {
            c.fetch_add(1, Ordering::SeqCst);
        }
        let stdout = if prog == labd::images::golden::POWERSHELL {
            let wrap = json!({
                "timed_out": false,
                "exit_code": 0,
                "stdout_b64": B64.encode(&out),
                "stderr_b64": "",
            });
            format!(
                "{}{wrap}\n",
                labd::services::guest::session::WIN_IX_RESULT_PREFIX
            )
        } else {
            out.clone()
        };
        Some(ExecOutput {
            exit_code: 0,
            stdout,
            stderr: String::new(),
        })
    }));
}

fn sent_key_chords(provider: &FakeProvider) -> Vec<Vec<u32>> {
    provider
        .sent_keys
        .lock()
        .unwrap()
        .iter()
        .map(|(_, k)| k.clone())
        .collect()
}

// ---------- exec ----------

#[tokio::test]
async fn exec_direct_and_shell_modes_on_linux_and_windows() {
    let app = test_app().await;
    seed_users(&app).await;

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

    let v = post_ok(
        &app,
        &format!("/api/machines/{lin_id}/exec"),
        BOB,
        json!({ "command": "/usr/bin/env", "args": ["FOO=1", "uname", "-a"] }),
    )
    .await;
    assert_eq!(v["exit_code"], 7);
    assert_eq!(v["stdout"], "OUT:/usr/bin/env:FOO=1|uname|-a");
    assert_eq!(v["stderr"], "warn");
    assert_eq!(v["truncated"], false);

    let v = post_ok(
        &app,
        &format!("/api/machines/{lin_id}/exec"),
        BOB,
        json!({ "command": "echo hi | tr a-z A-Z", "shell": true, "timeout_secs": 30 }),
    )
    .await;
    assert_eq!(v["stdout"], "OUT:/bin/sh:-lc|echo hi | tr a-z A-Z");

    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "Get-Service | Select-Object -First 1", "shell": true }),
    )
    .await;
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
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "trunc-box").await;
    let id = vm["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/exec");

    for (body, field) in [
        (json!({ "command": "   " }), "command"),
        (
            json!({ "command": "echo hi", "shell": true, "args": ["extra"] }),
            "args",
        ),
        (
            json!({ "command": "true", "timeout_secs": 0 }),
            "timeout_secs",
        ),
        (
            json!({ "command": "true", "timeout_secs": 601 }),
            "timeout_secs",
        ),
    ] {
        let v = post_err(&app, &uri, BOB, body, StatusCode::BAD_REQUEST, "invalid").await;
        assert_eq!(v["field"], field);
    }

    // Large output with multi-byte UTF-8 straddling the 256 KiB boundary.
    let cap = labd::api::guest::MAX_EXEC_OUTPUT_BYTES;
    let mut big_out = "a".repeat(cap - 1);
    big_out.push('é');
    big_out.push_str("tail");
    let big_err = "e".repeat(cap + 50);
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_, _| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: big_out.clone(),
            stderr: big_err.clone(),
        })
    }));

    let v = post_ok(
        &app,
        &uri,
        BOB,
        json!({ "command": "/bin/cat", "timeout_secs": 600 }),
    )
    .await;
    assert_eq!(v["truncated"], true);
    assert_eq!(v["stdout"].as_str().unwrap().len(), cap - 1);
    assert_eq!(v["stderr"].as_str().unwrap().len(), cap);
}

#[tokio::test]
async fn exec_audits_redacted_command_and_enforces_permissions_and_state() {
    let app = test_app().await;
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "perm-box").await;
    let id = vm["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/exec");

    let (s, _) = call(&app, "POST", &uri, None, Some(json!({ "command": "id" }))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = post(&app, &uri, CAROL, json!({ "command": "id" })).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    post_ok(
        &app,
        &uri,
        ALICE,
        json!({ "command": "curl --password supersecret TOKEN=xyz123 https://x", "shell": true }),
    )
    .await;

    let audit = get_ok(&app, "/api/audit?limit=50", ALICE).await;
    let entry = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.exec")
        .expect("machine.exec audit entry");
    assert_eq!(entry["target_id"], id);
    assert_eq!(entry["detail"]["name"], "perm-box");
    let preview = entry["detail"]["command"].as_str().unwrap();
    assert!(
        !preview.contains("supersecret") && !preview.contains("xyz123"),
        "{preview}"
    );
    assert!(
        preview.contains("--password [REDACTED]") && preview.contains("TOKEN=[REDACTED]"),
        "{preview}"
    );

    patch_ok(
        &app,
        &format!("/api/machines/{id}"),
        BOB,
        json!({ "shared": true }),
    )
    .await;
    post_ok(&app, &uri, CAROL, json!({ "command": "whoami" })).await;

    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    let v = post_err(
        &app,
        &uri,
        BOB,
        json!({ "command": "whoami" }),
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        v["message"].as_str().unwrap().contains("must be running"),
        "{v}"
    );
}

// ---------- screenshot ----------

#[tokio::test]
async fn screenshot_returns_png_and_enforces_permissions_and_state() {
    let app = test_app().await;
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "shot-box").await;
    let id = vm["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/screenshot");

    assert_eq!(
        get_bytes(&app, &uri, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_bytes(&app, &uri, Some(CAROL)).await.0,
        StatusCode::FORBIDDEN
    );

    let (s, ct, cc, bytes) = get_bytes(&app, &uri, Some(BOB)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(cc.as_deref(), Some("no-store"));
    assert!(bytes.starts_with(lab_core::png::PNG_MAGIC));

    let (s, ct, _, bytes) = get_bytes(&app, &uri, Some(ALICE)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert!(bytes.starts_with(lab_core::png::PNG_MAGIC));

    patch_ok(
        &app,
        &format!("/api/machines/{id}"),
        BOB,
        json!({ "shared": true }),
    )
    .await;
    let (s, ct, _, _) = get_bytes(&app, &uri, Some(CAROL)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));

    act(
        &app,
        &format!("/api/machines/{id}/stop"),
        BOB,
        json!({ "force": true }),
    )
    .await;
    let (s, _, _, body) = get_bytes(&app, &uri, Some(BOB)).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_api_error(&serde_json::from_slice::<Value>(&body).unwrap(), "conflict");
}

// ---------- files/push & files/pull ----------

#[tokio::test]
async fn files_push_and_pull_roundtrip_truncation_validation_and_audit() {
    let app = test_app().await;
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "file-box").await;
    let id = vm["id"].as_str().unwrap();
    let push_uri = format!("/api/machines/{id}/files/push");
    let pull_uri = format!("/api/machines/{id}/files/pull");

    let payload: Vec<u8> = vec![0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff, b'h', b'i', b'\n'];
    let (s, v) = post(
        &app,
        &push_uri,
        BOB,
        json!({ "path": "/tmp/blob.bin", "content_base64": B64.encode(&payload) }),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");

    let v = post_ok(&app, &pull_uri, BOB, json!({ "path": "/tmp/blob.bin" })).await;
    assert_eq!(v["size_bytes"], payload.len() as u64);
    assert_eq!(v["truncated"], false);
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        payload
    );

    let v = post_ok(
        &app,
        &pull_uri,
        BOB,
        json!({ "path": "/tmp/blob.bin", "max_bytes": 4 }),
    )
    .await;
    assert_eq!(v["size_bytes"], payload.len() as u64);
    assert_eq!(v["truncated"], true);
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        &payload[..4]
    );

    // Validation failures
    let oversize = vec![0x42u8; labd::api::guest::MAX_FILE_BYTES + 1];
    for (uri, body, field) in [
        (
            &push_uri,
            json!({ "path": "/tmp/x", "content_base64": "!!!not-base64!!!" }),
            "content_base64",
        ),
        (
            &push_uri,
            json!({ "path": "/tmp/huge.bin", "content_base64": B64.encode(&oversize) }),
            "content_base64",
        ),
        (
            &pull_uri,
            json!({ "path": "/tmp/blob.bin", "max_bytes": 0u32 }),
            "max_bytes",
        ),
        (
            &pull_uri,
            json!({ "path": "/tmp/blob.bin", "max_bytes": (labd::api::guest::MAX_FILE_BYTES as u32) + 1 }),
            "max_bytes",
        ),
    ] {
        let v = post_err(&app, uri, BOB, body, StatusCode::BAD_REQUEST, "invalid").await;
        assert_eq!(v["field"], field);
    }
    for bad_path in ["", "   ", "/tmp/dir/", "C:\\Temp\\", "/tmp/a\0b"] {
        let v = post_err(
            &app,
            &push_uri,
            BOB,
            json!({ "path": bad_path, "content_base64": B64.encode(b"ok") }),
            StatusCode::BAD_REQUEST,
            "invalid",
        )
        .await;
        assert_eq!(v["field"], "path");
    }

    // Permissions: Carol forbidden before share, allowed after
    assert_eq!(
        post(&app, &pull_uri, CAROL, json!({ "path": "/tmp/blob.bin" }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            &push_uri,
            CAROL,
            json!({ "path": "/tmp/c.txt", "content_base64": B64.encode(b"no") })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    patch_ok(
        &app,
        &format!("/api/machines/{id}"),
        BOB,
        json!({ "shared": true }),
    )
    .await;
    assert_eq!(
        post(
            &app,
            &push_uri,
            CAROL,
            json!({ "path": "/tmp/c.txt", "content_base64": B64.encode(b"yes") })
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let v = post_ok(&app, &pull_uri, ALICE, json!({ "path": "/tmp/c.txt" })).await;
    assert_eq!(
        B64.decode(v["content_base64"].as_str().unwrap()).unwrap(),
        b"yes"
    );

    let audit = get_ok(&app, "/api/audit?limit=50", ALICE).await;
    let rows = audit.as_array().unwrap();
    let push_row = rows
        .iter()
        .find(|e| e["action"] == "machine.file_push" && e["detail"]["path"] == "/tmp/blob.bin")
        .expect("push audit");
    assert_eq!(push_row["detail"]["size_bytes"], payload.len() as u64);
    assert_eq!(push_row["detail"]["name"], "file-box");
    let pull_row = rows
        .iter()
        .find(|e| {
            e["action"] == "machine.file_pull"
                && e["detail"]["path"] == "/tmp/blob.bin"
                && e["detail"]["truncated"] == true
        })
        .expect("pull audit");
    assert_eq!(pull_row["detail"]["size_bytes"], payload.len() as u64);
}

// ---------- imported VM refusal across all guest-ops endpoints ----------

#[tokio::test]
async fn imported_machines_refuse_all_guest_operations() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    let imported_id = make_imported_running(&app).await;

    let (s, _, _, body) = get_bytes(
        &app,
        &format!("/api/machines/{imported_id}/screenshot"),
        Some(ALICE),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_api_error(
        &serde_json::from_slice::<Value>(&body).unwrap(),
        "forbidden",
    );

    for (suffix, payload) in [
        ("exec", json!({ "command": "id" })),
        (
            "files/push",
            json!({ "path": "/tmp/x", "content_base64": B64.encode(b"hi") }),
        ),
        ("files/pull", json!({ "path": "/tmp/x" })),
        ("unlock", json!({})),
        ("keys", json!({ "keys": ["Enter"] })),
        (
            "mouse",
            json!({ "action": "click", "x": 10, "y": 10, "screen_width": 800, "screen_height": 600 }),
        ),
    ] {
        post_err(
            &app,
            &format!("/api/machines/{imported_id}/{suffix}"),
            ALICE,
            payload,
            StatusCode::FORBIDDEN,
            "forbidden",
        )
        .await;
    }
}

// ---------- POST /api/machines/{id}/unlock & /keys ----------

#[tokio::test]
async fn guest_unlock_windows_already_unlocked_tscon_and_send_key() {
    let app = test_app().await;
    seed_users(&app).await;
    let m = create_windows_ready(&app, ALICE, "win-unlock-1").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/machines/{id}/unlock");
    let secret_pw = "SecretPass42";
    seed_guest_password(&app, &id, secret_pw).await;

    // 1. Already unlocked -> no keys sent.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: "EXPLORER=1;LOGONUI=0;DISC=\n".into(),
            stderr: String::new(),
        })
    }));
    let v = post_ok(&app, &uri, ALICE, json!({})).await;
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
    let v = post_ok(&app, &uri, ALICE, json!({})).await;
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "tscon");
    assert!(app.provider.sent_keys.lock().unwrap().is_empty());

    // 3. Locked fresh boot -> send_key types password and unlocks; never leaks password.
    let probes = Arc::new(AtomicUsize::new(0));
    let probes_c = probes.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_, _| {
        let stdout = if probes_c.fetch_add(1, Ordering::SeqCst) == 0 {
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
    let v = post_ok(&app, &uri, ALICE, json!({})).await;
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "send_key");
    assert!(!v.to_string().contains(secret_pw));

    let sent = sent_key_chords(&app.provider);
    assert_eq!(sent.len(), 4 + secret_pw.len() + 1);
    assert_eq!(
        sent[0],
        vec![
            lab_core::keymap::code::LEFTCTRL,
            lab_core::keymap::code::LEFTALT,
            lab_core::keymap::code::DELETE
        ]
    );
    assert_eq!(sent.last().unwrap(), &vec![lab_core::keymap::code::ENTER]);

    let audit = get_ok(&app, "/api/audit?limit=50", ALICE).await;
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
    let app = test_app().await;
    seed_users(&app).await;
    let m = create_ready(&app, ALICE, "lin-unlock-1").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/machines/{id}/unlock");
    let secret_pw = "LinuxSecret9";
    seed_guest_password(&app, &id, secret_pw).await;

    // 1. Locked session -> loginctl unlock-sessions succeeds without send_key.
    let unlocked_flag = Arc::new(AtomicUsize::new(0));
    let u_c = unlocked_flag.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_, args| {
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
    let v = post_ok(&app, &uri, ALICE, json!({})).await;
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "loginctl");
    assert!(app.provider.sent_keys.lock().unwrap().is_empty());

    // 2. Greeter screen -> loginctl alone isn't enough, falls back to send_key.
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_c = polls.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_, args| {
        if args.iter().any(|a| a.contains("loginctl unlock-sessions")) {
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        let stdout = if polls_c.fetch_add(1, Ordering::SeqCst) < 2 {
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
    let v = post_ok(&app, &uri, ALICE, json!({})).await;
    assert_eq!(v["unlocked"], true);
    assert_eq!(v["method"], "send_key");
    assert!(!v.to_string().contains(secret_pw));
    assert!(!app.provider.sent_keys.lock().unwrap().is_empty());
}

#[tokio::test]
async fn guest_send_keys_validation_execution_and_audit_redaction() {
    let app = test_app().await;
    seed_users(&app).await;
    let m = create_windows_ready(&app, ALICE, "keys-box").await;
    let id = m["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/keys");

    let secret_text = "SuperSecretText!";
    let v = post_ok(
        &app,
        &uri,
        ALICE,
        json!({ "keys": ["Ctrl+Alt+Delete", "Win+R"], "text": secret_text, "delay_ms": 10 }),
    )
    .await;
    assert_eq!(v["events_sent"], 2 + secret_text.len());

    let sent = sent_key_chords(&app.provider);
    assert_eq!(sent.len(), 2 + secret_text.len());
    assert_eq!(
        sent[0],
        vec![
            lab_core::keymap::code::LEFTCTRL,
            lab_core::keymap::code::LEFTALT,
            lab_core::keymap::code::DELETE
        ]
    );
    assert_eq!(
        sent[1],
        vec![lab_core::keymap::code::LEFTMETA, lab_core::keymap::code::R]
    );

    let audit = get_ok(&app, "/api/audit?limit=20", ALICE).await;
    let audit_str = audit.to_string();
    assert!(!audit_str.contains(secret_text) && !audit_str.contains("Win+R"));
    let row = audit
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "machine.send_keys")
        .expect("send_keys audit");
    assert_eq!(row["detail"]["key_count"], 2);
    assert_eq!(row["detail"]["text_len"], secret_text.len());
    assert_eq!(row["detail"]["events_sent"], 2 + secret_text.len());

    for bad in [
        json!({}),
        json!({ "keys": [], "text": "" }),
        json!({ "keys": ["NotARealKey"] }),
        json!({ "text": "café" }),
        json!({ "keys": ["Enter"], "delay_ms": 501 }),
        json!({ "keys": vec!["Enter"; 65] }),
        json!({ "text": "a".repeat(257) }),
    ] {
        let (s, v) = post(&app, &uri, ALICE, bad.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "payload={bad}: {v}");
    }
}

#[tokio::test]
async fn guest_mouse_all_actions_validation_and_audit() {
    let app = test_app().await;
    seed_users(&app).await;
    let m = create_windows_ready(&app, ALICE, "mouse-box").await;
    let id = m["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/mouse");

    *app.provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(1280, 800, &vec![0u8; 1280 * 800 * 3]).unwrap());

    let v = post_ok(
        &app,
        &uri,
        ALICE,
        json!({ "action": "click", "x": 640, "y": 400 }),
    )
    .await;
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
                down: true
            }]
        );
        assert_eq!(
            sent[2].1,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false
            }]
        );
        sent.clear();
    }

    for (action, expected_batches) in [
        ("double_click", 5usize),
        ("right_click", 3),
        ("middle_click", 3),
        ("move", 1),
    ] {
        post_ok(&app, &uri, ALICE, json!({ "action": action, "x": 100, "y": 200, "screen_width": 1280, "screen_height": 800 })).await;
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), expected_batches, "action={action}");
        sent.clear();
    }

    post_ok(&app, &uri, ALICE, json!({ "action": "drag", "x": 0, "y": 0, "to_x": 1279, "to_y": 799, "screen_width": 1280, "screen_height": 800 })).await;
    {
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), 13);
        assert_eq!(sent[0].1, vec![MouseInputEvent::AbsMove { x: 0, y: 0 }]);
        assert_eq!(
            sent[11].1,
            vec![MouseInputEvent::AbsMove {
                x: lab_core::mouse::TABLET_MAX,
                y: lab_core::mouse::TABLET_MAX
            }]
        );
        assert_eq!(
            sent[12].1,
            vec![MouseInputEvent::Button {
                button: MouseButton::Left,
                down: false
            }]
        );
        sent.clear();
    }

    post_ok(&app, &uri, ALICE, json!({ "action": "scroll", "x": 500, "y": 400, "scroll_delta": -3, "screen_width": 1280, "screen_height": 800 })).await;
    {
        let mut sent = app.provider.sent_mouse.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(
            sent[1].1,
            vec![
                MouseInputEvent::Button {
                    button: MouseButton::WheelDown,
                    down: true
                },
                MouseInputEvent::Button {
                    button: MouseButton::WheelDown,
                    down: false
                },
            ]
        );
        sent.clear();
    }

    let audit = get_ok(&app, "/api/audit?limit=30", ALICE).await;
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.mouse"
            && e["detail"]["action"] == "scroll"
            && e["detail"]["x"] == 500
            && e["detail"]["y"] == 400
    }));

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
        let (s, v) = post(&app, &uri, ALICE, bad.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "payload={bad}: {v}");
    }
}

#[tokio::test]
async fn wait_guest_readiness_reboot_timeout_and_permissions() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "wait-box").await;
    let id = vm["id"].as_str().unwrap();
    let uri = format!("/api/machines/{id}/wait-guest");

    let v = post_ok(&app, &uri, BOB, json!({})).await;
    assert_eq!(v["ready"], true);
    assert!(v["elapsed_ms"].is_u64());

    app.provider
        .ping_responses
        .lock()
        .unwrap()
        .extend([true, true, false, false, true]);
    let v = post_ok(
        &app,
        &uri,
        BOB,
        json!({ "timeout_secs": 10, "wait_for_reboot": true }),
    )
    .await;
    assert_eq!(v["ready"], true);
    assert!(app.provider.ping_responses.lock().unwrap().is_empty());

    app.provider
        .ping_responses
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(false, 400));
    let v = post_ok(&app, &uri, BOB, json!({ "timeout_secs": 1 })).await;
    assert_eq!(v["ready"], false);
    app.provider.ping_responses.lock().unwrap().clear();

    let (s, v) = post(&app, &uri, BOB, json!({ "timeout_secs": 0 })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["field"], "timeout_secs");
    assert_eq!(
        post(&app, &uri, CAROL, json!({})).await.0,
        StatusCode::FORBIDDEN
    );

    let imported_id = make_imported_running(&app).await;
    assert_eq!(
        post(
            &app,
            &format!("/api/machines/{imported_id}/wait-guest"),
            ALICE,
            json!({})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    act(&app, &format!("/api/machines/{id}/stop"), BOB, json!({})).await;
    assert_eq!(
        post(&app, &uri, BOB, json!({})).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn exec_shell_cmd_clean_ps_stderr_os_validation_and_interactive() {
    let app = test_app().await;
    seed_users(&app).await;

    let lin = create_ready(&app, BOB, "ix-lin").await;
    let lin_id = lin["id"].as_str().unwrap();
    let win = create_windows_ready(&app, BOB, "ix-win").await;
    let win_id = win["id"].as_str().unwrap();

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

    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|prog, args| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: format!("{prog}|{}", args.join("|")),
            stderr: String::new(),
        })
    }));
    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "quser", "shell": "cmd" }),
    )
    .await;
    assert_eq!(
        v["stdout"],
        format!("{}|/d|/s|/c|quser", labd::services::guest::session::CMD_EXE)
    );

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
    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "quser.exe", "shell": "powershell" }),
    )
    .await;
    assert_eq!(v["stderr"], "quser.exe : No User exists for *\n");

    let provider_for_exec = Arc::clone(&app.provider);
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, args| {
        assert_eq!(prog, labd::images::golden::POWERSHELL);
        assert!(!args.iter().any(|a| a == "-EncodedCommand"), "{args:?}");
        let file_idx = args.iter().position(|a| a == "-File").expect("-File flag");
        let staged_path = args.get(file_idx + 1).expect("staged wrapper path");
        assert!(
            staged_path.starts_with(r"C:\Windows\Temp\testlab-ix-")
                && staged_path.ends_with("-wrap.ps1"),
            "{staged_path}"
        );
        let raw = provider_for_exec
            .guest_files
            .lock()
            .unwrap()
            .get(staged_path)
            .cloned()
            .expect("staged wrapper");
        assert!(raw.starts_with(labd::services::guest::session::UTF8_BOM));
        assert!(
            std::str::from_utf8(&raw[3..])
                .unwrap()
                .contains("New-ScheduledTaskPrincipal")
        );
        let payload = json!({ "timed_out": false, "exit_code": 0, "stdout_b64": B64.encode("desktop-ok\n"), "stderr_b64": B64.encode("") });
        Some(ExecOutput {
            exit_code: 0,
            stdout: format!(
                "{}{payload}\n",
                labd::services::guest::session::WIN_IX_RESULT_PREFIX
            ),
            stderr: String::new(),
        })
    }));
    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/exec"),
        BOB,
        json!({ "command": "Get-Process explorer", "shell": "powershell", "interactive": true }),
    )
    .await;
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "desktop-ok\n");

    let audit = get_ok(&app, "/api/audit?limit=10", ALICE).await;
    assert!(audit.as_array().unwrap().iter().any(|e| {
        e["action"] == "machine.exec"
            && e["detail"]["shell"] == "powershell"
            && e["detail"]["interactive"] == true
    }));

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
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "grid-box").await;
    let id = vm["id"].as_str().unwrap();

    *app.provider.screenshot_bytes.lock().unwrap() =
        Some(lab_core::png::encode_rgb8_png(400, 300, &vec![20u8; 400 * 300 * 3]).unwrap());

    let req = Request::get(format!(
        "/api/machines/{id}/screenshot?grid=true&x=100&y=50&w=200&h=150"
    ))
    .header(TEST_USER_HEADER, BOB)
    .body(Body::empty())
    .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    for (k, v) in [
        ("x-image-width", "200"),
        ("x-image-height", "150"),
        ("x-full-width", "400"),
        ("x-full-height", "300"),
        ("x-crop-x", "100"),
        ("x-crop-y", "50"),
    ] {
        assert_eq!(resp.headers()[k], v);
    }
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(lab_core::mouse::png_dimensions(&bytes), Some((200, 150)));

    for bad_q in [
        "x=10&y=10",
        "x=0&y=0&w=0&h=10",
        "x=0&y=0&w=10&h=0",
        "x=350&y=0&w=100&h=10",
        "x=0&y=250&w=10&h=100",
    ] {
        assert_eq!(
            get_bytes(
                &app,
                &format!("/api/machines/{id}/screenshot?{bad_q}"),
                Some(BOB)
            )
            .await
            .0,
            StatusCode::BAD_REQUEST,
            "{bad_q}"
        );
    }
}

#[tokio::test]
async fn screenshot_preview_suppresses_trajectory_while_explicit_capture_records_it() {
    let app = test_app().await;
    seed_users(&app).await;
    let vm = create_ready(&app, BOB, "preview-traj-box").await;
    let id = vm["id"].as_str().unwrap();
    let traj_uri = format!("/api/machines/{id}/trajectory");

    let src = lab_core::png::encode_rgb8_png(320, 200, &vec![40u8; 320 * 200 * 3]).unwrap();
    *app.provider.screenshot_bytes.lock().unwrap() = Some(src.clone());

    let (s, ct, _, bytes) = get_bytes(
        &app,
        &format!("/api/machines/{id}/screenshot?preview=true"),
        Some(BOB),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(lab_core::mouse::png_dimensions(&bytes), Some((320, 200)));
    assert!(
        get_ok(&app, &traj_uri, BOB)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );

    *app.provider.screenshot_bytes.lock().unwrap() = Some(b"not-a-valid-png".to_vec());
    assert_ne!(
        get_bytes(
            &app,
            &format!("/api/machines/{id}/screenshot?preview=true"),
            Some(BOB)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(
        get_ok(&app, &traj_uri, BOB)
            .await
            .as_array()
            .unwrap()
            .is_empty()
    );

    *app.provider.screenshot_bytes.lock().unwrap() = Some(src);
    assert_eq!(
        get_bytes(&app, &format!("/api/machines/{id}/screenshot"), Some(BOB))
            .await
            .0,
        StatusCode::OK
    );
    let events = get_ok(&app, &traj_uri, BOB).await;
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["tool"], "guest_screenshot");
    assert!(events[0]["error"].is_null());

    assert_eq!(
        get_bytes(
            &app,
            &format!("/api/machines/{id}/screenshot?preview=false"),
            Some(BOB)
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        get_ok(&app, &traj_uri, BOB).await.as_array().unwrap().len(),
        2
    );
}

#[tokio::test]
async fn ui_tree_and_clipboard_enforce_validation_audit_privacy_and_isolation() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.import_existing_vms = true).await;
    seed_users(&app).await;

    let win = create_windows_ready(&app, BOB, "ui-win").await;
    let win_id = win["id"].as_str().unwrap();
    let lin = create_ready(&app, BOB, "ui-lin").await;
    let lin_id = lin["id"].as_str().unwrap();
    let imported_id = make_imported_running(&app).await;

    let ui_json = json!({
        "windows": [{
            "title": "Secret Internal Window", "class_name": "Notepad", "process_name": "notepad",
            "x": 100, "y": 50, "width": 800, "height": 600, "center_x": 500, "center_y": 350, "active": true
        }],
        "elements": [
            { "name": "OK", "control_type": "Button", "automation_id": "btnOk", "x": 120, "y": 400, "width": 80, "height": 30, "center_x": 160, "center_y": 415, "enabled": true },
            { "name": "Cancel", "control_type": "Button", "automation_id": "btnCancel", "x": 220, "y": 400, "width": 80, "height": 30, "center_x": 260, "center_y": 415, "enabled": true }
        ],
        "truncated": false
    });
    set_ix_output(
        &app.provider,
        format!("{}{ui_json}\n", labd::api::guest::UITREE_JSON_PREFIX),
        None,
    );

    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/ui-tree"),
        BOB,
        json!({ "window": "Notepad", "max_depth": 99, "max_elements": 1 }),
    )
    .await;
    assert_eq!(v["windows"].as_array().unwrap().len(), 1);
    assert_eq!(v["elements"].as_array().unwrap().len(), 1);
    assert_eq!(v["elements"][0]["center_x"], 160);
    assert_eq!(v["truncated"], true);

    let v = post_ok(
        &app,
        &format!("/api/machines/{lin_id}/ui-tree"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(v["elements"].as_array().unwrap().len(), 2);

    let secret_clip = "SUPER_SECRET_CLIPBOARD_TOKEN_98765";
    set_ix_output(
        &app.provider,
        format!(
            "{}{}\n",
            labd::api::guest::CLIPBOARD_B64_PREFIX,
            B64.encode(secret_clip)
        ),
        None,
    );

    app.provider.sent_keys.lock().unwrap().clear();
    let v = post_ok(
        &app,
        &format!("/api/machines/{win_id}/clipboard"),
        BOB,
        json!({ "action": "set", "text": secret_clip, "paste": true }),
    )
    .await;
    assert_eq!(v["action"], "set");
    assert!(v["text"].is_null());
    assert_eq!(v["pasted"], true);
    assert_eq!(
        sent_key_chords(&app.provider),
        vec![vec![
            lab_core::keymap::code::LEFTCTRL,
            lab_core::keymap::code::V
        ]]
    );

    let v = post_ok(
        &app,
        &format!("/api/machines/{lin_id}/clipboard"),
        BOB,
        json!({ "action": "get" }),
    )
    .await;
    assert_eq!(v["action"], "get");
    assert_eq!(v["text"], secret_clip);
    assert_eq!(v["pasted"], false);

    let audit = get_ok(&app, "/api/audit?limit=30", ALICE).await;
    let audit_str = audit.to_string();
    assert!(!audit_str.contains(secret_clip) && !audit_str.contains("Secret Internal Window"));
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

    let oversized = "x".repeat(labd::api::guest::MAX_CLIPBOARD_BYTES + 1);
    for bad in [
        json!({ "action": "set" }),
        json!({ "action": "set", "text": oversized }),
        json!({ "action": "get", "paste": true }),
        json!({ "action": "get", "text": "nope" }),
    ] {
        assert_eq!(
            post(&app, &format!("/api/machines/{win_id}/clipboard"), BOB, bad)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }

    for (path, body) in [
        ("ui-tree", json!({})),
        ("clipboard", json!({ "action": "get" })),
    ] {
        assert_eq!(
            post(
                &app,
                &format!("/api/machines/{imported_id}/{path}"),
                ALICE,
                body
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn hitl_pause_blocks_mouse_until_human_cookie_resume_and_rejects_bearer() {
    use axum::http::header;
    use lab_core::TokenScope;

    let env = composite_test_app(Arc::new(FakeImages), |c| {
        c.auth.local.enabled = true;
        c.auth.local.allow_insecure_lan_cookie = true;
    })
    .await;
    let state = &env.app.state;
    let router = &env.app.router;

    let (alice, _) = db::upsert_user(&state.db, ALICE, "Alice").await.unwrap();
    let (_, raw_session) = db::create_session(&state.db, alice.id, time::Duration::hours(1))
        .await
        .unwrap();
    let (_, raw_token) = db::create_token(
        &state.db,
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
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let call_bearer = |method: &'static str, uri: String, body: Option<Value>| {
        let router = router.clone();
        let raw_token = raw_token.clone();
        async move { bearer_call(&router, method, &uri, &raw_token, body).await }
    };

    let (s, created) = call_bearer("POST", "/api/machines".into(), Some(linux("hitl-box"))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let mid = created["machine"]["id"].as_str().unwrap().to_owned();
    wait_job_ok(
        &state.db,
        created["job"]["id"].as_str().unwrap().parse().unwrap(),
    )
    .await;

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
    let epoch_before = state
        .ui_epochs
        .record_snapshot(mid.parse().unwrap(), ref_map);

    let click = |x, y, intent: Option<&str>| {
        let mut m = json!({ "action": "click", "x": x, "y": y, "screen_width": 1280, "screen_height": 800 });
        if let Some(i) = intent {
            m["intent"] = json!(i);
        }
        Some(m)
    };
    assert_eq!(
        call_bearer(
            "POST",
            format!("/api/machines/{mid}/mouse"),
            click(100, 100, Some("Click sign-in button"))
        )
        .await
        .0,
        StatusCode::OK
    );

    let (s, approval) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/hitl/request"),
        Some(json!({ "reason": "MFA challenge requires human approval" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{approval}");
    let approval_id = approval["id"].as_str().unwrap().to_owned();
    assert_eq!(approval["console_url"], format!("/machines/{mid}"));

    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        click(120, 120, None),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err.to_string().contains("hitl_paused"), "{err}");

    assert_eq!(
        call_bearer(
            "POST",
            format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call_bearer(
            "POST",
            format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
            Some(json!({ "approved": true }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    assert_eq!(
        call_cookie(
            "POST",
            format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    let (s, v) = call_cookie(
        "POST",
        format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
        Some(json!({ "approved": true, "note": "Completed MFA" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "approved");

    let (s, err) = call_bearer(
        "POST",
        format!("/api/machines/{mid}/mouse"),
        Some(
            json!({ "action": "click", "x": 0, "y": 0, "target_ref": "e1", "epoch": epoch_before }),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{err}");
    assert!(err.to_string().contains("stale_ref"), "{err}");

    assert_eq!(
        call_bearer(
            "POST",
            format!("/api/machines/{mid}/mouse"),
            click(200, 200, Some("Continue after MFA"))
        )
        .await
        .0,
        StatusCode::OK
    );

    let (s, traj) = call_bearer("GET", format!("/api/machines/{mid}/trajectory"), None).await;
    assert_eq!(s, StatusCode::OK, "{traj}");
    let tools: Vec<&str> = traj
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["tool"].as_str())
        .collect();
    for expected in [
        "guest_mouse",
        "guest_request_human",
        "hitl_takeover",
        "hitl_resume",
    ] {
        assert!(tools.contains(&expected), "{tools:?}");
    }
}

#[tokio::test]
async fn clipboard_and_verify_runbook_never_echo_malformed_secret_bodies() {
    let app = test_app().await;
    seed_users(&app).await;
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
        let req = Request::post(&path)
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
        assert!(!text.contains(sentinel), "{path}: {text}");
    }
}

#[tokio::test]
async fn guest_act_type_supports_unicode_auto_and_clipboard_modes_on_windows_and_linux() {
    let app = test_app().await;
    seed_users(&app).await;
    let win = create_windows_ready(&app, BOB, "act-unicode-win").await;
    let win_id = win["id"].as_str().unwrap();
    let lin = create_ready(&app, BOB, "act-unicode-lin").await;
    let lin_id = lin["id"].as_str().unwrap();

    let exec_calls = Arc::new(AtomicUsize::new(0));
    set_ix_output(
        &app.provider,
        format!(
            "{}{}\n",
            labd::api::guest::CLIPBOARD_B64_PREFIX,
            B64.encode("prior-clip-value")
        ),
        Some(Arc::clone(&exec_calls)),
    );

    let unicode_payload = "café 日本語 🚀";

    for mid in [win_id, lin_id] {
        app.provider.sent_keys.lock().unwrap().clear();
        exec_calls.store(0, Ordering::SeqCst);
        let v = post_ok(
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
        assert_eq!(v["steps_executed"], 2, "{v}");
        assert!(v["failed_step"].is_null(), "{v}");
        assert!(
            v["screenshot_base64"]
                .as_str()
                .is_some_and(|b| !b.is_empty())
        );
        assert_eq!(exec_calls.load(Ordering::SeqCst), 2, "{mid}");
        assert_eq!(
            sent_key_chords(&app.provider),
            vec![
                vec![lab_core::keymap::code::ENTER],
                vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V]
            ]
        );
    }

    app.provider.sent_keys.lock().unwrap().clear();
    exec_calls.store(0, Ordering::SeqCst);
    let v = post_ok(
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
    assert_eq!(v["steps_executed"], 3, "{v}");
    assert!(v["failed_step"].is_null(), "{v}");
    assert_eq!(exec_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        sent_key_chords(&app.provider),
        vec![
            vec![lab_core::keymap::code::TAB],
            vec![lab_core::keymap::code::LEFTCTRL, lab_core::keymap::code::V],
            vec![lab_core::keymap::code::ENTER],
        ]
    );

    app.provider.sent_keys.lock().unwrap().clear();
    exec_calls.store(0, Ordering::SeqCst);
    let v = post_ok(
        &app,
        &format!("/api/machines/{lin_id}/act"),
        BOB,
        json!({ "steps": [{ "action": "type", "text": "hi", "unicode_mode": "auto" }] }),
    )
    .await;
    assert_eq!(v["steps_executed"], 1, "{v}");
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);

    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_, _| {
        Some(ExecOutput {
            exit_code: 127,
            stdout: String::new(),
            stderr: String::new(),
        })
    }));
    let v = post_ok(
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
    assert_eq!(v["steps_executed"], 1, "{v}");
    assert_eq!(v["failed_step"], 1, "{v}");
    assert!(v["error"].as_str().is_some_and(|e| e.contains("Clipboard")));
    assert!(
        v["screenshot_base64"]
            .as_str()
            .is_some_and(|b| !b.is_empty())
    );

    let audit_str = get_ok(&app, "/api/audit?limit=30", ALICE).await.to_string();
    assert!(!audit_str.contains(unicode_payload) && !audit_str.contains("clip-middle-"));
}
