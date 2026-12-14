//! End-to-end integration tests exercising `labctl` against an in-process `labd` router.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use clap::Parser as _;
use lab_core::{ExecOutput, Image, ImageKind, ImageState};
use labctl::cli::{Cli, run};
use labctl::client::Client;
use labd::catalog::Catalog;
use labd::images::ImageLibrary;
use labd::images::store::{self, ImageRecord};
use labd::test_support::{FakeProvider, TEST_USER_HEADER, TestApp, test_app, test_app_custom};
use serde_json::{Value, json};
use uuid::Uuid;

mod api;
mod auth_parity;
mod login;
mod mcp;

const ALICE: &str = "alice@example.com";

struct ServerGuard(tokio::task::JoinHandle<()>);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct RawOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

async fn serve_labd(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

async fn wrap_as_alice(app: TestApp) -> (TestApp, String) {
    let router = app.router.clone().layer(middleware::from_fn(
        |mut req: Request, next: Next| async move {
            req.headers_mut()
                .insert(TEST_USER_HEADER, HeaderValue::from_static(ALICE));
            next.run(req).await
        },
    ));
    let url = serve_labd(router).await;
    (app, url)
}

async fn labd_as_alice() -> (TestApp, String) {
    wrap_as_alice(test_app().await).await
}

async fn labd_with_library_as_alice() -> (TestApp, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let mut lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    lib.timeouts.poll = std::time::Duration::from_millis(20);
    lib.timeouts.heartbeat = std::time::Duration::from_millis(60);
    let app = test_app_custom(Arc::new(lib), move |c| {
        c.data_dir = data;
        c.ready_timeout_secs = 1;
    })
    .await;
    let golden_dir = dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let golden_path = golden_dir.join("win11-24h2.qcow2");
    std::fs::write(&golden_path, b"golden").unwrap();
    store::insert_image(
        &app.state.db,
        &ImageRecord {
            image: Image {
                id: Uuid::new_v4(),
                catalog_id: "win11-24h2".into(),
                kind: ImageKind::Golden,
                name: "win11-24h2".into(),
                path: golden_path.to_string_lossy().into(),
                state: ImageState::Ready,
                size_bytes: Some(6),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: labd::db::now(),
                custom: None,
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        },
    )
    .await
    .unwrap();
    let (app, url) = wrap_as_alice(app).await;
    (app, url, dir)
}

async fn labctl_raw(url: &str, args: &[&str]) -> RawOut {
    let argv = ["labctl", "--url", url]
        .into_iter()
        .chain(args.iter().copied());
    let cli = Cli::try_parse_from(argv).expect("args parse");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run(cli, &mut out, &mut err).await;
    RawOut {
        code,
        stdout: out,
        stderr: String::from_utf8(err).unwrap(),
    }
}

async fn labctl(url: &str, args: &[&str]) -> Out {
    let raw = labctl_raw(url, args).await;
    Out {
        code: raw.code,
        stdout: String::from_utf8(raw.stdout).unwrap(),
        stderr: raw.stderr,
    }
}

async fn labctl_ok(url: &str, args: &[&str]) -> String {
    let o = labctl(url, args).await;
    assert_eq!(o.code, 0, "labctl {}: {}", args.join(" "), o.stderr);
    o.stdout
}

async fn labctl_json(url: &str, args: &[&str]) -> Value {
    let stdout = labctl_ok(url, args).await;
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid JSON ({e}): {stdout}"))
}

async fn labctl_err(url: &str, args: &[&str]) -> String {
    let o = labctl(url, args).await;
    assert_eq!(o.code, 1, "expected exit 1 for labctl {}", args.join(" "));
    o.stderr
}

/// Create a running Linux machine through the API and wait for its job.
async fn create_linux(url: &str, name: &str) -> Value {
    let c = Client::new(url).unwrap();
    let body = json!({ "name": name, "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "take_clean_snapshot": false });
    let v = c
        .request(reqwest::Method::POST, "/api/machines", Some(body))
        .await
        .unwrap();
    let job: Uuid = v["job"]["id"].as_str().unwrap().parse().unwrap();
    let job = c
        .wait_job(job, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(job.state, lab_core::JobState::Succeeded, "{job:?}");
    v["machine"].clone()
}

fn latest_pushed_script(provider: &FakeProvider, suffix: &str) -> String {
    let latest = provider
        .pushes
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(_, p, _)| p.ends_with(suffix))
        .map(|(_, p, _)| p.clone());
    latest
        .and_then(|p| provider.guest_files.lock().unwrap().get(&p).cloned())
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default()
}

fn dispatch_pack_hook(
    pushed: &str,
    installed: &AtomicBool,
    check_installed_json: &str,
    runbook_stdout: &str,
) -> Option<ExecOutput> {
    let ok = |s: &str| {
        Some(ExecOutput {
            exit_code: 0,
            stdout: s.into(),
            stderr: String::new(),
        })
    };
    if pushed.contains("HOOK=INSTALL") {
        installed.store(true, Ordering::SeqCst);
        return ok("installed ok\n");
    }
    if pushed.contains("HOOK=UNINSTALL") {
        installed.store(false, Ordering::SeqCst);
        return ok("uninstalled ok\n");
    }
    if pushed.contains("HOOK=CHECK") {
        return if installed.load(Ordering::SeqCst) {
            ok(check_installed_json)
        } else {
            Some(ExecOutput {
                exit_code: 3,
                stdout: r#"{"state":"not_installed","healthy":false,"summary":"Not installed"}"#
                    .into(),
                stderr: String::new(),
            })
        };
    }
    if pushed.contains("HOOK=ACTION") {
        return ok("action ok\n");
    }
    if pushed.contains("HOOK=RUNBOOK") {
        return ok(runbook_stdout);
    }
    None
}

/// Configure `FakeProvider` to simulate a Windows software pack + runbook while leaving every
/// other guest command (sysprep, Linux generalize, `guest_exec`) to `FakeProvider`'s defaults.
fn install_fake_windows_pack_guest(app: &TestApp, runbook_stdout: &'static str) {
    let installed = Arc::new(AtomicBool::new(false));
    let provider = app.provider.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_program, args| {
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("Get-ChildItem") && script.contains("ConvertTo-Json") {
            provider.guest_files.lock().unwrap().insert(
                r"C:\Windows\Temp\testlab-logs\pack-sample.log".to_owned(),
                b"2026-12-11 INFO sample pack connected to tenant\n".to_vec(),
            );
            return Some(ExecOutput {
                exit_code: 0,
                stdout: r#"[{"staged":"C:\\Windows\\Temp\\testlab-logs\\pack-sample.log","source":"C:\\ProgramData\\SamplePack\\pack.log","size":48,"copied":48,"truncated":false,"error":null}]"#.into(),
                stderr: String::new(),
            });
        }
        if !script.contains("testlab-run-") {
            return None;
        }
        if script.contains("icacls") || script.contains("Remove-Item") && !script.contains("try {")
        {
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        let pushed = latest_pushed_script(&provider, "script.ps1");
        dispatch_pack_hook(
            &pushed,
            &installed,
            r#"{"state":"installed","healthy":true,"version":"2.18.1.411","summary":"Sample Pack running","checks":[{"name":"service","status":"ok","detail":"Running"}]}"#,
            runbook_stdout,
        )
    }));
}

struct PackFixtureSpec<'a> {
    slug: &'a str,
    name: &'a str,
    action_slug: &'a str,
    action_label: &'a str,
    artifact_name: &'a str,
    profile_name: &'a str,
    tenant: &'a str,
    secret_key: &'a str,
    secret_val: &'a str,
    runbook_slug: &'a str,
    runbook_name: &'a str,
}

/// Seed a Windows pack, upload its MSI artifact, create a profile with a secret, and seed a runbook.
/// Returns `(pack_id, profile_id)`.
async fn seed_windows_pack_fixture(url: &str, spec: &PackFixtureSpec<'_>) -> (String, String) {
    use sha2::{Digest as _, Sha256};

    let c = Client::new(url).unwrap();
    let pack = c
        .request(
            reqwest::Method::POST,
            "/api/packs",
            Some(json!({
                "manifest": {
                    "schema_version": 1,
                    "slug": spec.slug,
                    "name": spec.name,
                    "category": "monitoring",
                    "params": [
                        { "key": "tenant", "label": "Tenant", "kind": "string", "required": true, "member_visible": true },
                        { "key": spec.secret_key, "label": "Secret", "kind": "secret", "required": true }
                    ],
                    "actions": [{
                        "slug": spec.action_slug,
                        "label": spec.action_label,
                        "os": { "windows": { "shell": "powershell", "script": "# HOOK=ACTION\nWrite-Host ok" } }
                    }],
                    "os": {
                        "windows": {
                            "mode": "automatic",
                            "shell": "powershell",
                            "artifact": { "default_source": "upload", "fallback_filename": spec.artifact_name, "magic_check": "msi" },
                            "install": { "script": "# HOOK=INSTALL\nexit 0" },
                            "health_check": { "script": "# HOOK=CHECK\nexit 0" },
                            "uninstall": { "script": "# HOOK=UNINSTALL\nexit 0" },
                            "logs": { "paths": [{ "root": "C:\\ProgramData\\SamplePack", "extensions": [".log"] }] }
                        }
                    }
                }
            })),
        )
        .await
        .unwrap();
    let pack_id = pack["id"].as_str().unwrap().to_owned();

    let msi_bytes = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1MSI".to_vec();
    let msi_sha = hex::encode(Sha256::digest(&msi_bytes));
    let start = c
        .request(
            reqwest::Method::POST,
            "/api/packs/uploads",
            Some(json!({
                "purpose": "pack_artifact",
                "pack_id": pack_id,
                "os": "windows",
                "file_name": spec.artifact_name,
                "size_bytes": msi_bytes.len(),
                "sha256": msi_sha
            })),
        )
        .await
        .unwrap();
    let upload_id = start["upload_id"].as_str().unwrap();
    reqwest::Client::new()
        .patch(format!("{url}/api/packs/uploads/{upload_id}?offset=0"))
        .body(msi_bytes)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    c.request(
        reqwest::Method::POST,
        &format!("/api/packs/uploads/{upload_id}/complete"),
        Some(json!({ "sha256": msi_sha })),
    )
    .await
    .unwrap();

    let profile = c
        .request(
            reqwest::Method::POST,
            "/api/pack-profiles",
            Some(json!({
                "pack_id": pack_id,
                "name": spec.profile_name,
                "params": { "tenant": spec.tenant },
                "secrets": { spec.secret_key: spec.secret_val }
            })),
        )
        .await
        .unwrap();
    let profile_id = profile["id"].as_str().unwrap().to_owned();

    c.request(
        reqwest::Method::POST,
        "/api/runbooks",
        Some(json!({
            "manifest": {
                "schema_version": 1,
                "slug": spec.runbook_slug,
                "name": spec.runbook_name,
                "category": "diagnostics",
                "os": { "windows": { "shell": "powershell", "script": "# HOOK=RUNBOOK\nWrite-Host ok" } }
            }
        })),
    )
    .await
    .unwrap();

    (pack_id, profile_id)
}
