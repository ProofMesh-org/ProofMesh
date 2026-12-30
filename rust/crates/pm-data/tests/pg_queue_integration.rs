//! PostgreSQL 16 lease reclaimer and `db-load` benchmark tests.
//!
//! Built-in verifier queue tables were retired in migration 0026 (#985 / #1018).
//! This suite verifies the remaining `LeaseReclaimer` node-lease recovery and
//! single-leader advisory lock, `pm_bench_*` namespace validation, and `ClusterLive`
//! load harness helpers.

use pm_data::bench::{compute_percentiles, run_db_load};
use pm_data::{
    queue_channel_for_schema, validate_bench_schema_name, DataError, DbLoadConfig, DbLoadWorkload,
    ExternalVerifierRepository, LeaseReclaimer, NodeWriteRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories, QUEUE_NOTIFY_CHANNEL,
};
use pm_domain::{
    ChildNodeSpec, ClaimNextNodeRequest, ClaimNodeRequest, CommitDecompositionRequest,
    CommitVerifiedProofRequest, CreateExternalVerificationJobRequest, PostNoteRequest,
    RenewLeaseRequest, SaveCheckpointRequest,
};
use std::env;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;

#[path = "pg_queue_integration/child_ids.rs"]
mod child_ids;
#[path = "pg_queue_integration/external_job_storage.rs"]
mod external_job_storage;
#[path = "pg_queue_integration/external_verifier_retention.rs"]
mod external_verifier_retention;
#[path = "pg_queue_integration/lease_extension.rs"]
mod lease_extension;
#[path = "pg_queue_integration/lock_order.rs"]
mod lock_order;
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

#[path = "pg_queue_integration/reclaim.rs"]
mod reclaim;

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

    // Hold the reclaimer advisory lock on a competing transaction so the reclaimer yields cleanly.
    let mut lock_tx = pool.begin_read_write().await.unwrap();
    let got_lock: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtext('pm_lease_reclaim'), hashtext(current_schema()))",
    )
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

// ---------------------------------------------------------------------------
// Issue #1166: node proof-commit CAS/idempotency/CAS-serialization/atomicity and
// external-job reservation & decomposition mid-loop rollback contracts.
// ---------------------------------------------------------------------------

struct QueueCasFixture {
    dsn: String,
    schema: String,
    pool: PgPoolHandle,
    repo: PgRepositories,
}

async fn queue_cas_fixture(prefix: &str, max_connections: u32) -> Option<QueueCasFixture> {
    let dsn = test_dsn()?;
    let schema = test_schema::create_and_migrate(&dsn, prefix).await;
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections,
        acquire_timeout: Duration::from_secs(15),
        statement_timeout: Some(Duration::from_secs(30)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    Some(QueueCasFixture {
        dsn,
        schema,
        pool,
        repo,
    })
}

async fn blocked_by(conn: &mut sqlx::PgConnection, holder: i32) -> i32 {
    loop {
        if let Some(pid) = sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(holder)
        .fetch_optional(&mut *conn)
        .await
        .unwrap()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl QueueCasFixture {
    async fn cleanup(self) {
        self.pool.close().await;
        test_schema::drop(&self.dsn, &self.schema).await;
    }

    async fn insert_task(&self, task_id: &str) {
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
             VALUES ($1, 'Demo', 'theorem t : True', '[\"Mathlib\"]', '[\"Mathlib\"]', 'lean')",
        )
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn insert_open_node(&self, task_id: &str, node_id: &str) {
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status)
             VALUES ($1, $2, 'theorem t : True', '[\"Mathlib\"]', 'normal', 'OPEN')",
        )
        .bind(node_id)
        .bind(task_id)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    async fn claim(
        &self,
        node_id: &str,
        agent_id: &str,
        member_key: &str,
        now: f64,
    ) -> pm_domain::ClaimedNodeLease {
        self.repo
            .claim_node(
                &ClaimNodeRequest {
                    node_id: node_id.into(),
                    agent_id: agent_id.into(),
                    member_key: member_key.into(),
                    model_id: "test-model".into(),
                    model_family: "test".into(),
                    harness: "cli".into(),
                    harness_version: "1".into(),
                    lease_ttl_seconds: 600.0,
                    initial_activity_ttl_seconds: 600.0,
                    now,
                    ..Default::default()
                },
                &|_| false,
            )
            .await
            .unwrap()
    }

    async fn merge_version(&self, task_id: &str) -> i32 {
        sqlx::query_scalar("SELECT merge_version FROM tasks WHERE task_id = $1")
            .bind(task_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    async fn lease_deadlines(&self, node_id: &str) -> (f64, Option<f64>) {
        sqlx::query_as(
            "SELECT lease_expires_at, initial_activity_deadline_at FROM nodes WHERE node_id = $1",
        )
        .bind(node_id)
        .fetch_one(self.pool.pool())
        .await
        .unwrap()
    }

    async fn verify_attempts_used(&self, node_id: &str) -> i32 {
        sqlx::query_scalar("SELECT verify_attempts_used FROM nodes WHERE node_id = $1")
            .bind(node_id)
            .fetch_one(self.pool.pool())
            .await
            .unwrap()
    }

    async fn session_tokens(&self, node_id: &str, lease_epoch: i32) -> (String, i64, i64, i64) {
        sqlx::query_as(
            "SELECT outcome, CAST(reported_input_tokens AS BIGINT), CAST(reported_output_tokens AS BIGINT), CAST(reported_total_tokens AS BIGINT)
             FROM contribution_sessions WHERE node_id = $1 AND lease_epoch = $2",
        )
        .bind(node_id)
        .bind(lease_epoch)
        .fetch_one(self.pool.pool())
        .await
        .unwrap()
    }
}

#[allow(clippy::too_many_arguments)]
fn verified_req(
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    expected_version: i32,
    sub_id: &str,
    digest: &str,
    now: f64,
) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member_key.into(),
        lease_epoch,
        expected_version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 120,
        output_tokens: 45,
        total_tokens: 165,
        submission_id: Some(sub_id.into()),
        request_digest: Some(digest.into()),
        now,
    }
}

#[allow(clippy::too_many_arguments)]
fn external_reserve_req(
    operation: &str,
    job_id: &str,
    node_id: &str,
    task_id: &str,
    agent_id: &str,
    member_id: &str,
    epoch: i32,
    node_version: i32,
    sub_id: &str,
    now: f64,
) -> CreateExternalVerificationJobRequest {
    CreateExternalVerificationJobRequest {
        job_id: job_id.into(),
        operation: operation.into(),
        node_id: node_id.into(),
        task_id: task_id.into(),
        node_version,
        lease_epoch: epoch,
        agent_id: agent_id.into(),
        member_id: member_id.into(),
        authenticated_member: Some(member_id.into()),
        instance_session: None,
        submission_id: sub_id.into(),
        explicit_submission: true,
        request_digest: format!("{:064x}", sub_id.len() * 17 + sub_id.as_bytes()[0] as usize),
        payload_json: "{\"proof_body\":\"by trivial\",\"helpers\":\"\"}".into(),
        verifier_target: if operation == "verify_draft" {
            "draft"
        } else {
            "trusted"
        }
        .into(),
        verifier_request_id: format!("req-{job_id}"),
        verifier_request_json: "{}".into(),
        lease_ttl_seconds: 1200.0,
        now,
        ..Default::default()
    }
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("pg_queue_integration/commits/mod.rs");
include!("pg_queue_integration/reservations.rs");
include!("pg_queue_integration/rollback.rs");
include!("pg_queue_integration/refunds.rs");
include!("pg_queue_integration/deadlines.rs");
