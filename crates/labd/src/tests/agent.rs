//! ControlUp agent profiles, secrets at rest, Windows install/uninstall/check/logs with a
//! scripted fake Windows guest, guided installs, and a grep of every captured log for the
//! secrets.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use lab_core::{AgentState, ExecOutput, JobState};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use super::*;
use crate::agent::windows;
use crate::fake::decode_powershell;
use crate::images::store;

pub(super) const TENANT: &str = "tenant-7f3a.example-lab";
pub(super) const CODE: &str = "c0de9b1e5ec2e7value0042";

/// Bytes that pass for an .msi (the OLE compound-file header).
fn fake_msi() -> Vec<u8> {
    let mut v = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    v.extend_from_slice(b"MSI-BYTES");
    v
}

/// A fake Windows guest: msiexec /i installs, /x uninstalls; the status script reports it.
struct Guest {
    installed: AtomicBool,
    service_running: AtomicBool,
    exit_code: AtomicI32,
}

fn windows_guest(app: &TestApp) -> Arc<Guest> {
    let g = Arc::new(Guest {
        installed: AtomicBool::new(false),
        service_running: AtomicBool::new(true),
        exit_code: AtomicI32::new(0),
    });
    let g2 = g.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |program, args| {
        let ok = |stdout: String| {
            Some(ExecOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        };
        if program == windows::MSIEXEC {
            let code = g2.exit_code.load(Ordering::SeqCst);
            match args.first().map(String::as_str) {
                Some("/i") if code == 0 => g2.installed.store(true, Ordering::SeqCst),
                Some("/x") => g2.installed.store(false, Ordering::SeqCst),
                _ => {}
            }
            // A chatty installer that echoes its command line: must be scrubbed.
            return Some(ExecOutput {
                exit_code: code,
                stdout: format!("msiexec {}", args.join(" ")),
                stderr: if code == 0 {
                    String::new()
                } else {
                    format!("failed with {}", args.join(" "))
                },
            });
        }
        let script = decode_powershell(args)?;
        if script.contains("ConvertTo-Json -Compress -Depth 4") {
            return ok(if g2.installed.load(Ordering::SeqCst) {
                json!({
                    "product": "ControlUp Agent Manager", "version": "2.18.1.411",
                    "product_code": "{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}",
                    "services": { "name": "cuAgentManager", "display": "ControlUp Agent Manager",
                        "status": if g2.service_running.load(Ordering::SeqCst) { "Running" } else { "Stopped" } }
                })
                .to_string()
            } else {
                json!({ "product": null, "version": null, "product_code": null, "services": [] })
                    .to_string()
            });
        }
        if script.contains("$stage = ") {
            return ok(json!([
                { "source": r"C:\Windows\Temp\testlab-agent\install.log",
                  "staged": r"C:\Windows\Temp\testlab-logs\0001.bin", "size": 10, "copied": 10,
                  "truncated": false, "error": null },
                { "source": r"C:\ProgramData\ControlUp\agent.log",
                  "staged": r"C:\Windows\Temp\testlab-logs\0002.bin", "size": 99_999_999, "copied": 20,
                  "truncated": true, "error": null },
                { "source": r"C:\ProgramData\ControlUp\locked.log",
                  "staged": r"C:\Windows\Temp\testlab-logs\0003.bin", "size": 1, "copied": 0,
                  "truncated": false, "error": "The process cannot access the file" }
            ])
            .to_string());
        }
        ok("ok".into())
    }));
    g
}

pub(super) async fn send(
    app: &TestApp,
    method: &str,
    uri: &str,
    user: &str,
    content_type: &str,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(TEST_USER_HEADER, user)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let s = resp.status();
    (
        s,
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
}

pub(super) async fn patch(
    app: &TestApp,
    uri: &str,
    user: &str,
    body: Value,
) -> (StatusCode, Value) {
    call(app, "PATCH", uri, Some(user), Some(body)).await
}

/// A local web server standing in for ControlUp's download site: `/agentmanagersetup.msi`
/// serves an MSI, `/page.msi` a web page. Returns its base URL and a hit counter.
async fn download_site() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let router = axum::Router::new()
        .route(
            "/agentmanagersetup.msi",
            axum::routing::get(move || {
                h.fetch_add(1, Ordering::SeqCst);
                async { fake_msi() }
            }),
        )
        .route(
            "/page.msi",
            axum::routing::get(|| async { "<!DOCTYPE html><html>sign in</html>" }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), hits)
}

/// Admin ALICE makes a profile with an uploaded Windows installer; returns its id.
async fn profile(app: &TestApp, extra: Value) -> String {
    get(app, "/api/me", ALICE).await;
    let mut body = json!({ "name": "Lab tenant", "tenant": TENANT, "code": CODE });
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    let (s, v) = post(app, "/api/agent-profiles", ALICE, body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["id"].as_str().unwrap().to_owned();
    let (s, b) = send(
        app,
        "PUT",
        &format!("/api/agent-profiles/{id}/installers/windows?file_name=agentmanagersetup.msi"),
        ALICE,
        "application/octet-stream",
        fake_msi(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    id
}

fn windows_vm(name: &str) -> Value {
    json!({ "name": name, "os": "windows", "os_variant": "win11-24h2", "size": "small", "take_clean_snapshot": false })
}

async fn create_windows(app: &TestApp, user: &str, body: Value) -> (Value, Job) {
    let (s, v) = post(app, "/api/machines", user, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(app, v["job"]["id"].as_str().unwrap()).await;
    let (_, m) = get(
        app,
        &format!("/api/machines/{}", v["machine"]["id"].as_str().unwrap()),
        user,
    )
    .await;
    (m, job)
}

pub(super) async fn job_log_text(app: &TestApp, job: Uuid) -> String {
    db::job_log(&app.state.db, job, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.message)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn assert_no_secret(what: &str, text: &str) {
    assert!(
        !text.contains(CODE),
        "{what} leaks the registration code:\n{text}"
    );
    assert!(!text.contains(TENANT), "{what} leaks the tenant:\n{text}");
}

#[tokio::test]
async fn profiles_crud_permissions_and_reveal() {
    let app = test_app().await;
    let id = profile(&app, json!({})).await;
    get(&app, "/api/me", BOB).await;

    // Admin view: tenant, defaults (ADR-0002 #5/#13), the installer; never the code.
    let (s, v) = get(&app, &format!("/api/agent-profiles/{id}"), ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["tenant"], TENANT);
    assert_eq!(v["code_set"], true);
    assert_eq!(v["methods"]["windows"]["method"], "automatic");
    assert!(
        v["methods"]["windows"]["command"]
            .as_str()
            .unwrap()
            .starts_with("msiexec /i \"{installer}\" /qn")
    );
    assert_eq!(
        v["methods"]["windows"]["installer"]["file_name"],
        "agentmanagersetup.msi"
    );
    // Uploading switched Windows from "download latest" (the default) to the upload.
    assert_eq!(v["methods"]["windows"]["source"], "upload");
    assert_eq!(
        v["methods"]["windows"]["download_url"],
        crate::agent::WINDOWS_DOWNLOAD_URL
    );
    assert_eq!(
        v["methods"]["windows"]["installer"]["source_url"],
        Value::Null
    );
    assert_eq!(v["methods"]["linux"]["method"], "off");
    assert_eq!(v["methods"]["linux"]["source"], "download");
    assert_eq!(v["group"], Value::Null);

    // Optional install properties: group (spaces fine), proxy host:port, Linux test IP.
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{id}"),
        ALICE,
        json!({ "proxy_test_ip": "192.0.2.10" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("needs a proxy"),
        "{v}"
    );
    for bad in [
        json!({ "proxy": "http://proxy:8080" }),
        json!({ "proxy": "proxy" }),
        json!({ "group": "a\"b" }),
        json!({ "tenant": "https://x.example" }),
    ] {
        let (s, v) = patch(
            &app,
            &format!("/api/agent-profiles/{id}"),
            ALICE,
            bad.clone(),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{id}"),
        ALICE,
        json!({ "group": "Lab Group", "proxy": "proxy.example:8080", "proxy_test_ip": "192.0.2.10" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["group"], "Lab Group");
    assert_eq!(v["proxy"], "proxy.example:8080");
    assert_eq!(v["proxy_test_ip"], "192.0.2.10");
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{id}"),
        ALICE,
        json!({ "proxy": "", "proxy_test_ip": "" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["proxy"], Value::Null);
    assert_eq!(v["group"], "Lab Group");

    // Not an MSI: refused before it's kept.
    let (s, b) = send(
        &app,
        "PUT",
        &format!("/api/agent-profiles/{id}/installers/windows?file_name=page.msi"),
        ALICE,
        "application/octet-stream",
        b"<!DOCTYPE html><html>".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&b).contains("web page"));
    assert_eq!(v["methods"]["linux"]["method"], "off");
    assert_eq!(v["methods"]["mac_os"]["method"], "off");
    assert_no_secret("admin GET", &v.to_string().replace(TENANT, ""));

    // Member view: name and methods only.
    let (s, list) = get(&app, "/api/agent-profiles", BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list[0]["name"], "Lab tenant");
    assert_eq!(list[0]["tenant"], Value::Null);
    assert_eq!(list[0]["methods"]["windows"]["command"], "");
    assert_eq!(list[0]["methods"]["windows"]["installer"], Value::Null);
    assert_eq!(list[0]["group"], Value::Null);
    assert_eq!(list[0]["methods"]["windows"]["download_url"], "");
    assert_no_secret("member list", &list.to_string());

    // Members can't change anything or reveal.
    for (method, uri, body) in [
        (
            "POST",
            "/api/agent-profiles".to_owned(),
            Some(json!({ "name": "x", "tenant": "t1t", "code": "c1c" })),
        ),
        (
            "PATCH",
            format!("/api/agent-profiles/{id}"),
            Some(json!({ "name": "y" })),
        ),
        ("DELETE", format!("/api/agent-profiles/{id}"), None),
        (
            "POST",
            format!("/api/agent-profiles/{id}/reveal-code"),
            None,
        ),
    ] {
        let (s, v) = call(&app, method, &uri, Some(BOB), body).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri}: {v}");
        assert_api_error(&v, "forbidden");
    }
    let (s, _) = send(
        &app,
        "PUT",
        &format!("/api/agent-profiles/{id}/installers/windows?file_name=x.msi"),
        BOB,
        "application/octet-stream",
        b"x".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Reveal: admin only, audited, and the code is sealed at rest.
    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/agent-profiles/{id}/reveal-code"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["code"], CODE);
    let audit = db::list_audit(&app.state.db, Some(&id), 50).await.unwrap();
    assert!(
        audit
            .iter()
            .any(|a| a.action == "agent_profile.reveal_code")
    );
    assert_no_secret("audit", &serde_json::to_string(&audit).unwrap());
    let raw: String = sqlx::query_scalar("SELECT code_sealed FROM agent_profiles WHERE id = $1")
        .bind(&id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert!(raw.starts_with("v1:") && !raw.contains(CODE));

    // Update: method per OS, guided steps, a new code; validation in plain words.
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/agent-profiles/{id}"),
        Some(ALICE),
        Some(json!({ "code": "newc0de", "mac_os": { "method": "guided", "steps": ["Open the app", " Sign in "] },
                     "linux": { "method": "automatic", "command": "dpkg -i {installer}" } })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["methods"]["mac_os"]["steps"],
        json!(["Open the app", "Sign in"])
    );
    let (_, v) = call(
        &app,
        "POST",
        &format!("/api/agent-profiles/{id}/reveal-code"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(v["code"], "newc0de");
    // Each validation refusal names the field it is about so the UI can highlight it.
    for (bad, field) in [
        (
            json!({ "windows": { "method": "automatic", "command": "msiexec /qn" } }),
            "windows.command",
        ),
        (
            json!({ "windows": { "method": "automatic", "command": "msiexec /i {installer} {tenent}" } }),
            "windows.command",
        ),
        (
            json!({ "windows": { "method": "automatic", "command": "msiexec /i \"{installer}\" /qn bogus" } }),
            "windows.command",
        ),
        (json!({ "code": "has space" }), "code"),
        (json!({ "name": "" }), "name"),
        (json!({ "tenant": "https://x" }), "tenant"),
        (json!({ "proxy": "nope" }), "proxy"),
        (
            json!({ "mac_os": { "method": "guided", "steps": ["x".repeat(5000)] } }),
            "mac_os.steps",
        ),
    ] {
        let (s, v) = call(
            &app,
            "PATCH",
            &format!("/api/agent-profiles/{id}"),
            Some(ALICE),
            Some(bad.clone()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
        assert_api_error(&v, "invalid");
        assert_eq!(v["field"], field, "{bad}: {v}");
    }
    // Errors about no field in particular don't have one.
    let (s, v) = call(
        &app,
        "PATCH",
        &format!("/api/agent-profiles/{}", Uuid::new_v4()),
        Some(ALICE),
        Some(json!({ "name": "x" })),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(v.get("field").is_none(), "{v}");
    // A malformed body doesn't echo values back.
    let (s, b) = send(
        &app,
        "PATCH",
        &format!("/api/agent-profiles/{id}"),
        ALICE,
        "application/json",
        format!("{{\"code\": [\"{CODE}\"]}}").into_bytes(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_no_secret("error body", &String::from_utf8_lossy(&b));

    // Duplicate names, bad installer names.
    let (s, _) = post(
        &app,
        "/api/agent-profiles",
        ALICE,
        json!({ "name": "lab TENANT", "tenant": "t1t", "code": "c1c" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = send(
        &app,
        "PUT",
        &format!("/api/agent-profiles/{id}/installers/windows?file_name=..%2Fx.msi"),
        ALICE,
        "application/octet-stream",
        b"x".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Delete removes the installer files.
    let dir = crate::agent::agent_dir(&app.state.config.data_dir)
        .join("profiles")
        .join(&id);
    assert!(dir.join("windows/agentmanagersetup.msi").is_file());
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/agent-profiles/{id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!dir.exists());
    let (s, _) = get(&app, &format!("/api/agent-profiles/{id}"), ALICE).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// A tracing writer that keeps everything in memory.
#[derive(Clone, Default)]
pub(super) struct Captured(pub(super) Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn capture_all_logs() -> Captured {
    static CAPTURED: std::sync::OnceLock<Captured> = std::sync::OnceLock::new();
    CAPTURED
        .get_or_init(|| {
            let c = Captured::default();
            let c2 = c.clone();
            let sub = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || c2.clone())
                .finish();
            tracing::subscriber::set_global_default(sub).expect("no other global subscriber");
            c
        })
        .clone()
}

#[tokio::test]
async fn install_check_logs_uninstall_never_leak_the_secrets() {
    // Capture every log line labd writes (TRACE and up). A process-wide subscriber: a
    // thread-scoped one misses events while other tests run (tracing caches interest).
    let captured = capture_all_logs();
    let app = test_app().await;
    let guest = windows_guest(&app);
    let pid = profile(
        &app,
        json!({ "group": "Lab Group", "proxy": "proxy.example:8080" }),
    )
    .await;
    get(&app, "/api/me", BOB).await;
    let (m, job) = create_windows(&app, ALICE, windows_vm("win")).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let mid = m["id"].as_str().unwrap().to_owned();
    let base = format!("/api/machines/{mid}/agent");
    let mut api_text = String::new();

    // Not shared: bob can't use it.
    let (s, v) = post(
        &app,
        &format!("{base}/install"),
        BOB,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // Install: before-agent snapshot, push, msiexec, service check.
    app.provider.execs.lock().unwrap().clear();
    let job = act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.steps.len(), 4);
    api_text += &serde_json::to_string(&job).unwrap();
    let vm = app.provider.vm(m["backend_ref"].as_str().unwrap()).unwrap();
    assert!(vm.snapshots.iter().any(|s| s.name == "before-agent"));
    let pushes = app.provider.pushes.lock().unwrap().clone();
    assert_eq!(
        pushes.last().unwrap().1,
        r"C:\Windows\Temp\testlab-agent\agentmanagersetup.msi"
    );
    assert_eq!(pushes.last().unwrap().2, fake_msi().len() as u64);
    let execs = app.provider.execs.lock().unwrap().clone();
    let (_, prog, args) = execs
        .iter()
        .find(|(_, p, _)| p == windows::MSIEXEC)
        .unwrap();
    assert_eq!(prog, windows::MSIEXEC);
    // The real values reach the guest, and only the guest.
    assert!(args.contains(&format!("DEVREGCODE={CODE}")));
    assert!(args.contains(&format!("TENANT={TENANT}")));
    assert!(args.contains(&r"C:\Windows\Temp\testlab-agent\install.log".to_owned()));
    // The profile's group and proxy ride along, each one argument.
    assert!(args.contains(&"GROUP=Lab Group".to_owned()), "{args:?}");
    assert!(
        args.contains(&"PROXY=proxy.example:8080".to_owned()),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.starts_with("ONLYSTARTONBOOT")));
    let log = job_log_text(&app, job.id).await;
    assert!(
        log.contains("DEVREGCODE=<redacted> TENANT=<redacted>"),
        "{log}"
    );
    assert!(log.contains(r#"GROUP="Lab Group""#), "{log}");
    assert!(log.contains("exited with code 0"), "{log}");
    assert_no_secret("install job log", &log);

    let (_, a) = get(&app, &base, BOB).await;
    api_text += &a.to_string();
    assert_eq!(a["state"], "installed");
    assert_eq!(a["version"], "2.18.1.411");
    assert_eq!(a["method"], "automatic");
    assert_eq!(a["profile_name"], "Lab tenant");
    assert!(
        a["service"]
            .as_str()
            .unwrap()
            .contains("cuAgentManager): Running")
    );
    let (_, mm) = get(&app, &format!("/api/machines/{mid}"), ALICE).await;
    assert_eq!(mm["agent_installed"], true);
    assert_eq!(mm["agent_state"], "installed");

    // A second install keeps the existing before-agent snapshot.
    let job = act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded);
    assert!(
        job_log_text(&app, job.id)
            .await
            .contains("Keeping the existing")
    );

    // Check status: service stopped → failed, with a reason.
    guest.service_running.store(false, Ordering::SeqCst);
    let job = act(&app, &format!("{base}/check"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "failed");
    assert!(a["message"].as_str().unwrap().contains("isn't running"));
    guest.service_running.store(true, Ordering::SeqCst);

    // Collect logs: secrets scrubbed in UTF-8 and UTF-16 files; zip downloadable.
    let utf16: Vec<u8> =
        format!("Property(S): WriteParameters = devregcode={CODE};tenant={TENANT};")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
    app.provider
        .guest_files
        .lock()
        .unwrap()
        .insert(r"C:\Windows\Temp\testlab-logs\0001.bin".into(), utf16);
    app.provider.guest_files.lock().unwrap().insert(
        r"C:\Windows\Temp\testlab-logs\0002.bin".into(),
        format!("registered with code {CODE} to {TENANT}").into_bytes(),
    );
    let job = act(&app, &format!("{base}/logs"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &base, ALICE).await;
    let url = a["logs"]["download_url"].as_str().unwrap().to_owned();
    assert!(url.ends_with(&job.id.to_string()));
    let (s, zip_bytes) = send(&app, "GET", &url, ALICE, "text/plain", vec![]).await;
    assert_eq!(s, StatusCode::OK);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes.clone())).unwrap();
    let names: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
    assert!(names.contains(&"MANIFEST.txt".to_owned()), "{names:?}");
    assert!(
        names.contains(&"C/Windows/Temp/testlab-agent/install.log".to_owned()),
        "{names:?}"
    );
    assert!(
        names.contains(&"C/ProgramData/ControlUp/agent.log".to_owned()),
        "{names:?}"
    );
    let mut all = Vec::new();
    for i in 0..z.len() {
        z.by_index(i).unwrap().read_to_end(&mut all).unwrap();
    }
    let utf16_code: Vec<u8> = CODE.encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(!all.windows(CODE.len()).any(|w| w == CODE.as_bytes()));
    assert!(
        !all.windows(utf16_code.len())
            .any(|w| w == utf16_code.as_slice())
    );
    let text = String::from_utf8_lossy(&all).into_owned();
    assert!(
        text.contains("registered with code <redacted> to <redacted>"),
        "{text}"
    );
    assert!(
        text.contains("SKIPPED") && text.contains("locked.log"),
        "{text}"
    );
    assert!(
        job_log_text(&app, job.id)
            .await
            .contains("Replaced 4 secret value(s)")
    );
    // Only the newest zip is kept; bob (can't use it) can't download.
    let (s, _) = send(&app, "GET", &url, BOB, "text/plain", vec![]).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &app,
        "GET",
        &format!("{base}/logs/{}", Uuid::new_v4()),
        ALICE,
        "text/plain",
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Revert to before-agent: the agent is gone in that snapshot.
    let job = act(
        &app,
        &format!("/api/machines/{mid}/snapshots/before-agent/revert"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded);
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "not_installed");
    assert_eq!(a["version"], Value::Null);

    // A failing install: 1603 in plain words; installer output (echoing the command) scrubbed.
    guest.exit_code.store(1603, Ordering::SeqCst);
    guest.installed.store(false, Ordering::SeqCst);
    let job = act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.clone().unwrap();
    assert!(
        err.message.contains("fatal error (exit code 1603)"),
        "{err:?}"
    );
    assert!(err.hint.unwrap().contains("Collect logs"));
    let log = job_log_text(&app, job.id).await;
    assert!(log.contains("Installer errors: failed with"), "{log}");
    assert_no_secret("failed install job log", &log);
    api_text += &serde_json::to_string(&job).unwrap();
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "failed");
    api_text += &a.to_string();
    guest.exit_code.store(0, Ordering::SeqCst);

    // Uninstall: msiexec /x with the product code.
    act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    app.provider.execs.lock().unwrap().clear();
    let job = act(&app, &format!("{base}/uninstall"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let execs = app.provider.execs.lock().unwrap().clone();
    let (_, _, args) = execs
        .iter()
        .find(|(_, p, _)| p == windows::MSIEXEC)
        .unwrap();
    assert_eq!(
        args[..2],
        [
            "/x".to_owned(),
            "{2AE0BDC4-26B3-4352-81EA-F4811B5B9B60}".to_owned()
        ]
    );
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "not_installed");

    // Everything anyone could read: job logs, jobs, audit, API answers, labd's own log.
    for j in db::list_jobs(&app.state.db, None, 500).await.unwrap() {
        assert_no_secret("job", &serde_json::to_string(&j).unwrap());
        assert_no_secret("job log", &job_log_text(&app, j.id).await);
    }
    let audit = db::list_audit(&app.state.db, None, 1000).await.unwrap();
    assert_no_secret("audit log", &serde_json::to_string(&audit).unwrap());
    assert_no_secret("API responses", &api_text);
    let (_, machines) = get(&app, "/api/machines", BOB).await;
    assert_no_secret("machine list", &machines.to_string());
    let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(
        logged.contains("job finished"),
        "the capture works: {logged}"
    );
    assert_no_secret("labd's log", &logged);
}

#[tokio::test]
async fn install_refusals_in_plain_words() {
    let app = test_app().await;
    windows_guest(&app);
    let pid = profile(&app, json!({})).await;
    let (lin, _) = create_windows(&app, ALICE, json!({ "name": "lin", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "take_clean_snapshot": false })).await;
    let (s, v) = post(
        &app,
        &format!(
            "/api/machines/{}/agent/install",
            lin["id"].as_str().unwrap()
        ),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("no agent installer for Linux"),
        "{v}"
    );

    let (win, _) = create_windows(&app, ALICE, windows_vm("w")).await;
    let wid = win["id"].as_str().unwrap();
    act(
        &app,
        &format!("/api/machines/{wid}/stop"),
        ALICE,
        json!({ "force": true }),
    )
    .await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{wid}/agent/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["hint"].as_str().unwrap().contains("Start it"));
    let (s, v) = post(
        &app,
        &format!("/api/machines/{wid}/agent/check"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");

    // Profile without an installer.
    let (_, p2) = post(
        &app,
        "/api/agent-profiles",
        ALICE,
        json!({ "name": "bare", "tenant": "t1t", "code": "c1c",
                "windows": { "method": "automatic", "source": "upload" } }),
    )
    .await;
    act(
        &app,
        &format!("/api/machines/{wid}/start"),
        ALICE,
        json!({}),
    )
    .await;
    let (s, v) = post(
        &app,
        &format!("/api/machines/{wid}/agent/install"),
        ALICE,
        json!({ "profile_id": p2["id"] }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["hint"].as_str().unwrap().contains("upload"), "{v}");
}

#[tokio::test]
async fn create_with_agent_installs_after_the_clean_snapshot() {
    let app = test_app().await;
    let guest = windows_guest(&app);
    let pid = profile(&app, json!({})).await;
    let mut body = windows_vm("auto");
    body["take_clean_snapshot"] = json!(true);
    body["agent_profile_id"] = json!(pid);
    let (m, job) = create_windows(&app, ALICE, body).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        job.steps,
        vec![
            "Copying the image",
            "Starting the machine",
            "Waiting for Windows to finish setting up",
            "Taking the clean snapshot",
            "Copying the installer",
            "Running the installer",
            "Checking the agent service",
        ]
    );
    assert!(guest.installed.load(Ordering::SeqCst));
    assert_eq!(m["agent_state"], "installed");
    let vm = app.provider.vm(m["backend_ref"].as_str().unwrap()).unwrap();
    let names: Vec<_> = vm.snapshots.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["clean"], "clean is the before-agent state");
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        db::snapshot_agent_state(&app.state.db, mid, "clean")
            .await
            .unwrap(),
        Some(AgentState::NotInstalled)
    );
    assert_no_secret("create job log", &job_log_text(&app, job.id).await);

    // Without the clean snapshot it takes before-agent itself.
    let mut body = windows_vm("auto2");
    body["agent_profile_id"] = json!(pid);
    let (m, job) = create_windows(&app, ALICE, body).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(job.steps[3], "Taking the before-agent snapshot");
    let vm = app.provider.vm(m["backend_ref"].as_str().unwrap()).unwrap();
    assert!(vm.snapshots.iter().any(|s| s.name == "before-agent"));

    // A failed agent install doesn't fail the machine.
    guest.exit_code.store(1618, Ordering::SeqCst);
    let mut body = windows_vm("auto3");
    body["agent_profile_id"] = json!(pid);
    let (m, job) = create_windows(&app, ALICE, body).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        job.message.contains("installing the agent failed"),
        "{}",
        job.message
    );
    assert_eq!(m["state"], "running");
    assert_eq!(m["agent_state"], "failed");

    // Off for the OS: refused up front.
    let (s, v) = post(&app, "/api/machines", ALICE, json!({ "name": "l", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "small", "agent_profile_id": pid })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

#[tokio::test]
async fn guided_checklist() {
    let app = test_app().await;
    let pid = profile(
        &app,
        json!({ "linux": { "method": "guided", "steps": [] } }),
    )
    .await;
    get(&app, "/api/me", BOB).await;
    let lnx = json!({ "name": "lnx", "os": "linux", "os_variant": "ubuntu-24.04-server", "size": "medium", "take_clean_snapshot": false, "agent_profile_id": pid });
    let (m, job) = create_windows(&app, ALICE, lnx).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let base = format!("/api/machines/{}/agent", m["id"].as_str().unwrap());
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["method"], "guided");
    assert_eq!(a["steps"], json!([]));

    // No steps written yet.
    let (s, v) = post(
        &app,
        &format!("{base}/guided-complete"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        v["message"],
        "An admin hasn't written the steps for this system yet."
    );

    call(
        &app,
        "PATCH",
        &format!("/api/agent-profiles/{pid}"),
        Some(ALICE),
        Some(json!({ "linux": { "method": "guided", "steps": ["Open **Edge DX**", "Sign in"] } })),
    )
    .await;
    // Members see the steps (not the tenant).
    let (_, list) = get(&app, "/api/agent-profiles", BOB).await;
    assert_eq!(list[0]["methods"]["linux"]["steps"][1], "Sign in");

    let step = |i: u32, done: bool| json!({ "profile_id": pid, "index": i, "done": done });
    let (s, a) = post(&app, &format!("{base}/guided-step"), ALICE, step(0, true)).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["state"], "not_installed");
    assert_eq!(a["steps"][0]["done"], true);
    assert_eq!(a["steps"][0]["done_by"], ALICE);
    // Not shared: bob can't tick.
    let (s, _) = post(&app, &format!("{base}/guided-step"), BOB, step(1, true)).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, a) = post(&app, &format!("{base}/guided-step"), ALICE, step(1, true)).await;
    assert_eq!(a["state"], "installed");
    let (_, a) = post(&app, &format!("{base}/guided-step"), ALICE, step(0, false)).await;
    assert_eq!(a["state"], "not_installed");
    let (s, _) = post(&app, &format!("{base}/guided-step"), ALICE, step(5, true)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, a) = post(
        &app,
        &format!("{base}/guided-complete"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(a["state"], "installed");
    let (_, mm) = get(
        &app,
        &format!("/api/machines/{}", m["id"].as_str().unwrap()),
        ALICE,
    )
    .await;
    assert_eq!(mm["agent_installed"], true);
    // Automatic install isn't offered when the profile uses guided steps.
    let (s, _) = post(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn plaintext_guest_passwords_are_sealed_at_startup() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "old").await;
    let mid = m["id"].as_str().unwrap();
    // A legacy pre-encryption row: plain text, not flagged as sealed.
    sqlx::query(
        "INSERT INTO machine_guest (machine_id, hostname, username, password, created_at)
         VALUES ($1, 'h', 'labuser', 'Plain9Password', '2026-01-01T00:00:00.000000Z')",
    )
    .bind(mid)
    .execute(&app.state.db)
    .await
    .unwrap();
    let sb = &app.state.secrets;
    assert_eq!(
        crate::secrets::seal_plaintext_guest_passwords(&app.state.db, sb)
            .await
            .unwrap(),
        1
    );
    let raw: (String, bool) =
        sqlx::query_as("SELECT password, password_sealed FROM machine_guest WHERE machine_id = $1")
            .bind(mid)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(raw.0.starts_with("v1:") && !raw.0.contains("Plain9Password"));
    assert!(raw.1);
    // Idempotent, and readable through the store and the login endpoint.
    assert_eq!(
        crate::secrets::seal_plaintext_guest_passwords(&app.state.db, sb)
            .await
            .unwrap(),
        0
    );
    let g = store::get_guest(&app.state.db, sb, mid.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g.password, "Plain9Password");
    let (s, v) = get(&app, &format!("/api/machines/{mid}/login"), ALICE).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["password"], "Plain9Password");

    // With another key the password can't be read: plain words, no crash.
    let other = crate::secrets::SecretBox::ephemeral();
    let g = store::get_guest(&app.state.db, &other, mid.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(g.password, "");
}

#[tokio::test]
async fn startup_sealing_encrypts_legacy_unsealed_passwords() {
    let tdb = db::TestDb::create().await.unwrap();
    db::ensure_local_node(&tdb, lab_core::ProviderKind::Libvirt, 0)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (id, login, display_name, role, quota_max_vcpus, quota_max_memory_mib,
                            quota_max_disk_gib, quota_max_running, created_at, last_seen_at)
         VALUES ('u1','a@x','a','admin',1,1,1,1,'2026-01-01T00:00:00.000000Z','2026-01-01T00:00:00.000000Z')",
    )
    .execute(&*tdb)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO machines (id, name, owner_id, os, os_variant, provider, node_id, backend_ref,
                               state, vcpus, memory_mib, disk_gib, agent_installed, agent_state,
                               created_at, state_changed_at)
         VALUES ('m1','w','u1','windows','win11-24h2','libvirt','local','tl-a-w-1','running',
                 2,4096,64,TRUE,'installed','2026-01-01T00:00:00.000000Z','2026-01-01T00:00:00.000000Z')",
    )
    .execute(&*tdb)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO machine_guest (machine_id, hostname, username, password, password_sealed, created_at)
         VALUES ('m1','h','labuser','OldPlain42',FALSE,'2026-01-01T00:00:00.000000Z')",
    )
    .execute(&*tdb)
    .await
    .unwrap();

    let sb = crate::secrets::SecretBox::ephemeral();
    assert_eq!(
        crate::secrets::seal_plaintext_guest_passwords(&tdb, &sb)
            .await
            .unwrap(),
        1
    );
    let state: String = sqlx::query_scalar("SELECT agent_state FROM machines WHERE id = 'm1'")
        .fetch_one(&*tdb)
        .await
        .unwrap();
    assert_eq!(state, "installed");
    let g: (String,) = sqlx::query_as("SELECT password FROM machine_guest WHERE machine_id = 'm1'")
        .fetch_one(&*tdb)
        .await
        .unwrap();
    assert!(g.0.starts_with("v1:"));
    assert_eq!(
        sb.open(&crate::secrets::guest_password_purpose("m1"), &g.0)
            .unwrap(),
        "OldPlain42"
    );
}

#[tokio::test]
async fn download_latest_and_start_on_first_boot() {
    let app = test_app_custom(Arc::new(FakeImages), |c| c.allow_private_downloads = true).await;
    let guest = windows_guest(&app);
    let (site, hits) = download_site().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;
    // A new profile downloads the latest Windows installer by default (no upload needed).
    let (s, v) = post(
        &app,
        "/api/agent-profiles",
        ALICE,
        json!({ "name": "Dl", "tenant": TENANT, "code": CODE,
                "windows": { "method": "automatic", "download_url": format!("{site}/page.msi") } }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["methods"]["windows"]["source"], "download");
    let pid = v["id"].as_str().unwrap().to_owned();

    // A web page instead of an MSI is refused, and nothing is kept.
    let dl = format!("/api/agent-profiles/{pid}/installers/windows/download");
    let (s, v) = post(&app, &dl, ALICE, json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("web page"), "{v}");
    let (s, v) = post(&app, &dl, BOB, json!({})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");

    // "Download latest" (admin): kept with size, sha256, date and where it came from.
    let url = format!("{site}/agentmanagersetup.msi");
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{pid}"),
        ALICE,
        json!({ "windows": { "method": "automatic", "source": "download", "download_url": url } }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = post(&app, &dl, ALICE, json!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let inst = &v["methods"]["windows"]["installer"];
    assert_eq!(inst["file_name"], "agentmanagersetup.msi");
    assert_eq!(inst["size_bytes"], fake_msi().len());
    assert_eq!(inst["source_url"], url.as_str());
    assert_eq!(
        inst["sha256"],
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fake_msi()))
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Install with "start on first boot": ONLYSTARTONBOOT=1, and a stopped service is fine.
    let (m, job) = create_windows(&app, ALICE, windows_vm("base")).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let mid = m["id"].as_str().unwrap().to_owned();
    guest.service_running.store(false, Ordering::SeqCst);
    app.provider.execs.lock().unwrap().clear();
    let install = format!("/api/machines/{mid}/agent/install");
    let job = act(
        &app,
        &install,
        ALICE,
        json!({ "profile_id": pid, "start_on_first_boot": true }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(job.message.contains("next restart"), "{}", job.message);
    // "Check status" later still says it starts on the next restart (not Failed).
    let (_, a) = get(&app, &format!("/api/machines/{mid}/agent"), ALICE).await;
    assert_eq!(a["starts_on_next_boot"], true, "{a}");
    let job = act(
        &app,
        &format!("/api/machines/{mid}/agent/check"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &format!("/api/machines/{mid}/agent"), ALICE).await;
    assert_eq!(a["state"], "installed", "{a}");
    assert_eq!(a["starts_on_next_boot"], true, "{a}");
    assert!(
        a["message"]
            .as_str()
            .unwrap()
            .ends_with("installed. Starts and registers on the next restart."),
        "{a}"
    );
    // The real MSI starts the service anyway: still installed, and the message says when it
    // registers.
    guest.service_running.store(true, Ordering::SeqCst);
    let job = act(
        &app,
        &install,
        ALICE,
        json!({ "profile_id": pid, "start_on_first_boot": true }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        job.message
            .contains("Registers on the next restart (Start on first boot)."),
        "{}",
        job.message
    );
    // The fresh download was reused, not fetched again.
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let execs = app.provider.execs.lock().unwrap().clone();
    let (_, _, args) = execs
        .iter()
        .find(|(_, p, _)| p == windows::MSIEXEC)
        .unwrap();
    assert!(args.contains(&"ONLYSTARTONBOOT=1".to_owned()), "{args:?}");
    let (_, a) = get(&app, &format!("/api/machines/{mid}/agent"), ALICE).await;
    assert_eq!(a["state"], "installed", "{a}");
    assert_eq!(a["starts_on_next_boot"], true, "{a}");
    // A restart through Testlab is that next boot.
    let job = act(
        &app,
        &format!("/api/machines/{mid}/reboot"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &format!("/api/machines/{mid}/agent"), ALICE).await;
    assert_eq!(a["starts_on_next_boot"], false, "{a}");

    // A day-old download is refreshed before the next install.
    let id = Uuid::parse_str(&pid).unwrap();
    let p = crate::agent::require_profile(&app.state.db, id)
        .await
        .unwrap();
    let mut old = p.methods.windows.installer.clone().unwrap();
    old.uploaded_at -= time::Duration::days(2);
    crate::agent::set_installer(
        &app.state.db,
        id,
        &lab_core::OsFamily::Windows,
        old,
        lab_core::InstallerSource::Download,
    )
    .await
    .unwrap();
    guest.service_running.store(true, Ordering::SeqCst);
    let job = act(&app, &install, ALICE, json!({ "profile_id": pid })).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let log = job_log_text(&app, job.id).await;
    assert!(log.contains("Downloading the latest installer"), "{log}");
}

/// A custom msiexec command msiexec can't read makes it show its help dialog and wait
/// (until the 20-minute job timeout). Such commands are refused when saved, and a profile
/// saved before that check fails at once, without running msiexec.
#[tokio::test]
async fn malformed_custom_msiexec_command_fails_fast() {
    let app = test_app().await;
    windows_guest(&app);
    let pid = profile(&app, json!({})).await;
    let bad = r#"msiexec /i "{installer}" /qn /silent TENANT="{tenant}" DEVREGCODE="{code}""#;
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{pid}"),
        ALICE,
        json!({ "windows": { "method": "automatic", "command": bad } }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(
        v["message"],
        "The Windows install command won't work with msiexec: msiexec has no /silent option"
    );
    assert!(v["hint"].as_str().unwrap().contains("help dialog"), "{v}");
    // No quiet switch: the installer's own UI would wait for a click.
    let (s, v) = patch(
        &app,
        &format!("/api/agent-profiles/{pid}"),
        ALICE,
        json!({ "windows": { "method": "automatic", "command": r#"msiexec /i "{installer}" TENANT="{tenant}""# } }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    // A profile stored before the check, with such a command.
    let id: Uuid = pid.parse().unwrap();
    let mut p = crate::agent::get_profile(&app.state.db, id)
        .await
        .unwrap()
        .unwrap();
    p.methods.windows.command = bad.to_owned();
    crate::agent::update_profile(&app.state.db, &p)
        .await
        .unwrap();

    let (m, _) = create_windows(&app, ALICE, windows_vm("w")).await;
    let mid = m["id"].as_str().unwrap();
    app.provider.execs.lock().unwrap().clear();
    let job = act(
        &app,
        &format!("/api/machines/{mid}/agent/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    let err = job.error.as_ref().unwrap();
    assert!(
        err.message.contains(
            "Windows install command won't work with msiexec: msiexec has no /silent option"
        ),
        "{err:?}"
    );
    let ran_msiexec = app
        .provider
        .execs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, prog, _)| prog == windows::MSIEXEC);
    assert!(
        !ran_msiexec,
        "msiexec must not run with a command it can't read"
    );
    let (_, m) = get(&app, &format!("/api/machines/{mid}"), ALICE).await;
    assert_eq!(m["agent_state"], "failed");
}

/// A valid custom command without a log gets one, so a stuck msiexec is noticed.
#[tokio::test]
async fn custom_msiexec_command_gets_a_log_for_the_watchdog() {
    let app = test_app().await;
    windows_guest(&app);
    let pid = profile(
        &app,
        json!({ "windows": { "method": "automatic", "source": "upload", "command": r#"msiexec /i "{installer}" /quiet TENANT="{tenant}" DEVREGCODE="{code}""# } }),
    )
    .await;
    let (m, _) = create_windows(&app, ALICE, windows_vm("w")).await;
    let mid = m["id"].as_str().unwrap();
    app.provider.execs.lock().unwrap().clear();
    let job = act(
        &app,
        &format!("/api/machines/{mid}/agent/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let execs = app.provider.execs.lock().unwrap().clone();
    let (_, _, args) = execs
        .iter()
        .find(|(_, prog, _)| prog == windows::MSIEXEC)
        .expect("msiexec ran");
    let n = args.len();
    assert_eq!(&args[n - 2..], ["/l*v", windows::INSTALL_LOG], "{args:?}");
}

/// Bytes that pass for a macOS `.pkg` (`xar!` magic header).
fn fake_pkg() -> Vec<u8> {
    let mut v = b"xar!\0\x1c".to_vec();
    v.extend_from_slice(b"FAKE-MACOS-PKG-BYTES");
    v
}

#[derive(Clone, Debug)]
struct PushedFile {
    path: String,
    bytes: Vec<u8>,
    mode: Option<u32>,
}

/// A fake Tart provider wrapping [`FakeProvider`] that rejects live snapshots (like Tart on
/// a running macOS VM) and records pushed file contents + host permissions for assertions.
struct TartFakeProvider {
    inner: Arc<FakeProvider>,
    pushed_files: Mutex<Vec<PushedFile>>,
}

impl TartFakeProvider {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeProvider::with_kind(lab_core::ProviderKind::Tart)),
            pushed_files: Mutex::default(),
        }
    }
}

#[async_trait::async_trait]
impl lab_core::Provider for TartFakeProvider {
    fn kind(&self) -> lab_core::ProviderKind {
        self.inner.kind()
    }
    async fn list(&self) -> lab_core::LabResult<Vec<lab_core::DiscoveredMachine>> {
        self.inner.list().await
    }
    async fn state(&self, backend_ref: &str) -> lab_core::LabResult<lab_core::MachineState> {
        self.inner.state(backend_ref).await
    }
    async fn create(&self, spec: &lab_core::CreateSpec) -> lab_core::LabResult<String> {
        self.inner.create(spec).await
    }
    async fn start(&self, backend_ref: &str) -> lab_core::LabResult<()> {
        self.inner.start(backend_ref).await
    }
    async fn stop(&self, backend_ref: &str, force: bool) -> lab_core::LabResult<()> {
        self.inner.stop(backend_ref, force).await
    }
    async fn reboot(&self, backend_ref: &str) -> lab_core::LabResult<()> {
        self.inner.reboot(backend_ref).await
    }
    async fn delete(&self, backend_ref: &str) -> lab_core::LabResult<()> {
        self.inner.delete(backend_ref).await
    }
    async fn snapshots(&self, _backend_ref: &str) -> lab_core::LabResult<Vec<lab_core::Snapshot>> {
        Ok(vec![])
    }
    async fn snapshot(
        &self,
        _backend_ref: &str,
        _name: &str,
        _description: &str,
    ) -> lab_core::LabResult<()> {
        Err(lab_core::LabError::unsupported(
            "Live snapshots while macOS is running",
        ))
    }
    async fn revert(&self, backend_ref: &str, name: &str) -> lab_core::LabResult<()> {
        self.inner.revert(backend_ref, name).await
    }
    async fn delete_snapshot(&self, backend_ref: &str, name: &str) -> lab_core::LabResult<()> {
        self.inner.delete_snapshot(backend_ref, name).await
    }
    async fn consoles(
        &self,
        backend_ref: &str,
    ) -> lab_core::LabResult<Vec<lab_core::ConsoleEndpoint>> {
        self.inner.consoles(backend_ref).await
    }
    async fn ip_address(&self, backend_ref: &str) -> lab_core::LabResult<Option<String>> {
        self.inner.ip_address(backend_ref).await
    }
    async fn exec(
        &self,
        backend_ref: &str,
        program: &str,
        args: &[String],
        timeout: Option<std::time::Duration>,
    ) -> lab_core::LabResult<ExecOutput> {
        self.inner.exec(backend_ref, program, args, timeout).await
    }
    async fn push_file(
        &self,
        backend_ref: &str,
        local: &std::path::Path,
        guest_path: &str,
    ) -> lab_core::LabResult<u64> {
        let bytes = std::fs::read(local).expect("read pushed file");
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(
                std::fs::metadata(local)
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
            )
        };
        #[cfg(not(unix))]
        let mode = None;
        self.pushed_files.lock().unwrap().push(PushedFile {
            path: guest_path.to_owned(),
            bytes,
            mode,
        });
        self.inner.push_file(backend_ref, local, guest_path).await
    }
    async fn pull_file(
        &self,
        backend_ref: &str,
        guest_path: &str,
        local: &std::path::Path,
    ) -> lab_core::LabResult<u64> {
        self.inner.pull_file(backend_ref, guest_path, local).await
    }
}

struct TartApp {
    state: crate::state::AppState,
    router: axum::Router,
    tart: Arc<TartFakeProvider>,
    _dir: tempfile::TempDir,
    _test_db: crate::db::TestDb,
}

impl TartApp {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let test_db = crate::db::TestDb::create().await.expect("create test db");
        let config = crate::config::Config {
            data_dir: dir.path().to_owned(),
            database_url: test_db.url.clone(),
            ..crate::config::Config::default()
        };
        let db = test_db.pool.clone();
        crate::db::ensure_local_node(
            &db,
            lab_core::ProviderKind::Libvirt,
            config.memory_reserve_mib,
        )
        .await
        .expect("seed local node");
        crate::db::ensure_static_node(
            &db,
            "mac-node",
            "MacBook Pro",
            lab_core::ProviderKind::Tart,
            "0000000000000000000000000000000000000000000000000000000000000000",
            Some(2),
            config.memory_reserve_mib,
        )
        .await
        .expect("seed mac-node");
        let provider = Arc::new(FakeProvider::new());
        let tart = Arc::new(TartFakeProvider::new());
        let nodes = Arc::new(crate::providers::NodeRegistry::new());
        nodes.register(Arc::new(crate::providers::NodeHandle::local(
            "local",
            "Local",
            provider,
            config.memory_reserve_mib,
        )));
        nodes.register(Arc::new(crate::providers::NodeHandle::local(
            "mac-node",
            "MacBook Pro",
            tart.clone(),
            config.memory_reserve_mib,
        )));
        let probe = Arc::new(crate::capacity::FixedProbe::new(
            crate::test_support::roomy_host(),
        ));
        let state = crate::state::AppState::new(crate::state::Deps {
            config,
            db,
            nodes,
            auth: Arc::new(crate::test_support::HeaderIdentity),
            probe,
            images: Arc::new(crate::images::FakeImages),
            secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
        });
        crate::lifecycle::init(&state)
            .await
            .expect("lifecycle settings");
        let router = crate::app(state.clone());
        Self {
            state,
            router,
            tart,
            _dir: dir,
            _test_db: test_db,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        user: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(TEST_USER_HEADER, user)
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 10 << 20)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    async fn json(&self, method: &str, uri: &str, user: &str, body: Value) -> (StatusCode, Value) {
        let (s, b) = self
            .send(
                method,
                uri,
                user,
                "application/json",
                serde_json::to_vec(&body).unwrap(),
            )
            .await;
        let v = serde_json::from_slice(&b).unwrap_or_else(|_| json!(String::from_utf8_lossy(&b)));
        (s, v)
    }

    async fn get(&self, uri: &str, user: &str) -> (StatusCode, Value) {
        let (s, b) = self
            .send("GET", uri, user, "application/json", vec![])
            .await;
        let v = serde_json::from_slice(&b).unwrap_or_else(|_| json!(String::from_utf8_lossy(&b)));
        (s, v)
    }

    async fn act(&self, uri: &str, user: &str, body: Value) -> lab_core::Job {
        let (s, v) = self.json("POST", uri, user, body).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{uri}: {v}");
        let jid: Uuid = v["id"].as_str().unwrap().parse().unwrap();
        for _ in 0..200 {
            let j = db::get_job(&self.state.db, jid).await.unwrap().unwrap();
            if matches!(
                j.state,
                JobState::Succeeded | JobState::Failed | JobState::Cancelled
            ) {
                return j;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("job {jid} didn't finish");
    }

    async fn job_log_text(&self, job: Uuid) -> String {
        db::job_log(&self.state.db, job, 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|l| l.message)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

struct MacGuest {
    installed: AtomicBool,
    running: AtomicBool,
    exit_code: AtomicI32,
    secured_config: AtomicBool,
    cleaned_stage: AtomicBool,
    forgotten_pkgs: Mutex<Vec<String>>,
}

fn macos_guest(tart: &TartFakeProvider) -> Arc<MacGuest> {
    let g = Arc::new(MacGuest {
        installed: AtomicBool::new(false),
        running: AtomicBool::new(true),
        exit_code: AtomicI32::new(0),
        secured_config: AtomicBool::new(false),
        cleaned_stage: AtomicBool::new(false),
        forgotten_pkgs: Mutex::default(),
    });
    let g2 = g.clone();
    *tart.inner.exec_handler.lock().unwrap() = Some(Arc::new(move |program, args| {
        let (script, sargs) = crate::agent::macos::script_of(program, args)?;
        let ok = |stdout: String| {
            Some(ExecOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        };
        if script.starts_with(crate::agent::macos::PREPARE_MARKER) {
            return ok("ok\n".into());
        }
        if script.starts_with(crate::agent::macos::SECURE_CONFIG_MARKER) {
            g2.secured_config.store(true, Ordering::SeqCst);
            return ok("ok\n".into());
        }
        if script.starts_with(crate::agent::macos::CLEANUP_CONFIG_MARKER) {
            return ok("ok\n".into());
        }
        if script.starts_with(crate::agent::macos::RUN_MARKER) {
            let code = g2.exit_code.load(Ordering::SeqCst);
            if code == 0 {
                g2.installed.store(true, Ordering::SeqCst);
            }
            return Some(ExecOutput {
                exit_code: code,
                stdout: format!(
                    "installer: Package name is ControlUp Agent Manager (tenant={TENANT} code={CODE})\n"
                ),
                stderr: if code == 0 {
                    String::new()
                } else {
                    format!("installer failed for tenant={TENANT} code={CODE}\n")
                },
            });
        }
        if script.starts_with(crate::agent::macos::STATUS_MARKER) {
            if g2.installed.load(Ordering::SeqCst) {
                let st = if g2.running.load(Ordering::SeqCst) {
                    "Running"
                } else {
                    "Stopped"
                };
                return ok(format!(
                    "os\tmacOS 26.0\n\
                     pkg\tcom.controlup.agentmanager\t2.18.1.411\n\
                     pkg\tcom.controlup.edgedx.agent\t2.19.0.100\n\
                     daemon\tcom.controlup.agentmanager\t{st}\t/Library/LaunchDaemons/com.controlup.agentmanager.plist\n\
                     daemon\tcom.controlup.edgedx.agent\t{st}\t/Library/LaunchDaemons/com.controlup.edgedx.agent.plist\n\
                     path\t/Library/Application Support/ControlUp\n\
                     end\n"
                ));
            }
            return ok("os\tmacOS 26.0\nend\n".into());
        }
        if script.starts_with(crate::agent::macos::STAGE_MARKER) {
            return ok(
                "staged\t/var/tmp/testlab-agent/install-output.log\t/var/tmp/testlab-logs/0001.bin\t42\t42\t0\t\n\
                 staged\t/Library/Application Support/ControlUp/agent.log\t/var/tmp/testlab-logs/0002.bin\t64\t64\t0\t\n\
                 end\n"
                    .into(),
            );
        }
        if script.starts_with(crate::agent::macos::CLEANUP_MARKER) {
            g2.cleaned_stage.store(true, Ordering::SeqCst);
            return ok("ok\n".into());
        }
        if script.starts_with(crate::agent::macos::UNINSTALL_MARKER) {
            *g2.forgotten_pkgs.lock().unwrap() = sargs.to_vec();
            g2.installed.store(false, Ordering::SeqCst);
            return ok("Uninstalled ControlUp agent on macOS\n".into());
        }
        ok("ok\n".into())
    }));
    g
}

#[tokio::test]
async fn macos_pkg_install_status_logs_uninstall_and_no_secret_leaks() {
    let app = TartApp::new().await;
    let guest = macos_guest(&app.tart);

    // First user becomes admin.
    let (s, _) = app.get("/api/me", ALICE).await;
    assert_eq!(s, StatusCode::OK);

    // Create a profile with macOS set to automatic + upload (default command is auto-filled).
    let (s, p) = app
        .json(
            "POST",
            "/api/agent-profiles",
            ALICE,
            json!({
                "name": "Mac Lab",
                "tenant": TENANT,
                "code": CODE,
                "group": "Mac Group",
                "mac_os": { "method": "automatic", "source": "upload" }
            }),
        )
        .await;
    assert_eq!(s, StatusCode::CREATED, "{p}");
    let pid = p["id"].as_str().unwrap().to_owned();
    assert_eq!(
        p["methods"]["mac_os"]["command"],
        crate::agent::MACOS_DEFAULT_COMMAND
    );

    // Non-xar file is rejected; valid xar! .pkg is accepted.
    let (s, _) = app
        .send(
            "PUT",
            &format!(
                "/api/agent-profiles/{pid}/installers/mac_os?file_name=ControlUp-Agent-Manager.pkg"
            ),
            ALICE,
            "application/octet-stream",
            b"not-a-pkg".to_vec(),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, _) = app
        .send(
            "PUT",
            &format!(
                "/api/agent-profiles/{pid}/installers/mac_os?file_name=ControlUp-Agent-Manager.pkg"
            ),
            ALICE,
            "application/octet-stream",
            fake_pkg(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    // Seed a running macOS VM on the Tart provider owned by Alice.
    let (alice, _) = db::upsert_user(&app.state.db, ALICE, "alice")
        .await
        .unwrap();
    let backend_ref = "tl-alice-mac-1";
    let res = lab_core::Resources {
        vcpus: 4,
        memory_mib: 8192,
        disk_gib: 50,
    };
    app.tart
        .inner
        .add_ours(backend_ref, lab_core::MachineState::Running, res.clone());
    let mid = Uuid::new_v4();
    let now = db::now();
    db::insert_machine_on_node(
        &app.state.db,
        &lab_core::Machine {
            id: mid,
            name: "mac-tahoe".to_owned(),
            owner_id: alice.id,
            owner_login: alice.login.clone(),
            os: lab_core::OsFamily::MacOs,
            os_variant: "macos-26".to_owned(),
            provider: lab_core::ProviderKind::Tart,
            backend_ref: backend_ref.to_owned(),
            state: lab_core::MachineState::Running,
            resources: res,
            agent_profile_id: None,
            agent_installed: false,
            agent_state: AgentState::NotInstalled,
            agent_version: None,
            ip_address: Some("192.168.64.5".to_owned()),
            notes: String::new(),
            shared: false,
            imported: false,
            created_at: now,
            expires_at: None,
            state_changed_at: now,
            keep_running: false,
            last_activity_at: None,
            idle_stop_at: None,
            idle_stopped_hours: None,
            disk_used_gib: None,
            archive: None,
            network_condition: lab_core::NetworkCondition::default(),
            network_error: None,
            stats: None,
            active_consoles: Vec::new(),
            forked_from_machine_id: None,
            forked_from_machine_name: None,
            forked_from_snapshot: None,
        },
        "mac-node",
    )
    .await
    .unwrap();

    let base = format!("/api/machines/{mid}/agent");
    let mut api_text = String::new();

    // Start on first boot is refused on macOS.
    let (s, v) = app
        .json(
            "POST",
            &format!("{base}/install"),
            ALICE,
            json!({ "profile_id": pid, "start_on_first_boot": true }),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("Windows"));

    // Install succeeds even though live snapshot() returns Unsupported.
    let job = app
        .act(
            &format!("{base}/install"),
            ALICE,
            json!({ "profile_id": pid }),
        )
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let log = app.job_log_text(job.id).await;
    assert!(
        log.contains("Skipping \"before-agent\" snapshot"),
        "live snapshot should be skipped cleanly: {log}"
    );
    assert_no_secret("macos install job log", &log);
    api_text += &serde_json::to_string(&job).unwrap();

    // Verify pushed files: .pkg and 0600 /tmp/ControlUpEdgeDX.json with exact JSON payload.
    let pushed = app.tart.pushed_files.lock().unwrap().clone();
    assert!(
        pushed
            .iter()
            .any(|f| f.path == "/var/tmp/testlab-agent/ControlUp-Agent-Manager.pkg"),
        "{pushed:?}"
    );
    let cfg = pushed
        .iter()
        .find(|f| f.path == crate::agent::macos::CONFIG_JSON_PATH)
        .expect("ControlUpEdgeDX.json pushed");
    #[cfg(unix)]
    assert_eq!(cfg.mode, Some(0o600));
    let cfg_val: Value = serde_json::from_slice(&cfg.bytes).unwrap();
    assert_eq!(
        cfg_val,
        json!({
            "Tenant": TENANT,
            "Device Registration Code": CODE,
            "Device Group": "Mac Group"
        })
    );
    assert!(guest.secured_config.load(Ordering::SeqCst));

    // Secrets must NEVER appear in any guest exec program or argv.
    for (_, prog, args) in app.tart.inner.execs.lock().unwrap().iter() {
        assert_no_secret("macos exec program", prog);
        for a in args {
            assert_no_secret("macos exec arg", a);
        }
    }

    // Machine agent state is installed with version and launchd daemons.
    let (s, a) = app.get(&base, ALICE).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    assert_eq!(a["state"], "installed");
    assert_eq!(a["version"], "2.19.0.100");
    assert!(
        a["service"]
            .as_str()
            .unwrap()
            .contains("ControlUp Edge DX Agent (com.controlup.edgedx.agent): Running")
    );
    api_text += &a.to_string();

    // Check status: daemon stopped -> failed; daemon running -> installed.
    guest.running.store(false, Ordering::SeqCst);
    let job = app.act(&format!("{base}/check"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = app.get(&base, ALICE).await;
    assert_eq!(a["state"], "failed");
    assert!(!a["message"].as_str().unwrap().contains("first boot"));
    api_text += &a.to_string();

    guest.running.store(true, Ordering::SeqCst);
    let job = app.act(&format!("{base}/check"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = app.get(&base, ALICE).await;
    assert_eq!(a["state"], "installed");

    // Collect logs: stages BSD paths, scrubs secrets in zip, cleans up staging dir.
    app.tart.inner.guest_files.lock().unwrap().insert(
        "/var/tmp/testlab-logs/0001.bin".to_owned(),
        format!("install output tenant={TENANT} code={CODE}\n").into_bytes(),
    );
    app.tart.inner.guest_files.lock().unwrap().insert(
        "/var/tmp/testlab-logs/0002.bin".to_owned(),
        format!("agent log tenant={TENANT} code={CODE}\n").into_bytes(),
    );
    let job = app.act(&format!("{base}/logs"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(guest.cleaned_stage.load(Ordering::SeqCst));
    let (s, zip_bytes) = app
        .send(
            "GET",
            &format!("{base}/logs/{}", job.id),
            ALICE,
            "application/octet-stream",
            vec![],
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let mut names = Vec::new();
    let mut manifest = String::new();
    for idx in 0..z.len() {
        let mut f = z.by_index(idx).unwrap();
        let name = f.name().unwrap().into_owned();
        let mut content = String::new();
        f.read_to_string(&mut content).unwrap();
        assert_no_secret(&name, &content);
        if name == "MANIFEST.txt" {
            manifest = content;
        }
        names.push(name);
    }
    assert!(
        manifest.contains("Package: com.controlup.edgedx.agent"),
        "{manifest}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("install-output.log")),
        "{names:?}"
    );
    assert!(names.iter().any(|n| n.ends_with("agent.log")), "{names:?}");

    // Failed install reports failed state and scrubs output/errors.
    guest.exit_code.store(1, Ordering::SeqCst);
    let job = app
        .act(
            &format!("{base}/install"),
            ALICE,
            json!({ "profile_id": pid }),
        )
        .await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    let log = app.job_log_text(job.id).await;
    assert_no_secret("failed macos install log", &log);
    guest.exit_code.store(0, Ordering::SeqCst);

    // Uninstall: forgets Agent Manager first, then Edge DX agent; status becomes not_installed.
    let job = app
        .act(&format!("{base}/uninstall"), ALICE, json!({}))
        .await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(
        *guest.forgotten_pkgs.lock().unwrap(),
        vec!["com.controlup.agentmanager", "com.controlup.edgedx.agent"]
    );
    let (_, a) = app.get(&base, ALICE).await;
    assert_eq!(a["state"], "not_installed");
    api_text += &a.to_string();

    // Sweep every job, job log, audit record, and API payload for leaked secrets.
    for j in db::list_jobs(&app.state.db, None, 500).await.unwrap() {
        assert_no_secret("macos job", &serde_json::to_string(&j).unwrap());
        assert_no_secret("macos job log", &app.job_log_text(j.id).await);
    }
    let audit = db::list_audit(&app.state.db, None, 1000).await.unwrap();
    assert_no_secret("macos audit log", &serde_json::to_string(&audit).unwrap());
    assert_no_secret("macos API responses", &api_text);
}

#[tokio::test]
async fn macos_check_create_choice_allows_download_source_without_cached_pkg() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let (s, p_dl) = post(
        &app,
        "/api/agent-profiles",
        ALICE,
        json!({
            "name": "Mac Download",
            "tenant": TENANT,
            "code": CODE,
            "mac_os": { "method": "automatic", "source": "download" }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{p_dl}");
    let dl_id: Uuid = p_dl["id"].as_str().unwrap().parse().unwrap();
    crate::services::agent::check_create_choice(&app.state, &lab_core::OsFamily::MacOs, dl_id)
        .await
        .expect("macOS automatic + download should be accepted without pre-cached .pkg");

    let (s, p_up) = post(
        &app,
        "/api/agent-profiles",
        ALICE,
        json!({
            "name": "Mac Upload Bare",
            "tenant": TENANT,
            "code": CODE,
            "mac_os": { "method": "automatic", "source": "upload" }
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{p_up}");
    let up_id: Uuid = p_up["id"].as_str().unwrap().parse().unwrap();
    let err =
        crate::services::agent::check_create_choice(&app.state, &lab_core::OsFamily::MacOs, up_id)
            .await
            .unwrap_err();
    assert!(
        err.to_string().contains("no macOS installer uploaded yet"),
        "{err}"
    );
}
