//! #507 S1: Real PostgreSQL 16 contract for the internal score ledger:
//! switch gating (default off), append-only events, idempotency keys,
//! reversal-based rollback and as-of balance. Exercises the production
//! `PgRepositories` SQL.

use pm_data::{
    score_ledger::{ScoreEventInput, ScoreEventSource, ScoreLedgerRepository, SWITCH_KEY},
    PgPoolConfig, PgPoolHandle, PgRepositories,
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
async fn postgres_score_ledger_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_scoreledger_{}_{}",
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
    let repo = PgRepositories::new(pool.clone());

    let t0 = 1_700_000_000.;
    // Switch defaults to off: writes are no-ops, balance stays zero.
    assert!(!repo.score_ledger_enabled().await.unwrap());
    repo.append_score_event(&ScoreEventInput {
        source: ScoreEventSource::Floor,
        member_id: "Alice".into(),
        subject: "gap-x".into(),
        points: 2.,
        ratio_snapshot: None,
        reversal_of: None,
        idempotency_key: Some("floor-a".into()),
        created_at: t0,
    })
    .await
    .unwrap();
    assert_eq!(repo.score_balance("Alice", t0 + 100.).await.unwrap(), 0.);

    sqlx::query("INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)")
        .bind(SWITCH_KEY)
        .bind(r#"{"enabled":true}"#)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo.score_ledger_enabled().await.unwrap());

    repo.append_score_event(&ScoreEventInput {
        source: ScoreEventSource::Floor,
        member_id: "Alice".into(),
        subject: "gap-x".into(),
        points: 2.,
        ratio_snapshot: None,
        reversal_of: None,
        idempotency_key: Some("floor-a".into()),
        created_at: t0,
    })
    .await
    .unwrap();
    repo.append_score_event(&ScoreEventInput {
        source: ScoreEventSource::ProblemPass,
        member_id: "Alice".into(),
        subject: "gap-y".into(),
        points: 3.,
        ratio_snapshot: Some(0.5),
        reversal_of: None,
        idempotency_key: Some("pp-a".into()),
        created_at: t0 + 10.,
    })
    .await
    .unwrap();
    // Idempotency: replaying floor-a adds nothing.
    repo.append_score_event(&ScoreEventInput {
        source: ScoreEventSource::Floor,
        member_id: "Alice".into(),
        subject: "gap-x".into(),
        points: 2.,
        ratio_snapshot: None,
        reversal_of: None,
        idempotency_key: Some("floor-a".into()),
        created_at: t0,
    })
    .await
    .unwrap();
    assert_eq!(repo.score_balance("Alice", t0 + 5.).await.unwrap(), 2.);
    assert_eq!(repo.score_balance("Alice", t0 + 100.).await.unwrap(), 5.);

    let floor_event: String = sqlx::query_scalar(
        "SELECT event_id FROM internal_score_events WHERE idempotency_key='floor-a'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        repo.append_score_reversal(&floor_event, "Alice", "duplicate credit", t0 + 20.)
            .await
            .unwrap(),
        pm_data::score_ledger::AppendOutcome::Appended
    );
    // Reversal is idempotent on its own key.
    assert_eq!(
        repo.append_score_reversal(&floor_event, "Alice", "duplicate credit", t0 + 20.)
            .await
            .unwrap(),
        pm_data::score_ledger::AppendOutcome::AlreadyReversed
    );
    assert_eq!(repo.score_balance("Alice", t0 + 100.).await.unwrap(), 3.);

    let err = repo
        .append_score_reversal("missing-event", "Alice", "x", t0 + 30.)
        .await
        .expect_err("missing original must fail");
    assert!(matches!(err, pm_data::DataError::NotFound(_)));

    // A reversal may not target a member other than the original's owner.
    let err = repo
        .append_score_reversal(&floor_event, "Mallory", "x", t0 + 40.)
        .await
        .expect_err("member mismatch must fail");
    assert!(matches!(err, pm_data::DataError::Query(_)));
    assert_eq!(repo.score_balance("Alice", t0 + 100.).await.unwrap(), 3.);

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    pool.close().await;
}
