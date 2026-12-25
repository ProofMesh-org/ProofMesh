//! PostgreSQL 16 lease reclaimer and `db-load` benchmark tests.
//!
//! Built-in verifier queue tables were retired in migration 0026 (#985 / #1018).
//! This suite verifies the remaining `LeaseReclaimer` node-lease recovery and
//! single-leader advisory lock, `pm_bench_*` namespace validation, and `ClusterLive`
//! load harness helpers.

use pm_data::bench::{compute_percentiles, run_db_load};
use pm_data::{
    queue_channel_for_schema, validate_bench_schema_name, DataError, DbLoadConfig, DbLoadWorkload,
    LeaseReclaimer, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
    QUEUE_NOTIFY_CHANNEL,
};
use pm_domain::{ClaimNextNodeRequest, ClaimNodeRequest, RenewLeaseRequest, SaveCheckpointRequest};
use std::env;
use std::time::Duration;

#[path = "common/test_schema.rs"]
mod test_schema;

fn test_dsn() -> Option<String> {
    let required = env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

#[tokio::test]
async fn reclaimer_reopens_expired_node_leases_and_enforces_single_leader() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_reclaim").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let now = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('t-rec', 'Demo.Rec', 'True', '[]', 'lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(
             task_id, node_id, status, statement, imports, claimed_by,
             lease_epoch, lease_expires_at, initial_activity_deadline_at,
             session_deadline_at, max_verify_attempts, token_budget, verify_attempts_used
         ) VALUES (
             't-rec', 'n-exp', 'LEASED', 'True', '[]', 'Ada:1',
             1, $1, $1, $2, 5, 1000, 2
         ), (
             't-rec', 'n-live', 'LEASED', 'True', '[]', 'Ada:1',
             1, $2, NULL, NULL, NULL, NULL, 0
         )",
    )
    .bind(now - 5.0)
    .bind(now + 600.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // Hold the schema advisory lock on a competing transaction so the reclaimer yields cleanly.
    let mut lock_tx = pool.begin_read_write().await.unwrap();
    let got_lock: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext(current_schema()))")
            .fetch_one(&mut *lock_tx)
            .await
            .unwrap();
    assert!(got_lock);

    let contended = repo.reclaim_if_leader(now).await.unwrap();
    assert!(!contended.acquired_lock);
    assert_eq!(contended.total_reclaimed(), 0);
    lock_tx.rollback().await.unwrap();

    let report = repo.reclaim_if_leader(now).await.unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_nodes, 1);
    assert_eq!(report.total_reclaimed(), 1);

    let (expired_status, live_status): (String, String) = sqlx::query_as(
        "SELECT (SELECT status FROM nodes WHERE node_id = 'n-exp'),
                (SELECT status FROM nodes WHERE node_id = 'n-live')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(expired_status, "OPEN");
    assert_eq!(live_status, "LEASED");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn bench_schema_validation_enforces_namespace_and_identifier_rules() {
    for valid in ["pm_bench_1", "pm_bench_smoke_2026", "pm_bench_a_b_c"] {
        assert!(
            validate_bench_schema_name(valid).is_ok(),
            "expected valid: {valid}"
        );
    }
    for invalid in [
        "",
        "public",
        "pm_bench_",
        "pm_other_123",
        "pm_bench_bad-name",
        "pm_bench_bad;drop",
        &format!("pm_bench_{}", "a".repeat(60)),
    ] {
        assert!(
            matches!(
                validate_bench_schema_name(invalid),
                Err(DataError::Query(_))
            ),
            "expected invalid: {invalid}"
        );
    }

    let Some(dsn) = test_dsn() else {
        return;
    };
    let mut cfg = DbLoadConfig::new(&dsn);
    cfg.workers = 2;
    cfg.ops_per_worker = 3;
    cfg.max_connections = 4;
    cfg.workloads = DbLoadWorkload::all();
    assert_eq!(cfg.workloads, vec![DbLoadWorkload::ClusterLive]);

    let report = run_db_load(&cfg).await.unwrap();
    assert_eq!(report.workloads.len(), 1);
    assert_eq!(report.workloads[0].name, "cluster_live");
    assert_eq!(report.workloads[0].ops, 6);
    assert_eq!(report.workloads[0].errors, 0);
}

#[test]
fn percentiles_and_channel_helpers() {
    let mut empty: Vec<f64> = Vec::new();
    assert_eq!(compute_percentiles(&mut empty), (0.0, 0.0, 0.0, 0.0));

    let mut samples = vec![10.0, 1.0, 5.0, 2.0, 8.0];
    let (p50, p95, p99, max) = compute_percentiles(&mut samples);
    assert_eq!(p50, 5.0);
    assert!(p95 >= p50 && p99 >= p95);
    assert_eq!(max, 10.0);

    assert_eq!(queue_channel_for_schema(None), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(queue_channel_for_schema(Some("")), QUEUE_NOTIFY_CHANNEL);
    assert_eq!(
        queue_channel_for_schema(Some(&"a".repeat(60))),
        QUEUE_NOTIFY_CHANNEL
    );
    assert_eq!(queue_channel_for_schema(Some("public")), "pmq_public");
    let scoped = queue_channel_for_schema(Some("pm_test_1"));
    assert_eq!(scoped, "pmq_pm_test_1");
    assert!(scoped.len() <= 63);
}

#[tokio::test]
async fn claim_caps_initial_lease_and_renew_never_shrinks() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_lease_init").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 4,
        acquire_timeout: Duration::from_secs(10),
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));
    let t0 = 1_700_000_000.0;

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('t-lease', 'Demo.Lease', 'True', '[]', 'lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('t-lease', 'n-direct', 'OPEN', 'True', '[]'),
                ('t-lease', 'n-auto', 'OPEN', 'True', '[]'),
                ('t-lease', 'n-presets', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports, claimed_by,
                           lease_epoch, lease_expires_at, session_deadline_at,
                           max_verify_attempts, token_budget, verify_attempts_used)
         VALUES ('t-lease', 'n-ranked-first', 'LEASED', 'True', '[]', 'Former:1',
                 4, $1, $2, 5, 1000, 3)",
    )
    .bind(t0 - 5.0)
    .bind(t0 - 2.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(
             task_id, node_id, node_version, lease_epoch, agent_id, member_key,
             model_id, model_family, harness, harness_version, started_at, last_activity_at
         ) VALUES ('t-lease', 'n-ranked-first', 1, 4, 'Former:1', 'Former',
                   'model', 'family', 'cli', '1', $1, $1)",
    )
    .bind(t0 - 600.0)
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Direct claim_node caps initial lease_expires_at to initial_activity_deadline_at.
    let direct = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-direct".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 1800.0,
                initial_activity_ttl_seconds: 600.0,
                now: t0,
                force_takeover: false,
                planner_override: false,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: Some(4),
                available_minutes: Some(35),
                max_verify_attempts: Some(2),
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(direct.lease_expires_at, t0 + 600.0);
    assert_eq!(direct.initial_activity_deadline_at, Some(t0 + 600.0));
    assert_eq!(direct.session_deadline_at, Some(t0 + 2100.0));
    assert_eq!(direct.max_verify_attempts, Some(2));
    assert_eq!(direct.verify_attempts_used, 0);

    // 2. Renew before first substantive activity does NOT shrink the lease.
    let before_activity = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-direct".into(),
            agent_id: "Ada:1".into(),
            lease_epoch: Some(direct.lease_epoch),
            lease_ttl_seconds: 1800.0,
            now: t0 + 60.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(before_activity.lease_expires_at, Some(t0 + 600.0));
    assert_eq!(
        before_activity.initial_activity_deadline_at,
        Some(t0 + 600.0)
    );

    // 3. Substantive checkpoint clears initial_activity_deadline_at; subsequent renew extends to full TTL.
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-direct".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(direct.lease_epoch),
        expected_version: None,
        checkpoint_code: "{\"partial_code\":\"by trivial\"}".into(),
        release: false,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: None,
        request_digest: None,
        now: t0 + 120.0,
    })
    .await
    .unwrap();
    let after_activity = repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-direct".into(),
            agent_id: "Ada:1".into(),
            lease_epoch: Some(direct.lease_epoch),
            lease_ttl_seconds: 1800.0,
            now: t0 + 125.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(after_activity.lease_expires_at, Some(t0 + 1925.0));
    assert_eq!(after_activity.initial_activity_deadline_at, None);
    let mut renew = RenewLeaseRequest {
        node_id: "n-direct".into(),
        agent_id: "Ada:1".into(),
        lease_epoch: Some(direct.lease_epoch),
        lease_ttl_seconds: 1800.0,
        now: t0 + 400.0,
        planner_override: false,
    };
    let bounded = repo.renew_lease(&renew).await.unwrap();
    assert_eq!(bounded.lease_expires_at, Some(t0 + 2100.0));
    renew.now = t0 + 2100.0;
    assert!(repo.renew_lease(&renew).await.is_err());

    // 4. Auto claim_next_node also caps initial lease_expires_at to initial_activity_deadline_at.
    let auto = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: Some(vec!["t-lease".into()]),
            exclude_task_ids: Vec::new(),
            required_tags: Vec::new(),
            candidates: (0..128)
                .map(|index| pm_domain::ClaimCandidate {
                    node_id: format!("missing-{index}"),
                    version: 1,
                })
                .chain([
                    pm_domain::ClaimCandidate {
                        node_id: "n-auto".into(),
                        version: 999,
                    },
                    pm_domain::ClaimCandidate {
                        node_id: "n-ranked-first".into(),
                        version: 1,
                    },
                    pm_domain::ClaimCandidate {
                        node_id: "n-auto".into(),
                        version: 1,
                    },
                ])
                .collect(),
            agent_id: "Ada:2".into(),
            member_key: "Ada".into(),
            model_id: "test-model".into(),
            model_family: "test".into(),
            harness: "cli".into(),
            harness_version: "1".into(),
            allowed_tiers: Vec::new(),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now: t0,
            max_active_leases_per_member: Some(4),
            available_minutes: None,
            max_verify_attempts: None,
        })
        .await
        .unwrap()
        .expect("claim_next_node should honor preview ranking");
    assert_eq!(auto.node_id, "n-ranked-first");
    assert_eq!(auto.lease_epoch, 5);
    assert_eq!(auto.lease_expires_at, t0 + 600.0);
    assert_eq!(auto.initial_activity_deadline_at, Some(t0 + 600.0));
    let budgets: (Option<f64>, Option<i32>, Option<i64>, i32) = sqlx::query_as(
        "SELECT session_deadline_at, max_verify_attempts, token_budget, verify_attempts_used
         FROM nodes WHERE node_id='n-ranked-first'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(budgets, (None, None, None, 0));
    let prior_session: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions
         WHERE node_id='n-ranked-first' AND lease_epoch=4",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(prior_session, "EXPIRED");

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, tags)
         VALUES ('t-filter', 'Demo.Filter', 'True', '[]', 'lean', '[\"alpha\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, status, statement, imports)
         VALUES ('t-filter', 'n-filter', 'OPEN', 'True', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let filtered = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: None,
            exclude_task_ids: vec!["t-filter".into()],
            required_tags: vec!["alpha".into()],
            candidates: vec![pm_domain::ClaimCandidate {
                node_id: "n-filter".into(),
                version: 1,
            }],
            agent_id: "Ada:3".into(),
            member_key: "Ada".into(),
            model_id: "test-model".into(),
            model_family: "test".into(),
            harness: "cli".into(),
            harness_version: "1".into(),
            allowed_tiers: Vec::new(),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now: t0,
            max_active_leases_per_member: Some(4),
            available_minutes: None,
            max_verify_attempts: None,
        })
        .await
        .unwrap();
    assert!(
        filtered.is_none(),
        "exclusion wins over preferred task and candidate list"
    );

    sqlx::query(
        "UPDATE nodes SET session_deadline_at=$1, max_verify_attempts=1, verify_attempts_used=1
         WHERE node_id='n-presets'",
    )
    .bind(t0 + 900.0)
    .execute(pool.pool())
    .await
    .unwrap();
    let preset = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-presets".into(),
                agent_id: "Ada:3".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 1800.0,
                initial_activity_ttl_seconds: 600.0,
                now: t0,
                force_takeover: false,
                planner_override: false,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: Some(4),
                available_minutes: Some(30),
                max_verify_attempts: Some(9),
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(preset.session_deadline_at, Some(t0 + 900.0));
    assert_eq!(preset.max_verify_attempts, Some(1));
    assert_eq!(preset.verify_attempts_used, 1);

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
