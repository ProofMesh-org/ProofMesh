//! #507 S2 v1: PG16 contract for the problem-pass hook: capture freezes the
//! cluster ratio vector at the REMOTE_ACCEPTED instant, staging diffs against
//! known keys, confirmation expands total × ratio into switch-gated ledger
//! events (idempotent, never twice), and the capture switch keeps the hook
//! off by default.

use pm_data::{
    problem_pass::{
        capture_problem_passes, confirm_problem_pass, load_staging_snapshot, save_staging_cas,
        ProblemPassStaging,
    },
    PgPoolConfig, PgPoolHandle, PgRepositories, ScoreLedgerRepository,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn postgres_problem_pass_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_problem_pass_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_secs(10)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();

    // Ledger balances frozen before any pass: a=60, b=40 -> 0.6/0.4 shares.
    for (member_id, points) in [("m-a", 60.0), ("m-b", 40.0)] {
        sqlx::query(
            "INSERT INTO internal_score_events
                (event_id, source, member_id, subject, points, ratio_snapshot,
                 reversal_of, idempotency_key, created_at)
             VALUES (gen_random_uuid()::text, 'floor', $1, 'seed', $2, NULL, NULL, $3, 1)",
        )
        .bind(member_id)
        .bind(points)
        .bind(format!("seed:{member_id}"))
        .execute(pool.pool())
        .await
        .unwrap();
    }
    // Outbox: two REMOTE_ACCEPTED entries (one without an explicit
    // idempotency_key, exercising the map-key fallback) and one pending.
    sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)")
        .bind("goldbach_outbox")
        .bind(
            serde_json::json!({
                "schema_version": 1,
                "entries": {
                    "submit:L-a:aaa": {
                        "task_id": "L-a",
                        "state": "RECONCILED",
                        "desk": "D1",
                        "idempotency_key": "submit:L-a:aaa",
                        "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:L-a", "run_id": 11, "desk": "D1", "gap": "L-a"}
                    },
                    "submit:L-c:ccc": {
                        "task_id": "L-c",
                        "state": "RECONCILED",
                        "desk": "D1",
                        "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:L-c", "run_id": 12, "desk": "D1", "gap": "L-c"}
                    },
                    "submit:L-b:bbb": {"task_id": "L-b", "state": "PENDING"}
                },
                "stats": {}
            })
            .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();

    let t0 = 1_700_000_000.;
    // Capture switch off by default: no staging, no writes.
    let staged = capture_problem_passes(&pool, t0).await.unwrap();
    assert!(staged.is_empty());
    sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)")
        .bind("problem_pass_hook_enabled")
        .bind(r#"{"enabled":true}"#)
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)")
        .bind("internal_score_ledger")
        .bind(r#"{"enabled":true}"#)
        .execute(pool.pool())
        .await
        .unwrap();

    // First capture: two accepted receipts staged with the frozen 0.6/0.4
    // vector; the pending entry stays out.
    let staged = capture_problem_passes(&pool, t0 + 10.).await.unwrap();
    assert_eq!(staged.len(), 2);
    assert_eq!(staged[0].receipt_key, "sub:L-a");
    assert_eq!(staged[1].receipt_key, "sub:L-c");
    assert_eq!(staged[0].desk.as_deref(), Some("D1"));
    assert!((staged[0].ratio_vector["m-a"] - 0.6).abs() < f64::EPSILON);
    assert!((staged[0].ratio_vector["m-b"] - 0.4).abs() < f64::EPSILON);
    // Second capture: nothing new.
    let staged = capture_problem_passes(&pool, t0 + 20.).await.unwrap();
    assert!(staged.is_empty());

    // Confirmation drains total × ratio into the ledger, once.
    let repo = PgRepositories::new(pool.clone());
    let appended = confirm_problem_pass(&repo, "D1", "sub:L-a", 100., t0 + 30.)
        .await
        .unwrap();
    assert_eq!(appended, 2);
    let balance_a: f64 = repo.score_balance("m-a", t0 + 40.).await.unwrap();
    let balance_b: f64 = repo.score_balance("m-b", t0 + 40.).await.unwrap();
    assert!((balance_a - 120.).abs() < f64::EPSILON);
    assert!((balance_b - 80.).abs() < f64::EPSILON);
    // Re-confirm is a no-op (staging flag + idempotency keys).
    let appended = confirm_problem_pass(&repo, "D1", "sub:L-a", 100., t0 + 40.)
        .await
        .unwrap();
    assert_eq!(appended, 0);
    // A different total on an already confirmed batch is a loud conflict.
    let replay_conflict = confirm_problem_pass(&repo, "D1", "sub:L-a", 90., t0 + 41.)
        .await
        .expect_err("different total on a confirmed batch must conflict");
    assert!(matches!(replay_conflict, pm_data::DataError::Conflict(_)));
    // Unknown receipt key fails closed.
    let err = confirm_problem_pass(&repo, "D1", "nope", 10., t0 + 40.)
        .await
        .unwrap_err();
    assert!(matches!(err, pm_data::DataError::NotFound(_)));

    // Staging snapshot records the drain.
    let row: String =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name='problem_pass_staging'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let staging: ProblemPassStaging = serde_json::from_str(&row).unwrap();
    assert_eq!(staging.items.len(), 2);
    let drained = staging
        .items
        .iter()
        .find(|item| item.receipt_key == "sub:L-a")
        .unwrap();
    assert!(drained.confirmed);
    assert!((drained.confirmed_points - 100.).abs() < f64::EPSILON);

    // A newly accepted receipt after the first capture stages on the next
    // pass; turning the hook off freezes capture again.
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind("goldbach_outbox")
    .bind(
        serde_json::json!({
            "schema_version": 1,
            "entries": {
                "submit:L-a:aaa": {"task_id": "L-a", "state": "RECONCILED", "desk": "D1", "idempotency_key": "submit:L-a:aaa", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:L-a", "run_id": 11, "desk": "D1", "gap": "L-a"}},
                "submit:L-c:ccc": {"task_id": "L-c", "state": "RECONCILED", "desk": "D1", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:L-c", "run_id": 12, "desk": "D1", "gap": "L-c"}},
                "submit:L-d:ddd": {"task_id": "L-d", "state": "RECONCILED", "desk": "D1", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:L-d", "run_id": 14, "desk": "D1", "gap": "L-d"}}
            },
            "stats": {}
        })
        .to_string(),
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let staged = capture_problem_passes(&pool, t0 + 50.).await.unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].receipt_key, "sub:L-d");
    sqlx::query("UPDATE runtime_settings SET value='{\"enabled\":false}' WHERE name='problem_pass_hook_enabled'")
        .execute(pool.pool())
        .await
        .unwrap();
    let staged = capture_problem_passes(&pool, t0 + 60.).await.unwrap();
    assert!(staged.is_empty());

    // CAS guard: a stale snapshot version is refused; the current one applies.
    let snap = load_staging_snapshot(&pool).await.unwrap();
    assert!(save_staging_cas(&pool, &snap.doc, snap.version)
        .await
        .unwrap());
    assert!(!save_staging_cas(&pool, &snap.doc, snap.version)
        .await
        .unwrap());

    // Shared settle key: a batch already settled under the settle key (the
    // transport path's key) is not re-booked by a manual confirm.
    for member_id in ["m-a", "m-b"] {
        sqlx::query(
            "INSERT INTO internal_score_events
                 (event_id, source, member_id, subject, points, ratio_snapshot,
                  reversal_of, idempotency_key, created_at)
             VALUES (gen_random_uuid()::text, 'problem_pass', $1, 'submit:L-c:ccc',
                     5., NULL, NULL, $2, 1)",
        )
        .bind(member_id)
        .bind(format!("D1:sub:L-c:settle:{member_id}"))
        .execute(pool.pool())
        .await
        .unwrap();
    }
    let balance_before: f64 = repo.score_balance("m-a", t0 + 70.).await.unwrap();
    // Same settle key with a different amount is a loud conflict now (S1
    // review L2); previously the second booking was silently dropped.
    let conflict = confirm_problem_pass(&repo, "D1", "sub:L-c", 100., t0 + 70.)
        .await
        .expect_err("reused settle key with a different amount must conflict");
    assert!(matches!(conflict, pm_data::DataError::Conflict(_)));
    let balance_after: f64 = repo.score_balance("m-a", t0 + 80.).await.unwrap();
    assert!((balance_after - balance_before).abs() < f64::EPSILON);

    // C1 negatives: upload registration alone, kernel_verified and rejected
    // entries never freeze a pass even when the hook is on.
    sqlx::query("UPDATE runtime_settings SET value='{\"enabled\":true}' WHERE name='problem_pass_hook_enabled'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind("goldbach_outbox")
    .bind(
        serde_json::json!({
            "schema_version": 1,
            "entries": {
                "submit:reg:1": {"task_id": "L-r1", "state": "REMOTE_ACCEPTED", "idempotency_key": "submit:reg:1"},
                "submit:ker:2": {"task_id": "L-k2", "state": "REMOTE_ACCEPTED", "remote_status": "kernel_verified"},
                "submit:rej:3": {"task_id": "L-j3", "state": "REMOTE_ACCEPTED", "remote_status": "rejected"},
                "submit:rec:4": {"task_id": "L-r4", "state": "RECONCILED", "desk": "D1", "accepted": {"verdict": "REJECTED", "submission_id": "sub:r4", "run_id": 41, "desk": "D1", "gap": "L-r4"}},
                "submit:rec:5": {"task_id": "L-r5", "state": "RECONCILED", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:r5", "run_id": 42, "gap": "L-r5"}}
            },
            "stats": {}
        })
        .to_string(),
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let staged = capture_problem_passes(&pool, t0 + 90.).await.unwrap();
    assert!(
        staged.is_empty(),
        "unaccepted evidence must not stage: {staged:?}"
    );

    // Duplicate receipt_key in one scan: only one staged item (dedupe by
    // (desk, submission_id)); two entries resolving to the same batch must not
    // leave a permanently unconfirmed copy behind.
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind("goldbach_outbox")
    .bind(
        serde_json::json!({
            "schema_version": 1,
            "entries": {
                "submit:dup:1": {"task_id": "L-dup", "state": "RECONCILED", "desk": "D1", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:dup", "run_id": 51, "desk": "D1", "gap": "L-dup"}},
                "submit:dup:2": {"task_id": "L-dup", "state": "RECONCILED", "desk": "D1", "accepted": {"verdict": "ACCEPTED", "submission_id": "sub:dup", "run_id": 51, "desk": "D1", "gap": "L-dup"}}
            },
            "stats": {}
        })
        .to_string(),
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let staged = capture_problem_passes(&pool, t0 + 92.).await.unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].receipt_key, "sub:dup");

    // A corrupt outbox document is an error, not an empty outbox.
    sqlx::query("UPDATE runtime_settings SET value='not-json' WHERE name='goldbach_outbox'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        capture_problem_passes(&pool, t0 + 91.).await,
        Err(pm_data::DataError::Query(_))
    ));

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    pool.close().await;
}
