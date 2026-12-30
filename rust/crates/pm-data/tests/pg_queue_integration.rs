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

#[path = "pg_queue_integration/external_job_storage.rs"]
mod external_job_storage;
#[path = "pg_queue_integration/external_verifier_retention.rs"]
mod external_verifier_retention;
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

    // 3. Substantive checkpoint clears initial_activity_deadline_at and extends lease_expires_at.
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
        lease_ttl_seconds: Some(1800.0),
        submission_id: None,
        request_digest: None,
        now: t0 + 120.0,
    })
    .await
    .unwrap();
    let after_checkpoint = repo
        .get_lease_status("n-direct", Some("Ada:1"), t0 + 120.0)
        .await
        .unwrap()
        .expect("lease should remain active after KEEP_LEASE checkpoint");
    assert_eq!(after_checkpoint.lease_expires_at, Some(t0 + 1920.0));
    assert_eq!(after_checkpoint.initial_activity_deadline_at, None);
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
    }
}

#[tokio::test]
async fn commit_verified_proof_is_atomic_idempotent_and_cas_safe() {
    let Some(f) = queue_cas_fixture("pm_vc_cas", 8).await else {
        return;
    };
    let t0 = 1_700_100_000.0;

    // --- Part 1: single-leaf commit, exact side effects, post-expiry replay, digest conflict ---
    f.insert_task("t-vc").await;
    f.insert_open_node("t-vc", "leaf-a").await;
    f.insert_open_node("t-vc", "leaf-a-sibling").await;
    let la = f.claim("leaf-a", "Ada:1", "Ada", t0).await;
    assert_eq!(la.lease_epoch, 1);
    sqlx::query(
        "UPDATE nodes SET max_verify_attempts = 5, token_budget = 5000 WHERE node_id = 'leaf-a'",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member, status,
             child_specs, glue_proof, rationale, target_version, created_at
         ) VALUES ('rp-1', 't-vc', 'leaf-a', 'Ada', 'PENDING', '[]', 'by trivial', 'split', $1, $2)",
    )
    .bind(la.version)
    .bind(t0)
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mv0 = f.merge_version("t-vc").await;
    assert_eq!(mv0, 0);
    let req_a = verified_req(
        "leaf-a",
        "Ada:1",
        "Ada",
        la.lease_epoch,
        la.version,
        "cp-a",
        &"1".repeat(64),
        t0 + 5.0,
    );
    let out_a = f.repo.commit_verified_proof(&req_a).await.unwrap();
    assert_eq!(out_a.status, "VERIFIED");
    assert!(!out_a.task_ready_for_merge);
    assert_eq!(out_a.merge_version, mv0);
    assert!(!out_a.replayed);

    type NodeBudgetRow = (
        String,
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<f64>,
        Option<i32>,
        Option<i64>,
        i32,
    );
    let row_a: NodeBudgetRow = sqlx::query_as(
        "SELECT status, claimed_by, verified_body, lease_expires_at, session_deadline_at,
                    max_verify_attempts, token_budget, verify_attempts_used
             FROM nodes WHERE node_id = 'leaf-a'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(row_a.0, "VERIFIED");
    assert_eq!(row_a.1, None);
    assert_eq!(row_a.2.as_deref(), Some("by trivial"));
    assert_eq!(row_a.3, None);
    assert_eq!(row_a.4, None);
    assert_eq!(row_a.5, None);
    assert_eq!(row_a.6, None);
    assert_eq!(row_a.7, 0);
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );

    let prop_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp-1'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(prop_status, "SUPERSEDED");
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM submission_receipts WHERE node_id = 'leaf-a' AND submission_id = 'cp-a'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(receipts, 1);

    // Replay after lease expiry still hits receipt cache and never re-accumulates tokens.
    let mut replay_req = req_a.clone();
    replay_req.now = t0 + 100_000.0;
    let replay = f.repo.commit_verified_proof(&replay_req).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.merge_version, out_a.merge_version);
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );
    assert_eq!(f.merge_version("t-vc").await, mv0);

    // Same submission_id with a different request digest is a Conflict and leaves DB untouched.
    let mut conflict_req = req_a.clone();
    conflict_req.request_digest = Some("2".repeat(64));
    conflict_req.now = t0 + 100_000.0;
    assert!(matches!(
        f.repo.commit_verified_proof(&conflict_req).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'leaf-a'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(receipts, 1);

    // Direct commit guards: expired lease time (without reclaimer), wrong epoch, wrong version.
    f.insert_task("t-guard").await;
    for (nid, exp, wrong_epoch, wrong_ver) in [
        ("g-exp", true, false, false),
        ("g-ep", false, true, false),
        ("g-ver", false, false, true),
    ] {
        f.insert_open_node("t-guard", nid).await;
        let lease = f.claim(nid, "Ada:1", "Ada", t0).await;
        let now = if exp { t0 + 601.0 } else { t0 + 5.0 };
        let mut r = verified_req(
            nid,
            "Ada:1",
            "Ada",
            if wrong_epoch {
                lease.lease_epoch + 1
            } else {
                lease.lease_epoch
            },
            if wrong_ver {
                lease.version + 1
            } else {
                lease.version
            },
            "sub-x",
            &"3".repeat(64),
            now,
        );
        assert!(matches!(
            f.repo.commit_verified_proof(&r).await,
            Err(DataError::Conflict(_))
        ));
        r.lease_epoch = lease.lease_epoch;
        r.expected_version = lease.version;
        // A wrong claimant on an otherwise valid lease is also rejected.
        r.agent_id = "Mallory:9".into();
        assert!(matches!(
            f.repo.commit_verified_proof(&r).await,
            Err(DataError::Conflict(_))
        ));
        let st: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = $1")
            .bind(nid)
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
        assert_eq!(st, "LEASED");
        assert_eq!(f.session_tokens(nid, lease.lease_epoch).await.0, "ACTIVE");
    }

    // --- Part 2: concurrent final two leaves -> merge_version exactly +1 per round, 5 rounds ---
    for round in 0..5u32 {
        let task_id = format!("t-race-{round}");
        let na = format!("r{round}-a");
        let nb = format!("r{round}-b");
        f.insert_task(&task_id).await;
        f.insert_open_node(&task_id, &na).await;
        f.insert_open_node(&task_id, &nb).await;
        let ca = f.claim(&na, "Ada:1", "Ada", t0).await;
        let cb = f.claim(&nb, "Bob:2", "Bob", t0).await;
        let mv_before = f.merge_version(&task_id).await;

        let pool_b = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 2,
            acquire_timeout: Duration::from_secs(15),
            ..PgPoolConfig::new(&f.dsn).with_schema(&f.schema)
        })
        .await
        .unwrap();
        let repo_b = PgRepositories::new(pool_b.clone());
        let barrier = Arc::new(Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier;
        let mut ra = verified_req(
            &na,
            "Ada:1",
            "Ada",
            ca.lease_epoch,
            ca.version,
            "sub-a",
            &format!("{round:a>03x}"),
            t0 + 10.0,
        );
        ra.request_digest = Some(format!("{:064x}", round + 10));
        let mut rb = verified_req(
            &nb,
            "Bob:2",
            "Bob",
            cb.lease_epoch,
            cb.version,
            "sub-b",
            "digest-b",
            t0 + 10.0,
        );
        rb.request_digest = Some(format!("{:064x}", round + 100));

        let h1 = tokio::spawn({
            let repo = f.repo.clone();
            async move {
                b1.wait().await;
                repo.commit_verified_proof(&ra).await
            }
        });
        let h2 = tokio::spawn({
            let repo = repo_b.clone();
            async move {
                b2.wait().await;
                repo.commit_verified_proof(&rb).await
            }
        });
        let (r1, r2) = tokio::join!(h1, h2);
        let o1 = r1.unwrap().unwrap();
        let o2 = r2.unwrap().unwrap();
        assert!(
            o1.task_ready_for_merge ^ o2.task_ready_for_merge,
            "round {round}: exactly one final leaf wins merge readiness: {o1:?} {o2:?}"
        );
        let loser_merge = if o1.task_ready_for_merge {
            o2.merge_version
        } else {
            o1.merge_version
        };
        let winner_merge = if o1.task_ready_for_merge {
            o1.merge_version
        } else {
            o2.merge_version
        };
        assert_eq!(
            winner_merge,
            mv_before + 1,
            "round {round}: merge_version bumps exactly once"
        );
        assert_eq!(loser_merge, mv_before);
        assert_eq!(f.merge_version(&task_id).await, mv_before + 1);
        pool_b.close().await;
    }

    // --- Part 3: rollback atomicity of commit_verified_proof_and_complete_job on non-Conflict failure ---
    f.insert_task("t-rb").await;
    f.insert_open_node("t-rb", "rb-leaf").await;
    let lr = f.claim("rb-leaf", "Ada:1", "Ada", t0).await;
    let job_id_rb = format!("vj_{:032x}", 777);
    let rres = f
        .repo
        .reserve_external_job(&external_reserve_req(
            "submit_proof",
            &job_id_rb,
            "rb-leaf",
            "t-rb",
            "Ada:1",
            "Ada",
            lr.lease_epoch,
            lr.version,
            "rb-sub",
            t0 + 1.0,
        ))
        .await
        .unwrap();
    assert!(rres.inserted);
    assert_eq!(f.verify_attempts_used("rb-leaf").await, 0);

    // Failing trigger on external_verification_jobs UPDATE makes the final job settle fail AFTER
    // node/session/receipt writes succeeded inside the savepoint; everything must roll back.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_ext_job_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected job settle failure'; END; $$",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER trg_fail_ext_job_update BEFORE UPDATE ON external_verification_jobs
         FOR EACH ROW EXECUTE FUNCTION fail_ext_job_update()",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let commit_req_rb = verified_req(
        "rb-leaf",
        "Ada:1",
        "Ada",
        lr.lease_epoch,
        lr.version,
        "rb-sub",
        &rres.record.request_digest,
        t0 + 2.0,
    );
    let err = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 2.0,
        )
        .await
        .expect_err("trigger failure must fail the transaction");
    assert!(
        !matches!(err, DataError::Conflict(_)),
        "non-Conflict rollback path, got {err:?}"
    );

    let job_after = f.repo.get_external_job(&job_id_rb).await.unwrap().unwrap();
    assert!(
        job_after.pending,
        "job stays pending for retry after rollback"
    );
    assert_eq!(job_after.status, "QUEUED");
    assert!(job_after.result_json.is_none());
    let rb_node: (String, Option<String>) =
        sqlx::query_as("SELECT status, verified_body FROM nodes WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_node, ("VERIFYING".into(), None));
    assert_eq!(
        f.session_tokens("rb-leaf", lr.lease_epoch).await,
        ("ACTIVE".into(), 0, 0, 0)
    );
    let rb_receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(
        rb_receipts, 0,
        "no partial receipt survives rolled-back settlement"
    );
    let rb_verifs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_verifs, 0);

    sqlx::query("DROP TRIGGER trg_fail_ext_job_update ON external_verification_jobs")
        .execute(f.pool.pool())
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION fail_ext_job_update()")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // After dropping the trigger the same pending job settles cleanly (recovery control).
    let settled = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 3.0,
        )
        .await
        .unwrap();
    assert!(!settled.pending);
    assert_eq!(settled.status, "DONE");

    f.cleanup().await;
}

#[tokio::test]
async fn concurrent_leaf_commits_succeed_above_single_file_merge_threshold() {
    let Some(f) = queue_cas_fixture("pm_merge_budget_race", 8).await else {
        return;
    };
    let task_id = "t-budget-race";
    let base_body = "x".repeat(1_900_000);
    f.insert_task(task_id).await;
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, status, statement, imports, verified_body)
         VALUES ('budget-base', $1, 'VERIFIED', 'theorem t : True', '[\"Mathlib\"]', $2)",
    )
    .bind(task_id)
    .bind(&base_body)
    .execute(f.pool.pool())
    .await
    .unwrap();
    f.insert_open_node(task_id, "budget-a").await;
    f.insert_open_node(task_id, "budget-b").await;

    let ca = f.claim("budget-a", "Ada:1", "Ada", 1_700_000_000.0).await;
    let cb = f.claim("budget-b", "Bob:2", "Bob", 1_700_000_000.0).await;
    let proof_body = "p".repeat(120_000);

    let barrier = Arc::new(Barrier::new(2));
    let request_a = verified_req(
        "budget-a",
        "Ada:1",
        "Ada",
        ca.lease_epoch,
        ca.version,
        "budget-sub-a",
        "a".repeat(64).as_str(),
        1_700_000_001.0,
    );
    let request_b = verified_req(
        "budget-b",
        "Bob:2",
        "Bob",
        cb.lease_epoch,
        cb.version,
        "budget-sub-b",
        "b".repeat(64).as_str(),
        1_700_000_001.0,
    );
    let h1 = tokio::spawn({
        let repo = f.repo.clone();
        let barrier = barrier.clone();
        let mut request = request_a;
        request.proof_body = proof_body.clone();
        async move {
            barrier.wait().await;
            repo.commit_verified_proof(&request).await
        }
    });
    let h2 = tokio::spawn({
        let repo = f.repo.clone();
        let mut request = request_b;
        request.proof_body = proof_body;
        async move {
            barrier.wait().await;
            repo.commit_verified_proof(&request).await
        }
    });
    let (result_a, result_b) = tokio::join!(h1, h2);
    assert!(result_a.unwrap().is_ok());
    assert!(result_b.unwrap().is_ok());

    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT node_id, status FROM nodes
         WHERE node_id IN ('budget-a', 'budget-b') ORDER BY node_id",
    )
    .fetch_all(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        statuses
            .iter()
            .filter(|(_, status)| status == "VERIFIED")
            .count(),
        2
    );

    f.cleanup().await;
}

#[tokio::test]
async fn inline_plan_preparation_defers_lease_activity_until_fallback_acceptance() {
    let Some(f) = queue_cas_fixture("pm_ext_inline", 2).await else {
        return;
    };
    f.insert_task("t").await;
    f.insert_open_node("t", "n").await;
    let lease = f.claim("n", "Ada:1", "Ada", 100.).await;
    let mut req = external_reserve_req(
        "submit_refinement",
        &format!("vj_{:032x}", 1),
        "n",
        "t",
        "Ada:1",
        "Ada",
        lease.lease_epoch,
        lease.version,
        "sub",
        110.,
    );
    req.verifier_request_id = "pending-inline".into();
    let job = f.repo.reserve_external_job(&req).await.unwrap().record;
    let inline = f
        .repo
        .replace_decomposition_plan(
            &job,
            &job.verifier_request_id,
            r#"{"plan":"inline"}"#,
            "{}",
            111.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.lease_deadlines("n").await, (700., Some(700.)));
    f.repo
        .replace_decomposition_plan(
            &inline,
            "pmjob-original",
            &req.verifier_request_json,
            &req.payload_json,
            115.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.lease_deadlines("n").await, (1310., None));
    f.cleanup().await;
}

#[tokio::test]
async fn reserve_external_job_guards_budget_and_abort_compensate() {
    let Some(f) = queue_cas_fixture("pm_ext_res", 4).await else {
        return;
    };
    let t0 = 1_700_200_000.0;
    f.insert_task("t-res").await;
    f.insert_open_node("t-res", "n-res").await;

    // Default claim has no max_verify_attempts; pin session_deadline_at and max_verify_attempts = 2.
    let lease = f.claim("n-res", "Ada:1", "Ada", t0).await;
    let session_deadline = t0 + 700.0; // lease_exp = t0 + 600; proposed reserve expiry = t0 + 1200 > session_deadline
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2, session_deadline_at = $1 WHERE node_id = 'n-res'")
        .bind(session_deadline)
        .execute(f.pool.pool())
        .await
        .unwrap();
    let epoch = lease.lease_epoch;
    let ver = lease.version;

    // Five negative cases on a fresh node state (used = 0 first, then used = max for budget check).
    type RejectCase<'a> = (&'a str, i32, i32, &'a str, f64);
    let cases: Vec<RejectCase<'_>> = vec![
        ("wrong-epoch", epoch + 1, ver, "Ada:1", t0 + 5.0),
        ("wrong-ver", epoch, ver + 1, "Ada:1", t0 + 5.0),
        ("expired-now", epoch, ver, "Ada:1", t0 + 601.0),
        ("wrong-agent", epoch, ver, "Bob:2", t0 + 5.0),
    ];
    for (label, ep, node_ver, agent, now) in cases {
        let jid = format!("vj_{:032x}", label.len());
        let mut r = external_reserve_req(
            "verify_draft",
            &jid,
            "n-res",
            "t-res",
            agent,
            "Ada",
            ep,
            node_ver,
            "sub-rej",
            now,
        );
        r.request_digest = format!("{:064x}", now as u64);
        let err = f.repo.reserve_external_job(&r).await.expect_err(label);
        assert!(
            matches!(err, DataError::Conflict(_)),
            "{label} expected Conflict, got {err:?}"
        );
    }
    // Over-budget rejection: set used == max == 2.
    sqlx::query("UPDATE nodes SET verify_attempts_used = 2 WHERE node_id = 'n-res'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let over = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc001),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-over",
        t0 + 10.0,
    );
    assert!(matches!(
        f.repo.reserve_external_job(&over).await,
        Err(DataError::Conflict(ref m)) if m.contains("max_verify_attempts")
    ));

    // All five rejections wrote zero job rows and left budget/session untouched.
    let jobs_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM external_verification_jobs WHERE node_id = 'n-res'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(jobs_count, 0);
    assert_eq!(f.verify_attempts_used("n-res").await, 2);
    let init_dl: Option<f64> = sqlx::query_scalar(
        "SELECT initial_activity_deadline_at FROM nodes WHERE node_id = 'n-res'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        init_dl,
        Some(t0 + 600.0),
        "rejected reservations must not clear initial_activity_deadline_at"
    );

    // Reserve an attempt but defer lease activity until the verifier accepts.
    sqlx::query("UPDATE nodes SET verify_attempts_used = 0 WHERE node_id = 'n-res'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let mut ok_req = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc002),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-ok",
        t0 + 10.0,
    );
    ok_req.verifier_request_id = "pending-first".into();
    let reserved = f.repo.reserve_external_job(&ok_req).await.unwrap();
    assert!(reserved.inserted);
    assert_eq!(f.verify_attempts_used("n-res").await, 1);
    let initial = (t0 + 600., Some(t0 + 600.));
    assert_eq!(f.lease_deadlines("n-res").await, initial);
    // Losing the envelope CAS must roll back the entire attempted acknowledgement.
    assert!(f
        .repo
        .attach_external_job_request(&ok_req.job_id, "req-first", "wrong", t0 + 11.)
        .await
        .unwrap()
        .is_none());
    assert_eq!(f.lease_deadlines("n-res").await, initial);

    // abort_reserved_external_job deletes pending job and decrements verify_attempts_used back.
    f.repo
        .abort_reserved_external_job(&ok_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert_eq!(f.verify_attempts_used("n-res").await, 0);
    assert!(f
        .repo
        .get_external_job(&ok_req.job_id)
        .await
        .unwrap()
        .is_none());

    assert_eq!(f.lease_deadlines("n-res").await, initial);

    // An accepted job caps the expiry at the session deadline and is no longer abortable.
    let mut done_req = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc003),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-done",
        t0 + 20.0,
    );
    done_req.verifier_request_id = "pending-second".into();
    f.repo.reserve_external_job(&done_req).await.unwrap();
    f.repo
        .attach_external_job_request(
            &done_req.job_id,
            "req-second",
            &done_req.verifier_request_json,
            t0 + 21.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.lease_deadlines("n-res").await, (session_deadline, None));
    f.repo
        .abort_reserved_external_job(&done_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert_eq!(f.verify_attempts_used("n-res").await, 1);
    f.repo
        .complete_external_job(
            &done_req.job_id,
            &done_req.verifier_request_json,
            "{\"ok\":true,\"verified\":true}",
            false,
            t0 + 21.0,
        )
        .await
        .unwrap();
    f.repo
        .abort_reserved_external_job(&done_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert!(f
        .repo
        .get_external_job(&done_req.job_id)
        .await
        .unwrap()
        .is_some());
    assert_eq!(f.verify_attempts_used("n-res").await, 1);

    f.cleanup().await;
}

#[tokio::test]
async fn commit_decomposition_child_conflict_rolls_back_prior_children_and_parent() {
    let Some(f) = queue_cas_fixture("pm_dec_rb", 4).await else {
        return;
    };
    let t0 = 1_700_300_000.0;
    f.insert_task("t-dec").await;
    f.insert_task("t-dec-other").await;
    // Use distinct non-implication statements so graph split passes reflector checks.
    sqlx::query("INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status) VALUES ('parent-p', 't-dec', 'theorem root_t : P → Q', '[\"Mathlib\"]', 'normal', 'OPEN')")
        .execute(f.pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status) VALUES ('existing-child', 't-dec-other', 'theorem other : S → R', '[\"Mathlib\"]', 'normal', 'OPEN')")
        .execute(f.pool.pool()).await.unwrap();
    let lp = f.claim("parent-p", "Ada:1", "Ada", t0).await;

    let children = [
        ChildNodeSpec {
            node_id: "new_c1".into(),
            statement: "theorem c1 : P".into(),
            difficulty: "normal".into(),
            ..Default::default()
        },
        ChildNodeSpec {
            node_id: "existing-child".into(),
            statement: "theorem c2 : Q → R".into(),
            difficulty: "normal".into(),
            ..Default::default()
        },
    ];
    let req = CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "parent-p".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(lp.lease_epoch),
        expected_version: Some(lp.version),
        glue_proof: "by constructor".into(),
        glue_helpers: String::new(),
        parent_imports: vec!["Mathlib".into()],
        children: children.to_vec(),
        shared_child_ids: Vec::new(),
        keep_child_id: None,
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 1500.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 10,
        output_tokens: 5,
        total_tokens: 15,
        submission_id: Some("decomp-1".into()),
        request_digest: Some("d".repeat(64)),
        now: t0 + 10.0,
    };

    let res = f.repo.commit_decomposition(&req).await;
    assert!(
        matches!(res, Err(DataError::Conflict(ref m)) if m.contains("already exists")),
        "expected second-child conflict from insert loop, got {res:?}"
    );

    let new_c1_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE node_id = 'new_c1'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(
        new_c1_count, 0,
        "first inserted child must roll back when second child conflicts"
    );
    let parent: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id = 'parent-p'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        parent,
        ("LEASED".into(), Some("Ada:1".into()), lp.lease_epoch)
    );
    assert_eq!(
        f.session_tokens("parent-p", lp.lease_epoch).await.0,
        "ACTIVE"
    );
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'parent-p' AND submission_id = 'decomp-1'")
        .fetch_one(f.pool.pool()).await.unwrap();
    assert_eq!(receipts, 0);
    let child_edges: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE parent_node_id = 'parent-p'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(child_edges, 0);

    f.cleanup().await;
}

#[tokio::test]
async fn post_note_enforces_500_cap_under_concurrency_and_node_ownership() {
    let Some(f) = queue_cas_fixture("pm_notes", 6).await else {
        return;
    };
    let t0 = 1_700_400_000.0;
    f.insert_task("t-notes").await;
    f.insert_task("t-other").await;
    f.insert_open_node("t-notes", "n-notes").await;
    f.insert_open_node("t-other", "n-other").await;

    sqlx::query(
        "INSERT INTO task_notes(task_id, node_id, author_member, author_role, kind, authority, content, created_at)
         SELECT 't-notes', 'n-notes', 'Ada', 'prover', 'note', 'member', 'prefill ' || g, $1 FROM generate_series(1, 499) g",
    )
    .bind(t0)
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut handles = Vec::new();
    for i in 0..4usize {
        let repo = f.repo.clone();
        handles.push(tokio::spawn(async move {
            repo.post_note(&PostNoteRequest {
                task_id: "t-notes".into(),
                node_id: Some("n-notes".into()),
                author_member: "Ada".into(),
                actor_member_id: Some("Ada".into()),
                author_role: "prover".into(),
                kind: "note".into(),
                authority: "member".into(),
                content: format!("concurrent note {i}"),
                now: t0 + i as f64,
            })
            .await
        }));
    }
    let mut ok_count = 0;
    let mut conflicts = 0;
    for h in handles {
        match h.await.unwrap() {
            Ok(rec) => {
                ok_count += 1;
                assert!(rec.content.starts_with("concurrent note "));
            }
            Err(DataError::Conflict(ref msg)) => {
                conflicts += 1;
                assert!(
                    msg.contains("500"),
                    "conflict message names the 500 cap: {msg}"
                );
            }
            Err(other) => panic!("unexpected post_note error: {other:?}"),
        }
    }
    assert_eq!(
        ok_count, 1,
        "499 prefilled + 4 concurrent -> exactly 1 succeeds"
    );
    assert_eq!(conflicts, 3);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_notes WHERE task_id = 't-notes'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(count, 500);

    // Cross-task node_id returns NotFound and does not write a row.
    let cross = PostNoteRequest {
        task_id: "t-notes".into(),
        node_id: Some("n-other".into()),
        author_member: "Bob".into(),
        actor_member_id: Some("Bob".into()),
        author_role: "prover".into(),
        kind: "note".into(),
        authority: "member".into(),
        content: "cross task note".into(),
        now: t0 + 10.0,
    };
    assert!(matches!(
        f.repo.post_note(&cross).await,
        Err(DataError::NotFound(_))
    ));

    f.cleanup().await;
}

#[tokio::test]
async fn complete_external_job_refund_verify_attempts_is_atomic_idempotent_and_epoch_fenced() {
    let Some(f) = queue_cas_fixture("pm_ext_refund", 4).await else {
        return;
    };
    let t0 = 1_700_000_000.0;
    f.insert_task("t-ref").await;
    f.insert_open_node("t-ref", "n-ref").await;
    let lease1 = f.claim("n-ref", "Ada:1", "Ada", t0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'n-ref'")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // 1. Reserve verify_draft -> consumes budget (1/1).
    let draft1 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd001),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d1",
        t0 + 1.0,
    );
    assert!(f.repo.reserve_external_job(&draft1).await.unwrap().inserted);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // Mismatched expected_request_json neither settles nor refunds.
    let mismatch = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            "{\"request_id\":\"wrong\"}",
            r#"{"ok":false,"compiler_checked":false,"retryable":true}"#,
            true,
            t0 + 2.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(mismatch.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // 2. Settling verify_draft with refund_verify_attempt=true atomically refunds 1 -> 0.
    let settled1 = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            &draft1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 3.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled1.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);

    // 3. Budget is restored, so a second verify_draft succeeds under max_verify_attempts=1.
    let draft2 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd002),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d2",
        t0 + 4.0,
    );
    assert!(f.repo.reserve_external_job(&draft2).await.unwrap().inserted);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    // 4. Idempotent replay of already-settled draft1 with refund_verify_attempt=true must NOT double-refund!
    let replay1 = f
        .repo
        .complete_external_job(
            &draft1.job_id,
            &draft1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 5.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!replay1.pending);
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "replaying already-settled infra_fault must not double-refund"
    );

    // 5. Settling draft2 with refund_verify_attempt=false (compiler-checked PROOF_REJECTED) keeps budget spent.
    let settled2 = f
        .repo
        .complete_external_job(
            &draft2.job_id,
            &draft2.verifier_request_json,
            r#"{"ok":false,"compiler_checked":true,"execution_class":"PROOF_REJECTED","retryable":false}"#,
            false,
            t0 + 8.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled2.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    let draft3 = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd004),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-d3",
        t0 + 9.0,
    );
    assert!(matches!(
        f.repo.reserve_external_job(&draft3).await,
        Err(DataError::Conflict(msg)) if msg.contains("max_verify_attempts")
    ));

    // 6. Stale lease_epoch fencing: reserve a draft on lease1 (bump cap to 2), end lease1,
    //    claim lease2 and consume 1 draft attempt, then settle lease1's draft with refund=true ->
    //    lease2's verify_attempts_used must remain 1.
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-ref'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let stale_draft = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd005),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-stale",
        t0 + 10.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&stale_draft)
            .await
            .unwrap()
            .inserted
    );
    // A final leaves both draft attempts intact until settlement closes the
    // entire lease. A replay with refund=true must not touch its successor.
    let submit1 = external_reserve_req(
        "submit_proof",
        &format!("vj_{:032x}", 0xd003),
        "n-ref",
        "t-ref",
        "Ada:1",
        "Ada",
        lease1.lease_epoch,
        lease1.version,
        "sub-s1",
        t0 + 11.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&submit1)
            .await
            .unwrap()
            .inserted
    );
    assert_eq!(f.verify_attempts_used("n-ref").await, 2);
    let settled_submit = f
        .repo
        .complete_external_job(
            &submit1.job_id,
            &submit1.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 12.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled_submit.pending);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);
    assert_eq!(
        f.repo
            .get_lease_status("n-ref", None, t0 + 13.)
            .await
            .unwrap()
            .unwrap()
            .status,
        "OPEN"
    );

    let lease2 = f.claim("n-ref", "Bob:1", "Bob", t0 + 10_000.0).await;
    assert_eq!(lease2.lease_epoch, lease1.lease_epoch + 1);
    assert_eq!(f.verify_attempts_used("n-ref").await, 0);
    let lease2_draft = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xd006),
        "n-ref",
        "t-ref",
        "Bob:1",
        "Bob",
        lease2.lease_epoch,
        lease2.version,
        "sub-l2",
        t0 + 10_001.0,
    );
    assert!(
        f.repo
            .reserve_external_job(&lease2_draft)
            .await
            .unwrap()
            .inserted
    );
    assert_eq!(f.verify_attempts_used("n-ref").await, 1);

    f.repo
        .complete_external_job(
            &submit1.job_id,
            &submit1.verifier_request_json,
            "{}",
            true,
            t0 + 10_002.,
        )
        .await
        .unwrap();
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "a replayed final cannot refund a new lease"
    );
    let settled_stale = f
        .repo
        .complete_external_job(
            &stale_draft.job_id,
            &stale_draft.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"execution_class":"ENV_FAULT","retryable":true}"#,
            true,
            t0 + 10_002.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!settled_stale.pending);
    assert_eq!(
        f.verify_attempts_used("n-ref").await,
        1,
        "stale lease_epoch infra_fault refund must not decrement new claimant's verify_attempts_used"
    );

    f.cleanup().await;
}

/// Issue #411 (§3.2d, §3.2h): PG16 contracts for:
/// 1. `renew_lease` capping at `session_deadline_at` while remaining non-shrinking below it;
/// 2. `save_checkpoint` (`KEEP_LEASE`) extending `lease_expires_at` (capped by `session_deadline_at`,
///    never shrinking an already longer lease) and clearing `initial_activity_deadline_at`;
/// 3. `save_checkpoint` blank/whitespace guard on `contribution_sessions.saved_checkpoint`;
/// 4. `PgPoolHandle::connect` rejecting `statement_timeout = Some(Duration::ZERO)`.
#[tokio::test]
async fn pg16_lease_deadline_checkpoint_guards_and_zero_timeout() {
    let Some(f) = queue_cas_fixture("pm_411_lease", 4).await else {
        return;
    };

    // 0. Pool connect rejects Some(Duration::ZERO) so Postgres statement_timeout cannot be disabled.
    let zero_cfg = PgPoolConfig {
        statement_timeout: Some(Duration::ZERO),
        ..PgPoolConfig::new(&f.dsn).with_schema(&f.schema)
    };
    assert!(
        PgPoolHandle::connect(&zero_cfg).await.is_err(),
        "PgPoolHandle::connect must reject statement_timeout = Some(Duration::ZERO)"
    );

    let t0 = 1_700_600_000.0;
    f.insert_task("t-411").await;
    for node_id in ["n-keep", "n-blank-rel", "n-renew"] {
        sqlx::query(
            "INSERT INTO nodes(task_id, node_id, status, statement, imports)
             VALUES ('t-411', $1, 'OPEN', 'True', '[]')",
        )
        .bind(node_id)
        .execute(f.pool.pool())
        .await
        .unwrap();
    }

    // 1. renew_lease: non-shrinking when old_expiry > now + ttl, hard-capped at session_deadline_at.
    let renew_lease = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-renew".into(),
                agent_id: "Ada:r1".into(),
                member_key: "Ada".into(),
                model_id: "test-model".into(),
                model_family: "test".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 3600.0,
                initial_activity_ttl_seconds: 0.0,
                now: t0,
                force_takeover: false,
                planner_override: true,
                allowed_tiers: Vec::new(),
                max_active_leases_per_member: None,
                available_minutes: Some(40), // session_deadline_at = t0 + 2400
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(renew_lease.session_deadline_at, Some(t0 + 2400.0));
    assert_eq!(renew_lease.lease_expires_at, t0 + 2400.0);

    // Shorter renew TTL must not shrink an existing lease that is already at t0 + 2400.
    let kept = f
        .repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-renew".into(),
            agent_id: "Ada:r1".into(),
            lease_epoch: Some(renew_lease.lease_epoch),
            lease_ttl_seconds: 600.0,
            now: t0 + 100.0,
            planner_override: false,
        })
        .await
        .unwrap();
    assert_eq!(kept.lease_expires_at, Some(t0 + 2400.0));

    // Longer renew TTL must still cap strictly at session_deadline_at.
    let capped = f
        .repo
        .renew_lease(&RenewLeaseRequest {
            node_id: "n-renew".into(),
            agent_id: "Ada:r1".into(),
            lease_epoch: Some(renew_lease.lease_epoch),
            lease_ttl_seconds: 7200.0,
            now: t0 + 1000.0,
            planner_override: true,
        })
        .await
        .unwrap();
    assert_eq!(capped.lease_expires_at, Some(t0 + 2400.0));

    // Once now >= session_deadline_at, renew_lease is rejected.
    assert!(matches!(
        f.repo
            .renew_lease(&RenewLeaseRequest {
                node_id: "n-renew".into(),
                agent_id: "Ada:r1".into(),
                lease_epoch: Some(renew_lease.lease_epoch),
                lease_ttl_seconds: 1800.0,
                now: t0 + 2400.0,
                planner_override: true,
            })
            .await,
        Err(DataError::Conflict(_))
    ));

    // 2. save_checkpoint KEEP_LEASE + blank guard.
    let keep = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-keep".into(),
                agent_id: "Ada:k1".into(),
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
                available_minutes: Some(25), // session_deadline_at = t0 + 1500
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(keep.lease_expires_at, t0 + 600.0);
    assert_eq!(keep.initial_activity_deadline_at, Some(t0 + 600.0));
    assert_eq!(keep.session_deadline_at, Some(t0 + 1500.0));

    // 2a. Blank/whitespace KEEP_LEASE does NOT flip saved_checkpoint 0 -> 1,
    //     does NOT clear initial_activity_deadline_at, and does NOT bypass it.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "   \n\t  ".into(),
            release: false,
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 100.0,
        })
        .await
        .unwrap();
    let (draft_after_blank, exp_after_blank, init_after_blank): (
        Option<String>,
        Option<f64>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = 'n-keep'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(draft_after_blank, None);
    assert_eq!(exp_after_blank, Some(t0 + 600.0));
    assert_eq!(init_after_blank, Some(t0 + 600.0));
    let saved_after_blank: i32 = sqlx::query_scalar(
        "SELECT saved_checkpoint FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        saved_after_blank, 0,
        "blank checkpoint must not flip saved_checkpoint from 0 to 1"
    );

    // 2b. Non-empty KEEP_LEASE clears initial_activity_deadline_at, extends lease_expires_at
    //     (capped by session_deadline_at = t0 + 1500), and sets saved_checkpoint = 1.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "by trivial".into(),
            release: false,
            input_tokens: 20,
            output_tokens: 10,
            total_tokens: 30,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 150.0,
        })
        .await
        .unwrap();
    let (draft_after_real, exp_after_real, init_after_real): (
        Option<String>,
        Option<f64>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT draft_checkpoint, lease_expires_at, initial_activity_deadline_at
         FROM nodes WHERE node_id = 'n-keep'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(draft_after_real.as_deref(), Some("by trivial"));
    assert_eq!(exp_after_real, Some(t0 + 1500.0));
    assert_eq!(init_after_real, None);
    let saved_after_real: i32 = sqlx::query_scalar(
        "SELECT saved_checkpoint FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(saved_after_real, 1);

    // 2c. KEEP_LEASE with a shorter lease_ttl_seconds must never shrink lease_expires_at.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "by simp".into(),
            release: false,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(300.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 200.0,
        })
        .await
        .unwrap();
    let exp_non_shrinking: Option<f64> =
        sqlx::query_scalar("SELECT lease_expires_at FROM nodes WHERE node_id = 'n-keep'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(exp_non_shrinking, Some(t0 + 1500.0));

    // 2d. Subsequent blank release preserves saved_checkpoint = 1 and existing draft_checkpoint.
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-keep".into(),
            agent_id: "Ada:k1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(keep.lease_epoch),
            expected_version: Some(keep.version),
            checkpoint_code: "   ".into(),
            release: true,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 250.0,
        })
        .await
        .unwrap();
    let (draft_after_release, status_after_release): (Option<String>, String) =
        sqlx::query_as("SELECT draft_checkpoint, status FROM nodes WHERE node_id = 'n-keep'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(draft_after_release.as_deref(), Some("by simp"));
    assert_eq!(status_after_release, "OPEN");
    let (saved_on_close, outcome_on_close): (i32, String) = sqlx::query_as(
        "SELECT saved_checkpoint, outcome FROM contribution_sessions
         WHERE node_id = 'n-keep' AND lease_epoch = $1",
    )
    .bind(keep.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(saved_on_close, 1);
    assert_eq!(outcome_on_close, "CHECKPOINT");

    // 3. Blank checkpoint with release=true on a fresh session must NOT flip saved_checkpoint 0 -> 1.
    let blank_rel = f
        .repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "n-blank-rel".into(),
                agent_id: "Ada:b1".into(),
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
                available_minutes: None,
                max_verify_attempts: None,
            },
            &|_| false,
        )
        .await
        .unwrap();
    f.repo
        .save_checkpoint(&SaveCheckpointRequest {
            node_id: "n-blank-rel".into(),
            agent_id: "Ada:b1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(blank_rel.lease_epoch),
            expected_version: Some(blank_rel.version),
            checkpoint_code: "".into(),
            release: true,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            lease_ttl_seconds: Some(1800.0),
            submission_id: None,
            request_digest: None,
            now: t0 + 50.0,
        })
        .await
        .unwrap();
    let (blank_saved, blank_outcome): (i32, String) = sqlx::query_as(
        "SELECT saved_checkpoint, outcome FROM contribution_sessions
         WHERE node_id = 'n-blank-rel' AND lease_epoch = $1",
    )
    .bind(blank_rel.lease_epoch)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        blank_saved, 0,
        "blank checkpoint release must not set saved_checkpoint = 1"
    );
    assert_eq!(blank_outcome, "CHECKPOINT");

    f.cleanup().await;
}
