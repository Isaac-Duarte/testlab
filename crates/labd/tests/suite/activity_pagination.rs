//! Machine activity pagination tests: `GET /api/machines/{id}/jobs`,
//! `GET /api/machines/{id}/audit`, and backwards-compatible `offset` support on
//! `GET /api/jobs` and `GET /api/audit`.

use std::collections::HashSet;

use lab_core::{AuditPage, JobKind, JobsPage};
use time::Duration as TimeDuration;

use super::*;

fn synthetic_job(
    id: Uuid,
    machine_id: Uuid,
    user_id: Uuid,
    created_at: time::OffsetDateTime,
    label: &str,
) -> Job {
    Job {
        id,
        kind: JobKind::StartMachine,
        state: JobState::Succeeded,
        machine_id: Some(machine_id),
        machine_name: None,
        machine_imported: None,
        user_id: Some(user_id),
        message: label.into(),
        progress: Some(1.0),
        eta_seconds: None,
        steps: Vec::new(),
        step_index: None,
        step_count: None,
        step_label: None,
        error: None,
        created_at,
        updated_at: created_at,
    }
}

#[tokio::test]
async fn machine_jobs_pagination_pages_bounds_and_tiebreak() {
    let app = test_app().await;
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();
    get(&app, "/api/me", BOB).await;

    let m1 = create_ready(&app, ALICE, "act-box-1").await;
    let m1_id: Uuid = m1["id"].as_str().unwrap().parse().unwrap();
    let m2 = create_ready(&app, ALICE, "act-box-2").await;
    let m2_id: Uuid = m2["id"].as_str().unwrap().parse().unwrap();

    // Seed 30 jobs on m1 (including 3 sharing an identical timestamp to test deterministic
    // `id DESC` tie-breaking) and 5 jobs on m2 (must never appear in m1's pages or total).
    let base = db::now() + TimeDuration::seconds(10);
    let tied_ts = base + TimeDuration::seconds(50);
    let tied_ids = [
        Uuid::parse_str("00000000-0000-4000-8000-000000000001").unwrap(),
        Uuid::parse_str("00000000-0000-4000-8000-000000000002").unwrap(),
        Uuid::parse_str("00000000-0000-4000-8000-000000000003").unwrap(),
    ];
    for (idx, jid) in tied_ids.into_iter().enumerate() {
        let j = synthetic_job(jid, m1_id, alice_id, tied_ts, &format!("tied-{idx}"));
        db::insert_job(&app.state.db, &j).await.unwrap();
    }
    for i in 0..27_i64 {
        let ts = base + TimeDuration::seconds(i);
        let j = synthetic_job(Uuid::new_v4(), m1_id, alice_id, ts, &format!("m1-job-{i}"));
        db::insert_job(&app.state.db, &j).await.unwrap();
    }
    for i in 0..5_i64 {
        let ts = base + TimeDuration::seconds(100 + i);
        let j = synthetic_job(Uuid::new_v4(), m2_id, alice_id, ts, &format!("m2-job-{i}"));
        db::insert_job(&app.state.db, &j).await.unwrap();
    }

    let expected_total = 31_u64; // 1 create_machine job + 30 synthetic jobs

    // 1. Default query: limit=25, offset=0.
    let (s, v) = get(&app, &format!("/api/machines/{m1_id}/jobs"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let page1: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(page1.limit, 25);
    assert_eq!(page1.offset, 0);
    assert_eq!(page1.total, expected_total);
    assert_eq!(page1.items.len(), 25);
    assert!(page1.has_more);
    assert!(page1.items.iter().all(|j| j.machine_id == Some(m1_id)));

    // First 3 items are the newest tied timestamp in `id DESC` order.
    let first3: Vec<Uuid> = page1.items.iter().take(3).map(|j| j.id).collect();
    assert_eq!(first3, vec![tied_ids[2], tied_ids[1], tied_ids[0]]);

    // 2. Second default page: remaining 6 items, has_more=false.
    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit=25&offset=25"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let page2: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(page2.limit, 25);
    assert_eq!(page2.offset, 25);
    assert_eq!(page2.total, expected_total);
    assert_eq!(page2.items.len(), 6);
    assert!(!page2.has_more);

    // 3. Walk across small pages (limit=2 splits the 3 tied-timestamp items across pages 1 and 2).
    let mut seen = Vec::new();
    let mut offset = 0_u32;
    loop {
        let (s, v) = get(
            &app,
            &format!("/api/machines/{m1_id}/jobs?limit=2&offset={offset}"),
            ALICE,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let p: JobsPage = serde_json::from_value(v).unwrap();
        assert_eq!(p.total, expected_total);
        assert_eq!(p.limit, 2);
        assert_eq!(p.offset, offset);
        seen.extend(p.items.iter().map(|j| j.id));
        if !p.has_more {
            break;
        }
        offset += 2;
    }
    assert_eq!(seen.len() as u64, expected_total);
    let unique: HashSet<Uuid> = seen.iter().copied().collect();
    assert_eq!(unique.len(), seen.len(), "pages must not overlap");
    assert_eq!(&seen[..3], &[tied_ids[2], tied_ids[1], tied_ids[0]]);

    // 4. Exact boundary: limit == total -> has_more == false.
    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit={expected_total}&offset=0"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let exact: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(exact.items.len() as u64, expected_total);
    assert!(!exact.has_more);

    // 5. Offset past total -> empty items, accurate total, has_more=false.
    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit=10&offset=100"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let past: JobsPage = serde_json::from_value(v).unwrap();
    assert!(past.items.is_empty());
    assert_eq!(past.total, expected_total);
    assert_eq!(past.offset, 100);
    assert!(!past.has_more);

    // 6. Clamping: limit=0 -> 1, limit=999 -> 200.
    let (s, v) = get(&app, &format!("/api/machines/{m1_id}/jobs?limit=0"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let min_p: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(min_p.limit, 1);
    assert_eq!(min_p.items.len(), 1);
    assert!(min_p.has_more);

    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit=999"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let max_p: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(max_p.limit, 200);
    assert_eq!(max_p.items.len() as u64, expected_total);
    assert!(!max_p.has_more);

    // 7. Invalid query params -> 400 Bad Request with ApiError payload.
    for bad in ["limit=-1", "offset=-5", "limit=abc", "offset=xyz"] {
        let (s, v) = get(&app, &format!("/api/machines/{m1_id}/jobs?{bad}"), ALICE).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
        assert!(v["message"].is_string(), "{bad}: {v}");
    }

    // 8. Private machine's jobs are hidden from non-members (403); once shared, Bob can view them.
    let (s, _) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit=5&offset=0"),
        BOB,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{m1_id}"),
        Some(ALICE),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/jobs?limit=5&offset=0"),
        BOB,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let bob_p: JobsPage = serde_json::from_value(v).unwrap();
    assert_eq!(bob_p.total, expected_total);
    assert_eq!(bob_p.items.len(), 5);

    // 9. Unknown machine -> 404.
    let (s, _) = get(
        &app,
        &format!("/api/machines/{}/jobs", Uuid::new_v4()),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn machine_audit_pagination_permissions_and_scoping() {
    let app = test_app().await;
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;

    let m1 = create_ready(&app, ALICE, "aud-box-1").await;
    let m1_id = m1["id"].as_str().unwrap().to_owned();
    let m2 = create_ready(&app, ALICE, "aud-box-2").await;
    let m2_id = m2["id"].as_str().unwrap().to_owned();

    // Insert 12 audit rows for m1, 4 for m2, and 3 global rows (target_id = None).
    for i in 0..12_u32 {
        db::audit_system(
            &app.state.db,
            "machine.test",
            "machine",
            Some(m1_id.clone()),
            json!({ "seq": i }),
        )
        .await
        .unwrap();
    }
    for i in 0..4_u32 {
        db::audit_system(
            &app.state.db,
            "machine.test",
            "machine",
            Some(m2_id.clone()),
            json!({ "seq": i }),
        )
        .await
        .unwrap();
    }
    for i in 0..3_u32 {
        db::audit_system(
            &app.state.db,
            "system.ping",
            "system",
            None,
            json!({ "seq": i }),
        )
        .await
        .unwrap();
    }

    // Count expected m1 rows (create audit + 12 seeded).
    let all_m1 = db::list_audit(&app.state.db, Some(&m1_id), 1000)
        .await
        .unwrap();
    let expected_total = all_m1.len() as u64;
    assert!(expected_total >= 13, "got {expected_total}");

    // Walk all pages with limit=5 and verify exact newest-first ordering and machine scoping.
    let mut collected = Vec::new();
    let mut offset = 0_u32;
    loop {
        let (s, v) = get(
            &app,
            &format!("/api/machines/{m1_id}/audit?limit=5&offset={offset}"),
            ALICE,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let p: AuditPage = serde_json::from_value(v).unwrap();
        assert_eq!(p.total, expected_total);
        assert_eq!(p.limit, 5);
        assert_eq!(p.offset, offset);
        assert!(
            p.items
                .iter()
                .all(|e| e.target_id.as_deref() == Some(m1_id.as_str()))
        );
        collected.extend(p.items.into_iter().map(|e| e.id));
        if !p.has_more {
            break;
        }
        offset += 5;
    }
    let expected_ids: Vec<i64> = all_m1.iter().map(|e| e.id).collect();
    assert_eq!(collected, expected_ids);

    // Offset past total -> empty items, accurate total, has_more=false.
    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/audit?limit=10&offset=500"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let past: AuditPage = serde_json::from_value(v).unwrap();
    assert!(past.items.is_empty());
    assert_eq!(past.total, expected_total);
    assert!(!past.has_more);

    // Clamping: limit=0 -> 1, limit=500 -> 200.
    let (s, v) = get(&app, &format!("/api/machines/{m1_id}/audit?limit=0"), ALICE).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let min_p: AuditPage = serde_json::from_value(v).unwrap();
    assert_eq!(min_p.limit, 1);
    assert_eq!(min_p.items.len(), 1);

    let (s, v) = get(
        &app,
        &format!("/api/machines/{m1_id}/audit?limit=500"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let max_p: AuditPage = serde_json::from_value(v).unwrap();
    assert_eq!(max_p.limit, 200);
    assert_eq!(max_p.items.len() as u64, expected_total);
    assert!(!max_p.has_more);

    // Invalid params -> 400.
    for bad in ["limit=-1", "offset=-1", "limit=nope"] {
        let (s, _) = get(&app, &format!("/api/machines/{m1_id}/audit?{bad}"), ALICE).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }

    // Non-admin member -> 403 Forbidden.
    let (s, _) = get(&app, &format!("/api/machines/{m1_id}/audit"), BOB).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Unknown machine -> 404 Not Found.
    let (s, _) = get(
        &app,
        &format!("/api/machines/{}/audit", Uuid::new_v4()),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn archived_machine_activity_pagination_works() {
    let app = test_app().await;
    app.state.storage.replace_fs(Arc::new(TightFs(1 << 40)));
    get(&app, "/api/me", ALICE).await;
    get(&app, "/api/me", BOB).await;

    let m = create_ready(&app, ALICE, "archived-act").await;
    let id = m["id"].as_str().unwrap().to_owned();
    let j = act(
        &app,
        &format!("/api/machines/{id}/archive"),
        ALICE,
        json!({}),
    )
    .await;
    assert_eq!(j.state, JobState::Succeeded, "{j:?}");

    // Both jobs and audit paginated endpoints still work on archived machines (for owner/admin,
    // and for Bob once shared).
    let (s, _) = call(
        &app,
        "PATCH",
        &format!("/api/machines/{id}"),
        Some(ALICE),
        Some(json!({ "shared": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = get(
        &app,
        &format!("/api/machines/{id}/jobs?limit=10&offset=0"),
        BOB,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let jp: JobsPage = serde_json::from_value(v).unwrap();
    assert!(jp.total >= 2, "create + archive jobs expected: {jp:?}");
    assert!(!jp.items.is_empty());

    let (s, v) = get(
        &app,
        &format!("/api/machines/{id}/audit?limit=10&offset=0"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let ap: AuditPage = serde_json::from_value(v).unwrap();
    assert!(
        ap.total >= 2,
        "create + archive audit entries expected: {ap:?}"
    );
    assert!(!ap.items.is_empty());
}

#[tokio::test]
async fn legacy_jobs_and_audit_endpoints_remain_arrays_with_offset() {
    let app = test_app().await;
    let (_, alice) = get(&app, "/api/me", ALICE).await;
    let alice_id: Uuid = alice["id"].as_str().unwrap().parse().unwrap();

    let m = create_ready(&app, ALICE, "legacy-act").await;
    let mid: Uuid = m["id"].as_str().unwrap().parse().unwrap();

    let base = db::now() + TimeDuration::seconds(10);
    for i in 0..8_i64 {
        let j = synthetic_job(
            Uuid::new_v4(),
            mid,
            alice_id,
            base + TimeDuration::seconds(i),
            &format!("j-{i}"),
        );
        db::insert_job(&app.state.db, &j).await.unwrap();
        db::audit_system(
            &app.state.db,
            "machine.test",
            "machine",
            Some(mid.to_string()),
            json!({ "seq": i }),
        )
        .await
        .unwrap();
    }

    // `GET /api/jobs` still returns a JSON array and supports `offset`.
    let (s, j1) = get(
        &app,
        &format!("/api/jobs?machine_id={mid}&limit=3&offset=0"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{j1}");
    let (s, j2) = get(
        &app,
        &format!("/api/jobs?machine_id={mid}&limit=3&offset=3"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{j2}");
    let j1_ids: Vec<&str> = j1
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    let j2_ids: Vec<&str> = j2
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(j1_ids.len(), 3);
    assert_eq!(j2_ids.len(), 3);
    assert!(j1_ids.iter().all(|id| !j2_ids.contains(id)));

    // `GET /api/audit` still returns a JSON array and supports `offset`.
    let (s, a1) = get(
        &app,
        &format!("/api/audit?target_id={mid}&limit=3&offset=0"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a1}");
    let (s, a2) = get(
        &app,
        &format!("/api/audit?target_id={mid}&limit=3&offset=3"),
        ALICE,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{a2}");
    let a1_ids: Vec<i64> = a1
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_i64().unwrap())
        .collect();
    let a2_ids: Vec<i64> = a2
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_i64().unwrap())
        .collect();
    assert_eq!(a1_ids.len(), 3);
    assert_eq!(a2_ids.len(), 3);
    assert!(a1_ids.iter().all(|id| !a2_ids.contains(id)));
}
