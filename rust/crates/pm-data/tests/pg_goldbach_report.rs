//! #507 S3-a: PG16 contract for the report side. The report switch stays off
//! by default and no-ops; a `posted` verdict becomes idempotent
//! `problem_pass` ledger events and drains the staged pass; `no_credit`
//! resolves the batch with zero events; `pending` keeps it; unknown award
//! UIDs are skipped (never invented); and with the ledger switch off the
//! whole apply is a no-op so a batch is never resolved without its awards.

use pm_data::{
    goldbach_report::{apply_report_result, ApplyOutcome, ReportOutcome},
    problem_pass::load_staging,
    PgPoolConfig, PgPoolHandle, PgRepositories,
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

async fn item_details(
    pool: &PgPoolHandle,
    receipt_key: &str,
) -> (bool, f64, Option<String>, Option<Vec<(u64, f64)>>) {
    let staging = load_staging(pool).await.unwrap();
    let item = staging
        .items
        .iter()
        .find(|item| item.receipt_key == receipt_key)
        .unwrap();
    (
        item.confirmed,
        item.confirmed_points,
        item.confirmed_verdict.clone(),
        item.confirmed_awards.clone(),
    )
}

async fn total_balance(pool: &PgPoolHandle, member_id: &str) -> f64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(points), 0)::float8 FROM internal_score_events WHERE member_id=$1",
    )
    .bind(member_id)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn problem_pass_count_for_subject(pool: &PgPoolHandle, subject: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM internal_score_events WHERE source='problem_pass' AND subject=$1",
    )
    .bind(subject)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn reversal_count_for_subject(pool: &PgPoolHandle, subject: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM internal_score_events r
         JOIN internal_score_events o ON o.event_id = r.reversal_of
         WHERE r.source='reversal' AND o.subject=$1",
    )
    .bind(subject)
    .fetch_one(pool.pool())
    .await
    .unwrap()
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

#[tokio::test]
async fn postgres_report_reversed_reverses_ledger_and_allows_correction() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_report_rev_{}_{}",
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

    let now = 1_765_756_800.;
    let roster: BTreeMap<String, (u64, String)> = [
        ("m-r1".to_string(), (201, "r1".to_string())),
        ("m-r2".to_string(), (202, "r2".to_string())),
    ]
    .into_iter()
    .collect();
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let staging_items: Vec<serde_json::Value> = ["S5", "S6", "S7"]
        .iter()
        .map(|key| {
            serde_json::json!({
                "receipt_key": key,
                "task_id": format!("L-{key}"),
                "desk": "D2",
                "ratio_vector": {"m-r1": 0.5, "m-r2": 0.5},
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

    let subject = "D2:S5";

    // 1. First posted settlement books one event per member.
    let posted_a = ReportOutcome::Posted {
        awards: vec![(201, 60), (202, 40)],
    };
    let outcome = apply_report_result(&pool, "D2", "S5", &posted_a, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-r1").await, 60.);
    assert_eq!(total_balance(&pool, "m-r2").await, 40.);
    assert_eq!(problem_pass_count_for_subject(&pool, subject).await, 2);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 0);
    let (confirmed, points, verdict, awards) = item_details(&pool, "S5").await;
    assert!(confirmed);
    assert_eq!(points, 100.);
    assert_eq!(verdict.as_deref(), Some("posted"));
    assert_eq!(awards, Some(vec![(201, 60.), (202, 40.)]));

    // 2. Reversed appends one negation per booked event and nets to zero,
    //    while staging keeps the last posted settlement as history.
    let outcome = apply_report_result(&pool, "D2", "S5", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-r1").await, 0.);
    assert_eq!(total_balance(&pool, "m-r2").await, 0.);
    assert_eq!(problem_pass_count_for_subject(&pool, subject).await, 2);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 2);
    let reversal_pairs: Vec<(f64, f64)> = sqlx::query_as(
        "SELECT o.points, r.points FROM internal_score_events r
         JOIN internal_score_events o ON o.event_id=r.reversal_of
         WHERE o.subject=$1 ORDER BY o.member_id",
    )
    .bind(subject)
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(reversal_pairs, vec![(60., -60.), (40., -40.)]);
    let (confirmed, points, verdict, awards) = item_details(&pool, "S5").await;
    assert!(confirmed);
    assert_eq!(points, 100.);
    assert_eq!(verdict.as_deref(), Some("reversed"));
    assert_eq!(awards, Some(vec![(201, 60.), (202, 40.)]));

    // 3. Replaying reversed is idempotent: no second reversal rows.
    let outcome = apply_report_result(&pool, "D2", "S5", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 2);
    assert_eq!(total_balance(&pool, "m-r1").await, 0.);
    assert_eq!(total_balance(&pool, "m-r2").await, 0.);

    // 4. A corrected posted verdict after reversed settles again under a new
    //    settle-key generation; the net balance follows the new receipt.
    let posted_b = ReportOutcome::Posted {
        awards: vec![(201, 30), (202, 10)],
    };
    let outcome = apply_report_result(&pool, "D2", "S5", &posted_b, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-r1").await, 30.);
    assert_eq!(total_balance(&pool, "m-r2").await, 10.);
    assert_eq!(problem_pass_count_for_subject(&pool, subject).await, 4);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 2);
    let (_, points, verdict, awards) = item_details(&pool, "S5").await;
    assert_eq!(points, 40.);
    assert_eq!(verdict.as_deref(), Some("posted"));
    assert_eq!(awards, Some(vec![(201, 30.), (202, 10.)]));
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT idempotency_key FROM internal_score_events
         WHERE source='problem_pass' AND member_id='m-r1' ORDER BY idempotency_key",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        keys,
        vec![
            "D2:S5:settle:m-r1".to_string(),
            "D2:S5:settle:m-r1:g2".to_string()
        ]
    );

    // 5. Replaying the corrected posted verdict is idempotent.
    let outcome = apply_report_result(&pool, "D2", "S5", &posted_b, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(problem_pass_count_for_subject(&pool, subject).await, 4);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 2);
    assert_eq!(total_balance(&pool, "m-r1").await, 30.);
    assert_eq!(total_balance(&pool, "m-r2").await, 10.);

    // 6. A plain posted replay with a different split still conflicts.
    let conflict = apply_report_result(
        &pool,
        "D2",
        "S5",
        &ReportOutcome::Posted {
            awards: vec![(201, 40), (202, 0)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("same-sum redistribution after posted must still conflict");
    assert!(matches!(conflict, pm_data::DataError::Conflict(_)));
    assert_eq!(total_balance(&pool, "m-r1").await, 30.);
    assert_eq!(total_balance(&pool, "m-r2").await, 10.);

    // 7. A second reversed reverses the corrected generation, and a further
    //    correction uses the next generation key.
    let outcome = apply_report_result(&pool, "D2", "S5", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-r1").await, 0.);
    assert_eq!(total_balance(&pool, "m-r2").await, 0.);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 4);
    let (_, points, verdict, awards) = item_details(&pool, "S5").await;
    assert_eq!(points, 40.);
    assert_eq!(verdict.as_deref(), Some("reversed"));
    assert_eq!(awards, Some(vec![(201, 30.), (202, 10.)]));

    let posted_c = ReportOutcome::Posted {
        awards: vec![(201, 20), (202, 20)],
    };
    let outcome = apply_report_result(&pool, "D2", "S5", &posted_c, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-r1").await, 20.);
    assert_eq!(total_balance(&pool, "m-r2").await, 20.);
    assert_eq!(problem_pass_count_for_subject(&pool, subject).await, 6);
    assert_eq!(reversal_count_for_subject(&pool, subject).await, 4);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT idempotency_key FROM internal_score_events
         WHERE source='problem_pass' AND member_id='m-r1' ORDER BY idempotency_key",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        keys,
        vec![
            "D2:S5:settle:m-r1".to_string(),
            "D2:S5:settle:m-r1:g2".to_string(),
            "D2:S5:settle:m-r1:g3".to_string()
        ]
    );

    // 8. Reversed before any posted settlement drains with zero ledger rows.
    let outcome = apply_report_result(&pool, "D2", "S6", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    let (confirmed, points, verdict, awards) = item_details(&pool, "S6").await;
    assert!(confirmed);
    assert_eq!(points, 0.);
    assert_eq!(verdict.as_deref(), Some("reversed"));
    assert_eq!(awards, Some(Vec::new()));
    assert_eq!(problem_pass_count_for_subject(&pool, "D2:S6").await, 0);
    assert_eq!(reversal_count_for_subject(&pool, "D2:S6").await, 0);
    assert_eq!(total_balance(&pool, "m-r1").await, 20.);
    assert_eq!(total_balance(&pool, "m-r2").await, 20.);

    // 9. Reversed over a no_credit batch is a conflict and leaves it intact.
    apply_report_result(&pool, "D2", "S7", &ReportOutcome::NoCredit, &roster, now)
        .await
        .unwrap();
    let conflict = apply_report_result(&pool, "D2", "S7", &ReportOutcome::Reversed, &roster, now)
        .await
        .expect_err("reversed over no_credit must conflict");
    assert!(matches!(conflict, pm_data::DataError::Conflict(_)));
    let (_, _, verdict, _) = item_details(&pool, "S7").await;
    assert_eq!(verdict.as_deref(), Some("no_credit"));
    assert_eq!(problem_pass_count_for_subject(&pool, "D2:S7").await, 0);
}

#[tokio::test]
async fn postgres_report_reversal_does_not_touch_manual_batch_with_same_subject() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_report_subject_{}_{}",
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

    let now = 1_765_756_800.;
    let roster: BTreeMap<String, (u64, String)> = [("m-1".to_string(), (101, "one".to_string()))]
        .into_iter()
        .collect();
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let staging_items = vec![
        serde_json::json!({
            "receipt_key": "S1",
            "task_id": "L-S1",
            "desk": "D",
            "ratio_vector": {"m-1": 1.0},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
        }),
        serde_json::json!({
            "receipt_key": "D:S1",
            "task_id": "L-manual",
            "desk": "E",
            "ratio_vector": {"m-1": 1.0},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
        }),
    ];
    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind("problem_pass_staging")
        .bind(
            serde_json::json!({"schema_version": 1, "captured_at": 1, "items": staging_items})
                .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();

    // Manual batch (desk=E, receipt_key="D:S1") books subject "D:S1" under key
    // "E:D:S1:settle:m-1" -- the same subject as report batch (desk=D, S1).
    let repo = PgRepositories::new(pool.clone());
    let manual = pm_data::problem_pass::confirm_problem_pass(&repo, "E", "D:S1", 50., now)
        .await
        .unwrap();
    assert_eq!(manual, 1);

    let outcome = apply_report_result(
        &pool,
        "D",
        "S1",
        &ReportOutcome::Posted {
            awards: vec![(101, 30)],
        },
        &roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 80.);

    // Reversing the report batch must reverse only "D:S1:settle:m-1"; the
    // manual ledger event keeps its 50 points.
    let outcome = apply_report_result(&pool, "D", "S1", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 50.);
    let manual_reversals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM internal_score_events r
         JOIN internal_score_events o ON o.event_id = r.reversal_of
         WHERE o.idempotency_key = 'E:D:S1:settle:m-1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(manual_reversals, 0);
    let report_reversals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM internal_score_events r
         JOIN internal_score_events o ON o.event_id = r.reversal_of
         WHERE o.idempotency_key = 'D:S1:settle:m-1'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(report_reversals, 1);
}

#[tokio::test]
async fn postgres_report_applies_frozen_uid_mapping_after_roster_drift() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_report_frozen_uid_{}_{}",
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

    let now = 1_765_756_800.;
    let frozen_body = serde_json::json!({
        "contract_version": 1,
        "desk": "D3",
        "gap": "G",
        "submission_id": "S8",
        "run_id": 1,
        "version": 1,
        "total": 100,
        "members": [
            {"uid": 101, "login": "one", "weight": 60},
            {"uid": 102, "login": "two", "weight": 40}
        ]
    })
    .to_string();
    let legacy_body = serde_json::json!({
        "contract_version": 1,
        "desk": "D3",
        "gap": "G",
        "submission_id": "S9",
        "run_id": 1,
        "version": 1,
        "total": 10,
        "members": [{"uid": 999, "login": "gone", "weight": 10}]
    })
    .to_string();
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let staging_items = vec![
        serde_json::json!({
            "receipt_key": "S8",
            "task_id": "L-S8",
            "desk": "D3",
            "ratio_vector": {"m-1": 0.6, "m-2": 0.4},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
            "frozen_request_body": frozen_body,
            "frozen_uid_members": [[101, "m-1"], [102, "m-2"]],
        }),
        serde_json::json!({
            "receipt_key": "S9",
            "task_id": "L-S9",
            "desk": "D3",
            "ratio_vector": {"m-1": 1.0},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
            "frozen_request_body": legacy_body,
        }),
    ];
    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind("problem_pass_staging")
        .bind(
            serde_json::json!({"schema_version": 1, "captured_at": 1, "items": staging_items})
                .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();

    // The live roster no longer binds either frozen UID; the persisted mapping
    // must still attribute both awards and allow reversal.
    let empty_roster: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let outcome = apply_report_result(
        &pool,
        "D3",
        "S8",
        &ReportOutcome::Posted {
            awards: vec![(101, 60), (102, 40)],
        },
        &empty_roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 60.);
    assert_eq!(total_balance(&pool, "m-2").await, 40.);

    // A legacy frozen body without a stored mapping fails before writing an
    // empty member row instead of tripping the non-empty ledger constraint.
    let legacy = apply_report_result(
        &pool,
        "D3",
        "S9",
        &ReportOutcome::Posted {
            awards: vec![(999, 10)],
        },
        &empty_roster,
        now,
    )
    .await
    .expect_err("unmapped frozen UID must fail clearly");
    assert!(matches!(legacy, pm_data::DataError::Conflict(_)));
    assert_eq!(problem_pass_count_for_subject(&pool, "D3:S9").await, 0);

    let outcome = apply_report_result(
        &pool,
        "D3",
        "S8",
        &ReportOutcome::Reversed,
        &empty_roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 0.);
    assert_eq!(total_balance(&pool, "m-2").await, 0.);
}

#[tokio::test]
async fn postgres_report_reverses_legacy_posted_batch_after_member_unbind() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_report_legacy_{}_{}",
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

    let now = 1_765_756_800.;
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let frozen_body = serde_json::json!({
        "contract_version": 1,
        "desk": "D4",
        "gap": "G",
        "submission_id": "S10",
        "run_id": 1,
        "version": 1,
        "total": 30,
        "members": [{"uid": 101, "login": "old", "weight": 100}]
    })
    .to_string();
    let staging_items = vec![serde_json::json!({
        "receipt_key": "S10",
        "task_id": "L-S10",
        "desk": "D4",
        "ratio_vector": {"m-old": 1.0},
        "captured_at": 1,
        "confirmed": true,
        "confirmed_points": 30.0,
        "confirmed_verdict": "posted",
        "confirmed_awards": [[101, 30.0]],
        "frozen_request_body": frozen_body,
    })];
    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind("problem_pass_staging")
        .bind(
            serde_json::json!({"schema_version": 1, "captured_at": 1, "items": staging_items})
                .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO internal_score_events(event_id, source, member_id, subject, points,
                ratio_snapshot, reversal_of, idempotency_key, created_at)
         VALUES ('legacy-s10', 'problem_pass', 'm-old', 'D4:S10', 30, NULL, NULL,
                 'D4:S10:settle:m-old', $1)",
    )
    .bind(now)
    .execute(pool.pool())
    .await
    .unwrap();

    // The member is no longer in the live roster and this legacy batch predates
    // frozen_uid_members. Reversal still finds the booked ledger row directly.
    let empty_roster: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let outcome = apply_report_result(
        &pool,
        "D4",
        "S10",
        &ReportOutcome::Reversed,
        &empty_roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-old").await, 0.);
    assert_eq!(reversal_count_for_subject(&pool, "D4:S10").await, 1);
    let (confirmed, points, verdict, _) = item_details(&pool, "S10").await;
    assert!(confirmed);
    assert_eq!(points, 30.);
    assert_eq!(verdict.as_deref(), Some("reversed"));
}

#[tokio::test]
async fn postgres_report_rejects_colon_in_batch_desk() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_report_colon_{}_{}",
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

    let now = 1_765_756_800.;
    let roster: BTreeMap<String, (u64, String)> = [("m-1".to_string(), (101, "one".to_string()))]
        .into_iter()
        .collect();
    set_switch(&pool, "internal_score_ledger", true).await;
    set_switch(&pool, "goldbach_report_enabled", true).await;
    let staging_items = vec![
        serde_json::json!({
            "receipt_key": "S",
            "task_id": "L-invalid",
            "desk": "D:X",
            "ratio_vector": {"m-1": 1.0},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
        }),
        serde_json::json!({
            "receipt_key": "X:S",
            "task_id": "L-valid",
            "desk": "D",
            "ratio_vector": {"m-1": 1.0},
            "captured_at": 1,
            "confirmed": false,
            "confirmed_points": 0,
        }),
    ];
    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind("problem_pass_staging")
        .bind(
            serde_json::json!({"schema_version": 1, "captured_at": 1, "items": staging_items})
                .to_string(),
        )
        .execute(pool.pool())
        .await
        .unwrap();

    let repo = PgRepositories::new(pool.clone());
    let manual = pm_data::problem_pass::confirm_problem_pass(&repo, "D:X", "S", 10., now)
        .await
        .expect_err("colon in manual batch desk must be rejected");
    assert!(matches!(manual, pm_data::DataError::Query(_)));
    let report = apply_report_result(
        &pool,
        "D:X",
        "S",
        &ReportOutcome::Posted {
            awards: vec![(101, 10)],
        },
        &roster,
        now,
    )
    .await
    .expect_err("colon in report desk must be rejected");
    assert!(matches!(report, pm_data::DataError::Query(_)));
    assert_eq!(problem_pass_count(&pool).await, 0);

    // A colon inside submission_id remains valid under a colon-free desk, and
    // its settle key is unambiguous because the desk cannot absorb a prefix.
    let outcome = apply_report_result(
        &pool,
        "D",
        "X:S",
        &ReportOutcome::Posted {
            awards: vec![(101, 10)],
        },
        &roster,
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 10.);
    let key: String = sqlx::query_scalar(
        "SELECT idempotency_key FROM internal_score_events
         WHERE source='problem_pass' AND subject='D:X:S'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(key, "D:X:S:settle:m-1");
    let outcome = apply_report_result(&pool, "D", "X:S", &ReportOutcome::Reversed, &roster, now)
        .await
        .unwrap();
    assert_eq!(outcome, ApplyOutcome::Applied);
    assert_eq!(total_balance(&pool, "m-1").await, 0.);
}
