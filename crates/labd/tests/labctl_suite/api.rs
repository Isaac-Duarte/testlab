//! labctl against a real labd router (labd's `test-support`: `FakeProvider`, temp SQLite),
//! served on a random loopback port. Commands run end to end through `labctl::cli::run`.

#![expect(clippy::unwrap_used, reason = "integration test helpers")]

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::{self, Next};
use clap::Parser;
use labctl::cli::{Cli, run};
use labctl::client::Client;
use labd::test_support::{TEST_USER_HEADER, TestApp, test_app};
use serde_json::{Value, json};

const ALICE: &str = "alice@example.com";

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

/// labd where every request is Alice.
async fn labd_as_alice() -> (TestApp, String) {
    let app = test_app().await;
    let router = app.router.clone().layer(middleware::from_fn(
        |mut req: Request, next: Next| async move {
            req.headers_mut()
                .insert(TEST_USER_HEADER, HeaderValue::from_static(ALICE));
            next.run(req).await
        },
    ));
    let url = serve(router).await;
    (app, url)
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

/// Create a running Linux machine through the API and wait for its job.
async fn create(url: &str, name: &str) -> Value {
    let c = Client::new(url).unwrap();
    let body = json!({ "name": name, "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "take_clean_snapshot": false });
    let v = c
        .request(reqwest::Method::POST, "/api/machines", Some(body))
        .await
        .unwrap();
    let job: uuid::Uuid = v["job"]["id"].as_str().unwrap().parse().unwrap();
    let job = c
        .wait_job(job, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(job.state, lab_core::JobState::Succeeded, "{job:?}");
    v["machine"].clone()
}

#[tokio::test]
async fn me_shows_login_role_and_quota() {
    let (_app, url) = labd_as_alice().await;
    let o = labctl(&url, &["me"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("Login:        alice@example.com\nName:         alice\nRole:         admin\nQuota:        3 running machines"), "{}", o.stdout);

    let o = labctl(&url, &["me", "--json"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["login"], ALICE);
}

#[tokio::test]
async fn machines_table_detail_and_lifecycle() {
    let (_app, url) = labd_as_alice().await;
    let o = labctl(&url, &["machines"]).await;
    assert_eq!(o.stdout, "No machines yet. Create one in the portal.\n");

    let m = create(&url, "web-1").await;
    let id = m["id"].as_str().unwrap();
    let short = &id[..8];

    let o = labctl(&url, &["machines"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", o.stdout);
    assert!(
        lines[0].starts_with("NAME   STATE    OS                   CPUS  RAM    DISK    IP"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].starts_with("web-1  running  ubuntu-24.04-server  2     2 GiB  24 GiB"),
        "{}",
        lines[1]
    );
    assert!(lines[1].ends_with(short));

    // --json is the raw API array.
    let o = labctl(&url, &["machines", "--all", "--json"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["name"], "web-1");

    // By name, and by the short id from the table.
    for q in ["web-1", short] {
        let o = labctl(&url, &["machine", q]).await;
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert!(
            o.stdout.starts_with(&format!(
                "Name:       web-1\nID:         {id}\nState:      running\n"
            )),
            "{}",
            o.stdout
        );
        assert!(o.stdout.ends_with("No snapshots.\n"));
    }

    let o = labctl(
        &url,
        &[
            "snapshot",
            "web-1",
            "clean",
            "-d",
            "fresh install",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Snapshot 'clean' of web-1: done.\n");
    let o = labctl(&url, &["machine", "web-1"]).await;
    assert!(o.stdout.contains("Snapshots:\nNAME"), "{}", o.stdout);
    assert!(o.stdout.contains("fresh install"));

    let o = labctl(&url, &["machine", "web-1", "--json"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["snapshots"][0]["name"], "clean");

    let o = labctl(&url, &["revert", "web-1", "clean"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .starts_with("Revert of web-1 to 'clean': queued as job "),
        "{}",
        o.stdout
    );

    let o = labctl(&url, &["jobs", "--machine", "web-1"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with("ID        KIND            STATE"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("create machine"));
    assert!(o.stdout.contains("snapshot"));

    // The revert above was only queued: wait until it no longer holds the machine.
    let mut o = labctl(&url, &["stop", "web-1", "--force"]).await;
    for _ in 0..50 {
        if o.code == 0 || !o.stderr.contains("already running") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        o = labctl(&url, &["stop", "web-1", "--force"]).await;
    }
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Force stop web-1: done.\n");

    // Rebooting a stopped machine: labd's message and hint, on stderr, exit 1.
    let o = labctl(&url, &["reboot", "web-1"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(o.stdout, "");
    assert_eq!(
        o.stderr,
        "error: This machine isn't running\n  hint: Start it instead.\n"
    );

    let o = labctl(&url, &["start", "web-1"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Start web-1: done.\n");
}

#[tokio::test]
async fn extend_and_keep_running() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "web-2").await;

    let o = labctl(&url, &["machine", "web-2"]).await;
    assert!(o.stdout.contains("Expires:    never\n"), "{}", o.stdout);
    assert!(o.stdout.contains(" if idle\n"), "{}", o.stdout);

    let o = labctl(&url, &["extend", "web-2", "7d"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with("web-2 deletes itself at "),
        "{}",
        o.stdout
    );
    let o = labctl(&url, &["--json", "machine", "web-2"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert!(v["expires_at"].is_string());

    let o = labctl(&url, &["extend", "web-2", "never"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "web-2 no longer deletes itself.\n");

    let o = labctl(&url, &["extend", "web-2", "400d"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("1d to 365d"), "{}", o.stderr);
    let o = labctl(&url, &["extend", "web-2", "0d"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("isn't between 1d and 365d"),
        "{}",
        o.stderr
    );

    let o = labctl(&url, &["keep-running", "web-2", "on"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "web-2 keeps running when idle.\n");
    let o = labctl(&url, &["machine", "web-2"]).await;
    assert!(
        o.stdout
            .contains("Idle stop:  never (keep running is on)\n"),
        "{}",
        o.stdout
    );
    let o = labctl(&url, &["keep-running", "web-2", "off"]).await;
    assert_eq!(o.stdout, "web-2 stops when idle.\n");
}

#[tokio::test]
async fn rename_machine_via_cli() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "web-old").await;
    create(&url, "web-taken").await;

    let before = labctl(&url, &["--json", "machine", "web-old"]).await;
    assert_eq!(before.code, 0, "{}", before.stderr);
    let before_json: Value = serde_json::from_str(&before.stdout).unwrap();
    let backend_ref = before_json["backend_ref"].as_str().unwrap().to_owned();

    let o = labctl(&url, &["rename", "web-old", "web-new"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Renamed web-old to web-new.\n");

    let after = labctl(&url, &["--json", "machine", "web-new"]).await;
    assert_eq!(after.code, 0, "{}", after.stderr);
    let after_json: Value = serde_json::from_str(&after.stdout).unwrap();
    assert_eq!(after_json["name"], "web-new");
    assert_eq!(after_json["backend_ref"], backend_ref);

    // JSON output mode returns the updated Machine object.
    let o = labctl(&url, &["--json", "rename", "web-new", "Web-New"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["name"], "Web-New");

    // Duplicate (case-insensitive) and invalid names fail cleanly with exit 1.
    let o = labctl(&url, &["rename", "Web-New", "WEB-TAKEN"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("already exists"), "{}", o.stderr);

    let o = labctl(&url, &["rename", "Web-New", "bad name!"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("isn't a valid machine name"),
        "{}",
        o.stderr
    );
}

#[tokio::test]
async fn api_errors_show_message_and_hint() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "web-1").await;

    let o = labctl(&url, &["machine", "nope"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(
        o.stderr,
        "error: There's no machine called 'nope' that you can see\n  hint: Run `labctl machines` to list names and ids.\n"
    );

    // A full UUID that doesn't exist goes to labd, which answers 404 with a hint.
    let o = labctl(&url, &["start", "00000000-0000-4000-8000-000000000000"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(
        o.stderr,
        "error: That machine was not found\n  hint: It may have been deleted. Refresh the page.\n"
    );

    let o = labctl(&url, &["snapshot", "web-1", "bad name!"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.starts_with("error: "), "{}", o.stderr);
    assert!(o.stderr.contains("\n  hint: "), "{}", o.stderr);
}

#[tokio::test]
async fn unauthenticated_explains_token_auth() {
    let app = test_app().await; // no identity header injected
    let url = serve(app.router.clone()).await;
    let o = labctl(&url, &["machines"]).await;
    assert_eq!(o.code, 1);
    let expected_prefix = format!(
        "error: Couldn't identify you\n  hint: {}\n  note: pass an API token with --token / LABCTL_TOKEN",
        labd::error::SIGN_IN_HINT
    );
    assert!(o.stderr.starts_with(&expected_prefix), "{}", o.stderr);
}

#[tokio::test]
async fn cli_sends_bearer_and_cf_service_token_headers() {
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::routing::get;

    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let seen_c = std::sync::Arc::clone(&seen);
    let router = axum::Router::new().route(
        "/api/me",
        get(move |req: Request| {
            let mut v = seen_c.lock().unwrap();
            for h in [
                "authorization",
                "cf-access-client-id",
                "cf-access-client-secret",
            ] {
                if let Some(val) = req.headers().get(h).and_then(|x| x.to_str().ok()) {
                    v.push((h.to_owned(), val.to_owned()));
                }
            }
            async { (StatusCode::UNAUTHORIZED, "") }
        }),
    );
    let url = serve(router).await;
    let _ = labctl(
        &url,
        &[
            "--token",
            "lab_deadbeef_secret",
            "--cf-client-id",
            "cf-id-1",
            "--cf-client-secret",
            "cf-sec-2",
            "me",
        ],
    )
    .await;
    let got = seen.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            ("authorization".into(), "Bearer lab_deadbeef_secret".into()),
            ("cf-access-client-id".into(), "cf-id-1".into()),
            ("cf-access-client-secret".into(), "cf-sec-2".into()),
        ]
    );
}

#[tokio::test]
async fn capacity_view() {
    let (_app, url) = labd_as_alice().await;
    let o = labctl(&url, &["capacity"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with(
            "\
Memory:      96 GiB available of 128 GiB (16 GiB kept back for other services, so 80 GiB for new machines)
Disk:        1500 GiB free of 2000 GiB
CPU threads: 32

Storage:
LOCATION  PATH"
        ),
        "{}",
        o.stdout
    );
    // The test labd's data folder (a temp dir) and its default library/archive inside it.
    for loc in ["data ", "library ", "archive "] {
        assert!(o.stdout.contains(loc), "{}", o.stdout);
    }
}

#[tokio::test]
async fn unreachable_and_non_labd_servers() {
    // Nothing listening: port 9 (discard) on loopback is closed on any sane host.
    let o = labctl("http://127.0.0.1:9", &["me"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.starts_with("error: can't reach labd at http://127.0.0.1:9 (connection refused)\n  hint: Is labd running?"), "{}", o.stderr);

    // Something that isn't labd: no ApiError body.
    let mock = axum::Router::new().route(
        "/api/me",
        axum::routing::get(|| async {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "<html>bad gateway</html>",
            )
        }),
    );
    let url = serve(mock).await;
    let o = labctl(&url, &["me"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(
        o.stderr,
        "error: labd answered HTTP 502 Bad Gateway without an error body\n  hint: Check that --url points at labd (not another service).\n"
    );
}

#[tokio::test]
async fn doctor_json_against_this_host_is_well_formed() {
    // Runs the real probes (whatever this machine has); only the shape is asserted.
    let (_app, url) = labd_as_alice().await;
    let o = labctl(&url, &["doctor", "--json", "--data-dir", "/tmp"]).await;
    assert!((0..=2).contains(&o.code));
    let v: Vec<Value> = serde_json::from_str(&o.stdout).unwrap();
    let ids: Vec<&str> = v.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, labctl::doctor::checks::CHECK_IDS);
    for c in &v {
        let obj = c.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["detail", "fix", "id", "status", "title"]);
        assert!(["pass", "warn", "fail"].contains(&c["status"].as_str().unwrap()));
    }
    // labd is up (the test server), so that check passes.
    let labd = v.iter().find(|c| c["id"] == "labd").unwrap();
    assert_eq!(labd["status"], "pass", "{labd}");
}

/// A fake Windows guest for the software pack & runbook commands: simulates `GuestScriptRunner`
/// hooks (install, check, uninstall, action, runbook) and log staging.
fn fake_windows_pack_guest(app: &TestApp) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let installed = Arc::new(AtomicBool::new(false));
    let provider = app.provider.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |_program, args| {
        let ok = |s: String| {
            Some(lab_core::ExecOutput {
                exit_code: 0,
                stdout: s,
                stderr: String::new(),
            })
        };
        let script = labd::fake::decode_powershell(args)?;
        if script.contains("Get-ChildItem") && script.contains("ConvertTo-Json") {
            provider.guest_files.lock().unwrap().insert(
                r"C:\Windows\Temp\testlab-stage\f-0001.bin".to_owned(),
                b"2026-12-11 INFO sample-pack connected\n".to_vec(),
            );
            return ok(
                r#"[{"staged":"C:\\Windows\\Temp\\testlab-stage\\f-0001.bin","source":"C:\\ProgramData\\SamplePack\\app.log","size":39,"copied":39,"truncated":false,"error":null}]"#
                    .into(),
            );
        }
        // Inspect the most recently pushed script.ps1 inside the run directory.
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
        if pushed_script.contains("HOOK=INSTALL") {
            installed.store(true, Ordering::SeqCst);
            return ok("installed ok\n".into());
        }
        if pushed_script.contains("HOOK=UNINSTALL") {
            installed.store(false, Ordering::SeqCst);
            return ok("uninstalled ok\n".into());
        }
        if pushed_script.contains("HOOK=CHECK") {
            if installed.load(Ordering::SeqCst) {
                return ok(
                    r#"{"state":"installed","healthy":true,"version":"2.18.1.411","summary":"Sample Pack 2.18.1.411 running","checks":[{"name":"service","status":"ok","detail":"Running"}]}"#
                        .into(),
                );
            }
            return Some(lab_core::ExecOutput {
                exit_code: 3,
                stdout: r#"{"state":"not_installed","healthy":false,"summary":"Not installed"}"#
                    .into(),
                stderr: String::new(),
            });
        }
        if pushed_script.contains("HOOK=ACTION") {
            return ok("action ok\n".into());
        }
        if pushed_script.contains("HOOK=RUNBOOK") {
            return ok("runbook stdout ok\n".into());
        }
        ok(String::new())
    }));
}

#[tokio::test]
async fn packs_profiles_software_and_runbook_cli_flow() {
    let (app, url) = labd_as_alice().await;
    fake_windows_pack_guest(&app);

    let o = labctl(&url, &["pack", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("No software packs yet"), "{}", o.stdout);

    let o = labctl(&url, &["pack-profile", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("No pack profiles yet"), "{}", o.stdout);

    let c = Client::new(&url).unwrap();
    let pack = c
        .request(
            reqwest::Method::POST,
            "/api/packs",
            Some(json!({
                "manifest": {
                    "schema_version": 1,
                    "slug": "sample-pack",
                    "name": "Sample Pack",
                    "category": "monitoring",
                    "params": [
                        { "key": "tenant", "label": "Tenant", "kind": "string", "required": true, "member_visible": true },
                        { "key": "api_key", "label": "API Key", "kind": "secret", "required": true }
                    ],
                    "actions": [
                        {
                            "slug": "restart-svc",
                            "label": "Restart Service",
                            "os": { "windows": { "shell": "powershell", "script": "# HOOK=ACTION\nWrite-Host ok" } }
                        }
                    ],
                    "os": {
                        "windows": {
                            "mode": "automatic",
                            "shell": "powershell",
                            "artifact": { "default_source": "upload", "fallback_filename": "sample.msi", "magic_check": "msi" },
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
    let pack_id = pack["id"].as_str().unwrap();

    reqwest::Client::new()
        .put(format!(
            "{url}/api/packs/{pack_id}/artifacts/windows?file_name=sample.msi"
        ))
        .body(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1MSI".to_vec())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    c.request(
        reqwest::Method::POST,
        "/api/pack-profiles",
        Some(json!({
            "pack_id": pack_id,
            "name": "Lab",
            "params": { "tenant": "ten.example" },
            "secrets": { "api_key": "c0de42-secret" }
        })),
    )
    .await
    .unwrap();

    c.request(
        reqwest::Method::POST,
        "/api/runbooks",
        Some(json!({
            "manifest": {
                "schema_version": 1,
                "slug": "diag-check",
                "name": "Diag Check",
                "category": "diagnostics",
                "os": { "windows": { "shell": "powershell", "script": "# HOOK=RUNBOOK\nWrite-Host ok" } }
            }
        })),
    )
    .await
    .unwrap();

    let o = labctl(&url, &["pack", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("sample-pack"), "{}", o.stdout);

    let o = labctl(&url, &["pack-profile", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("Lab"), "{}", o.stdout);
    assert!(!o.stdout.contains("c0de42-secret"));

    let body = json!({ "name": "w1", "os": "windows", "os_variant": "win11-24h2", "size": "small", "take_clean_snapshot": false });
    let v = c
        .request(reqwest::Method::POST, "/api/machines", Some(body))
        .await
        .unwrap();
    c.wait_job(
        v["job"]["id"].as_str().unwrap().parse().unwrap(),
        std::time::Duration::from_secs(10),
    )
    .await
    .unwrap();

    let o = labctl(
        &url,
        &["software", "check", "w1", "sample-pack", "--cached"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("not installed"), "{}", o.stdout);

    let o = labctl(
        &url,
        &[
            "software",
            "install",
            "w1",
            "sample-pack",
            "--profile",
            "nope",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no pack profile called"), "{}", o.stderr);

    let o = labctl(&url, &["software", "install", "w1", "sample-pack"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("2.18.1.411"), "{}", o.stdout);

    let o = labctl(&url, &["software", "check", "w1", "sample-pack"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("installed"), "{}", o.stdout);

    let o = labctl(
        &url,
        &["software", "action", "w1", "sample-pack", "restart-svc"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);

    let dir = tempfile::tempdir().unwrap();
    let zip = dir.path().join("l.zip");
    let o = labctl(
        &url,
        &[
            "software",
            "logs",
            "w1",
            "sample-pack",
            "-o",
            zip.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(std::fs::read(&zip).unwrap().starts_with(b"PK"));

    let o = labctl(&url, &["runbook", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("diag-check"), "{}", o.stdout);

    let o = labctl(&url, &["runbook", "run", "w1", "diag-check"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("runbook stdout ok"), "{}", o.stdout);

    let o = labctl(&url, &["software", "uninstall", "w1", "sample-pack"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = labctl(
        &url,
        &["software", "check", "w1", "sample-pack", "--cached"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("not installed"), "{}", o.stdout);
}

#[tokio::test]
async fn delete_needs_confirmation_or_yes() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "web-3").await;

    // Force non-interactive mode so this test never blocks on `stdin.is_terminal()` even when
    // `cargo test` runs from an interactive PTY/terminal.
    let cli = Cli::try_parse_from(["labctl", "--url", &url, "delete", "web-3"]).expect("args");
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = labctl::cli::run_non_interactive(cli, &mut out, &mut err).await;
    assert_eq!(code, 1);
    let stderr = String::from_utf8_lossy(&err);
    assert!(
        stderr.contains("Deleting web-3 needs confirmation"),
        "{stderr}"
    );
    assert!(stderr.contains("--yes"), "{stderr}");
    let o = labctl(&url, &["machine", "web-3"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);

    let o = labctl(&url, &["delete", "web-3", "--yes", "--wait"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Delete web-3: done.\n");
    let o = labctl(&url, &["machine", "web-3"]).await;
    assert_eq!(o.code, 1);
}

#[test]
fn typed_confirmation_must_match() {
    use labctl::cli::check_confirmation;
    assert!(check_confirmation("web-3", "web-3\n").is_ok());
    let e = check_confirmation("web-3", "web-33\n").unwrap_err();
    assert!(e.render().contains("Not deleted"), "{}", e.render());
}

/// Batch machine creation (`--count`) and live network condition updates (`labctl net`).
#[tokio::test]
async fn create_count_and_net() {
    let (_app, url) = labd_as_alice().await;
    let o = labctl(
        &url,
        &[
            "create",
            "agent",
            "--os",
            "ubuntu-24.04-server",
            "--count",
            "3",
            "--net",
            "offline",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "agent-1: ready.\nagent-2: ready.\nagent-3: ready.\n"
    );
    let o = labctl(&url, &["machines"]).await;
    assert_eq!(o.stdout.matches("offline").count(), 3, "{}", o.stdout);

    // Show, then change it live.
    let o = labctl(&url, &["net", "agent-2"]).await;
    assert_eq!(o.stdout, "agent-2: network Offline\n");
    let o = labctl(&url, &["net", "agent-2", "isolated", "--group", "lab1"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "agent-2: network Isolated (lab1)\n");
    let o = labctl(&url, &["machine", "agent-2"]).await;
    assert!(o.stdout.contains("Isolated (lab1)"), "{}", o.stdout);
    let o = labctl(&url, &["net", "agent-2", "normal", "--json"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["network_condition"]["mode"], "normal");

    // Bad input is caught before labd; labd's refusals come with its hint.
    let o = labctl(&url, &["net", "agent-1", "slow"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("needs a preset or custom values"),
        "{}",
        o.stderr
    );
    let o = labctl(&url, &["net", "agent-1", "slow", "--delay", "9000"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("Latency must be 0 to 5000 ms"),
        "{}",
        o.stderr
    );
    let o = labctl(&url, &["net-conditions"]).await;
    assert!(
        o.stdout.contains("slow_wan") && o.stdout.contains("Satellite"),
        "{}",
        o.stdout
    );

    // A taken name refuses the whole batch.
    let o = labctl(
        &url,
        &[
            "create",
            "agent",
            "--os",
            "ubuntu-24.04-server",
            "--count",
            "2",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("agent-1, agent-2"), "{}", o.stderr);
}

#[tokio::test]
async fn client_guest_ops_and_extended_methods() {
    use lab_core::{
        CreateMachineRequest, GuestExecRequest, GuestPullFileRequest, GuestPushFileRequest,
        NetworkCondition, NetworkMode, OsFamily, SizePreset, UpdateMachineRequest,
    };

    let (_app, url) = labd_as_alice().await;
    let c = Client::new(&url).unwrap();
    let api = c.api();

    // Typed create_machine + wait_job + job_log via shared lab_mcp::ApiClient
    let created = api
        .create_machine(&CreateMachineRequest {
            name: "mcp-box".into(),
            os: OsFamily::Linux,
            os_variant: "ubuntu-24.04-server".into(),
            size: SizePreset::Small,
            resources: None,
            packs: vec![],
            take_clean_snapshot: false,
            network: None,
            expires_in_days: None,
            base_image_id: None,
            iso_image_id: None,
            disk_bus: None,
            secure_boot: None,
            tpm: None,
            attach_virtio_win: None,
            network_condition: None,
            node_id: None,
            node_labels: Vec::new(),
            tags: Vec::new(),
            group_id: None,
            visibility: None,
        })
        .await
        .unwrap();
    let job = c
        .wait_job(created.job.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(job.state, lab_core::JobState::Succeeded);
    let _logs = api.job_log(created.job.id, Some(50)).await.unwrap();

    let id = created.machine.id;

    // guest_exec works for both shell and direct modes
    let exec_res = api
        .guest_exec(
            id,
            &GuestExecRequest {
                command: "echo hello-mcp".into(),
                args: vec![],
                shell: true.into(),
                interactive: false,
                timeout_secs: Some(30),
            },
        )
        .await
        .unwrap();
    assert_eq!(exec_res.exit_code, 0);
    assert!(exec_res.stdout.contains("echo hello-mcp"), "{exec_res:?}");
    assert!(!exec_res.truncated);

    let exec_res2 = api
        .guest_exec(
            id,
            &GuestExecRequest {
                command: "/bin/true".into(),
                args: vec![],
                shell: false.into(),
                interactive: false,
                timeout_secs: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(exec_res2.exit_code, 0);

    // guest_screenshot returns valid PNG
    let png = api.guest_screenshot(id, false, None).await.unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

    // guest_push_file + guest_pull_file roundtrip
    api.guest_push_file(
        id,
        &GuestPushFileRequest {
            path: "/tmp/mcp-test.txt".into(),
            content_base64: "aGVsbG8td29ybGQ=".into(), // "hello-world"
        },
    )
    .await
    .unwrap();
    let pulled = api
        .guest_pull_file(
            id,
            &GuestPullFileRequest {
                path: "/tmp/mcp-test.txt".into(),
                max_bytes: Some(5),
            },
        )
        .await
        .unwrap();
    assert_eq!(pulled.size_bytes, 11);
    assert!(pulled.truncated);
    assert_eq!(pulled.content_base64, "aGVsbG8="); // "hello"

    // PATCH machine + network_options + set_network
    let updated_raw = c
        .request(
            reqwest::Method::PATCH,
            &format!("/api/machines/{id}"),
            Some(
                serde_json::to_value(UpdateMachineRequest {
                    notes: Some("created by mcp test".into()),
                    ..Default::default()
                })
                .unwrap(),
            ),
        )
        .await
        .unwrap();
    let updated: lab_core::Machine = serde_json::from_value(updated_raw).unwrap();
    assert_eq!(updated.notes, "created by mcp test");

    let opts = api.network_options().await.unwrap();
    assert!(!opts.presets.is_empty());
    let net_m = api
        .set_network(
            id,
            &NetworkCondition {
                mode: NetworkMode::Offline,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(net_m.network_condition.mode, NetworkMode::Offline);

    // snapshot + delete_snapshot + delete_machine
    let snap_job = api.snapshot(id, "s1", "test").await.unwrap();
    c.wait_job(snap_job.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let del_snap_job = api.delete_snapshot(id, "s1").await.unwrap();
    c.wait_job(del_snap_job.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let del_job = api.delete_machine(id, "mcp-box").await.unwrap();
    let del_job = c
        .wait_job(del_job.id, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(del_job.state, lab_core::JobState::Succeeded);
}

#[tokio::test]
async fn guest_exec_direct_shell_json_exit_code_and_stderr() {
    use std::sync::Arc;

    let (app, url) = labd_as_alice().await;
    create(&url, "box-1").await;

    // Direct exec (shell: false).
    let o = labctl(
        &url,
        &["exec", "box-1", "--", "/bin/echo", "hello", "world"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "/bin/echo hello world");
    assert_eq!(o.stderr, "");

    // Shell exec (-s / --shell) joins tokens and runs through `/bin/sh -lc` on Linux.
    let o = labctl(
        &url,
        &[
            "exec",
            "box-1",
            "-s",
            "--timeout",
            "30",
            "--",
            "echo",
            "hello",
            "&&",
            "echo",
            "world",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "/bin/sh -lc echo hello && echo world");
    assert_eq!(o.stderr, "");

    // --json prints the GuestExecResponse JSON.
    let o = labctl(&url, &["--json", "exec", "box-1", "--", "/bin/echo", "hi"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "/bin/echo hi");
    assert_eq!(v["stderr"], "");
    assert_eq!(v["truncated"], false);

    // Custom guest handler: non-zero exit code, separate stdout/stderr, negative/large exit codes, truncation.
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(|program, _args| match program {
        "fail42" => Some(lab_core::ExecOutput {
            exit_code: 42,
            stdout: "out-line\n".into(),
            stderr: "err-line\n".into(),
        }),
        "neg" => Some(lab_core::ExecOutput {
            exit_code: -9,
            stdout: String::new(),
            stderr: "crashed\n".into(),
        }),
        "big" => Some(lab_core::ExecOutput {
            exit_code: 300,
            stdout: String::new(),
            stderr: String::new(),
        }),
        "trunc" => Some(lab_core::ExecOutput {
            exit_code: 0,
            stdout: "partial[output truncated by the guest agent]".into(),
            stderr: "err-without-newline".into(),
        }),
        _ => None,
    }));

    // Non-zero exit code propagates and stdout/stderr stay separated.
    let o = labctl(&url, &["exec", "box-1", "--", "fail42"]).await;
    assert_eq!(o.code, 42);
    assert_eq!(o.stdout, "out-line\n");
    assert_eq!(o.stderr, "err-line\n");

    // --json also propagates exit code while putting full GuestExecResponse on stdout.
    let o = labctl(&url, &["--json", "exec", "box-1", "--", "fail42"]).await;
    assert_eq!(o.code, 42);
    assert_eq!(o.stderr, "");
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["exit_code"], 42);
    assert_eq!(v["stdout"], "out-line\n");
    assert_eq!(v["stderr"], "err-line\n");
    assert_eq!(v["truncated"], false);

    // Negative exit code maps to 1; > 255 clamps to 255.
    let o = labctl(&url, &["exec", "box-1", "--", "neg"]).await;
    assert_eq!(o.code, 1);
    assert_eq!(o.stderr, "crashed\n");
    let o = labctl(&url, &["--json", "exec", "box-1", "--", "neg"]).await;
    assert_eq!(o.code, 1);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["exit_code"], -9);

    let o = labctl(&url, &["exec", "box-1", "--", "big"]).await;
    assert_eq!(o.code, 255);

    // Truncation appends a clear warning line on stderr in plain mode.
    let o = labctl(&url, &["exec", "box-1", "--", "trunc"]).await;
    assert_eq!(o.code, 0);
    assert!(o.stdout.starts_with("partial"));
    assert!(
        o.stderr
            .contains("err-without-newline\nwarning: command output was truncated"),
        "{}",
        o.stderr
    );
    let o = labctl(&url, &["--json", "exec", "box-1", "--", "trunc"]).await;
    assert_eq!(o.code, 0);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["truncated"], true);
}

#[tokio::test]
async fn guest_screenshot_file_stdout_and_json() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "shot-vm").await;
    let dir = tempfile::tempdir().unwrap();

    // Save to explicit file path.
    let shot_path = dir.path().join("screen.png");
    let o = labctl(
        &url,
        &["screenshot", "shot-vm", "-o", shot_path.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let png = std::fs::read(&shot_path).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        o.stdout,
        format!("Saved {} ({} bytes)\n", shot_path.display(), png.len())
    );

    // Save into a directory uses `<machine>-screenshot.png`.
    let o = labctl(
        &url,
        &["screenshot", "shot-vm", "-o", dir.path().to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let default_shot = dir.path().join("shot-vm-screenshot.png");
    assert_eq!(std::fs::read(&default_shot).unwrap(), png);

    // --json reports path and byte count.
    let json_path = dir.path().join("screen-json.png");
    let o = labctl(
        &url,
        &[
            "--json",
            "screenshot",
            "shot-vm",
            "-o",
            json_path.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["path"], json_path.to_string_lossy().as_ref());
    assert_eq!(v["bytes"], png.len());
    assert_eq!(std::fs::read(&json_path).unwrap(), png);

    // `-o -` writes raw PNG bytes directly to stdout with no status text.
    let raw = labctl_raw(&url, &["screenshot", "shot-vm", "-o", "-"]).await;
    assert_eq!(raw.code, 0, "{}", raw.stderr);
    assert_eq!(raw.stderr, "");
    assert!(raw.stdout.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(raw.stdout, png);
}

#[tokio::test]
async fn guest_cp_push_pull_roundtrip_json_truncation_and_errors() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "cp-vm").await;
    let dir = tempfile::tempdir().unwrap();

    // Push binary + UTF-8 bytes and pull back: exact byte round-trip.
    let payload = b"\x00\x01hello guest\xff\nline two\n";
    let src_file = dir.path().join("src.bin");
    let dst_file = dir.path().join("dst.bin");
    std::fs::write(&src_file, payload).unwrap();

    let o = labctl(
        &url,
        &["cp", src_file.to_str().unwrap(), "cp-vm:/tmp/roundtrip.bin"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains(&format!(
            "cp-vm:/tmp/roundtrip.bin ({} bytes)",
            payload.len()
        )),
        "{}",
        o.stdout
    );

    let o = labctl(
        &url,
        &["cp", "cp-vm:/tmp/roundtrip.bin", dst_file.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(std::fs::read(&dst_file).unwrap(), payload);

    // Windows-style guest path (`cp-vm:C:\Temp\out.txt`) round-trip with --json.
    let win_out = dir.path().join("win-out.bin");
    let o = labctl(
        &url,
        &[
            "--json",
            "cp",
            src_file.to_str().unwrap(),
            r"cp-vm:C:\Temp\out.txt",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["direction"], "push");
    assert_eq!(v["machine"], "cp-vm");
    assert_eq!(v["dst"], r"C:\Temp\out.txt");
    assert_eq!(v["bytes"], payload.len());

    let o = labctl(
        &url,
        &[
            "--json",
            "cp",
            r"cp-vm:C:\Temp\out.txt",
            win_out.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["direction"], "pull");
    assert_eq!(v["machine"], "cp-vm");
    assert_eq!(v["src"], r"C:\Temp\out.txt");
    assert_eq!(v["bytes"], payload.len());
    assert_eq!(v["size_bytes"], payload.len());
    assert_eq!(v["truncated"], false);
    assert_eq!(std::fs::read(&win_out).unwrap(), payload);

    // Pull with --max-bytes truncates and warns on stderr (plain) / reports truncated (json).
    let trunc_file = dir.path().join("trunc.bin");
    let o = labctl(
        &url,
        &[
            "cp",
            "cp-vm:/tmp/roundtrip.bin",
            trunc_file.to_str().unwrap(),
            "--max-bytes",
            "7",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(std::fs::read(&trunc_file).unwrap(), &payload[..7]);
    assert!(o.stderr.contains("warning:"), "{}", o.stderr);
    assert!(o.stderr.contains("truncated"), "{}", o.stderr);

    let o = labctl(
        &url,
        &[
            "--json",
            "cp",
            "cp-vm:/tmp/roundtrip.bin",
            trunc_file.to_str().unwrap(),
            "--max-bytes",
            "7",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["truncated"], true);
    assert_eq!(v["bytes"], 7);
    assert_eq!(v["size_bytes"], payload.len());

    // Pull to `-` streams raw bytes to stdout.
    let raw = labctl_raw(&url, &["cp", "cp-vm:/tmp/roundtrip.bin", "-"]).await;
    assert_eq!(raw.code, 0, "{}", raw.stderr);
    assert_eq!(raw.stderr, "");
    assert_eq!(raw.stdout, payload);

    // Pull into an existing directory uses the guest file's basename.
    let sub = dir.path().join("into-dir");
    std::fs::create_dir(&sub).unwrap();
    let o = labctl(
        &url,
        &["cp", "cp-vm:/tmp/roundtrip.bin", sub.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(std::fs::read(sub.join("roundtrip.bin")).unwrap(), payload);

    // Invalid invocations fail with exit 1 and helpful hints.
    let o = labctl(&url, &["cp", "./a.txt", "./b.txt"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("both source and destination are local"),
        "{}",
        o.stderr
    );

    let o = labctl(&url, &["cp", "cp-vm:/tmp/a", "cp-vm:/tmp/b"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("between two machines"), "{}", o.stderr);

    let o = labctl(&url, &["cp", src_file.to_str().unwrap(), "cp-vm:"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("missing guest path"), "{}", o.stderr);

    let o = labctl(
        &url,
        &[
            "cp",
            src_file.to_str().unwrap(),
            "cp-vm:/tmp/x",
            "--max-bytes",
            "10",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("--max-bytes"), "{}", o.stderr);

    let o = labctl(&url, &["cp", dir.path().to_str().unwrap(), "cp-vm:/tmp/x"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("is a directory"), "{}", o.stderr);

    let missing = dir.path().join("does-not-exist.bin");
    let o = labctl(&url, &["cp", missing.to_str().unwrap(), "cp-vm:/tmp/x"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("can't read"), "{}", o.stderr);
}

#[tokio::test]
async fn create_with_image_name_prefix_ambiguity_and_missing() {
    use std::sync::Arc;

    use lab_core::{CustomImageInfo, Image, ImageKind, ImageState, OsFamily};
    use labd::catalog::Catalog;
    use labd::images::ImageLibrary;
    use labd::images::store::{self, ImageRecord};
    use labd::test_support::test_app_custom;
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_owned();
    let lib = ImageLibrary::new(Catalog::embedded().clone(), data.clone());
    let app = test_app_custom(Arc::new(lib), move |c| {
        c.data_dir = data;
        c.ready_timeout_secs = 0;
    })
    .await;
    let router = app.router.clone().layer(middleware::from_fn(
        |mut req: Request, next: Next| async move {
            req.headers_mut()
                .insert(TEST_USER_HEADER, HeaderValue::from_static(ALICE));
            next.run(req).await
        },
    ));
    let url = serve(router).await;

    let golden_dir = dir.path().join("images/golden");
    std::fs::create_dir_all(&golden_dir).unwrap();
    let insert_custom = |id: Uuid, name: &str| {
        let p = golden_dir.join(format!("custom-{id}.qcow2"));
        std::fs::write(&p, b"qcow2").unwrap();
        ImageRecord {
            image: Image {
                id,
                catalog_id: "ubuntu-24.04-server".into(),
                kind: ImageKind::Golden,
                name: name.into(),
                path: p.to_string_lossy().into_owned(),
                state: ImageState::Ready,
                size_bytes: Some(5),
                sha256: None,
                managed: true,
                used_by: 0,
                used_by_names: vec![],
                job_id: None,
                error: None,
                created_at: labd::db::now(),
                custom: Some(CustomImageInfo {
                    description: "test custom base image".into(),
                    os: OsFamily::Linux,
                    created_by: Uuid::nil(),
                    created_by_login: ALICE.into(),
                    source_machine_id: Uuid::nil(),
                    source_machine_name: "src-vm".into(),
                    disk_gib: 24,
                    boot_mode: lab_core::BaseImageBootMode::Generalized,
                    hardware: None,
                }),
                custom_iso: None,
                baked_packs: Vec::new(),
                required_node_labels: Vec::new(),
            },
            source_url: None,
            built_from: None,
        }
    };

    let base_id: Uuid = "11223344-0000-4000-8000-000000000001".parse().unwrap();
    let dup1_id: Uuid = "aaaa0000-0000-4000-8000-000000000002".parse().unwrap();
    let dup2_id: Uuid = "bbbb0000-0000-4000-8000-000000000003".parse().unwrap();
    store::insert_image(&app.state.db, &insert_custom(base_id, "ifd-lin-agent-base"))
        .await
        .unwrap();
    store::insert_image(&app.state.db, &insert_custom(dup1_id, "ambig-base"))
        .await
        .unwrap();
    // Migration 0007 enforces case-insensitive uniqueness across custom images;
    // pair one custom image with a non-custom golden image of the same name to
    // exercise `labctl`'s ambiguous-name error handling.
    let mut dup2 = insert_custom(dup2_id, "ambig-base");
    dup2.image.custom = None;
    store::insert_image(&app.state.db, &dup2).await.unwrap();

    // 1. Create using exact image name (no --os needed: inferred from base image).
    let o = labctl(
        &url,
        &[
            "create",
            "clone-by-name",
            "--image",
            "ifd-lin-agent-base",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "clone-by-name: ready.\n");

    // 2. Create using case-insensitive image name.
    let o = labctl(
        &url,
        &[
            "create",
            "clone-by-ci-name",
            "--image",
            "IFD-LIN-AGENT-BASE",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "clone-by-ci-name: ready.\n");

    // 3. Create using unambiguous UUID prefix.
    let o = labctl(
        &url,
        &[
            "create",
            "clone-by-prefix",
            "--image",
            "11223344",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "clone-by-prefix: ready.\n");

    // 4. Ambiguous name fails with candidate IDs in hint.
    let o = labctl(&url, &["create", "clone-ambig", "--image", "ambig-base"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("2 images are called 'ambig-base'"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains(&dup1_id.to_string()), "{}", o.stderr);
    assert!(o.stderr.contains(&dup2_id.to_string()), "{}", o.stderr);

    // 5. Missing image fails with clear message and hint.
    let o = labctl(
        &url,
        &["create", "clone-missing", "--image", "no-such-base"],
    )
    .await;
    assert_eq!(o.code, 1);
    assert_eq!(
        o.stderr,
        "error: There's no image called 'no-such-base'\n  hint: Run `labctl images` to list names and ids.\n"
    );
}

#[tokio::test]
async fn create_picks_smallest_fitting_size_and_honors_explicit_small() {
    let (_app, url) = labd_as_alice().await;

    // Ubuntu Desktop requires >=4 GiB RAM / 25 GiB disk: omitting --size picks medium.
    let o = labctl(
        &url,
        &[
            "create",
            "desk-auto",
            "--os",
            "ubuntu-24.04-desktop",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "desk-auto: ready.\n");

    let o = labctl(&url, &["--json", "machine", "desk-auto"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["resources"]["vcpus"], 4);
    assert_eq!(m["resources"]["memory_mib"], 4096);
    assert_eq!(m["resources"]["disk_gib"], 40);

    // Ubuntu Server fits small when --size is omitted.
    let o = labctl(
        &url,
        &[
            "create",
            "srv-auto",
            "--os",
            "ubuntu-24.04-server",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = labctl(&url, &["--json", "machine", "srv-auto"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["resources"]["vcpus"], 2);
    assert_eq!(m["resources"]["memory_mib"], 2048);
    assert_eq!(m["resources"]["disk_gib"], 24);

    // Explicit --size small is still passed through to labd and rejected with its minimum hint.
    let o = labctl(
        &url,
        &[
            "create",
            "desk-small",
            "--os",
            "ubuntu-24.04-desktop",
            "--size",
            "small",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("needs at least"), "{}", o.stderr);
}

#[tokio::test]
async fn resize_stopped_and_running_with_restart() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "resize-box").await;

    // 1. Resizing a running machine without --restart is rejected by labd.
    let o = labctl(&url, &["resize", "resize-box", "--cpus", "4", "--wait"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("running") || o.stderr.contains("Stop"),
        "{}",
        o.stderr
    );

    // 2. Disk shrink is rejected by labd.
    let o = labctl(
        &url,
        &[
            "resize",
            "resize-box",
            "--disk-gib",
            "16",
            "--restart",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.to_lowercase().contains("shrink") || o.stderr.to_lowercase().contains("grow"),
        "{}",
        o.stderr
    );

    // 3. Resize while running with --restart: stops, resizes, and starts again.
    let o = labctl(
        &url,
        &[
            "resize",
            "resize-box",
            "--cpus",
            "4",
            "--memory-gib",
            "6",
            "--disk-gib",
            "40",
            "--restart",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "Resize resize-box (4 vCPUs, 6 GiB RAM, 40 GiB disk): done.\n"
    );
    let o = labctl(&url, &["--json", "machine", "resize-box"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "running");
    assert_eq!(m["resources"]["vcpus"], 4);
    assert_eq!(m["resources"]["memory_mib"], 6144);
    assert_eq!(m["resources"]["disk_gib"], 40);

    // 4. Stop the machine and resize while stopped (no --restart).
    let o = labctl(&url, &["stop", "resize-box", "--force"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);

    // Preset downgrade (`--size small`) preserves the already-grown 40 GiB disk.
    let o = labctl(&url, &["resize", "resize-box", "--size", "small", "--wait"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "Resize resize-box (2 vCPUs, 2 GiB RAM, 40 GiB disk): done.\n"
    );
    let o = labctl(&url, &["--json", "machine", "resize-box"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "stopped");
    assert_eq!(m["resources"]["vcpus"], 2);
    assert_eq!(m["resources"]["memory_mib"], 2048);
    assert_eq!(m["resources"]["disk_gib"], 40);

    // Explicit flags while stopped with --json + --wait return the succeeded job JSON.
    let o = labctl(
        &url,
        &[
            "--json",
            "resize",
            "resize-box",
            "--cpus",
            "3",
            "--memory-gib",
            "4",
            "--disk-gib",
            "50",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let job: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(job["kind"], "resize_machine");
    assert_eq!(job["state"], "succeeded");

    let o = labctl(&url, &["--json", "machine", "resize-box"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "stopped");
    assert_eq!(m["resources"]["vcpus"], 3);
    assert_eq!(m["resources"]["memory_mib"], 4096);
    assert_eq!(m["resources"]["disk_gib"], 50);
}

#[tokio::test]
async fn nodes_command_and_capacity_with_nodes() {
    use axum::Json;
    use axum::routing::get;
    use lab_core::{
        HostCapacity, NodeCapabilities, NodeCapacity, NodeInfo, NodeStatus, NodeVersionStatus,
        OsFamily, ProviderKind,
    };

    let online = NodeInfo {
        id: "mac-node".into(),
        name: "MacBook Pro".into(),
        provider: ProviderKind::Tart,
        arch: "aarch64".into(),
        supported_os: vec![OsFamily::MacOs],
        status: NodeStatus::Online,
        draining: false,
        schedulable: true,
        memory_reserve_mib: 16_384,
        max_vms: Some(2),
        labels: vec!["apple-silicon".into()],
        capabilities: NodeCapabilities::default(),
        version: Some("0.1.0".into()),
        version_status: NodeVersionStatus::UpToDate,
        last_seen_at: Some(time::OffsetDateTime::UNIX_EPOCH),
        capacity: Some(NodeCapacity {
            hostname: "macbook-pro.local".into(),
            memory_total_mib: 49_152,
            memory_available_mib: 36_864,
            memory_reserved_mib: 16_384,
            disk_total_gib: 1000,
            disk_free_gib: 420,
            cpu_threads: 14,
            max_vms: 2,
            running_vms: 1,
            cached_images: vec!["ghcr.io/cirruslabs/macos-tahoe-base:latest".into()],
            ..NodeCapacity::default()
        }),
        transport: None,
        update_policy: lab_core::NodeUpdateOverride::Inherit,
        target_triple: Some("aarch64-apple-darwin".into()),
        update_hold_reason: None,
        update_state: None,
        target_version: None,
        active_update_job_id: None,
        last_update_at: None,
        last_update_error: None,
    };
    let nodes_payload = vec![online.clone()];
    let cap_payload = HostCapacity {
        hostname: "labhost".into(),
        memory_total_mib: 65_536,
        memory_available_mib: 49_152,
        memory_reserved_mib: 16_384,
        disk_total_gib: 2000,
        disk_free_gib: 1500,
        cpu_threads: 32,
        storage: vec![],
        nodes: vec![online],
        storage_backend: lab_core::StorageBackendKind::LocalFs,
    };

    let router = axum::Router::new()
        .route(
            "/api/nodes",
            get(move || {
                let ns = nodes_payload.clone();
                async move { Json(ns) }
            }),
        )
        .route(
            "/api/host/capacity",
            get(move || {
                let cap = cap_payload.clone();
                async move { Json(cap) }
            }),
        );
    let url = serve(router).await;

    let o = labctl(&url, &["nodes"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .starts_with("NAME         ID        PROVIDER  STATUS  VERSION  VMS"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout
            .contains("MacBook Pro  mac-node  tart      online  0.1.0    1/2"),
        "{}",
        o.stdout
    );

    let o = labctl(&url, &["nodes", "--json"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["id"], "mac-node");
    assert_eq!(v[0]["status"], "online");

    let o = labctl(&url, &["capacity"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("\nNodes:\nNAME"), "{}", o.stdout);
    assert!(o.stdout.contains("MacBook Pro"), "{}", o.stdout);

    // Empty nodes response prints a plain message.
    let empty_router =
        axum::Router::new().route("/api/nodes", get(|| async { Json(Vec::<NodeInfo>::new()) }));
    let empty_url = serve(empty_router).await;
    let o = labctl(&empty_url, &["nodes"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "No compute nodes registered.\n");
}

#[tokio::test]
async fn hibernate_resume_and_discard_via_cli() {
    let (_app, url) = labd_as_alice().await;

    let o = labctl(
        &url,
        &[
            "create",
            "hib-cli",
            "--os",
            "ubuntu-24.04-server",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);

    // Hibernate via CLI.
    let o = labctl(&url, &["hibernate", "hib-cli"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "Hibernate hib-cli: done.\n");

    let o = labctl(&url, &["--json", "machine", "hib-cli"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "hibernated");

    // Resume via `labctl start`.
    let o = labctl(&url, &["start", "hib-cli"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = labctl(&url, &["--json", "machine", "hib-cli"]).await;
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "running");

    // Hibernate again, then discard saved state via `labctl stop --force`.
    let o = labctl(&url, &["hibernate", "hib-cli"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = labctl(&url, &["stop", "--force", "hib-cli"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = labctl(&url, &["--json", "machine", "hib-cli"]).await;
    let m: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(m["state"], "stopped");
}

#[tokio::test]
async fn clone_machine_and_snapshot_via_cli() {
    let (_app, url) = labd_as_alice().await;
    create(&url, "src-box").await;

    // Take a snapshot to fork from.
    let o = labctl(&url, &["snapshot", "src-box", "clean", "--wait"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);

    // Clone current state (default stopped).
    let o = labctl(&url, &["clone", "src-box", "fork-stopped", "--wait"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("Clone src-box into fork-stopped: done"),
        "{}",
        o.stdout
    );

    let o = labctl(&url, &["machine", "fork-stopped"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("Forked from: src-box"), "{}", o.stdout);

    // Fork from snapshot with --start and --json.
    let o = labctl(
        &url,
        &[
            "--json",
            "clone",
            "src-box",
            "fork-running",
            "--snapshot",
            "clean",
            "--start",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["job"]["kind"], "clone");
    assert_eq!(v["job"]["state"], "succeeded");
    assert_eq!(v["machine"]["state"], "running");
    assert_eq!(v["machine"]["forked_from_machine_name"], "src-box");
    assert_eq!(v["machine"]["forked_from_snapshot"], "clean");

    let o = labctl(&url, &["machine", "fork-running"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("Forked from: src-box (@ clean)"),
        "{}",
        o.stdout
    );
}

#[tokio::test]
async fn node_subcommands_and_create_node_flag() {
    let (_app, url) = labd_as_alice().await;
    let c = Client::new(&url).unwrap();

    // `labctl node list` & `labctl node inspect local`
    let o = labctl(&url, &["node", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("local"), "{}", o.stdout);

    let o = labctl(&url, &["node", "inspect", "local"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("ID:            local"), "{}", o.stdout);

    // Draining a node via admin API blocks `create --node local`, and undraining allows it again.
    c.request(
        reqwest::Method::PATCH,
        "/api/nodes/local",
        Some(json!({ "draining": true })),
    )
    .await
    .unwrap();

    let o = labctl(
        &url,
        &[
            "create",
            "blocked-box",
            "--os",
            "ubuntu-24.04-server",
            "--node",
            "local",
            "--no-clean-snapshot",
        ],
    )
    .await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("draining"), "{}", o.stderr);

    c.request(
        reqwest::Method::PATCH,
        "/api/nodes/local",
        Some(json!({ "draining": false })),
    )
    .await
    .unwrap();

    let o = labctl(
        &url,
        &[
            "--json",
            "create",
            "pinned-box",
            "--os",
            "ubuntu-24.04-server",
            "--node",
            "local",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let created: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(created[0]["machine"]["node_id"], "local");

    // `labctl machines --node local`
    let o = labctl(&url, &["machines", "--node", "local"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("pinned-box"), "{}", o.stdout);
}

#[tokio::test]
async fn create_validates_count_memory_overflow_and_emits_fresh_wait_json() {
    let (_app, url) = labd_as_alice().await;

    // Invalid --count bounds rejected locally.
    for bad in ["0", "11"] {
        let o = labctl(
            &url,
            &[
                "create",
                "bad-count",
                "--os",
                "ubuntu-24.04-server",
                "--count",
                bad,
            ],
        )
        .await;
        assert_eq!(o.code, 1, "count={bad} must fail");
        assert!(
            o.stderr.contains("--count must be between 1 and 10"),
            "{}",
            o.stderr
        );
    }

    // Overflowing --memory-gib rejected locally without panic.
    let huge = (u64::MAX / 1024 + 1).to_string();
    let o = labctl(
        &url,
        &[
            "create",
            "huge-ram",
            "--os",
            "ubuntu-24.04-server",
            "--cpus",
            "2",
            "--memory-gib",
            &huge,
            "--disk-gib",
            "20",
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("is too large"), "{}", o.stderr);

    // `create --wait --json` returns the refreshed post-wait machine and terminal job.
    let o = labctl(
        &url,
        &[
            "--json",
            "create",
            "fresh-json-box",
            "--os",
            "ubuntu-24.04-server",
            "--no-clean-snapshot",
            "--wait",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let created: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(created[0]["job"]["state"], "succeeded");
    assert_eq!(created[0]["machine"]["state"], "running");
}
