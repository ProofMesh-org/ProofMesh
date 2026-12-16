//! #507 S3-a: PG16 contract for the report side. The report switch stays off
//! by default and no-ops; a `posted` verdict becomes idempotent
//! `problem_pass` ledger events and drains the staged pass; `no_credit`
//! resolves the batch with zero events; `pending` keeps it; unknown award
//! UIDs are skipped (never invented); and with the ledger switch off the
//! whole apply is a no-op so a batch is never resolved without its awards.

use pm_data::{
    goldbach_report::{apply_report_result, ReportOutcome},
    problem_pass::load_staging,
    PgPoolConfig, PgPoolHandle,
};
use std::collections::BTreeMap;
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

async fn problem_pass_count(pool: &PgPoolHandle) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM internal_score_events WHERE source='problem_pass'")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn problem_pass_balance(pool: &PgPoolHandle, member_id: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(points), 0)::float8 FROM internal_score_events
         WHERE source='problem_pass' AND member_id=$1",
    )
    .bind(member_id)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn item_confirmed(pool: &PgPoolHandle, receipt_key: &str) -> (bool, f64) {
    let staging = load_staging(pool).await.unwrap();
    staging
        .items
        .iter()
        .find(|item| item.receipt_key == receipt_key)
        .map(|item| (item.confirmed, item.confirmed_points))
        .unwrap_or((false, -1.))
}

async fn set_switch(pool: &PgPoolHandle, name: &str, enabled: bool) {
    sqlx::query(
        "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(name)
    .bind(serde_json::json!({"enabled": enabled}).to_string())
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn postgres_report_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_report_{}_{}", std::process::id(), nanos % 1_000_000_000);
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

    let roster: BTreeMap<String, (u64, String)> = [
        ("m-a".to_string(), (101, "a".to_string())),
        ("m-b".to_string(), (102, "b".to_string())),
    ]
    .into_iter()
    .collect();
    let now = 1_765_756_800.;
    let posted = || ReportOutcome::Posted {
        awards: vec![(101, 50), (102, 50)],
    };

    // Ledger on, report switch off; three staged passes awaiting verdicts.
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", false).await;
    let staging_items: Vec<serde_json::Value> = ["S1", "S2", "S3"]
        .iter()
        .map(|key| {
            serde_json::json!({
                "receipt_key": key,
                "task_id": format!("L-{key}"),
                "desk": "D1",
                "ratio_vector": {"m-a": 0.5, "m-b": 0.5},
                "captured_at": 1,
                "confirmed": false,
                "confirmed_points": 0,
            })
        })
        .collect();
    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind("problem_pass_staging")
        .bind(
            serde_json::json!({"schema_version": 1, "captured_at": 1, "items": staging_items})
                .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();

    // 1. Report switch off: a posted verdict changes nothing.
    let outcome = apply_report_result(&pool, "D1", "S1", &posted(), &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, pm_data::goldbach_report::ApplyOutcome::NotApplied);
    assert_eq!(problem_pass_count(&pool).await, 0);
    assert!(!item_confirmed(&pool, "S1").await.0);

    // 2. Report switch on: awards land and the staged pass drains.
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let outcome = apply_report_result(&pool, "D1", "S1", &posted(), &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, pm_data::goldbach_report::ApplyOutcome::Applied);
    assert_eq!(problem_pass_count(&pool).await, 2);
    assert_eq!(problem_pass_balance(&pool, "m-a").await, 50.);
    assert_eq!(problem_pass_balance(&pool, "m-b").await, 50.);
    let (confirmed, points) = item_confirmed(&pool, "S1").await;
    assert!(confirmed);
    assert_eq!(points, 100.);

    // 3. Replay is idempotent: no second credit.
    let outcome = apply_report_result(&pool, "D1", "S1", &posted(), &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, pm_data::goldbach_report::ApplyOutcome::Applied);
    assert_eq!(problem_pass_count(&pool).await, 2);
    // The replay must not erase the previously recorded confirmed points (A4).
    assert_eq!(item_confirmed(&pool, "S1").await.1, 100.);

    // 4. Pending keeps the batch for a later retry.
    let outcome = apply_report_result(&pool, "D1", "S2", &ReportOutcome::Pending, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, pm_data::goldbach_report::ApplyOutcome::NotApplied);
    assert!(!item_confirmed(&pool, "S2").await.0);
    assert_eq!(problem_pass_count(&pool).await, 2);

    // 5. No_credit resolves with zero events (revocation, not invention).
    apply_report_result(&pool, "D1", "S2", &ReportOutcome::NoCredit, &roster, now)
        .await
        .unwrap();
    let (confirmed, points) = item_confirmed(&pool, "S2").await;
    assert!(confirmed);
    assert_eq!(points, 0.);
    assert_eq!(problem_pass_count(&pool).await, 2);

    // 6. Unknown award UIDs, missing requested UIDs and unstaged submissions
    //    are rejected before any ledger write (review A3).
    let unknown_uid = apply_report_result(
        &pool,
        "D1",
        "S3",
        &ReportOutcome::Posted {
            awards: vec![(999, 5), (101, 10), (102, 0)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("unrequested uid must be rejected");
    assert!(matches!(unknown_uid, pm_data::DataError::Query(_)));
    let missing_uid = apply_report_result(
        &pool,
        "D1",
        "S3",
        &ReportOutcome::Posted {
            awards: vec![(101, 10)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("missing requested uid must be rejected");
    assert!(matches!(missing_uid, pm_data::DataError::Query(_)));
    let unstaged = apply_report_result(
        &pool,
        "D1",
        "S9",
        &ReportOutcome::Posted {
            awards: vec![(101, 5), (102, 5)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("unstaged submission must be rejected");
    assert!(matches!(unstaged, pm_data::DataError::NotFound(_)));
    assert_eq!(problem_pass_count(&pool).await, 2);

    // 7. With the ledger switch off the whole apply no-ops (no drain without
    //    record), and flipping it back on lets the same verdict land once.
    set_switch(&pool, "internal_score_ledger", false).await;
    apply_report_result(
        &pool,
        "D1",
        "S3",
        &ReportOutcome::Posted {
            awards: vec![(101, 10), (102, 5)],
        },
        &roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(problem_pass_count(&pool).await, 2);
    assert!(!item_confirmed(&pool, "S3").await.0);
    set_switch(&pool, "internal_score_ledger", true).await;
    apply_report_result(
        &pool,
        "D1",
        "S3",
        &ReportOutcome::Posted {
            awards: vec![(101, 10), (102, 5)],
        },
        &roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(problem_pass_count(&pool).await, 4);
    assert_eq!(problem_pass_balance(&pool, "m-a").await, 60.);
    let (_, confirmed_points) = item_confirmed(&pool, "S3").await;
    assert_eq!(confirmed_points, 15.);

    // 8. A replay with the same total but a different per-member split is a
    //    conflict (blocking 1), not a silent "Applied".
    let same_sum = apply_report_result(
        &pool,
        "D1",
        "S1",
        &ReportOutcome::Posted {
            awards: vec![(101, 100), (102, 0)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("same-sum redistribution must conflict");
    assert!(matches!(same_sum, pm_data::DataError::Conflict(_)));
    assert_eq!(problem_pass_balance(&pool, "m-a").await, 60.);

    // 9. A no_credit replay over an already posted batch is a conflict too.
    let no_credit_after_posted =
        apply_report_result(&pool, "D1", "S1", &ReportOutcome::NoCredit, &roster, now)
            .await
            .expect_err("no_credit over posted must conflict");
    assert!(matches!(
        no_credit_after_posted,
        pm_data::DataError::Conflict(_)
    ));
    assert_eq!(problem_pass_count(&pool).await, 4);

    // 10. Roster drift after settlement: a member bound after the first
    //     settlement must not make an identical replay look different.
    let raw: String =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name='problem_pass_staging'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
    doc["items"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "receipt_key": "S4", "task_id": "L-S4", "desk": "D1",
            "ratio_vector": {"m-a": 0.5, "m-c": 0.5}, "captured_at": 1,
            "confirmed": false, "confirmed_points": 0,
        }));
    sqlx::query("UPDATE runtime_settings SET value=$1 WHERE name='problem_pass_staging'")
        .bind(doc.to_string())
        .execute(pool.pool())
        .await
        .unwrap();
    let roster_without_c: BTreeMap<String, (u64, String)> =
        [("m-a".to_string(), (101, "a".to_string()))]
            .into_iter()
            .collect();
    let first_settle = apply_report_result(
        &pool,
        "D1",
        "S4",
        &ReportOutcome::Posted {
            awards: vec![(101, 50)],
        },
        &roster_without_c,
        now,
    )
    .await
    .unwrap();
    assert_eq!(
        first_settle,
        pm_data::goldbach_report::ApplyOutcome::Applied
    );
    let mut roster_with_c = roster_without_c.clone();
    roster_with_c.insert("m-c".to_string(), (103, "c".to_string()));
    let replay = apply_report_result(
        &pool,
        "D1",
        "S4",
        &ReportOutcome::Posted {
            awards: vec![(101, 50)],
        },
        &roster_with_c,
        now,
    )
    .await
    .unwrap();
    assert_eq!(replay, pm_data::goldbach_report::ApplyOutcome::Applied);
}
