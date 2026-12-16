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
    let disabled = repo
        .append_score_event(&ScoreEventInput {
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
    assert_eq!(disabled, pm_data::score_ledger::AppendOutcome::Disabled);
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
    // Idempotency: replaying floor-a adds nothing; a changed payload on the
    // same key is a Conflict, not a silent no-op.
    let replay = repo
        .append_score_event(&ScoreEventInput {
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
    assert_eq!(replay, pm_data::score_ledger::AppendOutcome::Replayed);
    let conflict = repo
        .append_score_event(&ScoreEventInput {
            source: ScoreEventSource::Floor,
            member_id: "Alice".into(),
            subject: "gap-x".into(),
            points: 5.,
            ratio_snapshot: None,
            reversal_of: None,
            idempotency_key: Some("floor-a".into()),
            created_at: t0,
        })
        .await
        .unwrap();
    assert_eq!(conflict, pm_data::score_ledger::AppendOutcome::Conflict);
    let missing_key = repo
        .append_score_event(&ScoreEventInput {
            source: ScoreEventSource::Floor,
            member_id: "Alice".into(),
            subject: "gap-x".into(),
            points: 2.,
            ratio_snapshot: None,
            reversal_of: None,
            idempotency_key: None,
            created_at: t0,
        })
        .await
        .expect_err("unkeyed events are rejected");
    assert!(matches!(missing_key, pm_data::DataError::Query(_)));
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

    // Schema-level append-only guard: UPDATE / DELETE / TRUNCATE are rejected
    // even for a direct SQL writer, not just by this module's conventions.
    assert!(sqlx::query(
        "UPDATE internal_score_events SET points=999 WHERE idempotency_key='floor-a'"
    )
    .execute(pool.pool())
    .await
    .is_err());
    assert!(
        sqlx::query("DELETE FROM internal_score_events WHERE idempotency_key='floor-a'")
            .execute(pool.pool())
            .await
            .is_err()
    );
    assert!(sqlx::query("TRUNCATE internal_score_events")
        .execute(pool.pool())
        .await
        .is_err());
    // A second reversal for the same original is rejected by the partial
    // unique index.
    assert!(sqlx::query(
        "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,reversal_of,idempotency_key,created_at)
         VALUES ('rev2','reversal','Alice','x',-2,$1,'reversal2',1)"
    )
    .bind(&floor_event)
    .execute(pool.pool())
    .await
    .is_err());
    // A direct reversal row that does not negate the original is rejected by
    // the trigger as well.
    assert!(sqlx::query(
        "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,reversal_of,idempotency_key,created_at)
         VALUES ('rev3','reversal','Alice','x',-999,$1,'reversal3',1)"
    )
    .bind(&floor_event)
    .execute(pool.pool())
    .await
    .is_err());
    assert_eq!(repo.score_balance("Alice", t0 + 100.).await.unwrap(), 3.);
    // Invalid as_of must fail fast; a NaN comparison would otherwise be NaN > any
    // finite timestamp in PostgreSQL and return the all-time balance.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
        assert!(matches!(
            repo.score_balance("Alice", bad).await,
            Err(pm_data::DataError::Query(_))
        ));
    }

    // PostgreSQL float8 semantics: NaN compares greater than +Infinity and
    // NaN = NaN is TRUE, so the constraints must pin finite ranges explicitly.
    for (label, sql) in [
        (
            "created_at NaN",
            "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,idempotency_key,created_at) VALUES ('x1','floor','Alice','x',1,'k-nan','NaN'::float8)",
        ),
        (
            "created_at Infinity",
            "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,idempotency_key,created_at) VALUES ('x2','floor','Alice','x',1,'k-inf','Infinity'::float8)",
        ),
        (
            "points Infinity",
            "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,idempotency_key,created_at) VALUES ('x3','floor','Alice','x','Infinity'::float8,'k-pinf',1)",
        ),
        (
            "points NaN",
            "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,idempotency_key,created_at) VALUES ('x4','floor','Alice','x','NaN'::float8,'k-pnan',1)",
        ),
        (
            "ratio NaN",
            "INSERT INTO internal_score_events (event_id,source,member_id,subject,points,ratio_snapshot,idempotency_key,created_at) VALUES ('x5','floor','Alice','x',1,'NaN'::float8,'k-rnan',1)",
        ),
    ] {
        assert!(
            sqlx::query(sql).execute(pool.pool()).await.is_err(),
            "{label} must be rejected by the schema constraints"
        );
    }
    // Floor (保底分) ingestion: the main-site heartbeat counter mirrors into
    // one-point floor events, idempotently and only for newly credited hours.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at, legacy_blocked)
         VALUES(101, 'alice', 'Alice', '[]', 0, 0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES('goldbach_points:user:101',$1,1)",
    )
    .bind(r#"{"heartbeat": 2}"#)
    .execute(pool.pool())
    .await
    .unwrap();
    let before = repo.score_balance("Alice", t0 + 100.).await.unwrap();
    let appended = pm_data::score_ledger::ingest_floor_credits(&pool, t0 + 100.)
        .await
        .unwrap();
    assert_eq!(appended, 2);
    assert_eq!(
        repo.score_balance("Alice", t0 + 100.).await.unwrap(),
        before + 2.
    );
    // Replay adds nothing; a growing counter adds only the missing hours.
    assert_eq!(
        pm_data::score_ledger::ingest_floor_credits(&pool, t0 + 101.)
            .await
            .unwrap(),
        0
    );
    sqlx::query("UPDATE runtime_settings SET value=$1 WHERE name='goldbach_points:user:101'")
        .bind(r#"{"heartbeat": 3}"#)
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        pm_data::score_ledger::ingest_floor_credits(&pool, t0 + 102.)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.score_balance("Alice", t0 + 105.).await.unwrap(),
        before + 3.
    );

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    pool.close().await;
}
