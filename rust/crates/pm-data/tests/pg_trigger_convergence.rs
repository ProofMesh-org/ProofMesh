//! PostgreSQL 16 verification suite for Work Package G (#876):
//! - Fresh vs upgraded `pg_trigger` inventory equivalence after migrations 0019–0021;
//! - Preservation of append-only tamper-proof `internal_score_events` triggers
//!   and reversal-based score rollback;
//! - Explicit transaction participant-budget clearing across reclaim,
//!   checkpoint release, failure release, duplicate submission replay, planner
//!   force-release, pause/resume, overdue takeover, replan, and DB rollback;
//! - Explicit transaction `node_summary_changes` cursor maintenance across all
//!   node and failure write paths plus atomic rollback;
//! - Explicit transaction `verifier_workers.active_jobs` slot release across
//!   verification/certificate/build completion, requeue, multi-worker reclaim,
//!   queued-only expiry non-decrement, and DB rollback.

#[path = "common/test_schema.rs"]
mod test_schema;

use pm_data::{
    apply_schema_migrations, load_schema_bundle, LeaseReclaimer, NodeWriteRepository, PgPoolConfig,
    PgPoolHandle, PgRepositories, PlannerWriteRepository, VerifierQueueRepository,
};
use pm_domain::{
    CertificateJobOutcome, ClaimNextNodeRequest, ClaimNodeRequest, CompleteCertificateJobRequest,
    CompleteModuleBuildJobRequest, CompleteVerificationJobRequest, CreateTaskDbParams,
    PlannerActor, ReportFailureRequest, SaveCheckpointRequest, SetNodeDispatchDbParams,
    SetNodeRoutingDbParams, VerificationTerminalStatus,
};
use sqlx::Row;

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

async fn query_user_triggers(pool: &PgPoolHandle) -> Vec<(String, String, String)> {
    sqlx::query(
        "SELECT c.relname::text AS table_name, t.tgname::text AS trigger_name, t.tgenabled::text AS enabled
         FROM pg_trigger t
         JOIN pg_class c ON c.oid = t.tgrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema()
           AND NOT t.tgisinternal
         ORDER BY 1, 2",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
    .into_iter()
    .map(|row| {
        (
            row.get::<String, _>("table_name"),
            row.get::<String, _>("trigger_name"),
            row.get::<String, _>("enabled"),
        )
    })
    .collect()
}

struct BudgetSnapshot {
    status: String,
    claimed_by: Option<String>,
    lease_expires_at: Option<f64>,
    initial_activity_deadline_at: Option<f64>,
    session_deadline_at: Option<f64>,
    max_verify_attempts: Option<i32>,
    token_budget: Option<i64>,
    verify_attempts_used: i32,
}

async fn budget_snapshot(pool: &PgPoolHandle, node_id: &str) -> BudgetSnapshot {
    let row = sqlx::query(
        "SELECT status, claimed_by, lease_expires_at, initial_activity_deadline_at,
                session_deadline_at, max_verify_attempts, token_budget, verify_attempts_used
         FROM nodes WHERE node_id = $1",
    )
    .bind(node_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    BudgetSnapshot {
        status: row.get("status"),
        claimed_by: row.get("claimed_by"),
        lease_expires_at: row.get("lease_expires_at"),
        initial_activity_deadline_at: row.get("initial_activity_deadline_at"),
        session_deadline_at: row.get("session_deadline_at"),
        max_verify_attempts: row.get("max_verify_attempts"),
        token_budget: row.get("token_budget"),
        verify_attempts_used: row.get("verify_attempts_used"),
    }
}

async fn seed_budgeted_lease(pool: &PgPoolHandle, node_id: &str, epoch: i32, expires_at: f64) {
    sqlx::query(
        "UPDATE nodes
         SET status = 'LEASED',
             claimed_by = 'Ada',
             lease_epoch = $2,
             lease_expires_at = $3,
             initial_activity_deadline_at = 1700000500.0,
             session_deadline_at = 1700001000.0,
             max_verify_attempts = 5,
             token_budget = 100000,
             verify_attempts_used = 3
         WHERE node_id = $1",
    )
    .bind(node_id)
    .bind(epoch)
    .bind(expires_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn fresh_and_upgraded_schemas_match_pg_trigger_inventory_and_preserve_audit_guards() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let full_bundle = load_schema_bundle().unwrap();
    assert!(full_bundle.migrations.last().unwrap().version >= 21);

    // 1. Fresh schema migrated directly to the latest version.
    let fresh_schema = test_schema::create_and_migrate(&dsn, "pm_trg_fresh").await;
    let fresh_pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&fresh_schema))
        .await
        .unwrap();
    let fresh_triggers = query_user_triggers(&fresh_pool).await;

    // 2. Pre-0019 schema (migrations 1..=18 + all 9 legacy business triggers)
    //    upgraded in-place via migrations 0019, 0020, and 0021.
    let admin = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(&dsn)
    })
    .await
    .unwrap();
    let upg_schema = test_schema::create(&admin, "pm_trg_upgrade").await;
    admin.close().await;
    let upg_pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&upg_schema))
        .await
        .unwrap();

    let mut pre19_bundle = full_bundle.clone();
    pre19_bundle.migrations.retain(|m| m.version <= 18);
    apply_schema_migrations(&upg_pool, &pre19_bundle, 1_700_000_000.0)
        .await
        .unwrap();
    // Simulate legacy pre-0019 database with all 9 business side-effect triggers.
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION pm_trg_clear_participant_budget() RETURNS TRIGGER
         LANGUAGE plpgsql AS $$
         BEGIN
             NEW.initial_activity_deadline_at := NULL;
             NEW.session_deadline_at := NULL;
             NEW.max_verify_attempts := NULL;
             NEW.token_budget := NULL;
             NEW.verify_attempts_used := 0;
             RETURN NEW;
         END;
         $$;
         CREATE OR REPLACE TRIGGER clear_participant_budget
             BEFORE UPDATE OF status ON nodes
             FOR EACH ROW
             WHEN (NEW.status != 'LEASED'
                   AND (NEW.initial_activity_deadline_at IS NOT NULL OR NEW.session_deadline_at IS NOT NULL
                        OR NEW.max_verify_attempts IS NOT NULL
                        OR NEW.token_budget IS NOT NULL OR NEW.verify_attempts_used != 0))
             EXECUTE FUNCTION pm_trg_clear_participant_budget();
         CREATE OR REPLACE FUNCTION pm_trg_summary_on_node_insert() RETURNS TRIGGER
         LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO node_summary_changes(node_id, task_id) VALUES(NEW.node_id, NEW.task_id);
             RETURN NEW;
         END;
         $$;
         CREATE OR REPLACE TRIGGER summary_on_insert
             AFTER INSERT ON nodes
             FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_node_insert();
         CREATE OR REPLACE FUNCTION pm_trg_summary_on_node_update() RETURNS TRIGGER
         LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO node_summary_changes(node_id, task_id) VALUES(NEW.node_id, NEW.task_id)
                 ON CONFLICT (node_id) DO UPDATE SET task_id = EXCLUDED.task_id, change_id = DEFAULT;
             RETURN NEW;
         END;
         $$;
         CREATE OR REPLACE TRIGGER summary_on_update
             AFTER UPDATE OF status, version, planner_guidance, dispatch_paused, pause_reason,
                             pause_category, draft_checkpoint, difficulty, min_tier, preferred_tier, depends_on
             ON nodes
             FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_node_update();
         CREATE OR REPLACE FUNCTION pm_trg_summary_on_failure() RETURNS TRIGGER
         LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO node_summary_changes(node_id, task_id)
                 SELECT node_id, task_id FROM nodes WHERE node_id = NEW.node_id
                 ON CONFLICT (node_id) DO UPDATE SET task_id = EXCLUDED.task_id, change_id = DEFAULT;
             RETURN NEW;
         END;
         $$;
         CREATE OR REPLACE TRIGGER summary_on_failure
             AFTER INSERT ON negative_cache
             FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_failure();
         CREATE OR REPLACE TRIGGER summary_on_failure_update
             AFTER UPDATE ON negative_cache
             FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_failure();
         CREATE OR REPLACE FUNCTION pm_trg_release_worker_slot() RETURNS TRIGGER
         LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE verifier_workers SET active_jobs = GREATEST(0, active_jobs - 1)
                 WHERE worker_id = OLD.worker_id;
             RETURN COALESCE(NEW, OLD);
         END;
         $$;
         CREATE OR REPLACE TRIGGER release_certificate_slot
             AFTER UPDATE OF status ON certificate_jobs
             FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
             EXECUTE FUNCTION pm_trg_release_worker_slot();
         CREATE OR REPLACE TRIGGER remove_certificate_slot
             AFTER DELETE ON certificate_jobs
             FOR EACH ROW WHEN (OLD.status = 'CLAIMED')
             EXECUTE FUNCTION pm_trg_release_worker_slot();
         CREATE OR REPLACE TRIGGER release_verifier_slot
             AFTER UPDATE OF status ON verification_jobs
             FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
             EXECUTE FUNCTION pm_trg_release_worker_slot();
         CREATE OR REPLACE TRIGGER release_build_slot
             AFTER UPDATE OF status ON module_build_jobs
             FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
             EXECUTE FUNCTION pm_trg_release_worker_slot();",
    )
    .execute(upg_pool.pool())
    .await
    .unwrap();
    let pre19_triggers = query_user_triggers(&upg_pool).await;
    for legacy_name in [
        "clear_participant_budget",
        "summary_on_insert",
        "summary_on_update",
        "summary_on_failure",
        "summary_on_failure_update",
        "release_certificate_slot",
        "remove_certificate_slot",
        "release_verifier_slot",
        "release_build_slot",
    ] {
        assert!(
            pre19_triggers
                .iter()
                .any(|(_, name, mode)| name == legacy_name && mode == "O"),
            "pre-0019 schema must contain {legacy_name}"
        );
    }

    // Upgrade to version 21.
    apply_schema_migrations(&upg_pool, &full_bundle, 1_700_000_010.0)
        .await
        .unwrap();
    let upgraded_triggers = query_user_triggers(&upg_pool).await;

    // Fresh and upgraded schemas must expose the exact same 6 user triggers:
    // 2 permanent 0012 tamper-proof guards + 4 disabled opt-in outbox triggers.
    assert_eq!(fresh_triggers, upgraded_triggers);
    let expected: Vec<(String, String, String)> = vec![
        (
            "internal_score_events",
            "internal_score_events_append_only_trigger",
            "O",
        ),
        (
            "internal_score_events",
            "internal_score_events_no_truncate_trigger",
            "O",
        ),
        ("runtime_settings", "capture_gateway_receipt", "D"),
        ("verification_jobs", "capture_terminal_job", "D"),
        ("verification_jobs", "capture_verification_event", "D"),
        ("verifications", "capture_verification_result", "D"),
    ]
    .into_iter()
    .map(|(a, b, c)| (a.into(), b.into(), c.into()))
    .collect();
    assert_eq!(fresh_triggers, expected);

    // Confirm all 5 legacy trigger functions are dropped cleanly.
    let fn_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_proc p
         JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = current_schema()
           AND p.proname IN (
               'pm_trg_clear_participant_budget',
               'pm_trg_summary_on_node_insert',
               'pm_trg_summary_on_node_update',
               'pm_trg_summary_on_failure',
               'pm_trg_release_worker_slot'
           )",
    )
    .fetch_one(upg_pool.pool())
    .await
    .unwrap();
    assert_eq!(fn_count, 0);

    // 3. Verify 0012 tamper-proof audit triggers remain enforced AND reversal
    //    rollback works cleanly.
    sqlx::query(
        "INSERT INTO internal_score_events(
             event_id, source, member_id, subject, points, idempotency_key, created_at
         ) VALUES ('ev-1', 'problem_pass', 'Ada', 'task-1', 10.0, 'idem-ev-1', 1700000100.0)",
    )
    .execute(upg_pool.pool())
    .await
    .unwrap();

    // UPDATE, DELETE, and TRUNCATE must all be rejected by the database.
    assert!(
        sqlx::query("UPDATE internal_score_events SET points = 99.0 WHERE event_id = 'ev-1'")
            .execute(upg_pool.pool())
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM internal_score_events WHERE event_id = 'ev-1'")
            .execute(upg_pool.pool())
            .await
            .is_err()
    );
    assert!(sqlx::query("TRUNCATE internal_score_events")
        .execute(upg_pool.pool())
        .await
        .is_err());

    // Mismatched reversal amount is rejected; exact reversal nets to 0.0;
    // duplicate reversal is rejected by unique index.
    assert!(sqlx::query(
        "INSERT INTO internal_score_events(
             event_id, source, member_id, subject, points, reversal_of, idempotency_key, created_at
         ) VALUES ('rev-bad', 'reversal', 'Ada', 'task-1', -5.0, 'ev-1', 'idem-rev-bad', 1700000101.0)",
    )
    .execute(upg_pool.pool())
    .await
    .is_err());

    sqlx::query(
        "INSERT INTO internal_score_events(
             event_id, source, member_id, subject, points, reversal_of, idempotency_key, created_at
         ) VALUES ('rev-1', 'reversal', 'Ada', 'task-1', -10.0, 'ev-1', 'idem-rev-1', 1700000102.0)",
    )
    .execute(upg_pool.pool())
    .await
    .unwrap();

    let net_points: f64 =
        sqlx::query_scalar("SELECT SUM(points) FROM internal_score_events WHERE member_id = 'Ada'")
            .fetch_one(upg_pool.pool())
            .await
            .unwrap();
    assert!((net_points - 0.0).abs() < 1e-9);

    assert!(sqlx::query(
        "INSERT INTO internal_score_events(
             event_id, source, member_id, subject, points, reversal_of, idempotency_key, created_at
         ) VALUES ('rev-dup', 'reversal', 'Ada', 'task-1', -10.0, 'ev-1', 'idem-rev-dup', 1700000103.0)",
    )
    .execute(upg_pool.pool())
    .await
    .is_err());

    fresh_pool.close().await;
    upg_pool.close().await;
    test_schema::drop(&dsn, &fresh_schema).await;
    test_schema::drop(&dsn, &upg_schema).await;
}

#[tokio::test]
async fn explicit_transactions_clear_participant_budget_without_trigger_across_all_paths() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_trg_budget").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());

    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, allowed_imports)
         VALUES ('t-g1', 'Conjectures.Test.G1', 'theorem t : True', '[]', 'lean', '[\"Mathlib\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, status, version)
         VALUES ('n-g1', 't-g1', 'theorem t : True', '[]', 'OPEN', 1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let now = 1_700_000_200.0;
    let assert_cleared = |snap: &BudgetSnapshot, expected_status: &str| {
        assert_eq!(snap.status, expected_status);
        assert_eq!(snap.claimed_by, None);
        assert_eq!(snap.lease_expires_at, None);
        assert_eq!(
            snap.initial_activity_deadline_at, None,
            "initial_activity_deadline_at must be NULL"
        );
        assert_eq!(
            snap.session_deadline_at, None,
            "session_deadline_at must be NULL"
        );
        assert_eq!(
            snap.max_verify_attempts, None,
            "max_verify_attempts must be NULL"
        );
        assert_eq!(snap.token_budget, None, "token_budget must be NULL");
        assert_eq!(
            snap.verify_attempts_used, 0,
            "verify_attempts_used must be 0"
        );
    };

    // 1. Expired lease reclaim clears all 5 budget columns explicitly.
    seed_budgeted_lease(&pool, "n-g1", 1, now - 10.0).await;
    let report = repo.reclaim_if_leader(now).await.unwrap();
    assert_eq!(report.expired_nodes, 1);
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");

    // 2. Save checkpoint with release=true clears budget AND duplicate
    //    submission_id replays idempotently.
    seed_budgeted_lease(&pool, "n-g1", 2, now + 600.0).await;
    let ckpt_req = SaveCheckpointRequest {
        node_id: "n-g1".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(2),
        expected_version: Some(1),
        checkpoint_code: "-- partial proof".into(),
        release: true,
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 30,
        submission_id: Some("sub-ckpt-g1".into()),
        request_digest: Some("dig-ckpt-g1".into()),
        now,
    };
    let ckpt_out = repo.save_checkpoint(&ckpt_req).await.unwrap();
    assert!(ckpt_out.released && !ckpt_out.replayed);
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");
    let ckpt_replay = repo.save_checkpoint(&ckpt_req).await.unwrap();
    assert!(ckpt_replay.replayed);

    // 3. Report failure with release=true clears budget AND duplicate replay works.
    seed_budgeted_lease(&pool, "n-g1", 3, now + 600.0).await;
    let fail_req = ReportFailureRequest {
        node_id: "n-g1".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        model_family: "test".into(),
        lease_epoch: Some(3),
        expected_version: Some(1),
        failure_class: "LOCAL_STUCK".into(),
        strategy_fingerprint: "fp-1".into(),
        tried_approach: "simp".into(),
        lean_error_digest: "none".into(),
        verifiable_fact: "none".into(),
        recommended_action: "retry".into(),
        compiler_fact: String::new(),
        compiler_digest: String::new(),
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        release: true,
        submission_id: Some("sub-fail-g1".into()),
        request_digest: Some("dig-fail-g1".into()),
        now,
    };
    let fail_out = repo.report_failure(&fail_req).await.unwrap();
    assert!(fail_out.released && !fail_out.replayed);
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");
    let fail_replay = repo.report_failure(&fail_req).await.unwrap();
    assert!(fail_replay.replayed);

    // 4. Pause with force_release=true clears budget, then resume restores OPEN.
    let admin_actor = PlannerActor {
        role: "admin".into(),
        member_id: Some("Ops".into()),
    };
    seed_budgeted_lease(&pool, "n-g1", 4, now + 600.0).await;
    repo.set_node_dispatch(&SetNodeDispatchDbParams {
        actor: admin_actor.clone(),
        node_ids: vec!["n-g1".into()],
        paused: true,
        reason: "maintenance pause".into(),
        category: "MANUAL".into(),
        force_release: true,
        actor_label: "Ops".into(),
        now,
    })
    .await
    .unwrap();
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");
    repo.set_node_dispatch(&SetNodeDispatchDbParams {
        actor: admin_actor.clone(),
        node_ids: vec!["n-g1".into()],
        paused: false,
        reason: "resume".into(),
        category: "MANUAL".into(),
        force_release: false,
        actor_label: "Ops".into(),
        now: now + 1.0,
    })
    .await
    .unwrap();

    // 5. Planner force_release_node clears budget explicitly.
    seed_budgeted_lease(&pool, "n-g1", 5, now + 600.0).await;
    repo.force_release_node(&admin_actor, "n-g1", "manual release", now + 2.0)
        .await
        .unwrap();
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");

    // 6. Overdue/force takeover (`LEASED -> LEASED`) resets stale participant
    //    budget columns atomically while assigning the new lease epoch.
    seed_budgeted_lease(&pool, "n-g1", 6, now + 600.0).await;
    let taken = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "n-g1".into(),
            agent_id: "Ops".into(),
            member_key: "Ops".into(),
            model_id: "test".into(),
            model_family: "test".into(),
            harness: "test".into(),
            harness_version: "1".into(),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now: now + 3.0,
            force_takeover: true,
            planner_override: true,
            allowed_tiers: Vec::new(),
            max_active_leases_per_member: None,
        })
        .await
        .unwrap();
    assert_eq!(taken.lease_epoch, 7);
    let takeover_snap = budget_snapshot(&pool, "n-g1").await;
    assert_eq!(takeover_snap.status, "LEASED");
    assert_eq!(
        takeover_snap.session_deadline_at, None,
        "session_deadline_at must reset on takeover"
    );
    assert_eq!(
        takeover_snap.max_verify_attempts, None,
        "max_verify_attempts must reset on takeover"
    );
    assert_eq!(
        takeover_snap.token_budget, None,
        "token_budget must reset on takeover"
    );
    assert_eq!(
        takeover_snap.verify_attempts_used, 0,
        "verify_attempts_used must reset on takeover"
    );

    // 7. Database transaction rollback leaves leased status & budget intact.
    seed_budgeted_lease(&pool, "n-g1", 8, now + 600.0).await;
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query(
        "UPDATE nodes
         SET status = 'OPEN', claimed_by = NULL, lease_expires_at = NULL,
             initial_activity_deadline_at = NULL, session_deadline_at = NULL,
             max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
         WHERE node_id = 'n-g1'",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    let rolled_back = budget_snapshot(&pool, "n-g1").await;
    assert_eq!(rolled_back.status, "LEASED");
    assert_eq!(rolled_back.max_verify_attempts, Some(5));
    assert_eq!(rolled_back.token_budget, Some(100_000));
    assert_eq!(rolled_back.verify_attempts_used, 3);

    // 8. Replan clears budget explicitly.
    repo.replan_node(
        &admin_actor,
        &serde_json::json!({"node_id": "n-g1"}),
        now + 5.0,
    )
    .await
    .unwrap();
    assert_cleared(&budget_snapshot(&pool, "n-g1").await, "OPEN");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

async fn summary_change_id(pool: &PgPoolHandle, node_id: &str) -> i64 {
    sqlx::query_scalar("SELECT change_id FROM node_summary_changes WHERE node_id = $1")
        .bind(node_id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn explicit_transactions_maintain_node_summary_changes_without_triggers() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_trg_summary").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let now = 1_700_000_000.0;
    let admin = PlannerActor {
        role: "admin".into(),
        member_id: Some("Ops".into()),
    };

    // 1. create_root_task inserts root node and creates initial node_summary_changes row.
    repo.create_root_task(&CreateTaskDbParams {
        task_id: "t-g2".into(),
        root_node_id: "n-g2".into(),
        module_name: "Demo.G2".into(),
        frozen_statement: "True".into(),
        imports: Vec::new(),
        backend: "lean".into(),
        allowed_imports: Vec::new(),
        shared_prelude: String::new(),
        owner_planner: Some("Ops".into()),
        co_planners: Vec::new(),
        priority: 10,
        tags: Vec::new(),
        dispatch_enabled: true,
    })
    .await
    .unwrap();
    let mut prev = summary_change_id(&pool, "n-g2").await;

    // 2. claim_next_node advances change_id.
    let leased = repo
        .claim_next_node(&ClaimNextNodeRequest {
            task_ids: Some(vec!["t-g2".into()]),
            agent_id: "Ada".into(),
            member_key: "Ada".into(),
            model_id: "test".into(),
            model_family: "test".into(),
            harness: "test".into(),
            harness_version: "1".into(),
            allowed_tiers: Vec::new(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now,
            max_active_leases_per_member: None,
        })
        .await
        .unwrap()
        .expect("should claim n-g2");
    assert_eq!(leased.node_id, "n-g2");
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "claim_next_node must advance change_id");
    prev = cur;

    // 3. save_checkpoint (keep lease) and save_checkpoint (release) both advance change_id.
    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-g2".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        checkpoint_code: "-- step 1".into(),
        release: false,
        lease_epoch: Some(leased.lease_epoch),
        expected_version: Some(1),
        submission_id: Some("sub-g2-cp-keep".into()),
        request_digest: Some("dig-g2-cp-keep".into()),
        input_tokens: 1,
        output_tokens: 1,
        total_tokens: 2,
        now: now + 1.0,
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "save_checkpoint keep must advance change_id");
    prev = cur;

    repo.save_checkpoint(&SaveCheckpointRequest {
        node_id: "n-g2".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        checkpoint_code: "-- step 2".into(),
        release: true,
        lease_epoch: Some(leased.lease_epoch),
        expected_version: Some(1),
        submission_id: Some("sub-g2-cp-rel".into()),
        request_digest: Some("dig-g2-cp-rel".into()),
        input_tokens: 1,
        output_tokens: 1,
        total_tokens: 2,
        now: now + 2.0,
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "save_checkpoint release must advance change_id");
    prev = cur;

    // 4. claim_node + report_failure (keep then release) advance change_id.
    let leased2 = repo
        .claim_node(&ClaimNodeRequest {
            node_id: "n-g2".into(),
            agent_id: "Ada".into(),
            member_key: "Ada".into(),
            model_id: "test".into(),
            model_family: "test".into(),
            harness: "test".into(),
            harness_version: "1".into(),
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 300.0,
            now: now + 3.0,
            force_takeover: false,
            planner_override: false,
            allowed_tiers: Vec::new(),
            max_active_leases_per_member: None,
        })
        .await
        .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "claim_node must advance change_id");
    prev = cur;

    repo.report_failure(&ReportFailureRequest {
        node_id: "n-g2".into(),
        agent_id: "Ada".into(),
        member_key: "Ada".into(),
        model_family: "test".into(),
        failure_class: "LOCAL_STUCK".into(),
        strategy_fingerprint: "fp-g2-1".into(),
        tried_approach: "try 1".into(),
        lean_error_digest: "err 1".into(),
        verifiable_fact: "fact 1".into(),
        recommended_action: "retry".into(),
        compiler_fact: String::new(),
        compiler_digest: String::new(),
        release: false,
        lease_epoch: Some(leased2.lease_epoch),
        expected_version: Some(1),
        submission_id: Some("sub-g2-fail-keep".into()),
        request_digest: Some("dig-g2-fail-keep".into()),
        input_tokens: 1,
        output_tokens: 1,
        total_tokens: 2,
        now: now + 4.0,
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "report_failure keep must advance change_id");
    prev = cur;

    // 5. Planner guidance, routing, dispatch pause+force_release, resume, replan all advance change_id.
    repo.set_node_guidance(&admin, "n-g2", "focus on lemma A")
        .await
        .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "set_node_guidance must advance change_id");
    prev = cur;

    repo.set_node_routing(&SetNodeRoutingDbParams {
        actor: admin.clone(),
        node_id: "n-g2".into(),
        difficulty: Some("hard".into()),
        min_tier: Some(Some("S".into())),
        preferred_tier: Some(Some("S".into())),
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "set_node_routing must advance change_id");
    prev = cur;

    repo.set_node_dispatch(&SetNodeDispatchDbParams {
        actor: admin.clone(),
        actor_label: "Ops".into(),
        node_ids: vec!["n-g2".into()],
        paused: true,
        reason: "pause test".into(),
        category: "MANUAL".into(),
        force_release: true,
        now: now + 5.0,
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "set_node_dispatch pause must advance change_id");
    prev = cur;

    repo.set_node_dispatch(&SetNodeDispatchDbParams {
        actor: admin.clone(),
        actor_label: "Ops".into(),
        node_ids: vec!["n-g2".into()],
        paused: false,
        reason: "resume test".into(),
        category: "MANUAL".into(),
        force_release: false,
        now: now + 6.0,
    })
    .await
    .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(
        cur > prev,
        "set_node_dispatch resume must advance change_id"
    );
    prev = cur;

    // 6. Expired lease reclaim advances change_id.
    seed_budgeted_lease(&pool, "n-g2", leased2.lease_epoch + 1, now + 10.0).await;
    let reclaimed = repo.reclaim_if_leader(now + 20.0).await.unwrap();
    assert_eq!(reclaimed.expired_nodes, 1);
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "reclaim_if_leader must advance change_id");
    prev = cur;

    // 7. Replan advances change_id.
    repo.replan_node(&admin, &serde_json::json!({"node_id": "n-g2"}), now + 25.0)
        .await
        .unwrap();
    let cur = summary_change_id(&pool, "n-g2").await;
    assert!(cur > prev, "replan_node must advance change_id");
    prev = cur;

    // 8. Rolled-back transaction leaves node_summary_changes untouched.
    let mut tx = pool.begin_read_write().await.unwrap();
    pm_data::summary_changes::touch_node_summary_change(&mut tx, "n-g2", "t-g2")
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        summary_change_id(&pool, "n-g2").await,
        prev,
        "rolled-back transaction must not commit summary cursor advance"
    );

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

async fn worker_active_jobs(pool: &PgPoolHandle, worker_id: &str) -> i32 {
    sqlx::query_scalar("SELECT active_jobs FROM verifier_workers WHERE worker_id = $1")
        .bind(worker_id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn explicit_transactions_maintain_worker_active_jobs_without_triggers() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_trg_slots").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let now = 1_700_000_000.0;

    const CERT_SRC: &str =
        "import Mathlib\n\n-- fixture \u{6D4B}\ntheorem Conjectures.Demo.Queue : True := by trivial\n";
    const CERT_SHA: &str = "43d0029f00bf0d36819964068a558699caceb04287d1e3ca21823114159c5ff7";

    // Seed two workers (w-a, w-b), admission grants, and two tasks.
    for (wid, active) in [("w-a", 4_i32), ("w-b", 5_i32)] {
        sqlx::query(
            "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, max_concurrency, active_jobs, last_heartbeat_at)
             VALUES ($1, 1, 'ada', 'lean', 8, $2, $3)",
        )
        .bind(wid)
        .bind(active)
        .bind(now)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
         VALUES ('adm-a', 'ada', 'w-a', 'heavy', 'base1', $1),
                ('adm-b', 'ada', 'w-b', 'heavy', 'base1', $1)",
    )
    .bind(now + 3600.0)
    .execute(pool.pool())
    .await
    .unwrap();
    for tid in ["t-cert-complete", "t-cert-reclaim"] {
        sqlx::query(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, merged_source, merge_version)
             VALUES ($1, 'Demo.G3', 'True', '[]', 'lean', $2, 1)",
        )
        .bind(tid)
        .bind(CERT_SRC)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    // Seed w-a jobs: 1 verification DONE, 1 verification REQUEUE, 1 certificate FAILED, 1 build DONE.
    for jid in ["vj-done", "vj-requeue"] {
        sqlx::query(
            "INSERT INTO verification_jobs(
                 job_id, kind, backend, status, source, created_at, worker_id, worker_member_id,
                 worker_admission, lease_epoch, lease_expires_at, started_at, attempts, max_attempts
             ) VALUES ($1, 'L1', 'lean', 'CLAIMED', 'theorem t : True := trivial', $2, 'w-a', 'ada',
                       'adm-a', 1, $3, $2, 1, 3)",
        )
        .bind(jid)
        .bind(now)
        .bind(now + 600.0)
        .execute(pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO verification_attempts(job_id, epoch, worker_id, member_id, wait_seconds, retry)
             VALUES ($1, 1, 'w-a', 'ada', 0, 0)",
        )
        .bind(jid)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO certificate_jobs(
             task_id, merge_version, source_sha256, baseline_id, baseline_json, status,
             created_at, worker_id, worker_admission, lease_epoch, attempts, lease_expires_at
         ) VALUES ('t-cert-complete', 1, $1, 'base1', '{}', 'CLAIMED', $2, 'w-a', 'adm-a', 1, 1, $3)",
    )
    .bind(CERT_SHA)
    .bind(now)
    .bind(now + 600.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO module_build_jobs(
             build_key, module, backend, baseline_id, image, inventory_field, status,
             worker_id, lease_epoch, attempts, lease_expires_at, created_at, updated_at
         ) VALUES ('bk-done', 'Aux.Done', 'lean', 'base1', 'img', 'l1_modules', 'CLAIMED',
                   'w-a', 1, 1, $1, $2, $2)",
    )
    .bind(now + 600.0)
    .bind(now)
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Complete verification (DONE -> 3) and requeue verification (REQUEUE -> 2).
    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: "vj-done".into(),
        worker_id: "w-a".into(),
        lease_epoch: 1,
        terminal_status: VerificationTerminalStatus::Done,
        result_json: Some("{\"ok\":true}".into()),
        completion_digest: Some("dig-1".into()),
        execution_class: Some("LEAN_DIAG".into()),
        retryable: Some(false),
        counts_toward_job_outcome: Some(true),
        now: now + 1.0,
    })
    .await
    .unwrap();
    assert_eq!(worker_active_jobs(&pool, "w-a").await, 3);

    repo.complete_verification_job(&CompleteVerificationJobRequest {
        job_id: "vj-requeue".into(),
        worker_id: "w-a".into(),
        lease_epoch: 1,
        terminal_status: VerificationTerminalStatus::Requeue,
        result_json: Some("{\"ok\":false}".into()),
        completion_digest: None,
        execution_class: Some("TRANSPORT".into()),
        retryable: Some(true),
        counts_toward_job_outcome: Some(false),
        now: now + 2.0,
    })
    .await
    .unwrap();
    assert_eq!(worker_active_jobs(&pool, "w-a").await, 2);

    // 2. Complete certificate job (FAILED -> 1) and module build job (DONE -> 0).
    repo.complete_certificate_job(&CompleteCertificateJobRequest {
        task_id: "t-cert-complete".into(),
        worker_id: "w-a".into(),
        lease_epoch: 1,
        merge_version: 1,
        admission_token_hash: "adm-a".into(),
        outcome: CertificateJobOutcome::Failed(Some("diag".into())),
        now: now + 3.0,
    })
    .await
    .unwrap();
    assert_eq!(worker_active_jobs(&pool, "w-a").await, 1);

    repo.complete_module_build_job(&CompleteModuleBuildJobRequest {
        build_key: "bk-done".into(),
        worker_id: "w-a".into(),
        lease_epoch: 1,
        ok: true,
        diagnostic: String::new(),
        now: now + 4.0,
    })
    .await
    .unwrap();
    assert_eq!(worker_active_jobs(&pool, "w-a").await, 0);

    // 3. Multi-queue reclaim for w-b:
    //    - 1 expired retryable verification job (-1)
    //    - 1 expired exhausted verification job (-1)
    //    - 1 expired QUEUED job retaining an old worker_id (owns no slot)
    //    - 1 live claim so GREATEST(0, ...) cannot hide an extra decrement
    //    - 1 expired certificate job (-1)
    //    - 1 expired retryable build job (-1)
    //    Plus 1 extra failed build job on w-a (set active_jobs=1 first -> 0).
    sqlx::query("UPDATE verifier_workers SET active_jobs = 1 WHERE worker_id = 'w-a'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, status, source, created_at, worker_id, worker_member_id,
             worker_admission, lease_epoch, lease_expires_at, started_at, attempts, max_attempts
         ) VALUES
             ('vj-rec-retry', 'L1', 'lean', 'CLAIMED', 't', $1, 'w-b', 'ada', 'adm-b', 1, $2, $1, 1, 3),
             ('vj-rec-exhaust', 'L1', 'lean', 'CLAIMED', 't', $1, 'w-b', 'ada', 'adm-b', 1, $2, $1, 3, 3),
             ('vj-live', 'L1', 'lean', 'CLAIMED', 't', $1, 'w-b', 'ada', 'adm-b', 1, $3, $1, 1, 3)",
    )
    .bind(now)
    .bind(now + 5.0)
    .bind(now + 600.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verification_jobs(
             job_id, kind, backend, status, source, created_at, expires_at, attempts, max_attempts, worker_id
         ) VALUES ('vj-queued-exp', 'L1', 'lean', 'QUEUED', 't', $1, $2, 0, 3, 'w-b')",
    )
    .bind(now)
    .bind(now + 5.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO certificate_jobs(
             task_id, merge_version, source_sha256, baseline_id, baseline_json, status,
             created_at, worker_id, worker_admission, lease_epoch, attempts, lease_expires_at
         ) VALUES ('t-cert-reclaim', 1, $1, 'base1', '{}', 'CLAIMED', $2, 'w-b', 'adm-b', 1, 1, $3)",
    )
    .bind(CERT_SHA)
    .bind(now)
    .bind(now + 5.0)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO module_build_jobs(
             build_key, module, backend, baseline_id, image, inventory_field, status,
             worker_id, lease_epoch, attempts, lease_expires_at, created_at, updated_at
         ) VALUES
             ('bk-rec-retry', 'Aux.R', 'lean', 'base1', 'img', 'l1_modules', 'CLAIMED', 'w-b', 1, 1, $1, $2, $2),
             ('bk-rec-fail', 'Aux.F', 'lean', 'base1', 'img', 'l1_modules', 'CLAIMED', 'w-a', 1, 3, $1, $2, $2)",
    )
    .bind(now + 5.0)
    .bind(now)
    .execute(pool.pool())
    .await
    .unwrap();

    let reclaimed = repo.reclaim_if_leader(now + 10.0).await.unwrap();
    assert_eq!(reclaimed.retried_verification_jobs, 1);
    assert_eq!(reclaimed.expired_verification_jobs, 2);
    assert_eq!(reclaimed.expired_certificate_jobs, 1);
    assert_eq!(reclaimed.retried_build_jobs, 1);
    assert_eq!(reclaimed.failed_build_jobs, 1);
    assert_eq!(worker_active_jobs(&pool, "w-a").await, 0);
    assert_eq!(worker_active_jobs(&pool, "w-b").await, 1);

    // 4. Rolled-back transaction leaves verifier_workers.active_jobs intact.
    sqlx::query("UPDATE verifier_workers SET active_jobs = 2 WHERE worker_id = 'w-a'")
        .execute(pool.pool())
        .await
        .unwrap();
    let mut tx = pool.begin_read_write().await.unwrap();
    pm_data::worker_slots::release_worker_slot(&mut tx, "w-a", 1)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(
        worker_active_jobs(&pool, "w-a").await,
        2,
        "rolled-back slot release must not commit decrement"
    );

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
