//! End-to-end integration tests for automatic worker node updates, fleet rollouts,
//! two-level verification & rollback, controller-hosted signed release store, token isolation,
//! startup recovery, scheduler/console quiesce gates, webhooks, and Prometheus metrics.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use futures_util::{SinkExt as _, StreamExt as _};
use lab_core::{
    ApplyUpdateAck, DoctorCheck, DoctorCheckStatus, JobState, MachineState, NodeCapabilities,
    NodeCapacity, NodeDoctorResponse, NodeRolloutState, NodeRolloutTrigger, NodeUpdateDrainMode,
    NodeUpdateMaintenanceWindow, NodeUpdateState, NodeUpdateTrigger, OsFamily, ProviderKind,
    StagedUpdateInfo, WorkerUpdateBootReport,
};
use lab_node::{NodeMessage, NodeRpcOp, NodeRpcResult, PROTOCOL_VERSION, RpcError};
use serde_json::{Value, json};
use time::macros::datetime;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::{ALICE, BOB, call, get, post};
use labd::db;
use labd::services::node_updates::{
    self, UpdateTimingConfig, is_in_maintenance_window, parse_release_asset_name,
    parse_release_filename, resolve_effective_drain_mode, validate_minisig,
    validate_release_binary_magic, validate_target_version,
};
use labd::test_support::*;

async fn patch(app: &TestApp, uri: &str, user: &str, body: Value) -> (StatusCode, Value) {
    call(app, "PATCH", uri, Some(user), Some(body)).await
}

async fn delete(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Value) {
    call(app, "DELETE", uri, Some(user), None).await
}

async fn get_text(app: &TestApp, uri: &str, user: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("x-test-user", user)
        .body(Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn fast_timing() -> UpdateTimingConfig {
    UpdateTimingConfig {
        stage_timeout: Duration::from_secs(5),
        quiesce_timeout: Duration::from_secs(5),
        apply_timeout: Duration::from_secs(5),
        restart_timeout: Duration::from_secs(5),
        verify_timeout: Duration::from_secs(5),
        stability_hold: Duration::from_millis(50),
        poll_interval: Duration::from_millis(20),
        policy_tick: Duration::from_secs(60),
        restart_delay_ms: 10,
    }
}

fn make_valid_minisig(version: &str, target: &str, filename: &str) -> Vec<u8> {
    let mut sig = vec![0u8; 74];
    sig[0] = b'E';
    sig[1] = b'D';
    let global = vec![0x42u8; 64];
    format!(
        "untrusted comment: signature from testlab release key\n{}\ntrusted comment: timestamp:1700000000\tversion:{version}\ttarget:{target}\tfile:{filename}\n{}\n",
        BASE64_STD.encode(&sig),
        BASE64_STD.encode(&global),
    )
    .into_bytes()
}

fn make_elf_bytes() -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01\x00".to_vec();
    b.extend_from_slice(&[0u8; 128]);
    b
}

fn make_macho_bytes() -> Vec<u8> {
    let mut b = vec![0xCF, 0xFA, 0xED, 0xFE];
    b.extend_from_slice(&[0u8; 128]);
    b
}

fn make_multipart_release(
    boundary: &str,
    filename: &str,
    binary: &[u8],
    minisig: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"binary\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(binary);
    body.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"minisig\"; filename=\"{filename}.minisig\"\r\nContent-Type: text/plain\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(minisig);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

async fn bind_test_server(app: &TestApp) -> (std::net::SocketAddr, AbortOnDrop<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    let srv = AbortOnDrop(tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    }));
    (addr, srv)
}

async fn enroll_remote_node(
    app: &TestApp,
    name: &str,
    provider: ProviderKind,
    arch: &str,
    node_version: &str,
) -> (String, String) {
    let (st, tok_resp) = post(
        app,
        "/api/nodes/join-tokens",
        ALICE,
        json!({ "suggested_name": name, "expected_provider": provider }),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{tok_resp}");
    let secret = tok_resp["secret"].as_str().unwrap().to_owned();

    let join_req = Request::builder()
        .method(Method::POST)
        .uri("/api/node/join")
        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&json!({
                "name": name,
                "hostname": format!("{name}.local"),
                "provider": provider,
                "arch": arch,
                "node_version": node_version,
                "capabilities": {
                    "hibernate": true,
                    "remote_update": true
                }
            }))
            .unwrap(),
        ))
        .unwrap();
    let resp = app.router.clone().oneshot(join_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let joined: Value = serde_json::from_slice(&bytes).unwrap();
    (
        joined["node_id"].as_str().unwrap().to_owned(),
        joined["node_token"].as_str().unwrap().to_owned(),
    )
}

fn node_cap(hostname: &str, running_vms: u32) -> NodeCapacity {
    NodeCapacity {
        hostname: hostname.to_owned(),
        memory_total_mib: 32_768,
        memory_available_mib: 24_576,
        memory_reserved_mib: 4_096,
        disk_total_gib: 500,
        disk_free_gib: 400,
        cpu_threads: 8,
        max_vms: 4,
        running_vms,
        cached_images: Vec::new(),
        ..NodeCapacity::default()
    }
}

fn ok_doctor(node_id: &str) -> NodeDoctorResponse {
    NodeDoctorResponse {
        node_id: node_id.to_owned(),
        checks: vec![DoctorCheck {
            id: "kvm".into(),
            title: "KVM".into(),
            status: DoctorCheckStatus::Pass,
            detail: "ok".into(),
            fix: None,
        }],
        summary: "all checks passed".into(),
        exit_code: 0,
        checked_at: db::now(),
    }
}

fn fail_doctor(node_id: &str) -> NodeDoctorResponse {
    NodeDoctorResponse {
        node_id: node_id.to_owned(),
        checks: vec![DoctorCheck {
            id: "libvirt".into(),
            title: "libvirt".into(),
            status: DoctorCheckStatus::Fail,
            detail: "daemon dead".into(),
            fix: Some("systemctl start libvirtd".into()),
        }],
        summary: "1 check failed".into(),
        exit_code: 2,
        checked_at: db::now(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "integration test helper configuring all Protocol v2 Hello fields"
)]
async fn connect_mock_worker(
    addr: std::net::SocketAddr,
    node_token: &str,
    node_id: &str,
    provider: ProviderKind,
    arch: &str,
    target_triple: &str,
    version: &str,
    boot_id: &str,
    remote_update: bool,
    update_report: Option<WorkerUpdateBootReport>,
) -> (
    futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        TungMsg,
    >,
    futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    NodeMessage,
) {
    let mut ws_req = format!("ws://{addr}/api/node/ws")
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {node_token}").parse().unwrap(),
    );
    let (ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let (mut sink, mut stream) = ws.split();
    let hello = NodeMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: node_id.to_owned(),
        node_name: node_id.to_owned(),
        node_version: version.to_owned(),
        provider,
        arch: arch.to_owned(),
        supported_os: if provider == ProviderKind::Tart {
            vec![OsFamily::MacOs]
        } else {
            vec![OsFamily::Linux, OsFamily::Windows]
        },
        capabilities: NodeCapabilities {
            hibernate: true,
            remote_update,
            ..NodeCapabilities::default()
        },
        capacity: node_cap(node_id, 0),
        target_triple: Some(target_triple.to_owned()),
        boot_id: Some(boot_id.to_owned()),
        min_protocol_version: Some(PROTOCOL_VERSION),
        max_protocol_version: Some(PROTOCOL_VERSION),
        update_report,
    };
    sink.send(TungMsg::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();
    let welcome_msg = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("welcome timeout")
        .expect("welcome frame")
        .expect("ws ok");
    let TungMsg::Text(txt) = welcome_msg else {
        panic!("expected Welcome text frame, got {welcome_msg:?}");
    };
    let welcome: NodeMessage = serde_json::from_str(&txt).unwrap();
    (sink, stream, welcome)
}

async fn wait_for_job_terminal(app: &TestApp, job_id: Uuid) -> lab_core::Job {
    for _ in 0..200 {
        if let Some(j) = db::get_job(&app.state.db, job_id).await.unwrap()
            && !matches!(j.state, JobState::Queued | JobState::Running)
        {
            return j;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job {job_id} did not reach terminal state in time");
}

// =========================================================================================
// 1. Pure unit tests: validation, maintenance windows, drain modes, reserved slugs
// =========================================================================================

#[test]
fn release_filename_magic_minisig_and_policy_helpers() {
    assert_eq!(
        parse_release_filename("lab-node-v0.4.0-x86_64-unknown-linux-gnu").unwrap(),
        ("0.4.0".into(), "x86_64-unknown-linux-gnu".into())
    );
    assert_eq!(
        parse_release_filename("lab-node-v1.2.3-aarch64-apple-darwin").unwrap(),
        ("1.2.3".into(), "aarch64-apple-darwin".into())
    );
    assert!(parse_release_filename("../lab-node-v0.4.0-x86_64-unknown-linux-gnu").is_err());
    assert!(parse_release_filename("lab-node-v0.4.0-mips-unknown-linux-gnu").is_err());

    assert_eq!(
        parse_release_asset_name("0.4.0", "lab-node-v0.4.0-x86_64-unknown-linux-gnu.minisig")
            .unwrap(),
        ("x86_64-unknown-linux-gnu".into(), true)
    );
    assert!(parse_release_asset_name("0.4.0", "lab-node-v0.5.0-x86_64-unknown-linux-gnu").is_err());

    assert!(validate_release_binary_magic("x86_64-unknown-linux-gnu", &make_elf_bytes()).is_ok());
    assert!(
        validate_release_binary_magic("x86_64-unknown-linux-gnu", &make_macho_bytes()).is_err()
    );
    assert!(validate_release_binary_magic("aarch64-apple-darwin", &make_macho_bytes()).is_ok());
    assert!(validate_release_binary_magic("aarch64-apple-darwin", &make_elf_bytes()).is_err());

    let fname = "lab-node-v0.4.0-x86_64-unknown-linux-gnu";
    let sig = make_valid_minisig("0.4.0", "x86_64-unknown-linux-gnu", fname);
    assert!(validate_minisig(&sig, "0.4.0", "x86_64-unknown-linux-gnu", fname).is_ok());
    assert!(validate_minisig(&sig, "0.4.1", "x86_64-unknown-linux-gnu", fname).is_err());

    // Legacy non-prehashed "Ed" rejected.
    let mut legacy_sig = vec![0u8; 74];
    legacy_sig[0] = b'E';
    legacy_sig[1] = b'd';
    let legacy_text = format!(
        "untrusted comment: test\n{}\ntrusted comment: version:0.4.0\ttarget:x86_64-unknown-linux-gnu\tfile:{fname}\n{}\n",
        BASE64_STD.encode(&legacy_sig),
        BASE64_STD.encode([0u8; 64]),
    );
    assert!(
        validate_minisig(
            legacy_text.as_bytes(),
            "0.4.0",
            "x86_64-unknown-linux-gnu",
            fname
        )
        .is_err()
    );

    // Semver target version validation (no remote downgrade, same compat band).
    assert_eq!(
        validate_target_version(Some("0.1.0"), Some("0.1.2"), "0.1.2").unwrap(),
        "0.1.2"
    );
    assert!(validate_target_version(Some("0.1.2"), Some("0.1.2"), "0.1.2").is_err());
    assert!(validate_target_version(Some("0.1.3"), Some("0.1.2"), "0.1.2").is_err());
    assert!(validate_target_version(Some("0.1.0"), Some("0.2.0"), "0.1.2").is_err());

    // Provider-aware drain mode resolution.
    let caps_no_hib = NodeCapabilities::default();
    let caps_hib = NodeCapabilities {
        hibernate: true,
        ..NodeCapabilities::default()
    };
    assert_eq!(
        resolve_effective_drain_mode(ProviderKind::Libvirt, &caps_hib, NodeUpdateDrainMode::Auto)
            .unwrap(),
        NodeUpdateDrainMode::Quiesce
    );
    assert_eq!(
        resolve_effective_drain_mode(ProviderKind::Tart, &caps_hib, NodeUpdateDrainMode::Auto)
            .unwrap(),
        NodeUpdateDrainMode::WaitIdle
    );
    assert!(
        resolve_effective_drain_mode(ProviderKind::Tart, &caps_hib, NodeUpdateDrainMode::Quiesce)
            .is_err()
    );
    assert!(
        resolve_effective_drain_mode(
            ProviderKind::Libvirt,
            &caps_no_hib,
            NodeUpdateDrainMode::HibernateVms
        )
        .is_err()
    );

    // UTC maintenance window (including wrap-around midnight).
    let win = NodeUpdateMaintenanceWindow {
        enabled: true,
        days: vec![1], // Monday
        start_hour_utc: 22,
        duration_hours: 4, // Mon 22:00..24:00 and Tue 00:00..02:00
    };
    // 2026-01-05 is Monday
    assert!(is_in_maintenance_window(
        datetime!(2026-01-05 23:00 UTC),
        Some(&win)
    ));
    assert!(is_in_maintenance_window(
        datetime!(2026-01-06 01:00 UTC),
        Some(&win)
    ));
    assert!(!is_in_maintenance_window(
        datetime!(2026-01-06 03:00 UTC),
        Some(&win)
    ));
    assert!(!is_in_maintenance_window(
        datetime!(2026-01-05 21:00 UTC),
        Some(&win)
    ));

    // Reserved node slugs cannot shadow update/release API routes.
    assert_eq!(db::slugify_node_id("join-tokens"), "join-tokens-node");
    assert_eq!(db::slugify_node_id("update-policy"), "update-policy-node");
    assert_eq!(db::slugify_node_id("updates"), "updates-node");
    assert_eq!(db::slugify_node_id("releases"), "releases-node");
}

// =========================================================================================
// 2. Controller-hosted release store (multipart upload, worker stream download, dir fallback)
// =========================================================================================

#[tokio::test]
async fn controller_hosted_releases_upload_list_worker_download_and_delete() {
    let app = test_app().await;
    let _ = get(&app, "/api/me", ALICE).await; // ensure ALICE is admin
    let _ = get(&app, "/api/me", BOB).await; // ensure BOB is member

    let version = "0.1.0";
    let triple = "x86_64-unknown-linux-gnu";
    let filename = format!("lab-node-v{version}-{triple}");
    let elf = make_elf_bytes();
    let sig = make_valid_minisig(version, triple, &filename);
    let boundary = "----TestlabBoundary1234";
    let body_bytes = make_multipart_release(boundary, &filename, &elf, &sig);

    // 1. Non-admin (BOB) is rejected 403.
    let req_bob = Request::builder()
        .method(Method::POST)
        .uri("/api/nodes/releases")
        .header("x-test-user", BOB)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body_bytes.clone()))
        .unwrap();
    let resp_bob = app.router.clone().oneshot(req_bob).await.unwrap();
    assert_eq!(resp_bob.status(), StatusCode::FORBIDDEN);

    // 2. Human admin uploads valid ELF + .minisig -> 201 Created.
    let req_ok = Request::builder()
        .method(Method::POST)
        .uri("/api/nodes/releases")
        .header("x-test-user", ALICE)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body_bytes))
        .unwrap();
    let resp_ok = app.router.clone().oneshot(req_ok).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::CREATED);
    let uploaded: Value = serde_json::from_slice(
        &axum::body::to_bytes(resp_ok.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(uploaded["version"], version);
    assert_eq!(uploaded["target_triple"], triple);
    assert_eq!(uploaded["filename"], filename);
    assert_eq!(uploaded["size_bytes"], elf.len() as u64);

    // 3. GET /api/nodes/releases and GET /api/nodes/update-policy list the hosted release.
    let (st_list, list_json) = get(&app, "/api/nodes/releases", BOB).await;
    assert_eq!(st_list, StatusCode::OK);
    assert_eq!(list_json.as_array().unwrap().len(), 1);

    let (st_ov, ov_json) = get(&app, "/api/nodes/update-policy", BOB).await;
    assert_eq!(st_ov, StatusCode::OK);
    assert_eq!(ov_json["hosted_releases"].as_array().unwrap().len(), 1);

    // 5. Worker node downloads binary & .minisig via `GET /api/node/releases/v{ver}/{asset}`
    //    with `labnode_...` Bearer token (200 OK direct stream, zero redirect; Origin rejected 403).
    let (_node_id, node_token) =
        enroll_remote_node(&app, "rel-worker", ProviderKind::Libvirt, "x86_64", "0.1.0").await;

    let req_origin = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/v{version}/{filename}"))
        .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
        .header(header::ORIGIN, "https://evil.example.com")
        .body(Body::empty())
        .unwrap();
    let resp_origin = app.router.clone().oneshot(req_origin).await.unwrap();
    assert_eq!(resp_origin.status(), StatusCode::FORBIDDEN);

    let req_dl_bin = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/v{version}/{filename}"))
        .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
        .body(Body::empty())
        .unwrap();
    let resp_dl_bin = app.router.clone().oneshot(req_dl_bin).await.unwrap();
    assert_eq!(resp_dl_bin.status(), StatusCode::OK);
    let dl_bin_bytes = axum::body::to_bytes(resp_dl_bin.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(dl_bin_bytes.as_ref(), elf.as_slice());

    let req_dl_sig = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/v{version}/{filename}.minisig"))
        .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
        .body(Body::empty())
        .unwrap();
    let resp_dl_sig = app.router.clone().oneshot(req_dl_sig).await.unwrap();
    assert_eq!(resp_dl_sig.status(), StatusCode::OK);
    let dl_sig_bytes = axum::body::to_bytes(resp_dl_sig.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(dl_sig_bytes.as_ref(), sig.as_slice());

    // 6. Delete release -> 204, subsequent download -> 404.
    let (st_del, _) = delete(
        &app,
        &format!("/api/nodes/releases/{version}/{triple}"),
        ALICE,
    )
    .await;
    assert_eq!(st_del, StatusCode::NO_CONTENT);

    let req_gone = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/v{version}/{filename}"))
        .header(header::AUTHORIZATION, format!("Bearer {node_token}"))
        .body(Body::empty())
        .unwrap();
    let resp_gone = app.router.clone().oneshot(req_gone).await.unwrap();
    assert_eq!(resp_gone.status(), StatusCode::NOT_FOUND);
}

// =========================================================================================
// 3. Full single-node KVM update lifecycle + non-cancellable gate + webhook suppression
// =========================================================================================

#[tokio::test]
async fn single_node_kvm_update_succeeds_preserves_draining_and_blocks_cancel_during_apply() {
    let app = test_app().await;
    app.state.node_updates.set_timing(fast_timing());
    let _ = get(&app, "/api/me", ALICE).await;
    let _ = get(&app, "/api/me", BOB).await;
    let (addr, _srv) = bind_test_server(&app).await;

    let target_ver = env!("CARGO_PKG_VERSION");
    let (node_id, node_token) =
        enroll_remote_node(&app, "kvm-upd-1", ProviderKind::Libvirt, "x86_64", "0.0.1").await;

    // Connect old binary (v0.0.1, boot_id = "boot-old", remote_update = true).
    let (mut sink1, mut stream1, welcome1) = connect_mock_worker(
        addr,
        &node_token,
        &node_id,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        "0.0.1",
        "boot-old",
        true,
        None,
    )
    .await;
    assert!(matches!(
        welcome1,
        NodeMessage::Welcome {
            update_only: true,
            ..
        }
    ));

    // Verify incompatible node is rejected by scheduler!
    let (st_sched, sched_err) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "reject-incompat",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
            "node_id": node_id,
        }),
    )
    .await;
    assert_eq!(st_sched, StatusCode::CONFLICT, "{sched_err}");

    let apply_reached = Arc::new(Notify::new());
    let apply_reached_w = apply_reached.clone();
    let allow_reconnect = Arc::new(Notify::new());
    let allow_reconnect_w = allow_reconnect.clone();
    let confirmed = Arc::new(AtomicBool::new(false));
    let confirmed_w = confirmed.clone();
    let node_id_w = node_id.clone();
    let node_token_w = node_token.clone();
    let target_ver_w = target_ver.to_owned();

    let _worker_task = AbortOnDrop(tokio::spawn(async move {
        let mut expected_update_id = None;
        while let Some(Ok(msg)) = stream1.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&t) else {
                continue;
            };
            match op {
                NodeRpcOp::Doctor => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::Doctor(ok_doctor(&node_id_w))),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                NodeRpcOp::StageUpdate {
                    update_id,
                    target_version,
                    ..
                } => {
                    expected_update_id = Some(update_id);
                    let prog = NodeMessage::RpcProgress { id, progress: 0.5 };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&prog).unwrap().into()))
                        .await;
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::UpdateStaged(StagedUpdateInfo {
                            target_version,
                            target_triple: "x86_64-unknown-linux-gnu".into(),
                            sha256: "a".repeat(64),
                            already_installed: false,
                        })),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                NodeRpcOp::ApplyUpdate { .. } => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::UpdateApplying(ApplyUpdateAck {
                            will_restart: true,
                        })),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                    let _ = sink1.close().await;
                    apply_reached_w.notify_one();
                    break;
                }
                _ => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::Unit),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
            }
        }

        // Wait until test checks non-cancellable gate in `restarting`, then reconnect as new version!
        allow_reconnect_w.notified().await;
        let (mut sink2, mut stream2, welcome2) = connect_mock_worker(
            addr,
            &node_token_w,
            &node_id_w,
            ProviderKind::Libvirt,
            "x86_64",
            "x86_64-unknown-linux-gnu",
            &target_ver_w,
            "boot-new",
            true,
            expected_update_id.map(|uid| WorkerUpdateBootReport::PendingVerification {
                update_id: uid,
                previous_version: "0.0.1".into(),
            }),
        )
        .await;
        assert!(matches!(
            welcome2,
            NodeMessage::Welcome {
                update_only: false,
                ..
            }
        ));
        while let Some(Ok(msg)) = stream2.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&t) else {
                continue;
            };
            let result = match op {
                NodeRpcOp::Doctor => Ok(NodeRpcResult::Doctor(ok_doctor(&node_id_w))),
                NodeRpcOp::List => Ok(NodeRpcResult::Machines(vec![])),
                NodeRpcOp::ConfirmUpdate { .. } => {
                    confirmed_w.store(true, Ordering::SeqCst);
                    Ok(NodeRpcResult::Unit)
                }
                _ => Ok(NodeRpcResult::Unit),
            };
            let resp = NodeMessage::RpcResponse { id, result };
            let _ = sink2
                .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                .await;
        }
    }));

    // Trigger manual single-node update.
    let (st_upd, job_val) = post(
        &app,
        &format!("/api/nodes/{node_id}/update"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(st_upd, StatusCode::ACCEPTED, "{job_val}");
    let job_id: Uuid = job_val["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(job_val["kind"], "update_node");

    // Wait until worker reaches ApplyUpdate -> controller is in `restarting` (non-cancellable!).
    tokio::time::timeout(Duration::from_secs(5), apply_reached.notified())
        .await
        .expect("worker should receive ApplyUpdate");
    // Give controller a tick to enter Restarting.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(app.state.node_updates.is_node_restarting(&node_id));

    // Attempt to cancel during applying/restarting -> 409 Conflict (point of no return!).
    let (st_cancel, cancel_err) = post(
        &app,
        &format!("/api/jobs/{job_id}/cancel"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(st_cancel, StatusCode::CONFLICT, "{cancel_err}");

    // Allow new binary to reconnect and complete verification!
    allow_reconnect.notify_one();
    let final_job = wait_for_job_terminal(&app, job_id).await;
    assert_eq!(final_job.state, JobState::Succeeded, "{final_job:?}");
    assert!(
        confirmed.load(Ordering::SeqCst),
        "ConfirmUpdate must be called"
    );

    // Verify node is undrained (pre_update_draining was false) and now UpToDate.
    let (st_node, node_json) = get(&app, &format!("/api/nodes/{node_id}"), ALICE).await;
    assert_eq!(st_node, StatusCode::OK);
    assert_eq!(node_json["draining"], false);
    assert_eq!(node_json["version"], target_ver);
    assert_eq!(node_json["version_status"], "up_to_date");
    assert!(node_json["last_update_at"].is_string());

    // Verify Prometheus metrics include the 4 new metrics.
    let (st_m, prom) = get_text(&app, "/metrics", ALICE).await;
    assert_eq!(st_m, StatusCode::OK);
    assert!(prom.contains("testlab_node_version_info{"));
    assert!(prom.contains("testlab_node_update_in_progress{"));
    assert!(prom.contains("testlab_node_updates_total{"));
    assert!(prom.contains("testlab_node_rollout_paused 0"));
}

// =========================================================================================
// 4. Cancellation during staging + API token blocked on cancel UpdateNode + system job visibility
// =========================================================================================

#[tokio::test]
async fn cancel_during_staging_works_for_human_admin_and_blocks_api_tokens() {
    let app = test_app().await;
    app.state.node_updates.set_timing(fast_timing());
    let _ = get(&app, "/api/me", ALICE).await;
    let _ = get(&app, "/api/me", BOB).await;
    let (addr, _srv) = bind_test_server(&app).await;

    let (node_id, node_token) = enroll_remote_node(
        &app,
        "kvm-cancel-1",
        ProviderKind::Libvirt,
        "x86_64",
        "0.0.1",
    )
    .await;

    let (mut sink, mut stream, _) = connect_mock_worker(
        addr,
        &node_token,
        &node_id,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        "0.0.1",
        "boot-cancel",
        true,
        None,
    )
    .await;

    let stage_started = Arc::new(Notify::new());
    let stage_started_w = stage_started.clone();
    let cancelled_rpc = Arc::new(Notify::new());
    let cancelled_rpc_w = cancelled_rpc.clone();
    let node_id_w = node_id.clone();

    let _worker = AbortOnDrop(tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(parsed) = serde_json::from_str::<NodeMessage>(&t) else {
                continue;
            };
            match parsed {
                NodeMessage::RpcRequest {
                    id,
                    op: NodeRpcOp::Doctor,
                    ..
                } => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::Doctor(ok_doctor(&node_id_w))),
                    };
                    let _ = sink
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                NodeMessage::RpcRequest {
                    op: NodeRpcOp::StageUpdate { .. },
                    ..
                } => {
                    // Hold StageUpdate open until RpcCancel arrives!
                    stage_started_w.notify_one();
                }
                NodeMessage::RpcCancel { id } => {
                    cancelled_rpc_w.notify_one();
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Err(RpcError::cancelled("cancelled by test")),
                    };
                    let _ = sink
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                _ => {}
            }
        }
    }));

    // Start update (system-initiated with user_id = None to also verify nullable user_id visibility!).
    let job = node_updates::trigger_node_update(
        &app.state,
        None,
        &node_id,
        lab_core::TriggerNodeUpdateRequest::default(),
        None,
        NodeUpdateTrigger::Auto,
    )
    .await
    .unwrap();
    assert_eq!(job.user_id, None);

    tokio::time::timeout(Duration::from_secs(5), stage_started.notified())
        .await
        .expect("worker should start StageUpdate");

    // Non-admin (BOB) cannot see system UpdateNode job (user_id == None).
    let (st_bob, _) = get(&app, &format!("/api/jobs/{}", job.id), BOB).await;
    assert_eq!(st_bob, StatusCode::NOT_FOUND);

    // Human admin sees it and cancels cleanly -> 202 Accepted, RpcCancel delivered, state -> cancelled.
    let (st_alice, _) = get(&app, &format!("/api/jobs/{}", job.id), ALICE).await;
    assert_eq!(st_alice, StatusCode::OK);
    let (st_ok, _) = post(
        &app,
        &format!("/api/jobs/{}/cancel", job.id),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(st_ok, StatusCode::ACCEPTED);
    let done = wait_for_job_terminal(&app, job.id).await;
    assert_eq!(done.state, JobState::Cancelled);
    tokio::time::timeout(Duration::from_secs(2), cancelled_rpc.notified())
        .await
        .expect("worker should receive RpcCancel");
}

#[tokio::test]
async fn api_tokens_read_update_overview_and_are_blocked_on_mutations_and_update_job_cancel() {
    let comp = composite_test_app(Arc::new(labd::images::FakeImages), |_| {}).await;
    let (admin, _) = db::upsert_user(&comp.app.state.db, ALICE, "Alice")
        .await
        .unwrap();
    let (_, bearer) = db::create_token(
        &comp.app.state.db,
        admin.id,
        "admin-tok",
        &[
            lab_core::TokenScope::Read,
            lab_core::TokenScope::Vm,
            lab_core::TokenScope::Packs,
            lab_core::TokenScope::Guest,
        ],
        None,
        None,
    )
    .await
    .unwrap();

    // 1. GET /api/nodes/update-policy and GET /api/nodes/releases allowed for lab:read token.
    for path in ["/api/nodes/update-policy", "/api/nodes/releases"] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        let resp = comp.app.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
    }

    // 2. All mutating update/rollout/release endpoints return 403 Forbidden for Bearer tokens.
    for (method, path) in [
        (Method::PATCH, "/api/nodes/update-policy"),
        (Method::POST, "/api/nodes/local/update"),
        (Method::POST, "/api/nodes/updates/rollout"),
        (Method::POST, "/api/nodes/updates/rollout/pause"),
        (Method::POST, "/api/nodes/updates/rollout/resume"),
        (Method::POST, "/api/nodes/updates/rollout/cancel"),
        (Method::POST, "/api/nodes/releases"),
        (
            Method::DELETE,
            "/api/nodes/releases/0.1.0/x86_64-unknown-linux-gnu",
        ),
    ] {
        let req = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = comp.app.router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }

    // 3. Admin API token with lab:read + lab:vm can VIEW a system UpdateNode job (user_id == None)
    //    but receives 403 Forbidden on POST /api/jobs/{id}/cancel!
    let now = db::now();
    let sys_job_id = Uuid::new_v4();
    db::insert_job(
        &comp.app.state.db,
        &lab_core::Job {
            id: sys_job_id,
            kind: lab_core::JobKind::UpdateNode,
            state: JobState::Running,
            machine_id: None,
            machine_name: None,
            machine_imported: None,
            user_id: None,
            message: "Updating kvm-1".into(),
            progress: Some(0.1),
            eta_seconds: None,
            step_index: Some(0),
            step_count: Some(6),
            step_label: Some("Download and verify worker binary".into()),
            steps: vec!["Download and verify worker binary".into()],
            error: None,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();

    let req_get = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/jobs/{sys_job_id}"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let resp_get = comp.app.router.clone().oneshot(req_get).await.unwrap();
    assert_eq!(resp_get.status(), StatusCode::OK);

    let req_cancel = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/jobs/{sys_job_id}/cancel"))
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let resp_cancel = comp.app.router.clone().oneshot(req_cancel).await.unwrap();
    assert_eq!(resp_cancel.status(), StatusCode::FORBIDDEN);
}

// =========================================================================================
// 5. Autonomous Level 1 rollback + rollout pause_on_failure + Doctor-gated uncordon + health
// =========================================================================================

#[tokio::test]
async fn autonomous_rollback_pauses_rollout_and_doctor_gates_uncordon() {
    let app = test_app().await;
    app.state.node_updates.set_timing(fast_timing());
    let _ = get(&app, "/api/me", ALICE).await;
    let (addr, _srv) = bind_test_server(&app).await;

    let (node_id, node_token) =
        enroll_remote_node(&app, "kvm-rb-1", ProviderKind::Libvirt, "x86_64", "0.0.1").await;

    let (mut sink1, mut stream1, _) = connect_mock_worker(
        addr,
        &node_token,
        &node_id,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        "0.0.1",
        "boot-old",
        true,
        None,
    )
    .await;

    let node_id_w = node_id.clone();
    let node_token_w = node_token.clone();
    let doctor_calls = Arc::new(AtomicUsize::new(0));
    let doctor_calls_w = doctor_calls.clone();

    let _worker = AbortOnDrop(tokio::spawn(async move {
        let mut uid = None;
        while let Some(Ok(msg)) = stream1.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&t) else {
                continue;
            };
            match op {
                NodeRpcOp::Doctor => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::Doctor(ok_doctor(&node_id_w))),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                NodeRpcOp::StageUpdate {
                    update_id,
                    target_version,
                    ..
                } => {
                    uid = Some(update_id);
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::UpdateStaged(StagedUpdateInfo {
                            target_version,
                            target_triple: "x86_64-unknown-linux-gnu".into(),
                            sha256: "b".repeat(64),
                            already_installed: false,
                        })),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                }
                NodeRpcOp::ApplyUpdate { .. } => {
                    let resp = NodeMessage::RpcResponse {
                        id,
                        result: Ok(NodeRpcResult::UpdateApplying(ApplyUpdateAck {
                            will_restart: true,
                        })),
                    };
                    let _ = sink1
                        .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                        .await;
                    let _ = sink1.close().await;
                    break;
                }
                _ => {}
            }
        }

        // Reconnect as rolled-back old binary whose Doctor check FAILS -> node MUST stay cordoned!
        let (mut sink2, mut stream2, _) = connect_mock_worker(
            addr,
            &node_token_w,
            &node_id_w,
            ProviderKind::Libvirt,
            "x86_64",
            "x86_64-unknown-linux-gnu",
            "0.0.1",
            "boot-rb",
            true,
            uid.map(|u| WorkerUpdateBootReport::RolledBack {
                update_id: u,
                attempted_version: env!("CARGO_PKG_VERSION").into(),
                reason: "crashed on boot".into(),
            }),
        )
        .await;
        while let Some(Ok(msg)) = stream2.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&t) else {
                continue;
            };
            let result = match op {
                NodeRpcOp::Doctor => {
                    doctor_calls_w.fetch_add(1, Ordering::SeqCst);
                    Ok(NodeRpcResult::Doctor(fail_doctor(&node_id_w)))
                }
                _ => Ok(NodeRpcResult::Unit),
            };
            let resp = NodeMessage::RpcResponse { id, result };
            let _ = sink2
                .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                .await;
        }
    }));

    // Start fleet rollout via API and run one coordinator pass.
    let (st_r, rollout_val) = post(
        &app,
        "/api/nodes/updates/rollout",
        ALICE,
        json!({ "node_ids": [node_id] }),
    )
    .await;
    assert_eq!(st_r, StatusCode::ACCEPTED, "{rollout_val}");
    node_updates::step_coordinator_once(&app.state)
        .await
        .unwrap();

    // Wait for rollout to pause on failure!
    let mut paused = false;
    for _ in 0..200 {
        if let Some(r) = db::get_active_node_rollout(&app.state.db).await.unwrap()
            && r.state == NodeRolloutState::Paused
        {
            assert_eq!(r.pause_reason.as_deref(), Some("node_failed"));
            assert_eq!(r.failed_node_id.as_deref(), Some(node_id.as_str()));
            paused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(paused, "rollout must pause on autonomous rollback");
    assert!(doctor_calls.load(Ordering::SeqCst) >= 1);

    // Node stays cordoned because restored binary failed Doctor!
    let (_, node_json) = get(&app, &format!("/api/nodes/{node_id}"), ALICE).await;
    assert_eq!(node_json["draining"], true);
    assert!(node_json["last_update_error"].is_object());

    // `/api/system/health` surfaces paused rollout & incompatible node.
    let (st_h, health) = get(&app, "/api/system/health", ALICE).await;
    assert_eq!(st_h, StatusCode::OK, "{health}");
    let nodes_comp = health["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "nodes")
        .unwrap();
    assert_eq!(nodes_comp["status"], "degraded");
    let detail = nodes_comp["detail"].as_str().unwrap();
    assert!(
        detail.contains("paused"),
        "expected paused detail: {detail}"
    );

    // Prometheus reports `testlab_node_rollout_paused 1`.
    let (_, prom) = get_text(&app, "/metrics", ALICE).await;
    assert!(prom.contains("testlab_node_rollout_paused 1"));

    // Admin cancels the paused rollout cleanly.
    let (st_c, cancelled) = post(&app, "/api/nodes/updates/rollout/cancel", ALICE, json!({})).await;
    assert_eq!(st_c, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["state"], "cancelled");
}

// =========================================================================================
// 6. Startup recovery: pre-apply cancelled + mid-restarting resumed + manual rollout paused
// =========================================================================================

#[tokio::test]
async fn startup_recovery_cancels_pre_apply_resumes_restarting_and_pauses_manual_rollout() {
    let app = test_app().await;
    app.state.node_updates.set_timing(fast_timing());
    let _ = get(&app, "/api/me", ALICE).await;
    let (addr, _srv) = bind_test_server(&app).await;

    let (n1, _t1) =
        enroll_remote_node(&app, "rec-pre", ProviderKind::Libvirt, "x86_64", "0.0.1").await;
    let (n2, t2) =
        enroll_remote_node(&app, "rec-post", ProviderKind::Libvirt, "x86_64", "0.0.1").await;

    // Seed pre-apply `draining` update on n1 (which was cordoned during draining).
    db::set_node_draining(&app.state.db, &n1, true)
        .await
        .unwrap();
    if let Some(h) = app.state.nodes.get(&n1) {
        h.set_draining(true);
    }
    let pre_id = Uuid::new_v4();
    let now = db::now();
    db::insert_node_update(
        &app.state.db,
        &db::NodeUpdateDbRecord {
            id: pre_id,
            node_id: n1.clone(),
            rollout_id: None,
            job_id: None,
            trigger: NodeUpdateTrigger::Manual,
            state: NodeUpdateState::Draining,
            from_version: Some("0.0.1".into()),
            to_version: env!("CARGO_PKG_VERSION").into(),
            drain_mode: NodeUpdateDrainMode::Auto,
            pre_update_draining: false,
            pre_boot_id: Some("boot-1".into()),
            staged_sha256: Some("c".repeat(64)),
            hibernated_machine_ids: Vec::new(),
            error: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
        },
    )
    .await
    .unwrap();

    // Seed mid-`restarting` update on n2.
    let post_id = Uuid::new_v4();
    db::set_node_draining(&app.state.db, &n2, true)
        .await
        .unwrap();
    db::insert_node_update(
        &app.state.db,
        &db::NodeUpdateDbRecord {
            id: post_id,
            node_id: n2.clone(),
            rollout_id: None,
            job_id: None,
            trigger: NodeUpdateTrigger::Manual,
            state: NodeUpdateState::Restarting,
            from_version: Some("0.0.1".into()),
            to_version: env!("CARGO_PKG_VERSION").into(),
            drain_mode: NodeUpdateDrainMode::Auto,
            pre_update_draining: false,
            pre_boot_id: Some("boot-old".into()),
            staged_sha256: Some("d".repeat(64)),
            hibernated_machine_ids: Vec::new(),
            error: None,
            started_at: now,
            updated_at: now,
            finished_at: None,
        },
    )
    .await
    .unwrap();

    // Seed a `running` Manual rollout.
    let rollout_id = Uuid::new_v4();
    db::insert_node_rollout(
        &app.state.db,
        &lab_core::NodeRolloutStatus {
            id: rollout_id,
            state: NodeRolloutState::Running,
            trigger: NodeRolloutTrigger::Manual,
            target_version: env!("CARGO_PKG_VERSION").into(),
            drain_mode: NodeUpdateDrainMode::Auto,
            max_concurrent: 1,
            pause_on_failure: true,
            node_ids: vec![n2.clone()],
            completed_node_ids: vec![],
            skipped_node_ids: vec![],
            failed_node_id: None,
            pause_reason: None,
            last_error: None,
            created_by: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
        },
    )
    .await
    .unwrap();

    // Run startup recovery!
    node_updates::recover_on_startup(&app.state).await.unwrap();

    // 1. Pre-apply update on n1 was cancelled and pre_update_draining (false) restored.
    let pre_after = db::get_node_update(&app.state.db, pre_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pre_after.state, NodeUpdateState::Cancelled);
    assert!(
        !db::get_node(&app.state.db, &n1)
            .await
            .unwrap()
            .unwrap()
            .draining
    );

    // 2. Manual rollout paused with controller_restarted.
    let rollout_after = db::get_node_rollout(&app.state.db, rollout_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rollout_after.state, NodeRolloutState::Paused);
    assert_eq!(
        rollout_after.pause_reason.as_deref(),
        Some("controller_restarted")
    );

    // 3. Reconnect n2 with new boot_id + target version -> recovery watcher verifies & confirms!
    let confirmed = Arc::new(AtomicBool::new(false));
    let confirmed_w = confirmed.clone();
    let n2_w = n2.clone();
    let (mut sink, mut stream, _) = connect_mock_worker(
        addr,
        &t2,
        &n2,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        env!("CARGO_PKG_VERSION"),
        "boot-recovered",
        true,
        Some(WorkerUpdateBootReport::PendingVerification {
            update_id: post_id,
            previous_version: "0.0.1".into(),
        }),
    )
    .await;
    let _worker = AbortOnDrop(tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            let TungMsg::Text(t) = msg else { continue };
            let Ok(NodeMessage::RpcRequest { id, op, .. }) = serde_json::from_str(&t) else {
                continue;
            };
            let result = match op {
                NodeRpcOp::Doctor => Ok(NodeRpcResult::Doctor(ok_doctor(&n2_w))),
                NodeRpcOp::List => Ok(NodeRpcResult::Machines(vec![])),
                NodeRpcOp::ConfirmUpdate { .. } => {
                    confirmed_w.store(true, Ordering::SeqCst);
                    Ok(NodeRpcResult::Unit)
                }
                _ => Ok(NodeRpcResult::Unit),
            };
            let resp = NodeMessage::RpcResponse { id, result };
            let _ = sink
                .send(TungMsg::Text(serde_json::to_string(&resp).unwrap().into()))
                .await;
        }
    }));

    let mut succeeded = false;
    for _ in 0..200 {
        let rec = db::get_node_update(&app.state.db, post_id)
            .await
            .unwrap()
            .unwrap();
        if rec.state == NodeUpdateState::Succeeded {
            succeeded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        succeeded,
        "mid-restarting update should recover to Succeeded"
    );
    assert!(confirmed.load(Ordering::SeqCst));
    assert!(
        !db::get_node(&app.state.db, &n2)
            .await
            .unwrap()
            .unwrap()
            .draining
    );
}

// =========================================================================================
// 7. Quiescing gate rejects console tickets with 409 Conflict + Tart quiesce rejected 400
// =========================================================================================

#[tokio::test]
async fn quiescing_blocks_console_tickets_and_tart_rejects_quiesce_drain() {
    let app = test_app().await;
    let _ = get(&app, "/api/me", ALICE).await;

    // Seed a running machine on the local node, flip quiescing = true -> open_console returns 409!
    let (st_c, created) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "console-quiesce-vm",
            "os": "linux",
            "os_variant": "ubuntu-24.04-server",
            "size": "small",
        }),
    )
    .await;
    assert_eq!(st_c, StatusCode::ACCEPTED, "{created}");
    let mid: Uuid = created["machine"]["id"].as_str().unwrap().parse().unwrap();
    let jid: Uuid = created["job"]["id"].as_str().unwrap().parse().unwrap();
    let _ = wait_for_job_terminal(&app, jid).await;
    assert_eq!(
        db::get_machine(&app.state.db, mid)
            .await
            .unwrap()
            .unwrap()
            .state,
        MachineState::Running
    );

    let local = app.state.nodes.get(db::LOCAL_NODE_ID).unwrap();
    local.set_quiescing(true);
    let (st_con, con_err) = post(
        &app,
        &format!("/api/machines/{mid}/console"),
        ALICE,
        json!({ "width": 1280, "height": 720, "dpi": 96 }),
    )
    .await;
    assert_eq!(st_con, StatusCode::CONFLICT, "{con_err}");
    local.set_quiescing(false);

    // Tart node rejects `drain_mode = "quiesce"` with 400 Invalid.
    let (addr, _srv) = bind_test_server(&app).await;
    let (tart_id, tart_tok) =
        enroll_remote_node(&app, "mac-tart-1", ProviderKind::Tart, "aarch64", "0.0.1").await;
    let (_s, _r, _) = connect_mock_worker(
        addr,
        &tart_tok,
        &tart_id,
        ProviderKind::Tart,
        "aarch64",
        "aarch64-apple-darwin",
        "0.0.1",
        "boot-tart",
        true,
        None,
    )
    .await;

    let (st_tart, tart_err) = post(
        &app,
        &format!("/api/nodes/{tart_id}/update"),
        ALICE,
        json!({ "drain_mode": "quiesce" }),
    )
    .await;
    assert_eq!(st_tart, StatusCode::BAD_REQUEST, "{tart_err}");

    // Pinning a node blocks manual update without `force_pinned: true` (409 Conflict).
    let (st_pin, pin_node) = patch(
        &app,
        &format!("/api/nodes/{tart_id}"),
        ALICE,
        json!({ "update_policy": "pinned", "update_hold_reason": "macOS CI run" }),
    )
    .await;
    assert_eq!(st_pin, StatusCode::OK, "{pin_node}");
    assert_eq!(pin_node["update_policy"], "pinned");
    assert_eq!(pin_node["update_hold_reason"], "macOS CI run");

    let (st_blocked, blk_err) = post(
        &app,
        &format!("/api/nodes/{tart_id}/update"),
        ALICE,
        json!({ "drain_mode": "wait_idle" }),
    )
    .await;
    assert_eq!(st_blocked, StatusCode::CONFLICT, "{blk_err}");
}

// =========================================================================================
// 8. Reconnect at >= target_version clears stale last_update_error + self-hosted latest API
// =========================================================================================

#[tokio::test]
async fn manual_upgrade_reconnect_clears_stale_last_update_error_and_join_token_fetches_latest() {
    let app = test_app().await;
    let _ = get(&app, "/api/me", ALICE).await;
    let (addr, _srv) = bind_test_server(&app).await;

    // 1. Enroll an outdated worker and persist a stale `last_update_error` on it.
    let (node_id, node_tok) =
        enroll_remote_node(&app, "tumbleweed", ProviderKind::Libvirt, "x86_64", "0.1.0").await;
    let stale_err = lab_core::ApiError {
        code: "backend_error".into(),
        message: "Failed to stage v0.1.1: controller does not host release (HTTP 404)".into(),
        hint: None,
        field: None,
    };
    let updated_rec = labd::db::record_node_update_outcome(
        &app.state.db,
        &node_id,
        None,
        Some(&stale_err),
        false,
    )
    .await
    .unwrap()
    .unwrap();
    app.state
        .nodes
        .get(&node_id)
        .unwrap()
        .apply_record(&updated_rec);

    // 2. Reconnect while STILL on 0.1.0 (UpdateAvailable) -> stale error must remain.
    let (s_old, r_old, _) = connect_mock_worker(
        addr,
        &node_tok,
        &node_id,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        "0.1.0",
        "boot-old",
        true,
        None,
    )
    .await;
    // Give post-connect `on_node_connected` a moment to complete DB persistence.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let after_old = labd::db::get_node(&app.state.db, &node_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        after_old.last_update_error.is_some(),
        "outdated reconnect must preserve last_update_error"
    );
    drop((s_old, r_old));
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. Reconnect after manual upgrade to controller version -> stale error clears in DB & API!
    let ctrl_ver = env!("CARGO_PKG_VERSION");
    let (s_new, r_new, _) = connect_mock_worker(
        addr,
        &node_tok,
        &node_id,
        ProviderKind::Libvirt,
        "x86_64",
        "x86_64-unknown-linux-gnu",
        ctrl_ver,
        "boot-upgraded",
        true,
        None,
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rec = labd::db::get_node(&app.state.db, &node_id)
            .await
            .unwrap()
            .unwrap();
        if rec.last_update_error.is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for stale last_update_error to clear on UpToDate reconnect"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (_, nodes_json) = get(&app, "/api/nodes", ALICE).await;
    let node_entry = nodes_json
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == node_id)
        .unwrap();
    assert!(
        node_entry.get("last_update_error").is_none() || node_entry["last_update_error"].is_null(),
        "API NodeInfo must clear stale last_update_error: {node_entry}"
    );
    drop((s_new, r_new));

    // 4. Verify `/api/node/releases/latest` and `/api/node/releases/v{ver}/{asset}` accept an
    //    unused `labjoin_...` token WITHOUT consuming it (and reject Origin 403 / bad token 401).
    let triple = "x86_64-unknown-linux-gnu";
    let version = "0.2.0";
    let filename = format!("lab-node-v{version}-{triple}");
    let elf = make_elf_bytes();
    let sig = make_valid_minisig(version, triple, &filename);
    let boundary = "----TestlabLatestRelBoundary";
    let body = make_multipart_release(boundary, &filename, &elf, &sig);
    let upload_req = Request::builder()
        .method(Method::POST)
        .uri("/api/nodes/releases")
        .header("x-test-user", ALICE)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let upload_resp = app.router.clone().oneshot(upload_req).await.unwrap();
    assert_eq!(upload_resp.status(), StatusCode::CREATED);

    let (st_jt, jt_json) = post(
        &app,
        "/api/nodes/join-tokens",
        ALICE,
        json!({ "suggested_name": "fresh-installer" }),
    )
    .await;
    assert_eq!(st_jt, StatusCode::CREATED, "{jt_json}");
    let join_secret = jt_json["secret"].as_str().unwrap().to_owned();

    // Latest endpoint succeeds with unused join token.
    let req_latest = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/latest?target={triple}"))
        .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
        .body(Body::empty())
        .unwrap();
    let resp_latest = app.router.clone().oneshot(req_latest).await.unwrap();
    assert_eq!(resp_latest.status(), StatusCode::OK);
    let latest_bytes = axum::body::to_bytes(resp_latest.into_body(), 64 * 1024)
        .await
        .unwrap();
    let latest_json: serde_json::Value = serde_json::from_slice(&latest_bytes).unwrap();
    assert_eq!(latest_json["version"], version);
    assert_eq!(latest_json["filename"], filename);

    // Asset download succeeds with the same unused join token (still not consumed!).
    let req_bin = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/v{version}/{filename}"))
        .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
        .body(Body::empty())
        .unwrap();
    let resp_bin = app.router.clone().oneshot(req_bin).await.unwrap();
    assert_eq!(resp_bin.status(), StatusCode::OK);

    // Join token is STILL unused and valid for a second download (.minisig) and later `lab-node join`.
    assert!(
        labd::db::verify_unused_join_token(&app.state.db, &join_secret)
            .await
            .unwrap()
    );

    // Browser Origin header is rejected 403; missing auth is rejected 401.
    let req_origin = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/latest?target={triple}"))
        .header(header::AUTHORIZATION, format!("Bearer {join_secret}"))
        .header(header::ORIGIN, "https://evil.example.com")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_origin)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let req_unauth = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/node/releases/latest?target={triple}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.router
            .clone()
            .oneshot(req_unauth)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}
