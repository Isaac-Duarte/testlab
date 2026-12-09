//! WP-12: the ControlUp agent on Linux machines, with a scripted fake Ubuntu guest
//! ([`crate::fake::FakeLinuxAgent`]): install with ControlUp's install script (and the
//! profile's group and proxy as options), check status, collect logs (files + journal),
//! uninstall (the script's files, or a package), command checks, and a grep of everything
//! anyone can read for the tenant and code.

use std::io::Read;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use lab_core::JobState;
use serde_json::{Value, json};
use uuid::Uuid;

use super::agent::{CODE, TENANT, assert_no_secret, capture_all_logs, job_log_text, patch, send};
use super::*;
use crate::agent::linux;
use crate::fake::FakeLinuxAgent;

/// The install script as ControlUp serves it starts like this.
fn fake_script() -> Vec<u8> {
    b"#!/bin/sh\n# ControlUp Edge DX Linux Agent Installer\nexit 0\n".to_vec()
}

/// Admin ALICE makes a profile whose Linux method is automatic with an uploaded script.
async fn linux_profile(app: &TestApp, extra: Value) -> String {
    get(app, "/api/me", ALICE).await;
    let mut body = json!({ "name": "Linux tenant", "tenant": TENANT, "code": CODE,
        "linux": { "method": "automatic", "source": "upload" } });
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    let (s, v) = post(app, "/api/agent-profiles", ALICE, body).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["methods"]["linux"]["command"], linux::DEFAULT_COMMAND);
    let id = v["id"].as_str().unwrap().to_owned();
    let (s, b) = send(
        app,
        "PUT",
        &format!("/api/agent-profiles/{id}/installers/linux?file_name=sip-install-v2.sh"),
        ALICE,
        "application/octet-stream",
        fake_script(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    id
}

#[tokio::test]
async fn linux_install_check_logs_uninstall_never_leak_the_secrets() {
    let captured = capture_all_logs();
    let app = test_app().await;
    let guest = FakeLinuxAgent::attach(&app.provider);
    let pid = linux_profile(
        &app,
        json!({ "group": "Lab Group", "proxy": "proxy.example:3128", "proxy_test_ip": "192.0.2.10" }),
    )
    .await;
    let m = create_ready(&app, ALICE, "ubu").await;
    let mid = m["id"].as_str().unwrap().to_owned();
    let vm = m["backend_ref"].as_str().unwrap().to_owned();
    let base = format!("/api/machines/{mid}/agent");
    let mut api_text = String::new();

    // Start on first boot is a Windows thing.
    let (s, v) = post(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid, "start_on_first_boot": true }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["message"].as_str().unwrap().contains("Windows"), "{v}");

    // Install: before-agent snapshot, copy the script in, run it with the options.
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
    let fake_vm = app.provider.vm(&vm).unwrap();
    assert!(fake_vm.snapshots.iter().any(|s| s.name == "before-agent"));
    let pushes = app.provider.pushes.lock().unwrap().clone();
    assert_eq!(
        pushes.last().unwrap().1,
        "/var/tmp/testlab-agent/sip-install-v2.sh"
    );
    let runs = guest.runs.lock().unwrap().clone();
    let (rvm, prog, args) = runs.last().unwrap();
    assert_eq!(rvm, &vm);
    assert_eq!(prog, "/bin/sh");
    // The real values reach the guest as separate arguments, and only the guest.
    assert_eq!(
        args,
        &[
            "/var/tmp/testlab-agent/sip-install-v2.sh",
            "-t",
            TENANT,
            "-d",
            CODE,
            "-g",
            "Lab Group",
            "-p",
            "proxy.example:3128",
            "-x",
            "192.0.2.10"
        ]
    );
    let log = job_log_text(&app, job.id).await;
    assert!(
        log.contains(
            "-t <redacted> -d <redacted> -g \"Lab Group\" -p proxy.example:3128 -x 192.0.2.10"
        ),
        "{log}"
    );
    assert!(log.contains("exited with code 0"), "{log}");
    assert!(
        log.contains("Installer output: ControlUp Edge DX Agent Install Script"),
        "colour codes are dropped: {log}"
    );
    assert!(!log.contains('\u{1b}'));
    assert_no_secret("install job log", &log);

    let (_, a) = get(&app, &base, ALICE).await;
    api_text += &a.to_string();
    assert_eq!(a["state"], "installed", "{a}");
    assert_eq!(a["method"], "automatic");
    assert_eq!(a["version"], Value::Null);
    assert_eq!(
        a["service"],
        "ControlUp Edge DX Service (avaceesip.service): Running"
    );
    assert_eq!(
        a["message"],
        "ControlUp Edge DX agent is installed and its service is running."
    );

    // Check status: the service failed.
    guest.running.store(false, Ordering::SeqCst);
    let job = act(&app, &format!("{base}/check"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "failed");
    assert!(
        a["message"]
            .as_str()
            .unwrap()
            .contains("isn't running (ControlUp Edge DX Service (avaceesip.service): Failed)"),
        "{a}"
    );
    guest.running.store(true, Ordering::SeqCst);
    act(&app, &format!("{base}/check"), ALICE, json!({})).await;

    // Collect logs: install output, the agent's log, the service's journal; scrubbed.
    {
        let mut files = app.provider.guest_files.lock().unwrap();
        files.insert(
            format!("{}/0001.bin", linux::STAGE_DIR),
            format!("+ Registering agent settings: -t {TENANT} -d {CODE}\n").into_bytes(),
        );
        files.insert(
            format!("{}/0002.bin", linux::STAGE_DIR),
            format!("sipagent tenant={TENANT} devregcode={CODE}\n").into_bytes(),
        );
        files.insert(
            format!("{}/0003.bin", linux::STAGE_DIR),
            b"Dec 08 10:00:00 ubu systemd[1]: Started avaceesip.service\n".to_vec(),
        );
    }
    let job = act(&app, &format!("{base}/logs"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let (_, a) = get(&app, &base, ALICE).await;
    let url = a["logs"]["download_url"].as_str().unwrap().to_owned();
    let (s, zip_bytes) = send(&app, "GET", &url, ALICE, "text/plain", vec![]).await;
    assert_eq!(s, StatusCode::OK);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let names: Vec<String> = z.file_names().map(|n| n.unwrap().into_owned()).collect();
    for want in [
        "MANIFEST.txt",
        "var/tmp/testlab-agent/install-output.log",
        "var/log/avacee/sipagent.log",
        "var/tmp/testlab-agent/journal/avaceesip.service.txt",
    ] {
        assert!(names.contains(&want.to_owned()), "{want} in {names:?}");
    }
    let mut all = Vec::new();
    for i in 0..z.len() {
        z.by_index(i).unwrap().read_to_end(&mut all).unwrap();
    }
    let text = String::from_utf8_lossy(&all).into_owned();
    assert_no_secret("logs zip", &text);
    assert!(
        text.contains("tenant=<redacted> devregcode=<redacted>"),
        "{text}"
    );
    assert!(text.contains("Started avaceesip.service"), "{text}");
    assert!(
        text.contains("Services: ControlUp Edge DX Service (avaceesip.service): Running"),
        "{text}"
    );
    assert!(
        text.contains("/var/log/avacee/sipagent.log  (99999999 bytes, last "),
        "big files are tails: {text}"
    );
    // The stage folder in the guest is cleaned up afterwards.
    let execs = app.provider.execs.lock().unwrap().clone();
    assert!(execs.iter().any(|(_, p, a)| {
        p == linux::SH
            && a.get(1)
                .is_some_and(|s| s.starts_with(linux::CLEANUP_MARKER))
    }));

    // Uninstall: the install script's files and unit (no package).
    let job = act(&app, &format!("{base}/uninstall"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    let log = job_log_text(&app, job.id).await;
    assert!(
        log.contains("Found the agent installed by the install script"),
        "{log}"
    );
    assert!(guest.removed.lock().unwrap().is_empty(), "no package");
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "not_installed");
    assert!(!guest.has(&vm));
    // Again: nothing to do.
    let job = act(&app, &format!("{base}/uninstall"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded);
    assert!(
        job_log_text(&app, job.id)
            .await
            .contains("nothing to uninstall")
    );

    // A failed install: the script couldn't download the agent (exit 2).
    guest.install_exit.store(2, Ordering::SeqCst);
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
        err.message
            .contains("couldn't download the agent from ControlUp (exit code 2)"),
        "{err:?}"
    );
    assert!(err.hint.as_deref().unwrap().contains("internet"), "{err:?}");
    let log = job_log_text(&app, job.id).await;
    assert!(log.contains("Keeping the existing"), "{log}");
    assert_no_secret("failed install job log", &log);
    api_text += &serde_json::to_string(&job).unwrap();
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["state"], "failed");
    api_text += &a.to_string();
    guest.install_exit.store(0, Ordering::SeqCst);

    // Installed as a package: uninstall purges it with the package manager.
    guest.as_package.store(true, Ordering::SeqCst);
    act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    let (_, a) = get(&app, &base, ALICE).await;
    assert_eq!(a["version"], "1.2.3-1", "{a}");
    let job = act(&app, &format!("{base}/uninstall"), ALICE, json!({})).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!(*guest.removed.lock().unwrap(), ["controlup-agent"]);

    // Everything anyone could read: job logs, jobs, audit, API answers, labd's own log.
    for j in db::list_jobs(&app.state.db, None, 500).await.unwrap() {
        assert_no_secret("job", &serde_json::to_string(&j).unwrap());
        assert_no_secret("job log", &job_log_text(&app, j.id).await);
    }
    let audit = db::list_audit(&app.state.db, None, 1000).await.unwrap();
    assert_no_secret("audit log", &serde_json::to_string(&audit).unwrap());
    assert_no_secret("API responses", &api_text);
    let logged = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert_no_secret("labd's log", &logged);
}

#[tokio::test]
async fn linux_commands_are_checked_on_save_and_before_install() {
    let app = test_app().await;
    let guest = FakeLinuxAgent::attach(&app.provider);
    let pid = linux_profile(&app, json!({})).await;
    let uri = format!("/api/agent-profiles/{pid}");
    let refused = [
        (
            r#"/bin/sh "{installer}" -t "{tenant}""#,
            "registration code",
        ),
        (
            r#"/bin/sh "{installer}" -t "{tenant}" -d "{code}" --quiet"#,
            "no --quiet option",
        ),
        (
            r#"dpkg -i "{installer}" && systemctl start x"#,
            "without a shell",
        ),
        (
            r#"/bin/sh "{installer}" -t "{tenant}" -d "{code}" -x 192.0.2.1"#,
            "needs -p",
        ),
    ];
    for (cmd, why) in refused {
        let (s, v) = patch(
            &app,
            &uri,
            ALICE,
            json!({ "linux": { "method": "automatic", "command": cmd } }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{cmd}: {v}");
        let msg = v["message"].as_str().unwrap();
        assert!(
            msg.starts_with("The Linux install command won't work") && msg.contains(why),
            "{cmd}: {v}"
        );
        assert!(v["hint"].as_str().unwrap().contains(linux::DEFAULT_COMMAND));
    }

    // A profile saved before the check: refused before anything runs in the machine.
    let mut p = crate::agent::require_profile(&app.state.db, pid.parse::<Uuid>().unwrap())
        .await
        .unwrap();
    p.methods.linux.command = r#"/bin/sh "{installer}" -t "{tenant}""#.into();
    crate::agent::update_profile(&app.state.db, &p)
        .await
        .unwrap();
    let m = create_ready(&app, ALICE, "old").await;
    let base = format!("/api/machines/{}/agent", m["id"].as_str().unwrap());
    let job = act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed);
    let err = job.error.unwrap();
    assert!(err.message.contains("registration code"), "{err:?}");
    assert!(guest.runs.lock().unwrap().is_empty(), "nothing ran");

    // A .deb with a custom command: run as given, no script options added; a failure is
    // reported as the command's, not the script's.
    let (s, v) = patch(
        &app,
        &uri,
        ALICE,
        json!({ "linux": { "method": "automatic", "command": "apt-get install -y {installer}" } }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, b) = send(
        &app,
        "PUT",
        &format!(
            "/api/agent-profiles/{pid}/installers/linux?file_name=controlup-agent_1.2.3_amd64.deb"
        ),
        ALICE,
        "application/octet-stream",
        b"!<arch>\ndebian-binary   ".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    guest.install_exit.store(100, Ordering::SeqCst);
    let job = act(
        &app,
        &format!("{base}/install"),
        ALICE,
        json!({ "profile_id": pid }),
    )
    .await;
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error
            .unwrap()
            .message
            .contains("The install command failed (exit code 100)")
    );
    let runs = guest.runs.lock().unwrap().clone();
    let (_, prog, args) = runs.last().unwrap();
    assert_eq!(prog, "apt-get");
    assert_eq!(
        args[..],
        [
            "install",
            "-y",
            "/var/tmp/testlab-agent/controlup-agent_1.2.3_amd64.deb"
        ]
    );

    // A web page saved as the script is refused at upload.
    let (s, v) = send(
        &app,
        "PUT",
        &format!("/api/agent-profiles/{pid}/installers/linux?file_name=sip-install-v2.sh"),
        ALICE,
        "application/octet-stream",
        b"<!DOCTYPE html><html>sign in</html>".to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&v).contains("web page"));
}

#[tokio::test]
async fn linux_machine_created_with_an_automatic_profile_gets_the_agent() {
    let app = test_app().await;
    let guest = FakeLinuxAgent::attach(&app.provider);
    let pid = linux_profile(&app, json!({})).await;
    let mut body = linux("with-agent");
    body["agent_profile_id"] = json!(pid);
    body["take_clean_snapshot"] = json!(true);
    let (s, v) = post(&app, "/api/machines", ALICE, body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let job = wait_job(&app, v["job"]["id"].as_str().unwrap()).await;
    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert!(
        job.message.contains("installed and its service is running"),
        "{job:?}"
    );
    let vm = v["machine"]["backend_ref"].as_str().unwrap();
    assert!(guest.has(vm));
    let (_, a) = get(
        &app,
        &format!(
            "/api/machines/{}/agent",
            v["machine"]["id"].as_str().unwrap()
        ),
        BOB,
    )
    .await;
    assert_eq!(a["state"], "installed");
}
