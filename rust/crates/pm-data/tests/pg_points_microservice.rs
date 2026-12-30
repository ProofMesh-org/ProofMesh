//! PG16 behavioral coverage for the Points Host boundary.

use pm_data::{
    apply_schema_migrations, load_schema_bundle, ExternalVerifierRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, PointsRepository,
};
use pm_domain::{
    ChildNodeSpec, ClaimNodeRequest, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest,
};
use serde_json::json;
use std::env;

#[path = "common/test_schema.rs"]
mod test_schema;

fn dsn() -> Option<String> {
    match env::var("PROOFMESH_DATABASE_URL") {
        Ok(value) => Some(value),
        Err(_) if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL")
        }
        Err(_) => {
            eprintln!("Skipping Points PG16 tests");
            None
        }
    }
}

async fn fresh_pool(dsn: &str, prefix: &str) -> (String, PgPoolHandle) {
    let schema = test_schema::create_and_migrate(dsn, prefix).await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(&schema))
        .await
        .unwrap();
    (schema, pool)
}

async fn drop_schema(dsn: &str, schema: &str, pool: PgPoolHandle) {
    pool.close().await;
    test_schema::drop(dsn, schema).await;
}

async fn pg_now(pool: &PgPoolHandle) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn insert_task(pool: &PgPoolHandle, task: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,status)
         VALUES ($1,'Points.Test','theorem root : True','[\"Mathlib\"]','[\"Mathlib\"]','lean','ACTIVE')",
    )
    .bind(task)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_node(pool: &PgPoolHandle, task: &str, node: &str, status: &str) {
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports,difficulty,status,contributor)
         VALUES ($1,$2,$3,'[\"Mathlib\"]','normal',$4,$5)",
    )
    .bind(task)
    .bind(node)
    .bind(format!("theorem {node} : True"))
    .bind(status)
    .bind((status != "OPEN").then_some("member-a"))
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn set_scoring_mode(pool: &PgPoolHandle, json_value: &str) {
    sqlx::query(
        "INSERT INTO runtime_settings(name, value, version)
         VALUES ('scoring_mode', $1, 1)
         ON CONFLICT (name) DO UPDATE
         SET value = EXCLUDED.value, version = runtime_settings.version + 1",
    )
    .bind(json_value)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn claim_leaf(
    repo: &PgRepositories,
    node_id: &str,
    member: &str,
    now: f64,
) -> pm_domain::ClaimedNodeLease {
    repo.claim_node(
        &ClaimNodeRequest {
            node_id: node_id.into(),
            agent_id: format!("{member}:1"),
            member_key: member.into(),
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

fn verified_proof_req(
    lease: &pm_domain::ClaimedNodeLease,
    member: &str,
    sub_id: &str,
    now: f64,
) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: lease.node_id.clone(),
        agent_id: format!("{member}:1"),
        member_key: member.into(),
        lease_epoch: lease.lease_epoch,
        expected_version: lease.version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 100,
        output_tokens: 40,
        total_tokens: 140,
        submission_id: Some(sub_id.into()),
        request_digest: Some(format!("{:064x}", sub_id.len() + 1)),
        now,
    }
}

#[tokio::test]
async fn pg_points_cross_mode_claim_preserves_settlement_ownership_and_null_reset() {
    let Some(dsn) = dsn() else { return };
    // Non-`pm_*` prefix exercises real PG `clock_timestamp()` via `lease_now`.
    let (schema, pool) = fresh_pool(&dsn, "points_mode").await;
    insert_task(&pool, "task-mode").await;
    for node in ["leaf-a", "leaf-b", "leaf-c"] {
        insert_node(&pool, "task-mode", node, "OPEN").await;
    }
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");

    // Case A: claimed under microservice -> switched to legacy -> settles under microservice
    // and anchors `settled_at` on PG primary clock despite a +2h skewed Host wall clock.
    set_scoring_mode(&pool, "\"microservice\"").await;
    let lease_a = claim_leaf(&repo, "leaf-a", "alice", pg_now(&pool).await).await;
    set_scoring_mode(&pool, "\"legacy\"").await;
    let before_settle = pg_now(&pool).await;
    repo.commit_verified_proof(&verified_proof_req(
        &lease_a,
        "alice",
        "sub-a",
        before_settle + 7200.0,
    ))
    .await
    .unwrap();
    let after_settle = pg_now(&pool).await;
    let claim_a = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(claim_a.payload["claim_type"], "PROOF_SOLVED");
    assert_eq!(claim_a.payload["evidence"]["node_id"], "leaf-a");
    let settled_at = claim_a.payload["evidence"]["settled_at"].as_f64().unwrap();
    assert!(
        (before_settle..=after_settle).contains(&settled_at),
        "expected PG primary settled_at in [{before_settle}, {after_settle}], got {settled_at}"
    );
    repo.complete_points_claim(claim_a.event_id, &json!({"granted": true}))
        .await
        .unwrap();

    // Case B: claimed under legacy -> switched to microservice -> settles under legacy (no outbox).
    let lease_b = claim_leaf(&repo, "leaf-b", "bob", pg_now(&pool).await).await;
    set_scoring_mode(&pool, "\"microservice\"").await;
    repo.commit_verified_proof(&verified_proof_req(
        &lease_b,
        "bob",
        "sub-b",
        pg_now(&pool).await,
    ))
    .await
    .unwrap();
    assert!(repo.next_points_claim().await.unwrap().is_none());

    // Case C: resetting runtime_settings.scoring_mode to JSON `null` falls back to startup
    // `microservice` mode rather than coercing to `legacy`.
    set_scoring_mode(&pool, "null").await;
    let lease_c = claim_leaf(&repo, "leaf-c", "carol", pg_now(&pool).await).await;
    repo.commit_verified_proof(&verified_proof_req(
        &lease_c,
        "carol",
        "sub-c",
        pg_now(&pool).await,
    ))
    .await
    .unwrap();
    let claim_c = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(claim_c.payload["claim_type"], "PROOF_SOLVED");
    assert_eq!(claim_c.payload["evidence"]["node_id"], "leaf-c");

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_multi_leaf_settlement_shares_one_frozen_evidence_row() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_ev").await;
    insert_task(&pool, "task-ev").await;
    insert_node(&pool, "task-ev", "parent", "OPEN").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let now = pg_now(&pool).await;

    let parent_lease = claim_leaf(&repo, "parent", "planner", now).await;
    let decomp = repo
        .commit_decomposition(&CommitDecompositionRequest {
            operation: "submit_skeleton".into(),
            parent_node_id: "parent".into(),
            agent_id: "planner:1".into(),
            member_key: "planner".into(),
            lease_epoch: Some(parent_lease.lease_epoch),
            expected_version: Some(parent_lease.version),
            glue_proof: "by exact And.intro child_a child_b".into(),
            glue_helpers: String::new(),
            parent_imports: vec!["Mathlib".into()],
            children: vec![
                ChildNodeSpec {
                    node_id: "child-a".into(),
                    statement: "theorem child_a : 2 + 2 = 4".into(),
                    difficulty: "normal".into(),
                    ..Default::default()
                },
                ChildNodeSpec {
                    node_id: "child-b".into(),
                    statement: "theorem child_b : 1 + 1 = 2".into(),
                    difficulty: "normal".into(),
                    ..Default::default()
                },
            ],
            lease_ttl_seconds: 600.0,
            initial_activity_ttl_seconds: 600.0,
            submission_id: Some("decomp-sub".into()),
            request_digest: Some("d".repeat(64)),
            now,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(decomp.status, "DECOMPOSED");

    // Settle both leaves through real claim_node -> commit_verified_proof so ENQUEUE_CLAIMS runs twice.
    for (child, member, sub) in [("child-a", "alice", "sub-ca"), ("child-b", "bob", "sub-cb")] {
        let lease = claim_leaf(&repo, child, member, pg_now(&pool).await).await;
        repo.commit_verified_proof(&verified_proof_req(
            &lease,
            member,
            sub,
            pg_now(&pool).await,
        ))
        .await
        .unwrap();
    }

    let evidence_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM points_decomposition_evidence WHERE parent_node_id = 'parent'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        evidence_rows, 1,
        "siblings must be frozen once per parent/version"
    );

    let expected_siblings = json!(["theorem child_a : 2 + 2 = 4", "theorem child_b : 1 + 1 = 2"]);
    let mut proof_nodes = Vec::new();
    let mut decomp_sources = Vec::new();
    while let Some(claim) = repo.next_points_claim().await.unwrap() {
        let kind = claim.payload["claim_type"].as_str().unwrap().to_string();
        if kind == "PROOF_SOLVED" {
            proof_nodes.push(
                claim.payload["evidence"]["node_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        } else if kind == "DECOMP_ACCEPTED" {
            assert_eq!(
                claim.payload["evidence"]["sibling_statements"],
                expected_siblings
            );
            let source = claim.payload["evidence"]
                .get("source_leaf")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            decomp_sources.push(source);
        }
        repo.complete_points_claim(claim.event_id, &json!({"granted": true}))
            .await
            .unwrap();
    }
    proof_nodes.sort();
    decomp_sources.sort();
    assert_eq!(proof_nodes, vec!["child-a", "child-b"]);
    assert_eq!(decomp_sources, vec!["", "child-a", "child-b"]);

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_partial_auto_close_decomposition_enqueues_decomp_accepted() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_partial").await;
    insert_task(&pool, "task-partial").await;
    insert_node(&pool, "task-partial", "root", "OPEN").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let now = pg_now(&pool).await;

    let lease = claim_leaf(&repo, "root", "planner", now).await;
    let job_id = format!("vj_{:032x}", 77);
    let req_json = json!({"request_id": "req-partial"}).to_string();
    let reserved = repo
        .reserve_external_job(&CreateExternalVerificationJobRequest {
            job_id: job_id.clone(),
            operation: "submit_skeleton".into(),
            node_id: "root".into(),
            task_id: "task-partial".into(),
            node_version: lease.version,
            lease_epoch: lease.lease_epoch,
            agent_id: "planner:1".into(),
            member_id: "planner".into(),
            authenticated_member: Some("planner".into()),
            instance_session: None,
            submission_id: "sub-partial".into(),
            explicit_submission: true,
            request_digest: "e".repeat(64),
            payload_json: json!({"auto_close": ["closed-hole"]}).to_string(),
            verifier_target: "trusted".into(),
            verifier_request_id: "req-partial".into(),
            verifier_request_json: req_json.clone(),
            lease_ttl_seconds: 600.0,
            now,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(reserved.inserted);

    let settled = repo
        .commit_decomposition_and_complete_job(
            &CommitDecompositionRequest {
                operation: "submit_skeleton".into(),
                parent_node_id: "root".into(),
                agent_id: "planner:1".into(),
                member_key: "planner".into(),
                lease_epoch: Some(lease.lease_epoch),
                expected_version: Some(lease.version),
                glue_proof: "by exact kept_open".into(),
                glue_helpers: String::new(),
                parent_imports: vec!["Mathlib".into()],
                children: vec![ChildNodeSpec {
                    node_id: "kept-open".into(),
                    statement: "theorem kept_open : 2 + 2 = 4".into(),
                    difficulty: "normal".into(),
                    ..Default::default()
                }],
                lease_ttl_seconds: 600.0,
                initial_activity_ttl_seconds: 600.0,
                submission_id: Some("sub-partial".into()),
                request_digest: Some("e".repeat(64)),
                now,
                ..Default::default()
            },
            &job_id,
            &req_json,
            Some("worker-1"),
            now,
        )
        .await
        .unwrap();
    assert!(!settled.pending);
    let result_json = settled.result_json.as_deref().unwrap_or("");
    assert!(
        result_json.contains("\"DECOMPOSED\""),
        "expected DECOMPOSED job result, got {result_json}"
    );

    let claim_types: Vec<String> = sqlx::query_scalar(
        "SELECT claim_type FROM points_claim_outbox WHERE node_id = 'root' ORDER BY event_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(claim_types, vec!["DECOMP_ACCEPTED"]);

    drop_schema(&dsn, &schema, pool).await;
}

async fn insert_failed_proof_job(
    pool: &PgPoolHandle,
    job: &str,
    member: &str,
    execution_class: &str,
    created_at: f64,
) {
    sqlx::query(
        "INSERT INTO external_verification_jobs
             (job_id,operation,node_id,task_id,node_version,lease_epoch,agent_id,member_id,
              submission_id,explicit_submission,request_digest,payload_json,
              verifier_target,verifier_request_id,verifier_request_json,status,pending,
              result_json,created_at,updated_at)
         VALUES ($1,'submit_proof','leaf','task',1,0,'agent',$2,$1,FALSE,'digest','{}',
                'trusted',$1,'{}','DONE',FALSE,$3,$4,$4)",
    )
    .bind(job)
    .bind(member)
    .bind(json!({"execution_class": execution_class}).to_string())
    .bind(created_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn pg_points_quotes_deduplicate_members_window_failures_and_cap_growth() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_quote").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "leaf", "OPEN").await;
    let now = 1_800_000_000.0_f64;

    // Step 1 (strictly below the 32 cap): verify per-member dedup and 30-day cutoff independently.
    for index in 0..3 {
        insert_failed_proof_job(
            &pool,
            &format!("vj_{:032x}", 100 + index),
            "repeat",
            "LEAN_DIAG",
            now - 100.0,
        )
        .await;
    }
    insert_failed_proof_job(
        &pool,
        "vj_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "distinct-b",
        "PROOF_REJECTED",
        now - 200.0,
    )
    .await;
    insert_failed_proof_job(
        &pool,
        "vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "expired-c",
        "PROOF_REJECTED",
        now - 31.0 * 24.0 * 60.0 * 60.0,
    )
    .await;

    let repo = PgRepositories::new(pool.clone());
    let before_cap = repo
        .point_quote_targets(&[("task".into(), "leaf".into())], now, false)
        .await
        .unwrap();
    assert_eq!(
        before_cap[0]["failed_attempts"], 2,
        "expected 2 distinct recent members (repeat + distinct-b), excluding >30d expired-c"
    );

    // Step 2: add 40 more distinct recent members and confirm the 32 cap holds.
    for index in 0..40 {
        insert_failed_proof_job(
            &pool,
            &format!("vj_{index:032x}"),
            &format!("member-{index}"),
            "PROOF_REJECTED",
            now - 100.0,
        )
        .await;
    }
    let after_cap = repo
        .point_quote_targets(&[("task".into(), "leaf".into())], now, false)
        .await
        .unwrap();
    assert_eq!(after_cap[0]["failed_attempts"], 32);
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_quote_upgrade_keeps_existing_node_age_null() {
    let Some(dsn) = dsn() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "points_upgrade").await;
    admin.close().await;
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut partial = load_schema_bundle().unwrap();
    partial
        .migrations
        .retain(|migration| migration.version < 26123005);
    apply_schema_migrations(&pool, &partial, 1_700_000_000.)
        .await
        .unwrap();
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "old-node", "OPEN").await;
    apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1_700_000_001.)
        .await
        .unwrap();
    let value: Option<f64> =
        sqlx::query_scalar("SELECT points_created_at FROM nodes WHERE node_id='old-node'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(value.is_none());
    let index_valid: bool = sqlx::query_scalar(
        "SELECT i.indisvalid
         FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema()
           AND c.relname = 'points_quote_finished_proof_jobs'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(index_valid);
    drop_schema(&dsn, &schema, pool).await;
}
