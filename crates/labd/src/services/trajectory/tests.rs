use std::sync::Arc;

use uuid::Uuid;

use super::store::sanitize_args_redacted;
use super::*;
use crate::api::recordings::{recording_file_path, trajectory_file_path};
use crate::db;

#[test]
fn sanitize_args_redacted_scrubs_nested_sensitive_keys() {
    let mut val = serde_json::json!({
        "secret_ref": "pack:app/api_key",
        "password": "super-secret-password",
        "nested": {
            "text": "do-not-store",
            "safe_key": 42
        },
        "items": [
            { "token": "lab_deadbeef" }
        ]
    });
    sanitize_args_redacted(&mut val);
    assert_eq!(val["secret_ref"], "pack:app/api_key");
    assert_eq!(val["password"], "<redacted>");
    assert_eq!(val["nested"]["text"], "<redacted>");
    assert_eq!(val["nested"]["safe_key"], 42);
    assert_eq!(val["items"][0]["token"], "<redacted>");
}

#[tokio::test]
async fn headless_recording_end_to_end_with_trajectory_and_pause_blanking() {
    use axum::http::StatusCode;
    use lab_guac::{Instruction, LengthUnit, Parser};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::images::FakeImages;
    use crate::services::hitl::test_helpers::{ALICE, call, create_ready, get, post};
    use crate::test_support::test_app_custom;

    // Start a minimal mock guacd server over loopback TCP.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let guacd_addr = listener.local_addr().expect("local addr").to_string();
    let (saw_read_only_tx, saw_read_only_rx) = tokio::sync::oneshot::channel::<bool>();
    let (frame1_acked_tx, frame1_acked_rx) = tokio::sync::oneshot::channel::<()>();
    let (send_paused_tx, send_paused_rx) = tokio::sync::oneshot::channel::<()>();
    let (paused_acked_tx, paused_acked_rx) = tokio::sync::oneshot::channel::<()>();
    let (send_resumed_tx, send_resumed_rx) = tokio::sync::oneshot::channel::<()>();
    let (resumed_acked_tx, resumed_acked_rx) = tokio::sync::oneshot::channel::<()>();

    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut parser = Parser::new(LengthUnit::CodePoints);
        let mut buf = [0u8; 4096];

        // Helper: read until parser yields an instruction.
        let read_one = async |sock: &mut tokio::net::TcpStream,
                              parser: &mut Parser,
                              buf: &mut [u8]|
               -> Option<Instruction> {
            loop {
                if let Some(ins) = parser.next_instruction().expect("parse guac") {
                    return Some(ins);
                }
                let n = sock.read(buf).await.ok()?;
                if n == 0 {
                    return None;
                }
                parser.push(&buf[..n]);
            }
        };

        let select = read_one(&mut sock, &mut parser, &mut buf)
            .await
            .expect("select");
        assert_eq!(select.opcode, "select");
        assert_eq!(select.args, vec!["vnc"]);

        let args_ins = Instruction::new(
            "args",
            vec!["VERSION_1_5_0", "hostname", "port", "read-only"],
        );
        sock.write_all(args_ins.to_string().as_bytes())
            .await
            .expect("write args");

        // Read client handshake replies (`size`, `audio`, `video`, `image`, `timezone`, `name`, `connect`).
        let saw_read_only = loop {
            let ins = read_one(&mut sock, &mut parser, &mut buf)
                .await
                .expect("handshake ins");
            if ins.opcode == "connect" {
                // Guacamole 1.5 connect args: [VERSION_1_5_0, hostname, port, read-only]
                break ins.args.get(3).map(String::as_str) == Some("true");
            }
        };
        let _ = saw_read_only_tx.send(saw_read_only);

        // 1) Send `ready` + visible canvas frame + `sync` and wait for ack.
        let ready = Instruction::new("ready", vec!["$headless-test-conn"]);
        let visible = Instruction::new("rect", vec!["0", "0", "0", "800", "600"]);
        let sync1 = Instruction::new("sync", vec!["100"]);
        sock.write_all(format!("{ready}{visible}{sync1}").as_bytes())
            .await
            .expect("write frame 1");
        let ack1 = read_one(&mut sock, &mut parser, &mut buf)
            .await
            .expect("ack 1");
        assert_eq!(ack1.opcode, "sync");
        let _ = frame1_acked_tx.send(());

        // 2) Wait until test pauses recording, then emit a secret-window frame that MUST be blanked.
        let _ = send_paused_rx.await;
        let secret_frame = Instruction::new("rect", vec!["0", "11", "22", "333", "444"]);
        let sync2 = Instruction::new("sync", vec!["200"]);
        sock.write_all(format!("{secret_frame}{sync2}").as_bytes())
            .await
            .expect("write paused frame");
        let ack2 = read_one(&mut sock, &mut parser, &mut buf)
            .await
            .expect("ack 2");
        assert_eq!(ack2.opcode, "sync");
        let _ = paused_acked_tx.send(());

        // 3) Wait until test drops pause guard, then emit a post-resume frame that MUST be recorded.
        let _ = send_resumed_rx.await;
        let resumed_frame = Instruction::new("rect", vec!["0", "55", "66", "777", "888"]);
        let sync3 = Instruction::new("sync", vec!["300"]);
        sock.write_all(format!("{resumed_frame}{sync3}").as_bytes())
            .await
            .expect("write resumed frame");
        let ack3 = read_one(&mut sock, &mut parser, &mut buf)
            .await
            .expect("ack 3");
        assert_eq!(ack3.opcode, "sync");
        let _ = resumed_acked_tx.send(());

        while let Some(ins) = read_one(&mut sock, &mut parser, &mut buf).await {
            if ins.opcode == "disconnect" {
                break;
            }
        }
    });

    let app2 = test_app_custom(Arc::new(FakeImages), move |c| {
        c.guacd_addr = guacd_addr;
    })
    .await;

    let m = create_ready(&app2, ALICE, "rec-vm").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

    // 1. Start headless recording.
    let (status, start_body) = post(
        &app2,
        &format!("/api/machines/{mid}/recordings/headless/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{start_body}");
    let rec_id: Uuid = start_body["recording_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(start_body["protocol"], "vnc");
    assert!(saw_read_only_rx.await.unwrap());
    assert!(app2.state.active_consoles.is_recording_active(rec_id));

    // 2. Duplicate start returns 409 Conflict.
    let (status, _) = post(
        &app2,
        &format!("/api/machines/{mid}/recordings/headless/start"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 3. DELETE while recording is active returns 409 Conflict.
    let (status, _) = call(
        &app2,
        "DELETE",
        &format!("/api/recordings/{rec_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // 4. Append trajectory events while recording is active -> gets recording_id + guac_offset_ms + JSONL sidecar.
    let ev1 = append_event(
        &app2.state,
        NewTrajectoryEvent {
            machine_id: mid,
            actor: ALICE.into(),
            tool: "guest_act".into(),
            intent: Some("click login button".into()),
            args_redacted: json!({ "steps": 2, "password": "must-be-redacted" }),
            settled: Some(true),
            changed_ratio: Some(0.15),
            pre_hash: Some("aaaa".into()),
            post_hash: Some("bbbb".into()),
            error: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(ev1.seq, 1);
    assert!(ev1.guac_offset_ms.is_some());
    assert_eq!(ev1.args_redacted["password"], "<redacted>");

    let ev2 = append_event(
        &app2.state,
        NewTrajectoryEvent {
            machine_id: mid,
            actor: ALICE.into(),
            tool: "guest_mouse".into(),
            intent: Some("scroll feed".into()),
            args_redacted: json!({ "x": 100, "y": 200 }),
            settled: None,
            changed_ratio: None,
            pre_hash: None,
            post_hash: None,
            error: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(ev2.seq, 2);

    // 4b. Verify pause-blanking: frames emitted while a pause guard is held are dropped from `.guac`,
    //     while frames before and after the pause are recorded.
    frame1_acked_rx.await.expect("frame 1 acked");
    {
        let _pause_guard = app2.state.active_consoles.pause_recordings(mid);
        assert!(app2.state.active_consoles.is_recording_paused(mid));
        let _ = send_paused_tx.send(());
        paused_acked_rx.await.expect("paused frame acked");
    }
    assert!(!app2.state.active_consoles.is_recording_paused(mid));
    let _ = send_resumed_tx.send(());
    resumed_acked_rx.await.expect("resumed frame acked");

    // 5. Stop headless recording cleanly.
    let (status, stop_body) = post(
        &app2,
        &format!("/api/machines/{mid}/recordings/headless/stop"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stop_body}");
    assert_eq!(stop_body["stopped"], true);
    assert_eq!(stop_body["recording_id"], rec_id.to_string());
    server_task.await.unwrap();

    // Second stop is idempotent.
    let (status, stop_again) = post(
        &app2,
        &format!("/api/machines/{mid}/recordings/headless/stop"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stop_again}");
    assert_eq!(stop_again["stopped"], false);

    // 6. Verify .guac and .jsonl files on disk + finalized DB row.
    let guac_path = recording_file_path(&app2.state, rec_id);
    let jsonl_path = trajectory_file_path(&app2.state, rec_id);
    let guac_contents = tokio::fs::read_to_string(&guac_path)
        .await
        .expect("read guac");
    assert!(
        guac_contents.contains("4.rect,1.0,1.0,1.0,3.800,3.600;"),
        "pre-pause visible frame missing: {guac_contents}"
    );
    assert!(
        !guac_contents.contains("3.333,3.444"),
        "paused secret frame leaked into recording: {guac_contents}"
    );
    assert!(
        guac_contents.contains("4.rect,1.0,2.55,2.66,3.777,3.888;"),
        "post-resume visible frame missing: {guac_contents}"
    );
    let jsonl_contents = tokio::fs::read_to_string(&jsonl_path).await.unwrap();
    assert_eq!(jsonl_contents.lines().count(), 2);
    assert!(!jsonl_contents.contains("must-be-redacted"));

    let (rec_row, _) = db::get_recording(&app2.state.db, rec_id)
        .await
        .unwrap()
        .unwrap();
    assert!(rec_row.ended_at.is_some());
    assert!(rec_row.size_bytes > 0);

    // 7. Query both trajectory HTTP endpoints.
    let (status, rec_traj) = get(
        &app2,
        &format!("/api/recordings/{rec_id}/trajectory"),
        ALICE,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rec_traj}");
    assert_eq!(rec_traj.as_array().unwrap().len(), 2);
    assert_eq!(rec_traj[0]["seq"], 1);
    assert_eq!(rec_traj[1]["seq"], 2);

    let (status, machine_traj) =
        get(&app2, &format!("/api/machines/{mid}/trajectory"), ALICE).await;
    assert_eq!(status, StatusCode::OK, "{machine_traj}");
    assert_eq!(machine_traj.as_array().unwrap().len(), 2);

    // 8. DELETE /api/recordings/{id} deletes both .guac and .jsonl and cascades trajectory rows.
    let (status, _) = call(
        &app2,
        "DELETE",
        &format!("/api/recordings/{rec_id}"),
        Some(ALICE),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!guac_path.exists());
    assert!(!jsonl_path.exists());
    let (status, machine_traj_after) =
        get(&app2, &format!("/api/machines/{mid}/trajectory"), ALICE).await;
    assert_eq!(status, StatusCode::OK);
    assert!(machine_traj_after.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_append_event_allocates_strictly_unique_monotonic_seq_numbers() {
    use crate::services::hitl::test_helpers::{ALICE, create_ready, get};
    use crate::test_support::test_app;

    const N: usize = 16;

    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    let m = create_ready(&app, ALICE, "traj-race").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

    let mut set = tokio::task::JoinSet::new();
    for i in 0..N {
        let st = app.state.clone();
        set.spawn(async move {
            append_event(
                &st,
                NewTrajectoryEvent {
                    machine_id: mid,
                    actor: ALICE.into(),
                    tool: "guest_act".into(),
                    intent: Some(format!("step-{i}")),
                    args_redacted: serde_json::json!({ "idx": i }),
                    settled: Some(true),
                    changed_ratio: Some(0.1),
                    pre_hash: None,
                    post_hash: None,
                    error: None,
                },
            )
            .await
            .unwrap()
            .seq
        });
    }
    let mut seqs = Vec::with_capacity(N);
    while let Some(res) = set.join_next().await {
        seqs.push(res.unwrap());
    }
    seqs.sort_unstable();
    let expected: Vec<u64> = (1..=(N as u64)).collect();
    assert_eq!(
        seqs, expected,
        "concurrent append_event calls must allocate strictly unique 1..=N seq values"
    );
}
