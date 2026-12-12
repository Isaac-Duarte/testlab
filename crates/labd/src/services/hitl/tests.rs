use lab_core::LabError;
use uuid::Uuid;

use self::test_helpers::{ALICE, BOB, create_ready, get, post};
use super::*;
use crate::auth::CurrentUser;
use crate::test_support::test_app;

pub(crate) mod test_helpers {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use crate::test_support::{TEST_USER_HEADER, TestApp};

    pub(crate) const ALICE: &str = "alice@example.com";
    pub(crate) const BOB: &str = "bob@example.com";

    pub(crate) async fn call(
        app: &TestApp,
        method: &str,
        uri: &str,
        user: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(u) = user {
            req = req.header(TEST_USER_HEADER, u);
        }
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let resp = app.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, v)
    }

    pub(crate) async fn get(app: &TestApp, uri: &str, user: &str) -> (StatusCode, Value) {
        call(app, "GET", uri, Some(user), None).await
    }

    pub(crate) async fn post(
        app: &TestApp,
        uri: &str,
        user: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        call(app, "POST", uri, Some(user), Some(body)).await
    }

    pub(crate) async fn create_ready(app: &TestApp, user: &str, name: &str) -> Value {
        let (s, v) = post(
            app,
            "/api/machines",
            user,
            json!({
                "name": name,
                "os": "linux",
                "os_variant": "ubuntu-24.04",
                "size": "small",
            }),
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "create {name}: {v}");
        let jid = v["job"]["id"].as_str().unwrap().to_owned();
        let mid = v["machine"]["id"].as_str().unwrap().to_owned();
        for _ in 0..200 {
            let (_, j) = get(app, &format!("/api/jobs/{jid}"), user).await;
            let state = j["state"].as_str().unwrap();
            if state == "succeeded" {
                let (_, m) = get(app, &format!("/api/machines/{mid}"), user).await;
                return m;
            }
            assert!(
                state != "failed" && state != "cancelled",
                "create {name} job ended in {state}: {j}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("create {name} job timed out");
    }
}

#[test]
fn hitl_manager_pause_verifier_lock_and_generation() {
    let mgr = HitlManager::default();
    let mid = Uuid::new_v4();
    let aid = Uuid::new_v4();

    assert_eq!(mgr.is_paused(mid), None);
    assert!(mgr.require_unpaused(mid).is_ok());
    assert_eq!(mgr.resume_generation(mid), 0);

    // Acquiring a verifier lock pauses agent input and releases cleanly on drop.
    let guard = mgr.acquire_verifier_lock(mid).unwrap();
    assert!(mgr.is_verifier_locked(mid));
    assert!(mgr.is_paused(mid).is_some());
    let err = mgr.require_unpaused(mid).unwrap_err();
    assert!(err.to_string().contains("hitl_paused"));
    // Second verifier lock conflicts.
    assert!(matches!(
        mgr.acquire_verifier_lock(mid),
        Err(LabError::Conflict { .. })
    ));
    drop(guard);

    assert!(!mgr.is_verifier_locked(mid));
    assert_eq!(mgr.is_paused(mid), None);

    // HITL approval pause blocks verifier lock and agent input until synced clear.
    mgr.set_approval_paused(mid, aid);
    assert_eq!(mgr.is_paused(mid), Some(aid));
    assert!(matches!(
        mgr.acquire_verifier_lock(mid),
        Err(LabError::Conflict { .. })
    ));

    mgr.sync_pending_approval(mid, None);
    assert_eq!(mgr.is_paused(mid), None);
    assert_eq!(mgr.bump_resume_generation(mid), 1);
    assert_eq!(mgr.resume_generation(mid), 1);
}

#[test]
fn console_deep_link_is_human_web_route_only() {
    let id = Uuid::nil();
    assert_eq!(
        machine_console_deep_link(id),
        "/machines/00000000-0000-0000-0000-000000000000"
    );
}

#[tokio::test]
async fn hitl_lifecycle_token_rejection_and_restart_recovery() {
    use axum::http::StatusCode;
    use lab_core::TokenScope;
    use serde_json::json;

    use crate::auth::{AuthMethod, TokenClaims};

    let app = test_app().await;
    let m = create_ready(&app, ALICE, "hitl-vm").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();
    let other = create_ready(&app, ALICE, "other-vm").await;
    let other_id: Uuid = other["id"].as_str().unwrap().parse().unwrap();

    // 1. Request human takeover via HTTP.
    let (status, body) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/request"),
        ALICE,
        json!({
            "reason": "2FA code required",
            "action_summary": "Enter OTP on SSO prompt"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let approval_id: Uuid = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(body["status"], "pending");
    assert_eq!(body["console_url"], format!("/machines/{mid}"));
    assert!(app.state.hitl.is_paused(mid).is_some());

    // 2. GET /api/machines/{id}/hitl returns paused state + approval list.
    let (status, state_body) = get(&app, &format!("/api/machines/{mid}/hitl"), ALICE).await;
    assert_eq!(status, StatusCode::OK, "{state_body}");
    assert_eq!(state_body["paused"], true);
    assert_eq!(state_body["active_approval_id"], approval_id.to_string());
    assert_eq!(state_body["approvals"].as_array().unwrap().len(), 1);

    // 3. GET /api/machines/{id}/hitl/{approval_id} works on owning machine and 404s on another.
    let (status, single) = get(
        &app,
        &format!("/api/machines/{mid}/hitl/{approval_id}"),
        ALICE,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{single}");
    assert_eq!(single["id"], approval_id.to_string());

    let (status, _) = get(
        &app,
        &format!("/api/machines/{other_id}/hitl/{approval_id}"),
        ALICE,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 4. Defense-in-depth (ADR-0006): Bearer API tokens are rejected with 403 on takeover & resume.
    let alice_user = crate::db::get_user_by_login(&app.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let token_user = CurrentUser::new(
        alice_user,
        AuthMethod::ApiToken(TokenClaims {
            id: Uuid::new_v4(),
            name: "cua-bot".into(),
            token_prefix: "lab_12345678".into(),
            scopes: vec![TokenScope::Guest, TokenScope::Read, TokenScope::Vm],
            machine_prefix: None,
            allowed_secret_refs: None,
        }),
    );
    assert!(matches!(
        takeover(&app.state, &token_user, mid, approval_id).await,
        Err(LabError::Forbidden { .. })
    ));
    assert!(matches!(
        resume(
            &app.state,
            &token_user,
            mid,
            approval_id,
            &HitlResumeRequest {
                approved: true,
                note: None
            }
        )
        .await,
        Err(LabError::Forbidden { .. })
    ));

    // 5. Non-owner without share cannot take over.
    let _ = get(&app, "/api/me", BOB).await;
    let (status, _) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
        BOB,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 6. Restart recovery: reset in-memory warm cache and verify PG restores pending pause.
    app.state.hitl.reset_warm_cache();
    assert!(!app.state.hitl.is_warmed());
    assert_eq!(app.state.hitl.is_paused(mid), None);
    assert_eq!(
        app.state
            .hitl
            .is_paused_checked(&app.state.db, mid)
            .await
            .unwrap(),
        Some(approval_id)
    );
    assert!(app.state.hitl.is_warmed());
    assert_eq!(app.state.hitl.is_paused(mid), Some(approval_id));

    // 7. Human takeover succeeds and keeps machine paused.
    let (status, took) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/{approval_id}/takeover"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{took}");
    assert_eq!(took["status"], "pending");
    assert_eq!(app.state.hitl.is_paused(mid), Some(approval_id));

    // 8. Human resume approves, clears pause, bumps resume_generation, and forbids double-resolve.
    let gen_before = app.state.hitl.resume_generation(mid);
    let (status, resumed) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
        ALICE,
        json!({ "approved": true, "note": "Completed 2FA" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "approved");
    assert_eq!(resumed["resolved_by"], ALICE);
    assert!(resumed["resolved_at"].is_string());
    assert_eq!(app.state.hitl.is_paused(mid), None);
    assert_eq!(app.state.hitl.resume_generation(mid), gen_before + 1);

    let (status, _) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/{approval_id}/resume"),
        ALICE,
        json!({ "approved": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn hitl_warm_cache_loads_once_and_skips_db_on_unpaused_hot_path() {
    use axum::http::StatusCode;
    use serde_json::json;

    let app = test_app().await;
    let paused_vm = create_ready(&app, ALICE, "warm-paused-vm").await;
    let paused_id: Uuid = paused_vm["id"].as_str().unwrap().parse().unwrap();
    let unpaused_vm = create_ready(&app, ALICE, "warm-unpaused-vm").await;
    let unpaused_id: Uuid = unpaused_vm["id"].as_str().unwrap().parse().unwrap();

    // Open two pending approvals on paused_vm so we verify DISTINCT ON picks the newest one.
    let (s, first) = post(
        &app,
        &format!("/api/machines/{paused_id}/hitl/request"),
        ALICE,
        json!({ "reason": "first prompt" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{first}");
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let (s, second) = post(
        &app,
        &format!("/api/machines/{paused_id}/hitl/request"),
        ALICE,
        json!({ "reason": "second prompt" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{second}");
    let newest_approval_id: Uuid = second["id"].as_str().unwrap().parse().unwrap();

    // Create and immediately resolve an approval on unpaused_vm so resolved rows are ignored.
    let (s, resolved_req) = post(
        &app,
        &format!("/api/machines/{unpaused_id}/hitl/request"),
        ALICE,
        json!({ "reason": "already handled" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{resolved_req}");
    let resolved_id: Uuid = resolved_req["id"].as_str().unwrap().parse().unwrap();
    let (s, _) = post(
        &app,
        &format!("/api/machines/{unpaused_id}/hitl/{resolved_id}/resume"),
        ALICE,
        json!({ "approved": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // (a) Fresh HitlManager (simulating controller restart) warms all pending rows on first check.
    let fresh = HitlManager::default();
    assert!(!fresh.is_warmed());
    assert_eq!(fresh.is_paused(paused_id), None);

    // Querying an unpaused machine first still warms the whole pending table in one shot.
    assert_eq!(
        fresh
            .is_paused_checked(&app.state.db, unpaused_id)
            .await
            .unwrap(),
        None
    );
    assert!(fresh.is_warmed());
    assert_eq!(fresh.is_paused(paused_id), Some(newest_approval_id));
    assert_eq!(fresh.is_paused(unpaused_id), None);

    // (b) Subsequent is_paused_checked calls perform ZERO DB round-trips:
    // prove it by passing an explicitly closed PgPool.
    let closed_db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://testlab:testlab@127.0.0.1:1/never")
        .unwrap();
    closed_db.close().await;

    assert_eq!(
        fresh
            .is_paused_checked(&closed_db, unpaused_id)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        fresh
            .is_paused_checked(&closed_db, Uuid::new_v4())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        fresh
            .is_paused_checked(&closed_db, paused_id)
            .await
            .unwrap(),
        Some(newest_approval_id)
    );

    // (c) Resetting the warm cache forces a DB query (which fails against the closed pool)
    // and recovers cleanly once given the live pool again.
    fresh.reset_warm_cache();
    assert!(!fresh.is_warmed());
    assert!(
        fresh
            .is_paused_checked(&closed_db, paused_id)
            .await
            .is_err()
    );
    assert!(!fresh.is_warmed());
    assert_eq!(
        fresh
            .is_paused_checked(&app.state.db, paused_id)
            .await
            .unwrap(),
        Some(newest_approval_id)
    );
    assert!(fresh.is_warmed());
}

#[tokio::test]
async fn concurrent_request_human_vs_resume_and_list_approvals_never_wipes_live_pause_gate() {
    use lab_core::HitlRequest;

    use crate::auth::AuthMethod;

    let app = test_app().await;
    let m = create_ready(&app, ALICE, "hitl-race-vm").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();
    let alice = crate::db::get_user_by_login(&app.state.db, ALICE)
        .await
        .unwrap()
        .unwrap();
    let user = CurrentUser::new(alice, AuthMethod::Dev);

    // Repeat 20 concurrent interleavings of `resume(A)` + `request_human(B)` + `list_approvals()`.
    // Regardless of ordering, approval B remains pending in DB so `is_paused(mid)` MUST remain
    // `Some(B)` and NEVER be wiped to `None`.
    for round in 0..20 {
        let a = request_human(
            &app.state,
            &user,
            mid,
            &HitlRequest {
                reason: format!("gate A round {round}"),
                action_summary: None,
            },
        )
        .await
        .unwrap();

        let resume_req = HitlResumeRequest {
            approved: true,
            note: None,
        };
        let req_b = HitlRequest {
            reason: format!("gate B round {round}"),
            action_summary: None,
        };
        let (res_resume, res_req_b, res_list) = tokio::join!(
            resume(&app.state, &user, mid, a.id, &resume_req),
            request_human(&app.state, &user, mid, &req_b),
            list_approvals(&app.state, &user, mid),
        );
        res_resume.unwrap();
        let b = res_req_b.unwrap();
        res_list.unwrap();

        assert_eq!(
            app.state.hitl.is_paused(mid),
            Some(b.id),
            "round {round}: live HITL pause gate B must never be wiped by concurrent resume(A) or list_approvals()"
        );

        // Clean up B before next round.
        resume(
            &app.state,
            &user,
            mid,
            b.id,
            &HitlResumeRequest {
                approved: true,
                note: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(app.state.hitl.is_paused(mid), None);
    }

    // Read-only `list_approvals()` also must NEVER mutate a live pause gate in memory.
    let live = request_human(
        &app.state,
        &user,
        mid,
        &HitlRequest {
            reason: "active gate".into(),
            action_summary: None,
        },
    )
    .await
    .unwrap();
    let state = list_approvals(&app.state, &user, mid).await.unwrap();
    assert!(state.paused);
    assert_eq!(state.active_approval_id, Some(live.id));
    assert_eq!(app.state.hitl.is_paused(mid), Some(live.id));
}

#[tokio::test]
async fn windows_hitl_resume_triggers_best_effort_tscon_console_reattach() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::http::StatusCode;
    use lab_core::ExecOutput;
    use serde_json::json;

    let app = test_app().await;
    let (s, v) = post(
        &app,
        "/api/machines",
        ALICE,
        json!({
            "name": "win-hitl-tscon",
            "os": "windows",
            "os_variant": "win11-24h2",
            "size": "small",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let jid = v["job"]["id"].as_str().unwrap().to_owned();
    let mid: Uuid = v["machine"]["id"].as_str().unwrap().parse().unwrap();
    for _ in 0..200 {
        let (_, j) = get(&app, &format!("/api/jobs/{jid}"), ALICE).await;
        if j["state"] == "succeeded" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Request HITL takeover.
    let (s, req_body) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/request"),
        ALICE,
        json!({ "reason": "RDP takeover" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{req_body}");
    let aid = req_body["id"].as_str().unwrap();

    // Simulate a disconnected Windows RDP session (session id 2) waiting for `tscon`.
    let saw_tscon = Arc::new(AtomicBool::new(false));
    let saw_tscon_c = saw_tscon.clone();
    *app.provider.exec_handler.lock().unwrap() = Some(Arc::new(move |prog, args| {
        if prog.to_ascii_lowercase().contains("tscon") {
            if args == ["2", "/dest:console"] {
                saw_tscon_c.store(true, Ordering::SeqCst);
            }
            return Some(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        Some(ExecOutput {
            exit_code: 0,
            stdout: "EXPLORER=1;LOGONUI=0;DISC=2\n".into(),
            stderr: String::new(),
        })
    }));

    let (s, resumed) = post(
        &app,
        &format!("/api/machines/{mid}/hitl/{aid}/resume"),
        ALICE,
        json!({ "approved": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "approved");
    assert!(
        saw_tscon.load(Ordering::SeqCst),
        "Windows HITL resume must best-effort reattach disconnected session via tscon 2 /dest:console"
    );
}
