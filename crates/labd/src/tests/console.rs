//! Console API: permissions, endpoint choice, and the WebSocket tunnel end to end against a
//! scripted guacd over real TCP.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use lab_core::{ConsoleEndpoint, ConsoleProtocol, ConsoleScope, MachineState};
use lab_guac::{Instruction, LengthUnit, Parser};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::*;
use crate::images::FakeImages;

fn size() -> Value {
    json!({ "width": 1280, "height": 800, "dpi": 96, "timezone": "Europe/Berlin" })
}

async fn open(app: &TestApp, id: &str, user: &str, body: Value) -> (StatusCode, Value) {
    post(app, &format!("/api/machines/{id}/console"), user, body).await
}

fn id(m: &Value) -> String {
    m["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn console_permissions_follow_adr_0002() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", CAROL).await;
    let m = create_ready(&app, BOB, "desk").await;
    let mid = id(&m);

    let (s, v) = open(&app, &mid, BOB, size()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["protocol"], "vnc");
    assert_eq!(v["ws_url"], "/api/console/ws");
    assert_eq!(v["expires_in_secs"], 60);
    assert_eq!(v["token"].as_str().unwrap().len(), 64);

    // Someone else: 403 with a hint naming the owner.
    let (s, v) = open(&app, &mid, CAROL, size()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");
    assert!(v["hint"].as_str().unwrap().contains(BOB), "{v}");

    // Admins always can.
    let (s, _) = open(&app, &mid, ALICE, size()).await;
    assert_eq!(s, StatusCode::OK);

    // Shared: everyone it's shared with can.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{mid}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = open(&app, &mid, CAROL, size()).await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = call(
        &app,
        "POST",
        &format!("/api/machines/{mid}/console"),
        None,
        Some(size()),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{v}");
    let (s, _) = open(&app, &Uuid::new_v4().to_string(), BOB, size()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Tokens are in memory only.
    assert_eq!(app.state.consoles.len(), 3);
}

#[tokio::test]
async fn console_request_validation_and_endpoint_choice() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "srv").await;
    let mid = id(&m);

    for bad in [
        json!({ "width": 0, "height": 800, "dpi": 96 }),
        json!({ "width": 1280, "height": 800, "dpi": 9000 }),
        json!({ "width": 1280, "height": 800, "dpi": 96, "timezone": "Europe/Berlin; rm" }),
        json!({ "width": 1280 }),
    ] {
        let (s, v) = open(&app, &mid, ALICE, bad.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
        assert_api_error(&v, "invalid");
    }

    // Asking for a console the machine doesn't have: 409 naming what it does have.
    let (s, v) = open(
        &app,
        &mid,
        ALICE,
        json!({ "protocol": "ssh", "width": 800, "height": 600, "dpi": 96 }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["hint"], "Open it with VNC instead.");

    // SSH when asked for and available.
    *app.provider.consoles.lock().unwrap() = Some(vec![
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Vnc,
            scope: ConsoleScope::HostLoopback,
            host: "127.0.0.1".into(),
            port: 5901,
            password: None,
            username: None,
        },
        ConsoleEndpoint {
            protocol: ConsoleProtocol::Ssh,
            scope: ConsoleScope::GuestNetwork,
            host: "192.168.122.50".into(),
            port: 22,
            password: None,
            username: None,
        },
    ]);
    let (s, v) = open(
        &app,
        &mid,
        ALICE,
        json!({ "protocol": "ssh", "width": 800, "height": 600, "dpi": 96 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["protocol"], "ssh");

    // A SPICE-only display: 422 with the "switch it to VNC" hint.
    *app.provider.consoles.lock().unwrap() = Some(vec![ConsoleEndpoint {
        protocol: ConsoleProtocol::Spice,
        scope: ConsoleScope::HostLoopback,
        host: "127.0.0.1".into(),
        port: 5930,
        password: None,
        username: None,
    }]);
    let (s, v) = open(&app, &mid, ALICE, size()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_api_error(&v, "unsupported");
    assert_eq!(v["hint"], lab_guac::SPICE_HINT);

    // Not running: 409 "Start it first."
    app.provider
        .set_state(m["backend_ref"].as_str().unwrap(), MachineState::Stopped);
    reconciler::reconcile_once(&app.state).await.unwrap();
    let (s, v) = open(&app, &mid, ALICE, size()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["hint"], "Start it first.");
}

/// A scripted guacd on a real TCP port: answers the handshake, sends a first frame, and
/// records everything it receives. Hangs up when told `disconnect`.
async fn fake_guacd() -> (String, Arc<Mutex<Vec<Instruction>>>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(vec![]));
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let seen = seen2.clone();
            tokio::spawn(async move {
                let mut p = Parser::new(LengthUnit::CodePoints);
                let mut buf = [0u8; 4096];
                loop {
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    p.push(&buf[..n]);
                    while let Some(i) = p.next_instruction().unwrap() {
                        seen.lock().unwrap().push(i.clone());
                        let reply: &[u8] = match i.opcode.as_str() {
                            "select" => {
                                if i.args.first().is_some_and(|a| a.starts_with('$')) {
                                    b"4.args,13.VERSION_1_5_0,9.read-only;"
                                } else {
                                    b"4.args,13.VERSION_1_5_0,8.hostname,4.port,9.read-only,8.password;"
                                }
                            }
                            "connect" => {
                                b"5.ready,5.$c0ff;4.size,1.0,4.1280,3.800;4.sync,2.42,1.0;"
                            }
                            "disconnect" => return,
                            _ => b"",
                        };
                        s.write_all(reply).await.unwrap();
                    }
                }
            });
        }
    });
    (addr, seen)
}

async fn serve(app: &TestApp) -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move {
        axum::serve(
            l,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_ws(addr: SocketAddr, token: &str, user: &str) -> Ws {
    let mut req = format!("ws://{addr}/api/console/ws?token={token}")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "guacamole".parse().unwrap());
    req.headers_mut()
        .insert("origin", format!("http://{addr}").parse().unwrap());
    req.headers_mut()
        .insert(TEST_USER_HEADER, user.parse().unwrap());
    let (ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(resp.headers()["sec-websocket-protocol"], "guacamole");
    ws
}

/// Next message: `Ok(text)` or `Err((close code, reason))`.
async fn next(ws: &mut Ws) -> Result<String, (u16, String)> {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("tunnel went quiet")
            .expect("stream ended")
            .unwrap();
        match m {
            Message::Text(t) => return Ok(t.as_str().to_owned()),
            Message::Close(Some(f)) => return Err((f.code.into(), f.reason.as_str().to_owned())),
            Message::Close(None) => return Err((0, String::new())),
            _ => {}
        }
    }
}

async fn wait_audit(app: &TestApp, action: &str) -> lab_core::AuditEntry {
    for _ in 0..200 {
        let rows = db::list_audit(&app.state.db, None, 100).await.unwrap();
        if let Some(r) = rows.into_iter().find(|r| r.action == action) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {action} audit row");
}

#[tokio::test]
async fn console_tunnel_end_to_end() {
    let (guacd, seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;
    let m = create_ready(&app, ALICE, "desk").await;
    let (s, v) = open(&app, &id(&m), ALICE, size()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let token = v["token"].as_str().unwrap();

    let mut ws = connect_ws(addr, token, ALICE).await;
    // 1. the tunnel UUID, exactly as WebSocketTunnel expects it
    let first = next(&mut ws).await.unwrap();
    assert!(first.starts_with("0.,36."), "{first}");
    let mut got = lab_guac::protocol::parse_all(&first, LengthUnit::Utf16).unwrap();
    assert_eq!(got[0].opcode, "");
    let tunnel_id: Uuid = got[0].args[0].parse().unwrap();
    // 2. ready + display instructions
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    let ops: Vec<_> = got.iter().map(|i| i.opcode.as_str()).collect();
    assert_eq!(ops, ["", "ready", "size", "sync"]);
    assert_eq!(got[1].args, ["$c0ff"]);

    // guacd got the handshake: VNC to the fake endpoint, our size, timezone and name.
    {
        let seen = seen.lock().unwrap();
        let by = |op: &str| seen.iter().find(|i| i.opcode == op).cloned().unwrap();
        assert_eq!(by("select").args, ["vnc"]);
        assert_eq!(by("size").args, ["1280", "800", "96"]);
        assert_eq!(by("timezone").args, ["Europe/Berlin"]);
        assert_eq!(by("name").args, [ALICE]);
        assert_eq!(
            by("connect").args,
            ["VERSION_1_5_0", "127.0.0.1", "5900", "", ""]
        );
    }
    let open_row = wait_audit(&app, "console.open").await;
    assert_eq!(open_row.detail["protocol"], "vnc");
    assert_eq!(open_row.detail["tunnel_id"], tunnel_id.to_string());
    assert_eq!(open_row.target_id, Some(id(&m)));

    // Pings are answered by labd, not forwarded; real instructions are.
    ws.send(Message::text("0.,4.ping,13.1700000000000;"))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await.unwrap(), "0.,4.ping,13.1700000000000;");
    ws.send(Message::text("4.sync,2.42;")).await.unwrap();
    ws.send(Message::text("10.disconnect;")).await.unwrap();
    // guacd hangs up after `disconnect`: a normal close, reason "0".
    assert_eq!(next(&mut ws).await, Err((1000, "0".into())));
    {
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|i| i.opcode == "sync"));
        assert!(
            !seen.iter().any(|i| i.opcode.is_empty()),
            "pings leaked to guacd"
        );
    }
    let close_row = wait_audit(&app, "console.close").await;
    assert_eq!(close_row.detail["reason"], "client_disconnected");
    assert!(
        close_row.detail["duration_secs"].is_number(),
        "{close_row:?}"
    );
    assert_eq!(close_row.detail["tunnel_id"], tunnel_id.to_string());

    // The token was single-use.
    let mut ws = connect_ws(addr, token, ALICE).await;
    let err = next(&mut ws).await.unwrap();
    assert!(err.starts_with("5.error,"), "{err}");
    assert!(err.ends_with(",3.769;"), "{err}");
    assert_eq!(next(&mut ws).await, Err((1008, "769".into())));
}

#[tokio::test]
async fn console_tunnel_rejections() {
    let app = test_app_custom(Arc::new(FakeImages), |c| {
        // Nothing listens here.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        c.guacd_addr = l.local_addr().unwrap().to_string();
    })
    .await;
    let addr = serve(&app).await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, BOB, "desk").await;

    // Someone else's token.
    let (_, v) = open(&app, &id(&m), BOB, size()).await;
    let mut ws = connect_ws(addr, v["token"].as_str().unwrap(), ALICE).await;
    let err = next(&mut ws).await.unwrap();
    assert!(err.contains("someone else"), "{err}");
    assert_eq!(next(&mut ws).await, Err((1008, "771".into())));

    // guacd down: UPSTREAM_NOT_FOUND (519) with a hint to start it.
    let (_, v) = open(&app, &id(&m), BOB, size()).await;
    let mut ws = connect_ws(addr, v["token"].as_str().unwrap(), BOB).await;
    let err = next(&mut ws).await.unwrap();
    assert!(err.contains("guacd") && err.contains("compose"), "{err}");
    assert_eq!(next(&mut ws).await, Err((1011, "519".into())));

    // Plain HTTP (no upgrade) and a missing token: ordinary ApiErrors.
    let (s, v) = get(&app, "/api/console/ws?token=abc", BOB).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
    let (s, v) = get(&app, "/api/console/ws", BOB).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_api_error(&v, "invalid");
}

#[tokio::test]
async fn console_tunnel_inactivity_timeout_disconnects_and_frees_guard() {
    let (guacd, _seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| {
        c.guacd_addr = guacd;
        c.console_idle_timeout_secs = 1;
    })
    .await;
    let addr = serve(&app).await;
    let m = create_ready(&app, ALICE, "idle-desk").await;
    let mid: Uuid = id(&m).parse().unwrap();
    let (s, v) = open(&app, &id(&m), ALICE, size()).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let token = v["token"].as_str().unwrap();

    let mut ws = connect_ws(addr, token, ALICE).await;
    // Drain opening frames (UUID, ready, size, sync).
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    assert!(app.state.lifecycle.console_open(mid));

    // Keep sending protocol keepalives (pings, nop, sync) with no user input.
    let mut saw_idle_error = false;
    let mut closed = None;
    for i in 0..10 {
        let _ = ws
            .send(Message::text(format!(
                "0.,4.ping,1.{i};3.nop;4.sync,1.{i};"
            )))
            .await;
        match tokio::time::timeout(Duration::from_millis(250), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                if t.as_str().contains("5.error,") && t.as_str().ends_with(",3.522;") {
                    assert!(t.as_str().contains("inactivity"), "{t}");
                    saw_idle_error = true;
                }
            }
            Ok(Some(Ok(Message::Close(Some(f))))) => {
                closed = Some((u16::from(f.code), f.reason.as_str().to_owned()));
                break;
            }
            _ => {}
        }
    }
    // Drain remaining frames if close came right after error.
    while closed.is_none() {
        match next(&mut ws).await {
            Ok(t) => {
                if t.contains("5.error,") && t.ends_with(",3.522;") {
                    assert!(t.contains("inactivity"), "{t}");
                    saw_idle_error = true;
                }
            }
            Err(c) => closed = Some(c),
        }
    }
    assert!(saw_idle_error, "expected Guacamole 522 error instruction");
    assert_eq!(closed, Some((1000, "522".into())));

    let close_row = wait_audit(&app, "console.close").await;
    assert_eq!(close_row.detail["reason"], "idle_timeout");
    assert!(
        !app.state.lifecycle.console_open(mid),
        "ConsoleGuard must be freed after inactivity disconnect"
    );
}

#[tokio::test]
async fn read_only_live_join_and_fresh_watch() {
    let (guacd, seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", CAROL).await;
    let m = create_ready(&app, BOB, "watch-desk").await;
    let mid = id(&m);

    // Private machine: CAROL cannot watch even with read_only: true.
    let (s, _) = open(
        &app,
        &mid,
        CAROL,
        json!({ "width": 1024, "height": 768, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Fresh read-only watch by BOB when no interactive session is open: joined == false, read-only=true.
    let (s, v) = open(
        &app,
        &mid,
        BOB,
        json!({ "width": 1024, "height": 768, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["read_only"], true);
    assert_eq!(v["joined"], false);
    let mut ws_fresh = connect_ws(addr, v["token"].as_str().unwrap(), BOB).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws_fresh).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    // Input instructions from read-only watcher must be dropped before reaching guacd.
    ws_fresh
        .send(Message::text("3.key,2.97,1.1;10.disconnect;"))
        .await
        .unwrap();
    assert_eq!(next(&mut ws_fresh).await, Err((1000, "0".into())));
    {
        let seen = seen.lock().unwrap();
        let conn = seen.iter().find(|i| i.opcode == "connect").unwrap();
        assert_eq!(
            conn.args,
            ["VERSION_1_5_0", "127.0.0.1", "5900", "true", ""]
        );
        assert!(
            !seen.iter().any(|i| i.opcode == "key"),
            "read-only leaked key"
        );
    }

    // Share machine so CAROL can join an active interactive session by BOB.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{mid}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // BOB opens interactive console.
    let (s, v_primary) = open(&app, &mid, BOB, size()).await;
    assert_eq!(s, StatusCode::OK);
    let mut ws_primary = connect_ws(addr, v_primary["token"].as_str().unwrap(), BOB).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws_primary).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }

    // Machine endpoint reports 1 active interactive viewer.
    let (s, m_live) = get(&app, &format!("/api/machines/{mid}"), CAROL).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(m_live["active_consoles"].as_array().unwrap().len(), 1);
    assert_eq!(m_live["active_consoles"][0]["read_only"], false);

    // CAROL opens read-only watch -> joins BOB's `$c0ff` session!
    seen.lock().unwrap().clear();
    let (s, v_join) = open(
        &app,
        &mid,
        CAROL,
        json!({ "width": 1024, "height": 768, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v_join}");
    assert_eq!(v_join["read_only"], true);
    assert_eq!(v_join["joined"], true);
    let mut ws_join = connect_ws(addr, v_join["token"].as_str().unwrap(), CAROL).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws_join).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    {
        let seen = seen.lock().unwrap();
        let sel = seen.iter().find(|i| i.opcode == "select").unwrap();
        assert_eq!(sel.args, ["$c0ff"]);
        let conn = seen.iter().find(|i| i.opcode == "connect").unwrap();
        assert_eq!(conn.args, ["VERSION_1_5_0", "true"]);
    }

    // Machine endpoint now reports 2 active viewers.
    let (s, m_live) = get(&app, &format!("/api/machines/{mid}"), BOB).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(m_live["active_consoles"].as_array().unwrap().len(), 2);

    ws_join.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut ws_join).await;
    ws_primary
        .send(Message::text("10.disconnect;"))
        .await
        .unwrap();
    let _ = next(&mut ws_primary).await;
}

#[tokio::test]
async fn console_recording_end_to_end_stream_rbac_and_cleanup() {
    let (guacd, _seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;
    get(&app, "/api/me", ALICE).await; // admin
    get(&app, "/api/me", CAROL).await;
    let m = create_ready(&app, BOB, "rec-desk").await;
    let mid = id(&m);

    // Open with record: true.
    let (s, v) = open(
        &app,
        &mid,
        BOB,
        json!({ "width": 1280, "height": 800, "dpi": 96, "record": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["recording"], true);
    let rec_id = v["recording_id"].as_str().unwrap().to_owned();

    let mut ws = connect_ws(addr, v["token"].as_str().unwrap(), BOB).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }

    // Cannot delete while recording is still active (409 Conflict).
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/recordings/{rec_id}"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Close the console cleanly so the recording finalizes.
    ws.send(Message::text("10.disconnect;")).await.unwrap();
    assert_eq!(next(&mut ws).await, Err((1000, "0".into())));
    let _ = wait_audit(&app, "console.close").await;

    // List recordings for the machine.
    let (s, list) = get(&app, &format!("/api/machines/{mid}/recordings"), BOB).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], rec_id);
    assert_eq!(arr[0]["started_by"], BOB);
    assert_eq!(arr[0]["protocol"], "vnc");
    assert!(arr[0]["ended_at"].is_string());
    assert!(arr[0]["size_bytes"].as_u64().unwrap() > 0);
    assert_eq!(arr[0]["capped"], false);

    // Private machine: CAROL cannot stream the recording (403).
    let (s, _) = get(&app, &format!("/api/recordings/{rec_id}/stream"), CAROL).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Owner streams the `.guac` file and it parses cleanly as Guacamole protocol instructions.
    let req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/recordings/{rec_id}/stream"))
        .header(TEST_USER_HEADER, BOB)
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["accept-ranges"], "bytes");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    let instrs = lab_guac::protocol::parse_all(text, LengthUnit::CodePoints).unwrap();
    let ops: Vec<&str> = instrs.iter().map(|i| i.opcode.as_str()).collect();
    assert_eq!(ops, ["size", "sync"]);

    // Range request returns 206 Partial Content.
    let req = axum::http::Request::builder()
        .method("GET")
        .uri(format!("/api/recordings/{rec_id}/stream"))
        .header(TEST_USER_HEADER, BOB)
        .header("range", "bytes=0-9")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    let partial = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(partial.len(), 10);
    assert_eq!(&partial[..], &body[..10]);

    // Non-owner member cannot delete even when machine is shared.
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{mid}"),
        Some(BOB),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/recordings/{rec_id}"),
        Some(CAROL),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Owner deletes the recording -> 204, file gone, DB row gone, audit written.
    let rec_path = app
        .state
        .config
        .recordings_dir()
        .join(format!("{rec_id}.guac"));
    assert!(rec_path.exists());
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/recordings/{rec_id}"),
        Some(BOB),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(!rec_path.exists());
    let (_, list) = get(&app, &format!("/api/machines/{mid}/recordings"), BOB).await;
    assert!(list.as_array().unwrap().is_empty());
    let _ = wait_audit(&app, "recording.delete").await;

    // Record another session and verify machine deletion removes the `.guac` file from disk.
    let (_, v2) = open(
        &app,
        &mid,
        BOB,
        json!({ "width": 1280, "height": 800, "dpi": 96, "record": true }),
    )
    .await;
    let rec2_id = v2["recording_id"].as_str().unwrap().to_owned();
    let mut ws2 = connect_ws(addr, v2["token"].as_str().unwrap(), BOB).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws2).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    ws2.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut ws2).await;
    let rec2_path = app
        .state
        .config
        .recordings_dir()
        .join(format!("{rec2_id}.guac"));
    for _ in 0..50 {
        if rec2_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(rec2_path.exists());

    let (s, del_job) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{mid}"),
        Some(BOB),
        Some(json!({ "confirm_name": "rec-desk" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{del_job}");
    let done = wait_job(&app, del_job["id"].as_str().unwrap()).await;
    assert_eq!(done.state, lab_core::JobState::Succeeded);
    assert!(
        !rec2_path.exists(),
        "machine delete must remove .guac files"
    );
}

#[tokio::test]
async fn recording_preflight_blocks_when_disk_is_full() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "full-disk").await;
    let fs = Arc::new(crate::storage::FakeFs::default());
    let data = app.state.config.data_dir.clone();
    fs.mount("/", 1, "/dev/nvme0n1p1", "259:1", 100 << 30, 512 << 20);
    fs.dir(data.to_str().unwrap());
    app.state.storage.replace_fs(fs);

    let (s, v) = open(
        &app,
        &id(&m),
        ALICE,
        json!({ "width": 1024, "height": 768, "dpi": 96, "record": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "capacity");
}

#[tokio::test]
async fn hibernated_machine_rejects_console_and_preserves_recordings_across_lifecycle() {
    let (guacd, _seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;

    let m = create_ready(&app, ALICE, "hib-console").await;
    let mid = id(&m);

    // Record a short session while running.
    let (s, v) = open(
        &app,
        &mid,
        ALICE,
        json!({ "width": 1024, "height": 768, "dpi": 96, "record": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let rec_id = v["recording_id"].as_str().unwrap().to_owned();
    let mut ws = connect_ws(addr, v["token"].as_str().unwrap(), ALICE).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    ws.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut ws).await;
    let _ = wait_audit(&app, "console.close").await;

    // Wait for recording finalization.
    for _ in 0..50 {
        let (_, list) = get(&app, &format!("/api/machines/{mid}/recordings"), ALICE).await;
        if list[0]["ended_at"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Hibernate the machine.
    let hib_j = act(
        &app,
        &format!("/api/machines/{mid}/hibernate"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(hib_j.state, lab_core::JobState::Succeeded, "{hib_j:?}");

    // Both interactive open_console and read_only watch-only reject Hibernated cleanly.
    for body in [
        json!({ "width": 1024, "height": 768, "dpi": 96 }),
        json!({ "width": 1024, "height": 768, "dpi": 96, "read_only": true }),
    ] {
        let (s, v) = open(&app, &mid, ALICE, body).await;
        assert_eq!(s, StatusCode::CONFLICT, "{v}");
        assert_api_error(&v, "conflict");
        assert!(v["message"].as_str().unwrap().contains("hibernated"), "{v}");
        assert!(
            v["hint"].as_str().is_some_and(|h| h.contains("Resume")),
            "{v}"
        );
    }

    // Recordings remain accessible and streamable while hibernated.
    let (s, list) = get(&app, &format!("/api/machines/{mid}/recordings"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], rec_id);

    // Resume the machine -> recordings stay intact, active_consoles empty, and cloning produces
    // an independent fork with no inherited recordings.
    let start_j = act(
        &app,
        &format!("/api/machines/{mid}/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(start_j.state, lab_core::JobState::Succeeded, "{start_j:?}");

    let (s, fork_resp) = post(
        &app,
        &format!("/api/machines/{mid}/clone"),
        ALICE,
        json!({ "name": "hib-console-fork" }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{fork_resp}");
    let fork_id = fork_resp["machine"]["id"].as_str().unwrap().to_owned();
    let fork_j = wait_job(&app, fork_resp["job"]["id"].as_str().unwrap()).await;
    assert_eq!(fork_j.state, lab_core::JobState::Succeeded, "{fork_j:?}");

    let (_, fork_recs) = get(&app, &format!("/api/machines/{fork_id}/recordings"), ALICE).await;
    assert!(fork_recs.as_array().unwrap().is_empty(), "{fork_recs}");

    // Deleting the fork leaves parent's recording file and row completely untouched.
    let (s, del_j) = call(
        &app,
        "DELETE",
        &format!("/api/machines/{fork_id}"),
        Some(ALICE),
        Some(json!({ "confirm_name": "hib-console-fork" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{del_j}");
    let done = wait_job(&app, del_j["id"].as_str().unwrap()).await;
    assert_eq!(done.state, lab_core::JobState::Succeeded, "{done:?}");

    let rec_path = app
        .state
        .config
        .recordings_dir()
        .join(format!("{rec_id}.guac"));
    assert!(rec_path.exists());
    let (_, parent_recs) = get(&app, &format!("/api/machines/{mid}/recordings"), ALICE).await;
    assert_eq!(parent_recs.as_array().unwrap().len(), 1);
}

async fn open_build(app: &TestApp, job_id: Uuid, user: &str, body: Value) -> (StatusCode, Value) {
    post(
        app,
        &format!("/api/images/builds/{job_id}/console"),
        user,
        body,
    )
    .await
}

async fn insert_build_job(
    db: &db::Db,
    user_id: Uuid,
    kind: lab_core::JobKind,
    state: lab_core::JobState,
    steps: Vec<String>,
    step_index: Option<u32>,
    step_label: Option<&str>,
) -> Uuid {
    let now = db::now();
    let id = Uuid::new_v4();
    let step_count = (!steps.is_empty()).then_some(steps.len() as u32);
    db::insert_job(
        db,
        &lab_core::Job {
            id,
            kind,
            state,
            machine_id: None,
            user_id,
            message: "Building image".into(),
            progress: Some(0.4),
            eta_seconds: None,
            step_index,
            step_count,
            step_label: step_label.map(str::to_owned),
            steps,
            error: None,
            created_at: now,
            updated_at: now,
        },
    )
    .await
    .unwrap();
    id
}

async fn create_fake_build_vm(provider: &FakeProvider, vm_name: &str) {
    provider
        .create(&lab_core::CreateSpec {
            backend_name: vm_name.to_owned(),
            os: lab_core::OsFamily::Windows,
            os_variant: "win11-24h2".into(),
            resources: Resources {
                vcpus: 4,
                memory_mib: 4096,
                disk_gib: 40,
            },
            base_image: None,
            install_media: vec!["/tmp/fake-win11.iso".into()],
            network: "default".into(),
        })
        .await
        .unwrap();
    provider.start(vm_name).await.unwrap();
}

#[tokio::test]
async fn build_console_admin_opens_tunnels_joins_and_forbids_non_admin() {
    let (guacd, seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;

    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let (_, _bob) = get(&app, "/api/me", BOB).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();

    let job_id = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::golden::build_steps_plan(),
        Some(3),
        Some("Installing Windows"),
    )
    .await;
    let vm_name = "tl-golden-win11-24h2-a1b2";
    create_fake_build_vm(&app.provider, vm_name).await;
    db::register_active_build_vm(&app.state.db, db::LOCAL_NODE_ID, vm_name, Some(job_id))
        .await
        .unwrap();

    // Non-admin member gets 403 Forbidden.
    let (s, v) = open_build(
        &app,
        job_id,
        BOB,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_api_error(&v, "forbidden");

    // Admin opens build console; `record: true` is forced to false.
    let (s, v) = open_build(
        &app,
        job_id,
        ALICE,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true, "record": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["protocol"], "vnc");
    assert_eq!(v["ws_url"], "/api/console/ws");
    assert_eq!(v["read_only"], true);
    assert_eq!(v["recording"], false);
    assert!(v["recording_id"].is_null());
    assert_eq!(v["joined"], false);

    // Connect over WebSocket and verify tunnel + audit + ActiveConsoles join.
    let mut ws1 = connect_ws(addr, v["token"].as_str().unwrap(), ALICE).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut ws1).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    let open_audit = wait_audit(&app, "image.build.console.open").await;
    assert_eq!(open_audit.target_kind, "job");
    assert_eq!(
        open_audit.target_id.as_deref(),
        Some(job_id.to_string().as_str())
    );
    assert_eq!(open_audit.detail["vm_name"], vm_name);
    assert_eq!(open_audit.detail["read_only"], true);

    // Second read-only viewer joins the active guacd connection instead of kicking the first off.
    let (s, v2) = open_build(
        &app,
        job_id,
        ALICE,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v2}");
    assert_eq!(v2["joined"], true);
    let mut ws2 = connect_ws(addr, v2["token"].as_str().unwrap(), ALICE).await;
    let mut got2 = vec![];
    while got2.len() < 4 {
        got2.extend(
            lab_guac::protocol::parse_all(&next(&mut ws2).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|i| i.opcode == "select" && i.args == ["$c0ff"]),
        "second viewer must join active guacd connection id"
    );

    ws2.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut ws2).await;
    ws1.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut ws1).await;

    let close_audit = wait_audit(&app, "image.build.console.close").await;
    assert_eq!(close_audit.target_kind, "job");
    assert_eq!(
        close_audit.target_id.as_deref(),
        Some(job_id.to_string().as_str())
    );
    assert_eq!(close_audit.detail["vm_name"], vm_name);

    // Ticket issued before build VM disappears is rejected cleanly on WS upgrade.
    let (s, v3) = open_build(
        &app,
        job_id,
        ALICE,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v3}");
    db::clear_active_build_vm(&app.state.db, db::LOCAL_NODE_ID, vm_name)
        .await
        .unwrap();
    let mut ws3 = connect_ws(addr, v3["token"].as_str().unwrap(), ALICE).await;
    let err_frame = next(&mut ws3).await.unwrap();
    let parsed = lab_guac::protocol::parse_all(&err_frame, LengthUnit::Utf16).unwrap();
    assert_eq!(parsed[0].opcode, "error");
    assert_eq!(parsed[0].args[1], "516"); // ResourceNotFound
}

#[tokio::test]
async fn build_console_allows_admin_cookie_and_blocks_bearer_token() {
    use axum::http::header;
    use lab_core::TokenScope;

    let dir = tempfile::tempdir().unwrap();
    let test_db = db::TestDb::create().await.unwrap();
    let config = crate::config::Config {
        data_dir: dir.path().to_owned(),
        database_url: test_db.url.clone(),
        ..crate::config::Config::default()
    };
    let db = test_db.pool.clone();
    db::ensure_local_node(
        &db,
        lab_core::ProviderKind::Libvirt,
        config.memory_reserve_mib,
    )
    .await
    .unwrap();
    let provider = Arc::new(FakeProvider::new());
    let nodes = Arc::new(crate::providers::NodeRegistry::new());
    nodes.register(Arc::new(crate::providers::NodeHandle::local(
        db::LOCAL_NODE_ID,
        "Local host",
        provider.clone(),
        config.memory_reserve_mib,
    )));
    let auth = Arc::new(crate::auth::CompositeAuth::with_options(
        db.clone(),
        None,
        true,
        true,
    ));
    let state = crate::state::AppState::try_new(crate::state::Deps {
        config,
        db: db.clone(),
        nodes,
        auth,
        probe: Arc::new(crate::capacity::FixedProbe::new(roomy_host())),
        images: Arc::new(FakeImages),
        secrets: Arc::new(crate::secrets::SecretBox::ephemeral()),
    })
    .unwrap();
    crate::lifecycle::init(&state).await.unwrap();
    let router = crate::app(state.clone());

    // Create admin user, a local browser session cookie, and a full-scope API token.
    let (admin, _) = db::upsert_user(&db, ALICE, "alice").await.unwrap();
    let (_, raw_session) = db::create_session(&db, admin.id, time::Duration::hours(1))
        .await
        .unwrap();
    let (_, raw_token) = db::create_token(
        &db,
        admin.id,
        "admin-all-scopes",
        TokenScope::ALL,
        None,
        None,
    )
    .await
    .unwrap();

    let job_id = insert_build_job(
        &db,
        admin.id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::golden::build_steps_plan(),
        Some(3),
        Some("Installing Windows"),
    )
    .await;
    let vm_name = "tl-golden-win11-cookie";
    create_fake_build_vm(&provider, vm_name).await;
    db::register_active_build_vm(&db, db::LOCAL_NODE_ID, vm_name, Some(job_id))
        .await
        .unwrap();

    let body = json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }).to_string();

    // Admin session cookie succeeds.
    let cookie_req = Request::builder()
        .method("POST")
        .uri(format!("/api/images/builds/{job_id}/console"))
        .header(
            header::COOKIE,
            format!(
                "{}={raw_session}",
                crate::auth_local::INSECURE_LAN_SESSION_COOKIE_NAME
            ),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.clone()))
        .unwrap();
    let cookie_resp = router.clone().oneshot(cookie_req).await.unwrap();
    assert_eq!(cookie_resp.status(), StatusCode::OK);

    // Admin Bearer API token with all scopes is hard-blocked (403).
    let bearer_req = Request::builder()
        .method("POST")
        .uri(format!("/api/images/builds/{job_id}/console"))
        .header(header::AUTHORIZATION, format!("Bearer {raw_token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let bearer_resp = router.clone().oneshot(bearer_req).await.unwrap();
    assert_eq!(bearer_resp.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(bearer_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_api_error(&v, "forbidden");
}

#[tokio::test]
async fn build_console_job_state_and_phase_errors() {
    let app = test_app().await;
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    let req = json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true });

    // Unknown job -> 404.
    let (s, v) = open_build(&app, Uuid::new_v4(), ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_api_error(&v, "not_found");

    // Non-build job -> 409.
    let other_job = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::CreateMachine,
        lab_core::JobState::Running,
        vec![],
        None,
        None,
    )
    .await;
    let (s, v) = open_build(&app, other_job, ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");

    // Finished build job -> 409.
    let finished_job = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Succeeded,
        crate::images::golden::build_steps_plan(),
        Some(7),
        Some("Removing the build machine"),
    )
    .await;
    let (s, v) = open_build(&app, finished_job, ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    assert!(
        v["message"].as_str().unwrap().contains("ended"),
        "expected ended message: {v}"
    );

    // Queued build job -> 409 pre-boot message.
    let queued_job = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Queued,
        crate::images::golden::build_steps_plan(),
        None,
        None,
    )
    .await;
    let (s, v) = open_build(&app, queued_job, ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("hasn't started yet"),
        "expected pre-boot message: {v}"
    );

    // Running build job before VM is registered -> 409 pre-boot message.
    let pre_boot_job = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::golden::build_steps_plan(),
        Some(0),
        Some("Writing the answer file"),
    )
    .await;
    let (s, v) = open_build(&app, pre_boot_job, ALICE, req.clone()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("hasn't started yet"),
        "expected pre-boot message: {v}"
    );

    // Running build job in post-shutdown phase ("Saving the golden image") -> 409 post-shutdown message.
    let saving_job = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::golden::build_steps_plan(),
        Some(6),
        Some("Saving the golden image"),
    )
    .await;
    db::register_active_build_vm(
        &app.state.db,
        db::LOCAL_NODE_ID,
        "tl-golden-shut-down",
        Some(saving_job),
    )
    .await
    .unwrap();
    let (s, v) = open_build(&app, saving_job, ALICE, req).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("shut down to save the image"),
        "expected post-shutdown message: {v}"
    );
}

#[tokio::test]
async fn concurrent_builds_resolve_distinct_vms_and_sessions() {
    let (guacd, _seen) = fake_guacd().await;
    let app = test_app_custom(Arc::new(FakeImages), |c| c.guacd_addr = guacd).await;
    let addr = serve(&app).await;

    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();

    let job_a = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::golden::build_steps_plan(),
        Some(3),
        Some("Installing Windows"),
    )
    .await;
    let job_b = insert_build_job(
        &app.state.db,
        alice_id,
        lab_core::JobKind::BuildGolden,
        lab_core::JobState::Running,
        crate::images::desktop::steps_plan(),
        Some(2),
        Some("Installing the desktop"),
    )
    .await;

    let vm_a = "tl-golden-win11-aaaa";
    let vm_b = "tl-golden-ubuntu-bbbb";
    create_fake_build_vm(&app.provider, vm_a).await;
    create_fake_build_vm(&app.provider, vm_b).await;
    db::register_active_build_vm(&app.state.db, db::LOCAL_NODE_ID, vm_a, Some(job_a))
        .await
        .unwrap();
    db::register_active_build_vm(&app.state.db, db::LOCAL_NODE_ID, vm_b, Some(job_b))
        .await
        .unwrap();

    let req = json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true });
    let (sa, va) = open_build(&app, job_a, ALICE, req.clone()).await;
    assert_eq!(sa, StatusCode::OK, "{va}");
    let (sb, vb) = open_build(&app, job_b, ALICE, req.clone()).await;
    assert_eq!(sb, StatusCode::OK, "{vb}");

    // Verify each issued ticket targets its own distinct VM and job_id.
    let ticket_a = app
        .state
        .consoles
        .redeem(va["token"].as_str().unwrap())
        .unwrap();
    let ticket_b = app
        .state
        .consoles
        .redeem(vb["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(ticket_a.backend_ref, vm_a);
    assert_eq!(ticket_a.target.session_key(), job_a);
    assert_eq!(ticket_b.backend_ref, vm_b);
    assert_eq!(ticket_b.target.session_key(), job_b);

    // Connect a live session for job_a and verify ActiveConsoles isolates job_a vs job_b.
    let (_, va2) = open_build(&app, job_a, ALICE, req.clone()).await;
    let mut wsa = connect_ws(addr, va2["token"].as_str().unwrap(), ALICE).await;
    let mut got = vec![];
    while got.len() < 4 {
        got.extend(
            lab_guac::protocol::parse_all(&next(&mut wsa).await.unwrap(), LengthUnit::Utf16)
                .unwrap(),
        );
    }

    let (sa3, va3) = open_build(&app, job_a, ALICE, req.clone()).await;
    assert_eq!(sa3, StatusCode::OK, "{va3}");
    assert_eq!(va3["joined"], true);

    let (sb2, vb2) = open_build(&app, job_b, ALICE, req).await;
    assert_eq!(sb2, StatusCode::OK, "{vb2}");
    assert_eq!(vb2["joined"], false);

    wsa.send(Message::text("10.disconnect;")).await.unwrap();
    let _ = next(&mut wsa).await;
}

#[tokio::test]
async fn creating_machine_allows_read_only_watch_and_rejects_interactive() {
    let app = test_app().await;
    let m = create_ready(&app, ALICE, "first-boot").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();
    let mid_str = mid.to_string();

    // Put the machine into Creating state (simulating first-boot wait_ready).
    db::set_machine_state(&app.state.db, mid, &MachineState::Creating, None)
        .await
        .unwrap();

    // Interactive console (read_only: false) is rejected with 409.
    let (s, v) = open(&app, &mid_str, ALICE, size()).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("still being set up"),
        "{v}"
    );

    // Read-only watch mode succeeds when a VNC console exists.
    let (s, v) = open(
        &app,
        &mid_str,
        ALICE,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["protocol"], "vnc");
    assert_eq!(v["read_only"], true);

    // Read-only watch mode returns 409 when no console is available yet.
    *app.provider.consoles.lock().unwrap() = Some(vec![]);
    let (s, v) = open(
        &app,
        &mid_str,
        ALICE,
        json!({ "width": 1280, "height": 800, "dpi": 96, "read_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_api_error(&v, "conflict");
}
