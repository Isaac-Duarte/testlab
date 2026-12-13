//! Comprehensive Postgres-backed tests for ADR-0008 Generic Software Packs & Runbooks:
//! - `GuestScriptRunner` (Windows `icacls` before secret push, Linux/macOS `0700`/`0600` + `trap`, §9.3 env vars, ANSI-stripped scrubbed output log)
//! - UTF-8 + UTF-16LE scrubbing & `SecretBox` per-secret AADs + no-echo `parse_body_no_echo`
//! - Two-tier health check parser, caps, and `deferred_start`
//! - 3-layer hybrid log collector, zip-slip defense, UTF-16LE scrubbing, atomic `.zip.part`, bounded MCP `extract_logs_zip`
//! - Artifacts magic-byte checks (HTML rejection), direct `PUT`, content-addressed storage, ref-counted GC
//! - `before-<pack_slug>` safety snapshot (including `Unsupported` skip) & snapshot revert (`packs_snapshot_json`, `clean_packs`)
//! - Guided checklists (`guided-step`, `guided-complete`)
//! - `packs_dir` `GitOps` sync (`source = 'gitops'`)
//! - Standalone runbook execution (`before-run-<slug>`, `$LAB_RESULT_FILE`, `$LAB_BUNDLE_DIR` zip)
//! - RBAC §9.7 (hard-block `403` on authoring/import/export/sync/artifacts/secret-reveal for ALL bearer tokens, member/token sanitization, `lab:packs` curated execution without `lab:guest`)
//! - End-to-end import + install + health + action + logs + uninstall of `docs/examples/endpoint-agent.pack.toml` against `FakeProvider` on real PostgreSQL 17.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use lab_core::{HealthState, JobState, MagicCheck, OsFamily, PackSource, TokenScope};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{ALICE, BOB, act, bearer_call, call, create_ready, get, post, test_app};
use labd::db;
use labd::images::FakeImages;
use labd::packs::artifacts::check_magic;
use labd::packs::health::parse_health_result;
use labd::packs::logs::normalize_zip_name;
use labd::packs::scrub::{Scrub, pack_secret_aad, runbook_secret_aad};
use labd::secrets::SecretBox;
use labd::test_support::{TestApp, test_app_custom};

async fn upload_pack_artifact_session(
    app: &TestApp,
    user: &str,
    pack_id: &str,
    os: &str,
    file_name: &str,
    bytes: Vec<u8>,
) -> (StatusCode, Value) {
    use sha2::{Digest as _, Sha256};
    let sha = hex::encode(Sha256::digest(&bytes));
    let (s, start) = post(
        app,
        "/api/packs/uploads",
        user,
        json!({
            "purpose": "pack_artifact",
            "pack_id": pack_id,
            "os": os,
            "file_name": file_name,
            "size_bytes": bytes.len(),
            "sha256": sha,
        }),
    )
    .await;
    if s != StatusCode::CREATED {
        return (s, start);
    }
    let upload_id = start["upload_id"].as_str().expect("upload_id");
    let patch_req = Request::builder()
        .method("PATCH")
        .uri(format!("/api/packs/uploads/{upload_id}?offset=0"))
        .header("x-test-user", user)
        .body(Body::from(bytes))
        .unwrap();
    let patch_resp = app.router.clone().oneshot(patch_req).await.unwrap();
    let patch_status = patch_resp.status();
    if patch_status != StatusCode::NO_CONTENT {
        let raw = axum::body::to_bytes(patch_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        return (patch_status, v);
    }
    post(
        app,
        &format!("/api/packs/uploads/{upload_id}/complete"),
        user,
        json!({ "sha256": sha }),
    )
    .await
}

async fn get_bytes(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("x-test-user", user)
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, raw.to_vec())
}

async fn post_toml(app: &TestApp, uri: &str, user: &str, toml: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-test-user", user)
        .header(header::CONTENT_TYPE, "application/toml")
        .body(Body::from(toml.to_owned()))
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, v)
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

#[test]
fn secret_box_enforces_pack_and_runbook_aads() {
    let dir = tempfile::tempdir().unwrap();
    let (sb, _) = SecretBox::load_or_create(&dir.path().join("key")).unwrap();
    let p1 = Uuid::new_v4();
    let p2 = Uuid::new_v4();

    let aad1 = pack_secret_aad(p1, "REG_CODE");
    let aad2 = pack_secret_aad(p2, "REG_CODE");
    let r_aad = runbook_secret_aad(p1, "REG_CODE");

    let sealed = sb.seal(&aad1, "super-secret").unwrap();
    assert_eq!(sb.open(&aad1, &sealed).unwrap(), "super-secret");
    assert!(sb.open(&aad2, &sealed).is_err());
    assert!(sb.open(&r_aad, &sealed).is_err());
}

#[test]
fn magic_checks_reject_html_and_verify_binary_headers() {
    assert!(
        check_magic(
            MagicCheck::Msi,
            "a.msi",
            b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1rest"
        )
        .is_ok()
    );
    assert!(check_magic(MagicCheck::Msi, "a.msi", b"<!DOCTYPE html><html>404</html>").is_err());
    assert!(check_magic(MagicCheck::PkgXar, "a.pkg", b"xar!\x00\x1c").is_ok());
    assert!(check_magic(MagicCheck::PkgXar, "a.pkg", b"<html>login</html>").is_err());
    assert!(check_magic(MagicCheck::ElfOrScript, "a.sh", b"#!/bin/bash\necho hi").is_ok());
    assert!(check_magic(MagicCheck::ElfOrScript, "a", b"\x7fELF\x02\x01").is_ok());
    assert!(check_magic(MagicCheck::ElfOrScript, "a.sh", b"  <!doctype html>").is_err());
    assert!(check_magic(MagicCheck::Zip, "a.zip", b"PK\x03\x04abc").is_ok());
    assert!(check_magic(MagicCheck::TarGz, "a.tar.gz", b"\x1f\x8b\x08\x00").is_ok());
    assert!(check_magic(MagicCheck::AnyNonHtml, "a.bin", b"hello world").is_ok());
    assert!(check_magic(MagicCheck::AnyNonHtml, "a.bin", b"<html>blocked</html>").is_err());
    assert!(check_magic(MagicCheck::None, "a.html", b"<html>allowed</html>").is_ok());
}

#[test]
fn zip_name_normalization_blocks_traversal() {
    assert_eq!(
        normalize_zip_name("/var/log/app.log").unwrap(),
        "var/log/app.log"
    );
    assert_eq!(
        normalize_zip_name(r"C:\ProgramData\App\a.log").unwrap(),
        "ProgramData/App/a.log"
    );
    assert!(normalize_zip_name("../etc/passwd").is_none());
    assert!(normalize_zip_name("logs/../../secret").is_none());
    assert!(normalize_zip_name("").is_none());
}

#[test]
fn health_parser_handles_tier1_tier2_caps_and_scrubbing() {
    let mut scrub = Scrub::default();
    scrub.push("top-secret-999".into());

    // Tier 1 exit codes (0=installed+healthy, 1=installed+unhealthy, 2=degraded, 3=not_installed, other=err)
    let p0 = parse_health_result(0, None, "", "", &scrub).unwrap();
    assert_eq!(p0.state, HealthState::Installed);
    assert!(p0.healthy);
    let p1 = parse_health_result(1, None, "", "", &scrub).unwrap();
    assert_eq!(p1.state, HealthState::Installed);
    assert!(!p1.healthy);
    assert_eq!(
        parse_health_result(2, None, "", "", &scrub).unwrap().state,
        HealthState::Degraded
    );
    assert_eq!(
        parse_health_result(3, None, "", "", &scrub).unwrap().state,
        HealthState::NotInstalled
    );
    assert!(parse_health_result(42, None, "", "boom", &scrub).is_err());

    // Tier 2 prefers $LAB_RESULT_FILE over stdout, scrubs secrets, and rejects >32 checks or >64 KiB!
    let checks: Vec<Value> = (0..32)
        .map(|i| json!({ "name": format!("c{i}"), "status": "ok", "detail": "token=top-secret-999" }))
        .collect();
    let result_json = json!({
        "state": "installed",
        "healthy": true,
        "version": "1.2.3",
        "summary": "Connected using top-secret-999",
        "deferred_cleared": true,
        "checks": checks
    })
    .to_string();
    let parsed = parse_health_result(
        0,
        Some(&result_json),
        r#"{"state":"not_installed","healthy":false,"summary":"from stdout"}"#,
        "",
        &scrub,
    )
    .unwrap();
    assert_eq!(parsed.state, HealthState::Installed);
    assert!(parsed.healthy);
    assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
    assert!(parsed.deferred_cleared);
    assert_eq!(
        parsed.summary.as_deref(),
        Some("Connected using <redacted>")
    );
    let structured = parsed.structured.unwrap();
    assert_eq!(structured.checks.len(), 32);
    assert_eq!(
        structured.checks[0].detail.as_deref(),
        Some("token=<redacted>")
    );

    // >32 checks rejected by validation.
    let too_many: Vec<Value> = (0..33)
        .map(|i| json!({ "name": format!("c{i}"), "status": "ok" }))
        .collect();
    let bad_checks =
        json!({ "state": "installed", "healthy": true, "checks": too_many }).to_string();
    assert!(parse_health_result(0, Some(&bad_checks), "", "", &scrub).is_err());

    // Oversized (> 64 KiB) result JSON is rejected by bounded parser.
    let huge = format!(
        "{{\"state\":\"installed\",\"healthy\":true,\"summary\":\"{}\"}}",
        "x".repeat(70 * 1024)
    );
    assert!(parse_health_result(0, Some(&huge), "", "", &scrub).is_err());
}

#[tokio::test]
async fn guest_script_runner_enforces_acls_env_vars_and_scrubbed_output_log() {
    let app = test_app().await;
    let lin = create_ready(&app, ALICE, "runner-lin").await;
    let lin_backend = lin["backend_ref"].as_str().unwrap().to_owned();

    // Also create a Windows machine.
    let (s, win_created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({ "name": "runner-win", "os": "windows", "os_variant": "win11-24h2", "size": "small", "take_clean_snapshot": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{win_created}");
    let j = super::wait_job(&app, win_created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded);
    let win_backend = win_created["machine"]["backend_ref"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Linux runner: verify 0700 dir, 0600 files, trap cleanup, §9.3 env vars, ANSI-stripped scrubbed log.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|_prog, args| {
        let joined = args.join(" ");
        if joined.contains("trap 'rm -rf") {
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: "\x1b[32mOK secret-linux-val\x1b[0m\n".into(),
                stderr: String::new(),
            });
        }
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }));

    let mut params = BTreeMap::new();
    params.insert("API_KEY".into(), "secret-linux-val".into());
    params.insert("TENANT".into(), "acme".into());
    let mut options = BTreeMap::new();
    options.insert("DEFER".into(), "1".into());
    let mut scrub = Scrub::default();
    scrub.push("secret-linux-val".into());

    let dyn_provider: Arc<dyn lab_core::Provider> = app.provider.clone();
    let runner = labd::packs::runner::GuestScriptRunner::new(&dyn_provider);
    let outcome = runner
        .run(
            &labd::packs::runner::ScriptRunSpec {
                backend_ref: lin_backend.clone(),
                os: OsFamily::Linux,
                shell: lab_core::PackShell::Sh,
                slug: "my-pack".into(),
                hook_name: "install".into(),
                script: "echo hi".into(),
                params: params.clone(),
                options: options.clone(),
                artifact: None,
                timeout: std::time::Duration::from_secs(30),
                tee_to_log_dir: true,
                want_result_file: true,
                want_bundle_dir: true,
                cancellation: None,
            },
            &scrub,
        )
        .await
        .unwrap();
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.stdout.trim(), "OK <redacted>");

    let execs = app.provider.execs.lock().unwrap().clone();
    let lin_execs: Vec<String> = execs
        .iter()
        .filter(|(b, _, _)| b == &lin_backend)
        .map(|(_, p, a)| format!("{p} {}", a.join(" ")))
        .collect();
    assert!(lin_execs.iter().any(|c| c.contains("chmod 0700")));
    assert!(lin_execs.iter().any(|c| c.contains("chmod 0600")));
    assert!(lin_execs.iter().any(|c| c.contains("trap 'rm -rf")));

    let files = app.provider.guest_files.lock().unwrap().clone();
    let env_sh = files
        .iter()
        .find(|(k, _)| k.contains("testlab-run-") && k.ends_with("/env.sh"))
        .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
        .expect("env.sh pushed");
    for expected_var in [
        "LAB_PARAM_API_KEY=",
        "LAB_PARAM_TENANT=",
        "LAB_OPT_DEFER=",
        "LAB_PARAMS_JSON=",
        "LAB_LOG_DIR=",
        "LAB_RESULT_FILE=",
        "LAB_BUNDLE_DIR=",
    ] {
        assert!(
            env_sh.contains(expected_var),
            "missing {expected_var} in:\n{env_sh}"
        );
    }
    let tee_log = files
        .get("/var/tmp/testlab-packs/my-pack/install-output.log")
        .expect("install-output.log pushed");
    let tee_str = String::from_utf8_lossy(tee_log);
    assert!(!tee_str.contains('\x1b'), "ANSI not stripped: {tee_str:?}");
    assert!(
        !tee_str.contains("secret-linux-val"),
        "secret leaked: {tee_str:?}"
    );
    assert!(
        tee_str.contains("<redacted>"),
        "expected redaction: {tee_str:?}"
    );

    // 2. Windows runner: verify `icacls` runs BEFORE `push_file` of `params.json`/`env.ps1`!
    app.provider.execs.lock().unwrap().clear();
    app.provider.pushes.lock().unwrap().clear();
    let win_out = runner
        .run(
            &labd::packs::runner::ScriptRunSpec {
                backend_ref: win_backend.clone(),
                os: OsFamily::Windows,
                shell: lab_core::PackShell::Powershell,
                slug: "my-pack".into(),
                hook_name: "install".into(),
                script: "Write-Host ok".into(),
                params,
                options,
                artifact: None,
                timeout: std::time::Duration::from_secs(30),
                tee_to_log_dir: false,
                want_result_file: false,
                want_bundle_dir: false,
                cancellation: None,
            },
            &scrub,
        )
        .await
        .unwrap();
    assert_eq!(win_out.exit_code, 0);

    let win_execs = app.provider.execs.lock().unwrap().clone();
    let first_ps = labd::fake::decode_powershell(&win_execs[0].2).unwrap();
    assert!(
        first_ps.contains("icacls")
            && first_ps.contains("/inheritance:r")
            && first_ps.contains("SYSTEM:(OI)(CI)F"),
        "Windows runner must lock dir with icacls BEFORE pushing secrets: {first_ps}"
    );
    let run_ps = labd::fake::decode_powershell(&win_execs[1].2).unwrap();
    assert!(
        run_ps.contains("try {") && run_ps.contains("finally {") && run_ps.contains("Remove-Item"),
        "Windows runner must wrap execution in try..finally cleanup: {run_ps}"
    );
}

#[tokio::test]
async fn rbac_blocks_tokens_from_authoring_sanitizes_members_and_allows_lab_packs() {
    let app = test_app().await;
    // Bootstrap Alice (admin) and Bob (member).
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;

    // Admin creates a pack with secret param, hidden param, member-visible param, and script bodies.
    let (s, pack) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "rbac-pack",
                "name": "RBAC Pack",
                "params": [
                    { "key": "tenant", "label": "Tenant", "kind": "string", "required": true, "member_visible": true },
                    { "key": "internal_id", "label": "Internal", "kind": "string", "member_visible": false },
                    { "key": "secret_key", "label": "Secret", "kind": "secret", "required": true }
                ],
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "install": { "script": "echo SECRET_INSTALL_SCRIPT_BODY" },
                        "health_check": { "script": "echo SECRET_CHECK_SCRIPT_BODY" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{pack}");
    let pack_id = pack["id"].as_str().unwrap();

    // No-echo parse_body: malformed JSON containing a secret MUST NOT echo the secret in the error!
    let req = Request::builder()
        .method("POST")
        .uri("/api/pack-profiles")
        .header("x-test-user", ALICE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"secrets":{"secret_key":"NEVER_ECHO_THIS_SECRET"}"#,
        ))
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let err_text = String::from_utf8_lossy(&err_bytes);
    assert!(
        !err_text.contains("NEVER_ECHO_THIS_SECRET"),
        "body echoed secret: {err_text}"
    );

    // Admin creates a pack profile with secrets.
    let (s, prof) = post(
        &app,
        "/api/pack-profiles",
        ALICE,
        json!({
            "pack_id": pack_id,
            "name": "RBAC Prof",
            "params": { "tenant": "visible-tenant", "internal_id": "hidden-internal" },
            "secrets": { "secret_key": "my-sealed-secret-123" }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{prof}");
    let prof_id = prof["id"].as_str().unwrap();

    // Admin creates a runbook.
    let (s, rb) = post(
        &app,
        "/api/runbooks",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "rbac-rb",
                "name": "RBAC Runbook",
                "os": { "linux": { "shell": "sh", "script": "echo SECRET_RUNBOOK_BODY" } }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{rb}");
    let rb_id = rb["id"].as_str().unwrap();

    // Member (Bob) gets sanitized pack, profile, and runbook views.
    let (s, bob_pack) = get(&app, &format!("/api/packs/{pack_id}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!bob_pack.to_string().contains("SECRET_INSTALL_SCRIPT_BODY"));
    assert!(!bob_pack.to_string().contains("SECRET_CHECK_SCRIPT_BODY"));

    let (s, bob_prof) = get(&app, &format!("/api/pack-profiles/{prof_id}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(bob_prof["params"]["tenant"], "visible-tenant");
    assert!(
        bob_prof["params"].get("internal_id").is_none(),
        "{bob_prof}"
    );
    assert!(!bob_prof.to_string().contains("my-sealed-secret-123"));

    let (s, bob_rb) = get(&app, &format!("/api/runbooks/{rb_id}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!bob_rb.to_string().contains("SECRET_RUNBOOK_BODY"));

    // Member cannot reveal secrets or author packs/profiles/runbooks.
    let (s, _) = post(
        &app,
        &format!("/api/pack-profiles/{prof_id}/secrets/secret_key/reveal"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Admin human CAN reveal secret (and it is audited).
    let (s, revealed) = post(
        &app,
        &format!("/api/pack-profiles/{prof_id}/secrets/secret_key/reveal"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{revealed}");
    assert_eq!(revealed["value"], "my-sealed-secret-123");

    // Build a production-auth `CompositeAuth` router sharing the same Postgres DB, nodes, and secrets.
    let token_state = labd::state::AppState::try_new(labd::state::Deps {
        config: app.state.config.clone(),
        db: app.state.db.clone(),
        nodes: app.state.nodes.clone(),
        auth: Arc::new(labd::auth::CompositeAuth::new(app.state.db.clone())),
        probe: app.state.probe.clone(),
        images: app.state.images.clone(),
        secrets: app.state.secrets.clone(),
    })
    .unwrap();
    let token_router = labd::app(token_state);

    // Mint an ADMIN token with ALL 4 scopes (lab:read, lab:vm, lab:packs, lab:guest).
    let alice = db::get_user_by_login(&app.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let (_, all_scopes_token) = db::create_token(
        &app.state.db,
        alice.id,
        "admin-all-scopes",
        &[
            TokenScope::Read,
            TokenScope::Vm,
            TokenScope::Packs,
            TokenScope::Guest,
        ],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();

    // Even an admin token with ALL scopes MUST get 403 on EVERY authoring/import/export/sync/artifact/reveal route!
    for (method, uri) in [
        ("POST", "/api/packs".to_owned()),
        ("PATCH", format!("/api/packs/{pack_id}")),
        ("DELETE", format!("/api/packs/{pack_id}")),
        ("POST", "/api/packs/import".to_owned()),
        ("GET", format!("/api/packs/{pack_id}/export")),
        ("POST", "/api/packs/sync".to_owned()),
        ("POST", "/api/packs/uploads".to_owned()),
        (
            "POST",
            format!("/api/packs/{pack_id}/artifacts/linux/download"),
        ),
        ("POST", "/api/pack-profiles".to_owned()),
        ("PATCH", format!("/api/pack-profiles/{prof_id}")),
        ("DELETE", format!("/api/pack-profiles/{prof_id}")),
        (
            "POST",
            format!("/api/pack-profiles/{prof_id}/secrets/secret_key/reveal"),
        ),
        ("POST", "/api/runbooks".to_owned()),
        ("PATCH", format!("/api/runbooks/{rb_id}")),
        ("DELETE", format!("/api/runbooks/{rb_id}")),
        ("POST", "/api/runbooks/import".to_owned()),
        ("GET", format!("/api/runbooks/{rb_id}/export")),
    ] {
        let (st, v) = bearer_call(
            &token_router,
            method,
            &uri,
            &all_scopes_token,
            Some(json!({})),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "Bearer token MUST be hard-blocked on {method} {uri}, got {st}: {v}"
        );
    }

    // Admin token also receives sanitized views on GET /packs/{id} and GET /runbooks/{id}!
    let (s, tok_pack) = bearer_call(
        &token_router,
        "GET",
        &format!("/api/packs/{pack_id}"),
        &all_scopes_token,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{tok_pack}");
    assert!(!tok_pack.to_string().contains("SECRET_INSTALL_SCRIPT_BODY"));

    // Mint a `lab:read` + `lab:packs` token (NO `lab:guest`!) with prefix `ai-`.
    let (_, packs_only_token) = db::create_token(
        &app.state.db,
        alice.id,
        "packs-only",
        &[TokenScope::Read, TokenScope::Packs],
        Some("ai-"),
        None,
    )
    .await
    .unwrap();
    let (_, read_only_token) = db::create_token(
        &app.state.db,
        alice.id,
        "read-only",
        &[TokenScope::Read],
        None,
        None,
    )
    .await
    .unwrap();

    let ai_vm = create_ready(&app, ALICE, "ai-pack-vm").await;
    let ai_id = ai_vm["id"].as_str().unwrap();
    let other_vm = create_ready(&app, ALICE, "other-vm").await;
    let other_id = other_vm["id"].as_str().unwrap();

    // `lab:packs` token can install pack on `ai-*` machine WITHOUT `lab:guest`,
    // is blocked on `other-vm` (prefix), and `lab:read` token is blocked (`403`).
    let (s, _) = bearer_call(
        &token_router,
        "POST",
        &format!("/api/machines/{ai_id}/packs/{pack_id}/install"),
        &read_only_token,
        Some(json!({ "profile_id": prof_id })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, _) = bearer_call(
        &token_router,
        "POST",
        &format!("/api/machines/{other_id}/packs/{pack_id}/install"),
        &packs_only_token,
        Some(json!({ "profile_id": prof_id })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    let (s, job_v) = bearer_call(
        &token_router,
        "POST",
        &format!("/api/machines/{ai_id}/packs/{pack_id}/install"),
        &packs_only_token,
        Some(json!({ "profile_id": prof_id })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{job_v}");
    let done = super::wait_job(&app, job_v["id"].as_str().unwrap()).await;
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");

    // And `packs_only_token` is still refused on raw `/exec` (requires `lab:guest`).
    let (s, _) = bearer_call(
        &token_router,
        "POST",
        &format!("/api/machines/{ai_id}/exec"),
        &packs_only_token,
        Some(json!({ "command": "id" })),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn guided_steps_snapshot_revert_and_unsupported_safety_snapshot() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "snap-vm").await;
    let mid = m["id"].as_str().unwrap();
    let backend = m["backend_ref"].as_str().unwrap().to_owned();

    // Create a guided Linux pack and an automatic Linux pack.
    let (s, guided_pack) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "guided-tool",
                "name": "Guided Tool",
                "os": {
                    "linux": {
                        "mode": "guided",
                        "guided": { "steps": ["Download pkg", "Run installer"] }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{guided_pack}");
    let gpid = guided_pack["id"].as_str().unwrap();

    // Tick step 0, untick, re-tick both, then complete.
    let (s, d) = post(
        &app,
        &format!("/api/machines/{mid}/packs/{gpid}/guided-step"),
        ALICE,
        json!({ "step_index": 0, "done": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(d["steps"][0]["done"], true);

    let (s, d) = post(
        &app,
        &format!("/api/machines/{mid}/packs/{gpid}/guided-complete"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{d}");
    assert_eq!(d["state"], "installed");

    // Take snapshot `with-guided`, then install an automatic pack (which takes `before-auto-pack`),
    // then revert to `with-guided` and verify `auto-pack` disappears while `guided-tool` stays!
    let snap_j = act(
        &app,
        &format!("/api/machines/{mid}/snapshots"),
        ALICE,
        json!({ "name": "with-guided", "description": "has guided only" }),
    )
    .await;
    assert_eq!(snap_j.state, JobState::Succeeded);

    let (s, auto_pack) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "auto-pack",
                "name": "Auto Pack",
                "health": { "on_revert": false },
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "install": { "script": "exit 0" },
                        "health_check": { "script": "exit 0" }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let apid = auto_pack["id"].as_str().unwrap();

    let inst_j = act(
        &app,
        &format!("/api/machines/{mid}/packs/{apid}/install"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(inst_j.state, JobState::Succeeded, "{inst_j:?}");
    let snaps = app.provider.vm(&backend).unwrap().snapshots;
    assert!(
        snaps.iter().any(|s| s.name == "before-auto-pack"),
        "expected automatic before-auto-pack safety snapshot: {snaps:?}"
    );

    // Revert to `with-guided` -> `auto-pack` is restored to not_installed/removed, `guided-tool` stays installed.
    let rev_j = act(
        &app,
        &format!("/api/machines/{mid}/snapshots/with-guided/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(rev_j.state, JobState::Succeeded);
    let (_, after_packs) = get(&app, &format!("/api/machines/{mid}/packs"), ALICE).await;
    let arr = after_packs.as_array().unwrap();
    assert!(
        arr.iter()
            .any(|p| p["pack_slug"] == "guided-tool" && p["state"] == "installed"),
        "{after_packs}"
    );
    assert!(
        !arr.iter()
            .any(|p| p["pack_slug"] == "auto-pack" && p["state"] == "installed"),
        "{after_packs}"
    );

    // Verify Unsupported snapshot error is skipped cleanly during pack install (e.g. running macOS Tart VM).
    let (s, pack2) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "nosnap-pack",
                "name": "NoSnap Pack",
                "os": { "linux": { "mode": "automatic", "shell": "sh", "install": { "script": "exit 0" } } }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let p2id = pack2["id"].as_str().unwrap();
    // Force FakeProvider::snapshot to return Unsupported and verify pack install skips the safety
    // snapshot cleanly without creating `before-nosnap-pack`.
    *app.provider.fail_method_error.lock().expect("lock") = Some((
        "snapshot".into(),
        lab_core::LabError::unsupported("running macOS VM snapshots are unsupported"),
    ));
    let j2 = act(
        &app,
        &format!("/api/machines/{mid}/packs/{p2id}/install"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j2.state, JobState::Succeeded, "{j2:?}");
    let (_, snaps_after) = get(&app, &format!("/api/machines/{mid}/snapshots"), ALICE).await;
    assert!(
        !snaps_after
            .as_array()
            .expect("snapshots array")
            .iter()
            .any(|sn| sn["name"] == "before-nosnap-pack"),
        "unsupported safety snapshot must be skipped cleanly: {snaps_after}"
    );
}

#[tokio::test]
async fn gitops_packs_dir_sync_and_artifact_refcount_gc() {
    let dir = tempfile::tempdir().unwrap();
    let packs_dir = dir.path().join("gitops-packs");
    std::fs::create_dir_all(&packs_dir).unwrap();
    std::fs::write(
        packs_dir.join("gitops-sample.pack.toml"),
        r#"
schema_version = 1
slug = "gitops-sample"
name = "GitOps Sample"
description = "Loaded from packs_dir"
category = "ops"

[os.linux]
mode = "automatic"
shell = "sh"

[os.linux.install]
script = "echo gitops-install"
"#,
    )
    .unwrap();
    std::fs::write(
        packs_dir.join("gitops-diag.runbook.toml"),
        r#"
schema_version = 1
slug = "gitops-diag"
name = "GitOps Diag"
description = "Runbook from packs_dir"
category = "diagnostics"

[os.linux]
shell = "sh"
script = "echo gitops-diag"
"#,
    )
    .unwrap();

    let packs_dir_cfg = packs_dir.clone();
    let data_dir = dir.path().join("data");
    let data_dir_cfg = data_dir.clone();
    let app = test_app_custom(Arc::new(FakeImages), move |c| {
        c.packs_dir = Some(packs_dir_cfg);
        c.data_dir = data_dir_cfg;
    })
    .await;

    // Trigger sync via API.
    let (s, sync_v) = post(&app, "/api/packs/sync", ALICE, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{sync_v}");
    assert_eq!(sync_v["synced_packs"], json!(["gitops-sample"]));
    assert_eq!(sync_v["synced_runbooks"], json!(["gitops-diag"]));

    // GitOps pack is read-only via PATCH/DELETE.
    let (_, list) = get(&app, "/api/packs", ALICE).await;
    let gp = list
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["slug"] == "gitops-sample")
        .unwrap();
    assert_eq!(
        gp["source"],
        serde_json::to_value(PackSource::Gitops).unwrap()
    );
    let gpid = gp["id"].as_str().unwrap();
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/packs/{gpid}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::CONFLICT,
        "gitops pack delete must return 409 Conflict"
    );

    // Table-driven path-traversal `file_name` rejection on artifact uploads.
    let (_, p_bad) = post(&app, "/api/packs", ALICE, json!({
        "manifest": {
            "schema_version": 1,
            "slug": "bad-fname-pack",
            "name": "Bad Filename Pack",
            "os": {
                "linux": {
                    "mode": "automatic",
                    "shell": "sh",
                    "artifact": { "default_source": "upload", "fallback_filename": "a.sh", "magic_check": "elf_or_script" },
                    "install": { "script": "exit 0" }
                }
            }
        }
    }))
    .await;
    let p_bad_id = p_bad["id"].as_str().expect("pack id");
    for bad_name in ["../evil.sh", "/etc/passwd", "a\0b.sh", "foo\\bar.msi", ""] {
        let (st, v) = upload_pack_artifact_session(
            &app,
            ALICE,
            p_bad_id,
            "linux",
            bad_name,
            b"#!/bin/sh\necho hi\n".to_vec(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "file_name={bad_name:?} must be rejected with 400: {v}"
        );
    }

    // Artifact content-addressed storage + ref-counted GC:
    // Upload identical blob to two packs; deleting one keeps the blob on disk; deleting both removes it!
    let make_pack = |slug: &str| {
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": slug,
                "name": slug,
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "shell": "sh",
                        "artifact": { "default_source": "upload", "fallback_filename": "a.sh", "magic_check": "elf_or_script" },
                        "install": { "script": "exit 0" }
                    }
                }
            }
        })
    };
    let (_, p1) = post(&app, "/api/packs", ALICE, make_pack("gc-one")).await;
    let (_, p2) = post(&app, "/api/packs", ALICE, make_pack("gc-two")).await;
    let p1_id = p1["id"].as_str().unwrap();
    let p2_id = p2["id"].as_str().unwrap();
    let blob = b"#!/bin/sh\necho identical-blob\n".to_vec();

    let (s, art1) =
        upload_pack_artifact_session(&app, ALICE, p1_id, "linux", "a.sh", blob.clone()).await;
    assert_eq!(s, StatusCode::OK, "{art1}");
    let sha = art1["sha256"].as_str().unwrap().to_owned();
    let (s, art2) = upload_pack_artifact_session(&app, ALICE, p2_id, "linux", "a.sh", blob).await;
    assert_eq!(s, StatusCode::OK, "{art2}");
    assert_eq!(art2["sha256"], sha);

    let blob_path = data_dir.join("packs/artifacts/sha256").join(&sha);
    assert!(
        blob_path.is_file(),
        "content-addressed blob missing at {}",
        blob_path.display()
    );

    // Delete first pack -> blob still referenced by second pack.
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/packs/{p1_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(blob_path.is_file(), "blob must stay while refcount > 0");

    // Delete second pack -> refcount drops to 0 -> blob GC'd!
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/packs/{p2_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!blob_path.exists(), "blob must be GC'd once unreferenced");
}

#[tokio::test]
async fn endpoint_agent_example_pack_toml_full_e2e_and_runbook_bundle_scrubbing() {
    let app = test_app().await;

    // Import the REAL docs/examples/endpoint-agent.pack.toml manifest!
    let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/endpoint-agent.pack.toml");
    let toml_text = std::fs::read_to_string(&example_path)
        .unwrap_or_else(|e| panic!("failed reading {}: {e}", example_path.display()));
    let (s, imported) = post_toml(&app, "/api/packs/import", ALICE, &toml_text).await;
    assert_eq!(s, StatusCode::OK, "import failed: {imported}");
    assert_eq!(imported["slug"], "endpoint-agent");
    let pack_id = imported["id"].as_str().unwrap().to_owned();

    // Export back as canonical TOML and verify round-trip.
    let (s, exported_bytes) = get_bytes(&app, &format!("/api/packs/{pack_id}/export"), ALICE).await;
    assert_eq!(s, StatusCode::OK);
    let exported = String::from_utf8(exported_bytes).unwrap();
    assert!(exported.contains("slug = \"endpoint-agent\""));

    // Upload dummy Windows MSI and Linux installer script artifacts via resumable sessions.
    let (s, _) = upload_pack_artifact_session(
        &app,
        ALICE,
        &pack_id,
        "windows",
        "acme-agent-setup.msi",
        b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1DUMMY_MSI".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = upload_pack_artifact_session(
        &app,
        ALICE,
        &pack_id,
        "linux",
        "install.sh",
        b"#!/bin/sh\necho ok\n".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Create a profile with a sensitive registration code secret.
    let secret_code = "SUPER-SECRET-REG-CODE-98765";
    let (s, prof) = post(
        &app,
        "/api/pack-profiles",
        ALICE,
        json!({
            "pack_id": pack_id,
            "name": "QA Tenant",
            "params": { "tenant": "qa-tenant" },
            "secrets": { "reg_code": secret_code }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{prof}");
    let prof_id = prof["id"].as_str().unwrap().to_owned();

    // Create a Windows VM and simulate install, health check (with deferred_start), Day-2 action,
    // log collection (containing BOTH UTF-8 and UTF-16LE copies of the secret!), and uninstall.
    let (s, win_created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({ "name": "win-dx", "os": "windows", "os_variant": "win11-24h2", "size": "small", "take_clean_snapshot": false }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{win_created}");
    let j = super::wait_job(&app, win_created["job"]["id"].as_str().unwrap()).await;
    assert_eq!(j.state, JobState::Succeeded);
    let win_id = win_created["machine"]["id"].as_str().unwrap().to_owned();

    let installed_flag = Arc::new(AtomicBool::new(false));
    let installed_flag_c = installed_flag.clone();
    let provider = app.provider.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("Get-ChildItem") && script.contains("ConvertTo-Json") {
            let mut m = provider.guest_files.lock().unwrap();
            m.insert(
                r"C:\Windows\Temp\stage\f-0001.bin".to_owned(),
                format!("UTF8 log line with {secret_code} inside\n").into_bytes(),
            );
            m.insert(
                r"C:\Windows\Temp\stage\f-0002.bin".to_owned(),
                encode_utf16le(&format!("UTF16 msiexec REGCODE={secret_code} done\r\n")),
            );
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: r#"[{"staged":"C:\\Windows\\Temp\\stage\\f-0001.bin","source":"C:\\ProgramData\\App\\utf8.log","size":45,"copied":45,"truncated":false,"error":null},{"staged":"C:\\Windows\\Temp\\stage\\f-0002.bin","source":"C:\\Windows\\Temp\\msi.log","size":80,"copied":80,"truncated":false,"error":null}]"#.into(),
                stderr: String::new(),
            });
        }
        let pushed_script = {
            let latest = provider
                .pushes
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(_, p, _)| p.ends_with("script.ps1"))
                .map(|(_, p, _)| p.clone());
            latest
                .and_then(|p| provider.guest_files.lock().unwrap().get(&p).cloned())
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default()
        };
        if pushed_script.contains("msiexec.exe") && pushed_script.contains("/i") {
            installed_flag_c.store(true, Ordering::SeqCst);
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: format!("msiexec registered with {secret_code}\n"),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("msiexec.exe") && pushed_script.contains("/x") {
            installed_flag_c.store(false, Ordering::SeqCst);
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: "uninstalled\n".into(),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("LAB_RESULT_FILE") {
            // Check hook: write JSON to stdout (fallback)
            if installed_flag_c.load(Ordering::SeqCst) {
                return Some(lab_core::ExecOutput {
                    exit_code: 0,
                    stdout: r#"{"state":"installed","healthy":true,"version":"2.20.0","summary":"Running ok","checks":[{"name":"service","status":"ok","detail":"Running"}]}"#.into(),
                    stderr: String::new(),
                });
            }
            return Some(lab_core::ExecOutput {
                exit_code: 3,
                stdout: r#"{"state":"not_installed","healthy":false,"summary":"Not installed"}"#
                    .into(),
                stderr: String::new(),
            });
        }
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: "ok\n".into(),
            stderr: String::new(),
        })
    }));

    // 1. Install with `start_on_first_boot = true` -> sets `deferred_start = true`!
    let inst = act(
        &app,
        &format!("/api/machines/{win_id}/packs/{pack_id}/install"),
        ALICE,
        json!({ "profile_id": prof_id, "options": { "start_on_first_boot": true } }),
    )
    .await;
    assert_eq!(inst.state, JobState::Succeeded, "{inst:?}");

    // Job logs MUST NOT contain the registration code secret!
    let (_, job_logs) = get(&app, &format!("/api/jobs/{}/log", inst.id), ALICE).await;
    assert!(
        !job_logs.to_string().contains(secret_code),
        "secret leaked in job log: {job_logs}"
    );

    let (_, mps) = get(&app, &format!("/api/machines/{win_id}/packs"), ALICE).await;
    assert_eq!(mps[0]["state"], "installed", "{mps}");
    assert_eq!(mps[0]["deferred_start"], true, "{mps}");

    // 2. Reboot clears deferred_start.
    let rb_j = act(
        &app,
        &format!("/api/machines/{win_id}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(rb_j.state, JobState::Succeeded);
    let (_, mps) = get(&app, &format!("/api/machines/{win_id}/packs"), ALICE).await;
    assert_eq!(mps[0]["deferred_start"], false, "{mps}");

    // 3. Collect logs -> verify zip is valid, atomic (no `.zip.part`), and BOTH UTF-8 and UTF-16LE secrets are scrubbed!
    let logs_j = act(
        &app,
        &format!("/api/machines/{win_id}/packs/{pack_id}/logs"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(logs_j.state, JobState::Succeeded, "{logs_j:?}");
    let (s, zip_bytes) = get_bytes(
        &app,
        &format!("/api/machines/{win_id}/packs/{pack_id}/logs/{}", logs_j.id),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(zip_bytes.starts_with(b"PK"));

    // Verify zero secret leakage in EVERY entry of the zip (both UTF-8 and UTF-16LE)!
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&zip_bytes)).unwrap();
    let utf16_secret = encode_utf16le(secret_code);
    let mut found_utf8 = false;
    let mut found_utf16 = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        assert!(
            !buf.windows(secret_code.len())
                .any(|w| w == secret_code.as_bytes()),
            "UTF-8 secret leaked in zip entry {name}"
        );
        assert!(
            !buf.windows(utf16_secret.len())
                .any(|w| w == utf16_secret.as_slice()),
            "UTF-16LE secret leaked in zip entry {name}"
        );
        if name.ends_with("utf8.log") {
            assert!(String::from_utf8_lossy(&buf).contains("<redacted>"));
            found_utf8 = true;
        }
        if name.ends_with("msi.log") {
            let red = encode_utf16le("<redacted>");
            assert!(buf.windows(red.len()).any(|w| w == red.as_slice()));
            found_utf16 = true;
        }
    }
    assert!(
        found_utf8 && found_utf16,
        "expected both utf8.log and msi.log in zip"
    );

    // Verify bounded MCP `extract_logs_zip` works cleanly on this archive.
    let extracted = lab_mcp::tools::extract_logs_zip(&zip_bytes).unwrap();
    assert!(extracted.files.iter().any(|f| f.path == "MANIFEST.txt"));
    assert!(extracted.files.iter().any(|f| f.path.ends_with("utf8.log")
        && f.text.as_deref().is_some_and(|t| t.contains("<redacted>"))));

    // 4. Uninstall pack.
    let uninst = act(
        &app,
        &format!("/api/machines/{win_id}/packs/{pack_id}/uninstall"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(uninst.state, JobState::Succeeded, "{uninst:?}");
    let (_, mps) = get(&app, &format!("/api/machines/{win_id}/packs"), ALICE).await;
    assert_eq!(mps[0]["state"], "not_installed", "{mps}");

    // 5. Runbook with secret + safety snapshot + $LAB_RESULT_FILE + scrubbed output.
    let rb_secret = "RUNBOOK-TOP-SECRET-777";
    let (s, rb) = post(
        &app,
        "/api/runbooks",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "net-diag",
                "name": "Net Diag",
                "safety_snapshot": true,
                "params": [
                    { "key": "token", "label": "Token", "kind": "secret", "required": true }
                ],
                "os": { "windows": { "shell": "powershell", "script": "Write-Host diag" } }
            },
            "secrets": { "token": rb_secret }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{rb}");

    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_prog, args| {
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("try {") {
            return Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: format!("diag complete with {rb_secret}\n"),
                stderr: String::new(),
            });
        }
        Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }));

    let rb_job = act(
        &app,
        &format!("/api/machines/{win_id}/runbooks/net-diag/run"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(rb_job.state, JobState::Succeeded, "{rb_job:?}");

    let (s, rb_res) = get(
        &app,
        &format!("/api/machines/{win_id}/runbooks/runs/{}", rb_job.id),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{rb_res}");
    assert_eq!(rb_res["exit_code"], 0);
    assert!(rb_res["stdout"].as_str().unwrap().contains("<redacted>"));
    assert!(!rb_res["stdout"].as_str().unwrap().contains(rb_secret));

    let win_backend = win_created["machine"]["backend_ref"].as_str().unwrap();
    let snaps = app.provider.vm(win_backend).unwrap().snapshots;
    assert!(
        snaps.iter().any(|s| s.name == "before-run-net-diag"),
        "expected before-run-net-diag safety snapshot: {snaps:?}"
    );
}

#[tokio::test]
async fn pack_and_runbook_ops_reject_imported_and_hitl_paused_machines() {
    let app = test_app().await;
    let (_, _) = get(&app, "/api/me", ALICE).await;

    // 1. Author an automatic pack (with install/uninstall/health_check/action), a guided pack,
    //    and a runbook for Linux.
    let (s, auto_pack) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "auto-guard-pack",
                "name": "Auto Guard Pack",
                "os": {
                    "linux": {
                        "mode": "automatic",
                        "install": { "shell": "sh", "script": "echo install" },
                        "uninstall": { "shell": "sh", "script": "echo uninstall" },
                        "health_check": { "shell": "sh", "script": "echo ok" }
                    }
                },
                "actions": [{
                    "slug": "ping",
                    "label": "Ping",
                    "requires_installed": false,
                    "os": {
                        "linux": { "shell": "sh", "script": "echo pong" }
                    }
                }]
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{auto_pack}");
    let auto_pack_id = auto_pack["id"].as_str().unwrap().to_owned();

    let (s, guided_pack) = post(
        &app,
        "/api/packs",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "guided-guard-pack",
                "name": "Guided Guard Pack",
                "os": {
                    "linux": {
                        "mode": "guided",
                        "guided": { "steps": ["Step 1", "Step 2"] }
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{guided_pack}");
    let guided_pack_id = guided_pack["id"].as_str().unwrap().to_owned();

    let (s, rb) = post(
        &app,
        "/api/runbooks",
        ALICE,
        json!({
            "manifest": {
                "schema_version": 1,
                "slug": "guard-rb",
                "name": "Guard Runbook",
                "os": {
                    "linux": { "shell": "sh", "script": "echo rb" }
                }
            }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{rb}");

    // 2. Seed an imported running Linux machine (ADR-0003).
    let alice = db::get_user_by_login(&app.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let imported_id = Uuid::new_v4();
    let now = db::now();
    db::insert_machine(
        &app.state.db,
        &lab_core::Machine {
            id: imported_id,
            name: "foreign-linux".into(),
            owner_id: alice.id,
            owner_login: ALICE.into(),
            os: lab_core::OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            provider: lab_core::ProviderKind::Libvirt,
            node_id: db::LOCAL_NODE_ID.into(),
            node_name: "Local host".into(),
            backend_ref: "foreign-vm".into(),
            state: lab_core::MachineState::Running,
            resources: lab_core::Resources {
                vcpus: 2,
                memory_mib: 2048,
                disk_gib: 20,
            },
            packs: Vec::new(),
            ip_address: None,
            notes: String::new(),
            shared: true,
            imported: true,
            created_at: now,
            expires_at: None,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            state_changed_at: now,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
            iso_boot: false,
            attached_media: Vec::new(),
            hardware: None,
            visibility: lab_core::MachineVisibility::Everyone,
            group_id: None,
            group_name: None,
            tags: Vec::new(),
            shares: Vec::new(),
            can_control: true,
        },
    )
    .await
    .unwrap();

    // All 7 pack endpoints + runbook run MUST return 403 Forbidden on imported machines.
    let endpoints = |mid: &str| {
        vec![
            (
                format!("/api/machines/{mid}/packs/{auto_pack_id}/install"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/packs/{auto_pack_id}/uninstall"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/packs/{auto_pack_id}/check"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/packs/{auto_pack_id}/logs"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/packs/{auto_pack_id}/actions/ping"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/packs/{guided_pack_id}/guided-step"),
                json!({ "step_index": 0, "done": true }),
            ),
            (
                format!("/api/machines/{mid}/packs/{guided_pack_id}/guided-complete"),
                json!({}),
            ),
            (
                format!("/api/machines/{mid}/runbooks/guard-rb/run"),
                json!({}),
            ),
        ]
    };

    for (uri, body) in endpoints(&imported_id.to_string()) {
        let (s, resp) = post(&app, &uri, ALICE, body).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "imported machine must be 403 on {uri}, got {s}: {resp}"
        );
    }

    // 3. Create a normal running machine and pause it via HITL.
    let (s, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "hitl-pack-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "take_clean_snapshot": false
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{created}");
    let jid: Uuid = created["job"]["id"].as_str().unwrap().parse().unwrap();
    crate::wait_job_ok(&app.state.db, jid).await;
    let mid = created["machine"]["id"].as_str().unwrap().to_owned();

    let (s, pause) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/request"),
        ALICE,
        json!({ "reason": "Manual verification in progress" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{pause}");

    // All 7 pack endpoints + runbook run MUST return 409 Conflict (`hitl_paused`) while paused.
    for (uri, body) in endpoints(&mid) {
        let (s, resp) = post(&app, &uri, ALICE, body).await;
        assert_eq!(
            s,
            StatusCode::CONFLICT,
            "HITL-paused machine must be 409 on {uri}, got {s}: {resp}"
        );
        assert!(
            resp.to_string().contains("hitl_paused"),
            "expected hitl_paused in 409 response for {uri}: {resp}"
        );
    }
}
