//! PG16 behavioral coverage for the Points Host boundary.

use pm_data::{
    apply_schema_migrations, load_schema_bundle, ExternalVerifierRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, PlannerWriteRepository, PointsRepository,
};
use pm_domain::{
    ChildNodeSpec, ClaimNodeRequest, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, PlannerActor, ResetNodeReplanRequest,
};
use serde_json::json;
use std::env;

#[path = "pg_points_microservice/isolation.rs"]
mod isolation;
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

async fn enable_subtree_policy(pool: &PgPoolHandle) {
    let old: bool = sqlx::query_scalar("SELECT enabled FROM points_subtree_policy")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert!(!old);
    sqlx::query("UPDATE points_subtree_policy SET enabled=true")
        .execute(pool.pool())
        .await
        .unwrap();
}

async fn pg_now(pool: &PgPoolHandle) -> f64 {
    sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::float8")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn insert_task(pool: &PgPoolHandle, task: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,status,owner_planner)
         VALUES ($1,'Points.Test','theorem root : True','[\"Mathlib\"]','[\"Mathlib\"]','lean','ACTIVE','planner')",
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
async fn pg_points_retry_preserves_task_order() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_order").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    sqlx::raw_sql(
        r#"INSERT INTO points_claim_outbox
          (claim_type, task_id, node_id, node_version, member_id, difficulty,
           settled_at, extra_evidence, retry_at) VALUES
          ('PROOF_SOLVED','t','leaf',1,'alice','normal',1,'{"subtree_path":[]}',now()+interval '1 hour'),
          ('SPLIT_INVALIDATED','t','root',1,'bob','normal',2,'{"reason":"REPLAN","root_budget_difficulty":"normal"}',now()),
          ('PROOF_SOLVED','t','root',2,'carol','hard',3,'{"subtree_path":[]}',now()),
          ('PROOF_SOLVED','other','another',1,'dan','normal',4,'{}',now());"#,
    ).execute(pool.pool()).await.unwrap();
    for member in ["dan", "alice", "bob", "carol"] {
        if member == "alice" {
            assert!(repo.next_points_claim().await.unwrap().is_none());
            sqlx::query("UPDATE points_claim_outbox SET retry_at=now() WHERE node_id='leaf'")
                .execute(pool.pool())
                .await
                .unwrap();
        }
        let claim = repo.next_points_claim().await.unwrap().unwrap();
        assert_eq!(claim.payload["user_id"], member);
        assert!(repo.next_points_claim().await.unwrap().is_none());
        repo.complete_points_claim(claim.event_id, &json!({"granted":true}))
            .await
            .unwrap();
    }
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_multi_leaf_settlement_shares_one_frozen_evidence_row() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_ev").await;
    enable_subtree_policy(&pool).await;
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
            authenticated_member: Some("planner".into()),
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

    assert!(repo.next_points_claim().await.unwrap().is_none());
    // Neither the first nor the last proof substitutes for a successful FULL receipt.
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
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM points_claim_outbox WHERE claim_type='DECOMP_ACCEPTED'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(count, 0);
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
    let task = repo.next_merge_task("").await.unwrap().unwrap();
    assert!(repo
        .finish_merge(&task, Ok(("proof", "req-full")))
        .await
        .unwrap());
    assert!(!repo
        .finish_merge(&task, Ok(("proof", "req-full")))
        .await
        .unwrap());
    let mut dividends = 0;
    while let Some(claim) = repo.next_points_claim().await.unwrap() {
        let kind = claim.payload["claim_type"].as_str().unwrap().to_string();
        assert_eq!(
            claim.payload["evidence"]["root_budget_difficulty"],
            "normal"
        );
        if kind == "PROOF_SOLVED" {
            assert_eq!(
                claim.payload["evidence"]["subtree_path"][0],
                json!({"node_id":"parent","difficulty":"normal","child_count":2})
            );
            assert_eq!(
                claim.payload["evidence"]["subtree_path"][1]["child_count"],
                0
            );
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
            assert_eq!(claim.payload["evidence"]["merged"], true);
            assert_eq!(claim.payload["evidence"]["self_decomposed"], false);
            assert!(claim.payload["evidence"].get("source_leaf").is_none());
            assert_eq!(claim.payload["user_id"], "planner");
            assert_eq!(
                claim.payload["evidence"]["subtree_path"],
                json!([{"node_id":"parent","difficulty":"normal","child_count":2}])
            );
            dividends += 1;
        }
        repo.complete_points_claim(claim.event_id, &json!({"granted": true}))
            .await
            .unwrap();
    }
    proof_nodes.sort();
    assert_eq!(proof_nodes, vec!["child-a", "child-b"]);
    assert_eq!(dividends, 1);

    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT points_invalidate_split('task-ev','parent',$1,'REPLAN')")
        .bind(parent_lease.version)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(repo.next_points_claim().await.unwrap().is_none());
    // Existing generations still need reversal after new enrollment stops.
    sqlx::query("UPDATE points_subtree_policy SET enabled=false")
        .execute(pool.pool())
        .await
        .unwrap();
    repo.replan_node(
        &PlannerActor {
            role: "admin".into(),
            member_id: Some("operator".into()),
        },
        &ResetNodeReplanRequest {
            node_id: "parent".into(),
            now: pg_now(&pool).await,
        },
    )
    .await
    .unwrap();
    let event = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(event.payload["claim_type"], "SPLIT_INVALIDATED");
    assert_eq!(event.payload["reason"], "REPLAN");
    assert_eq!(event.payload["root_budget_difficulty"], "normal");
    assert_eq!(event.payload["node_version"], parent_lease.version);
    assert_eq!(event.payload["user_id"], "planner");
    assert_eq!(
        event.payload["idempotency_key"],
        format!(
            "pm-host:v3:SPLIT_INVALIDATED:7:task-ev:6:parent:{}:REPLAN",
            parent_lease.version
        )
    );
    // Even a stale aggregate from an old service must not turn a replan into a penalty.
    repo.complete_points_claim(
        event.event_id,
        &json!({"granted":true,"low_quality_split_penalty":99}),
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM points_split_risk")
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        0
    );

    // Delayed explicit adjudication upgrades the same generation once. A retry
    // or a later ordinary replan may neither double-count nor downgrade it.
    for reason in ["TAUTOLOGICAL_SPLIT", "TAUTOLOGICAL_SPLIT", "REPLAN"] {
        sqlx::query("SELECT points_invalidate_split('task-ev','parent',$1,$2)")
            .bind(parent_lease.version)
            .bind(reason)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    let confirmed = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(
        confirmed.payload["idempotency_key"],
        format!(
            "pm-host:v3:SPLIT_INVALIDATED:7:task-ev:6:parent:{}:TAUTOLOGICAL_SPLIT",
            parent_lease.version
        )
    );
    assert_eq!(confirmed.payload["user_id"], event.payload["user_id"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT low_quality_split_penalty FROM points_split_risk WHERE member_id='planner'"
        )
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        1
    );
    for count in [7, 9] {
        repo.complete_points_claim(
            confirmed.event_id,
            &json!({"granted":true,
            "low_quality_split_penalty":count}),
        )
        .await
        .unwrap();
    }
    let risk: i64 = sqlx::query_scalar(
        "SELECT low_quality_split_penalty
        FROM points_split_risk WHERE member_id='planner'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(risk, 7);
    assert!(repo.next_points_claim().await.unwrap().is_none());

    // The first payout seen by Points may be a direct proof after a replan.
    // Its current difficulty must not replace the original split budget.
    enable_subtree_policy(&pool).await;
    sqlx::query("UPDATE nodes SET difficulty='hard' WHERE node_id='parent'")
        .execute(pool.pool())
        .await
        .unwrap();
    let lease = claim_leaf(&repo, "parent", "carol", pg_now(&pool).await).await;
    repo.commit_verified_proof(&verified_proof_req(
        &lease,
        "carol",
        "direct-after-replan",
        pg_now(&pool).await,
    ))
    .await
    .unwrap();
    let direct = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(direct.payload["claim_type"], "PROOF_SOLVED");
    assert_eq!(direct.payload["difficulty"], "hard");
    assert_eq!(
        direct.payload["evidence"]["root_budget_difficulty"],
        "normal"
    );
    assert_eq!(
        direct.payload["evidence"]["subtree_path"],
        json!([{"node_id":"parent","difficulty":"hard","child_count":0}])
    );

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_multi_file_dividend_requires_full_receipt_for_current_root() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_multi").await;
    enable_subtree_policy(&pool).await;
    insert_task(&pool, "multi").await;
    insert_node(&pool, "multi", "root", "DECOMPOSED").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    sqlx::raw_sql(
        "UPDATE tasks SET merge_mode='multi_file', merge_version=1 WHERE task_id='multi';
         INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,contributor)
           VALUES ('multi','left','root','L','[]','VERIFIED','member-a:1'),
                  ('multi','right','root','R','[]','VERIFIED','Member-A:2');
         INSERT INTO points_root_budgets(task_id, difficulty) VALUES ('multi','normal');
         INSERT INTO points_decomposition_evidence(
            parent_node_id,parent_version,task_id,sibling_statements,split_member_id)
            VALUES ('root',1,'multi','[\"L\",\"R\"]','member-a');
         -- A previously acknowledged v2 acceptance must not absorb this FULL receipt.
         INSERT INTO points_claim_outbox(
            claim_type,task_id,node_id,node_version,member_id,difficulty,settled_at,delivered_at)
            VALUES ('DECOMP_ACCEPTED','multi','root',1,'member-a','normal',1,now());",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let finish = |root| {
        repo.finish_multi_file_merge(
            "multi",
            1,
            root,
            "theorem root : True",
            "Points.Test",
            Ok(("{}", "digest", "worker", 5)),
        )
    };
    assert!(!finish("left").await.unwrap());
    assert!(repo.next_points_claim().await.unwrap().is_none());
    assert!(finish("root").await.unwrap());
    assert!(!finish("root").await.unwrap());
    let event = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(event.payload["claim_type"], "DECOMP_ACCEPTED");
    assert_eq!(event.payload["evidence"]["self_decomposed"], true);
    assert_eq!(
        event.payload["idempotency_key"],
        "pm-host:v3:DECOMP_ACCEPTED:5:multi:4:root:1"
    );
    assert_eq!(
        event.payload["evidence"]["root_budget_difficulty"],
        "normal"
    );
    assert_eq!(event.payload["evidence"]["merged"], true);
    repo.complete_points_claim(event.event_id, &json!({"granted":true}))
        .await
        .unwrap();
    assert!(repo.next_points_claim().await.unwrap().is_none());
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_partial_auto_close_decomposition_defers_dividend() {
    partial_auto_close(true).await;
}

#[tokio::test]
async fn pg_points_default_preserves_partial_auto_close_settlement() {
    partial_auto_close(false).await;
}

async fn partial_auto_close(enabled: bool) {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_partial").await;
    if enabled {
        enable_subtree_policy(&pool).await;
    }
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
                authenticated_member: Some("planner".into()),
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
    if !enabled {
        assert_eq!(claim_types, vec!["DECOMP_ACCEPTED"]);
        let queued = repo.next_points_claim().await.unwrap().unwrap();
        assert_eq!(queued.payload["claim_type"], "DECOMP_ACCEPTED");
        assert!(queued.payload["idempotency_key"]
            .as_str()
            .unwrap()
            .starts_with("pm-host:v2:DECOMP_ACCEPTED:"));
        assert!(queued.payload["evidence"].get("merged").is_none());
        assert!(queued.payload["evidence"]
            .get("root_budget_difficulty")
            .is_none());
        drop_schema(&dsn, &schema, pool).await;
        return;
    }
    assert!(claim_types.is_empty());
    // Simulate an explicit confirmation, separate from reports. Redelivery
    // and a subsequent replan cannot create a second penalty.
    for reason in ["TAUTOLOGICAL_SPLIT", "TAUTOLOGICAL_SPLIT", "REPLAN"] {
        sqlx::query("SELECT points_invalidate_split('task-partial','root',$1,$2)")
            .bind(lease.version)
            .bind(reason)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    let event = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(event.payload["reason"], "TAUTOLOGICAL_SPLIT");
    assert_eq!(event.payload["root_budget_difficulty"], "normal");
    assert_eq!(event.payload["node_version"], lease.version);
    assert_eq!(event.payload["user_id"], "planner");
    repo.complete_points_claim(event.event_id, &json!({"granted":true}))
        .await
        .unwrap();
    assert!(repo.next_points_claim().await.unwrap().is_none());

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
        .point_quote_targets(&[("task".into(), "leaf".into())], now)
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
        .point_quote_targets(&[("task".into(), "leaf".into())], now)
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
    let mut before_policy = load_schema_bundle().unwrap();
    before_policy.migrations.retain(|m| m.version < 26123078);
    apply_schema_migrations(&pool, &before_policy, 1_700_000_000.)
        .await
        .unwrap();
    // A pre-existing #1490 incident awaits review. It is not an adjudication.
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS split_risk_incidents (
        parent_node_id TEXT, parent_version INTEGER, task_id TEXT,
        splitter_member_id TEXT, created_at DOUBLE PRECISION);
        INSERT INTO split_risk_incidents
            (parent_node_id, parent_version, task_id, splitter_member_id, created_at)
            VALUES ('old-node',1,'task','planner',1700000000);",
    )
    .execute(pool.pool())
    .await
    .unwrap();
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
    enable_subtree_policy(&pool).await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM points_claim_outbox WHERE claim_type='SPLIT_INVALIDATED'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(n, 0);
    let penalties: i64 = sqlx::query_scalar("SELECT count(*) FROM points_split_risk")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(penalties, 0);
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_shared_only_split_never_owns_another_parents_proof() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_shared").await;
    enable_subtree_policy(&pool).await;
    insert_task(&pool, "dag").await;
    insert_node(&pool, "dag", "root", "DECOMPOSED").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    sqlx::raw_sql(
        "UPDATE tasks SET merge_mode='multi_file', merge_version=1 WHERE task_id='dag';
         INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status,contributor)
           VALUES ('dag','shared','root','L','[]','VERIFIED','alice:1'),
                  ('dag','other','root','R','[]','DECOMPOSED',NULL);
         INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('dag','other','shared');
         INSERT INTO points_root_budgets(task_id,difficulty) VALUES ('dag','normal');
         INSERT INTO points_decomposition_evidence(
            parent_node_id,parent_version,task_id,sibling_statements,split_member_id)
            VALUES ('root',1,'dag','[]','planner'),('other',1,'dag','[]','other-planner');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(repo
        .finish_multi_file_merge(
            "dag",
            1,
            "root",
            "theorem root : True",
            "Points.Test",
            Ok(("{}", "digest", "worker", 5))
        )
        .await
        .unwrap());
    let event = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(event.payload["user_id"], "planner");
    assert_eq!(
        event.payload["evidence"]["subtree_path"][0]["child_count"],
        2
    );
    repo.complete_points_claim(event.event_id, &json!({"granted":true}))
        .await
        .unwrap();
    assert!(repo.next_points_claim().await.unwrap().is_none());
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_outbox_defers_claim_and_guards_attempts_int4_overflow() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_defer").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "leaf", "OPEN").await;
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let now = pg_now(&pool).await;
    let lease = claim_leaf(&repo, "leaf", "Ada", now).await;
    repo.commit_verified_proof(&verified_proof_req(&lease, "Ada", "sub-defer", now + 1.0))
        .await
        .unwrap();

    let first = repo
        .next_points_claim()
        .await
        .unwrap()
        .expect("leased claim");
    assert_eq!(first.attempts, 1);

    let initial_remaining: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_at - now())::float8 FROM points_claim_outbox WHERE event_id = $1",
    )
    .bind(first.event_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(initial_remaining < 10.0);

    // Mismatched attempts must be a no-op.
    repo.defer_points_claim(first.event_id, first.attempts + 1, 120)
        .await
        .unwrap();
    let after_mismatch: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_at - now())::float8 FROM points_claim_outbox WHERE event_id = $1",
    )
    .bind(first.event_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(after_mismatch < 10.0);

    // Matching attempts defers retry_at by 120s.
    repo.defer_points_claim(first.event_id, first.attempts, 120)
        .await
        .unwrap();
    let after_120: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_at - now())::float8 FROM points_claim_outbox WHERE event_id = $1",
    )
    .bind(first.event_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(
        (100.0..=125.0).contains(&after_120),
        "expected ~120s deferral, got {after_120}"
    );

    // Smaller deferral must never shorten an existing later retry_at (GREATEST).
    repo.defer_points_claim(first.event_id, first.attempts, 10)
        .await
        .unwrap();
    let after_shorter: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_at - now())::float8 FROM points_claim_outbox WHERE event_id = $1",
    )
    .bind(first.event_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(
        after_shorter >= 100.0,
        "retry_at shortened to {after_shorter}"
    );

    // Oversized deferral clamps at 300s.
    repo.defer_points_claim(first.event_id, first.attempts, 9999)
        .await
        .unwrap();
    let after_clamp: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM retry_at - now())::float8 FROM points_claim_outbox WHERE event_id = $1",
    )
    .bind(first.event_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(
        (280.0..=305.0).contains(&after_clamp),
        "expected <=300s clamp, got {after_clamp}"
    );

    // Saturating int4 attempts guard: i32::MAX must not overflow on next_points_claim.
    sqlx::query(
        "UPDATE points_claim_outbox SET attempts = 2147483647, retry_at = now() - interval '1 second' WHERE event_id = $1",
    )
    .bind(first.event_id)
    .execute(pool.pool())
    .await
    .unwrap();
    let saturated = repo
        .next_points_claim()
        .await
        .unwrap()
        .expect("claim at i32::MAX attempts must still lease without overflow");
    assert_eq!(saturated.event_id, first.event_id);
    assert_eq!(saturated.attempts, i32::MAX);

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_confirmed_lease_quote_target_enforces_owner_epoch_and_active_lease() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_confirmed_target").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "root", "DECOMPOSED").await;
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,difficulty,status)
         VALUES ('task','leaf','root','theorem leaf : True','[\"Mathlib\"]','hard','OPEN')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,depends_on,statement,imports,difficulty,status)
         VALUES ('task','dep','root','[\"leaf\"]','theorem dep : True','[\"Mathlib\"]','normal','OPEN')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let repo = PgRepositories::new(pool.clone());
    let now = pg_now(&pool).await;

    // OPEN node must not return a confirmed lease target.
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", 1, "Ada", now)
        .await
        .unwrap()
        .is_none());

    let lease = claim_leaf(&repo, "leaf", "Ada", now).await;

    // Matching owner (case/whitespace insensitive) + epoch + active lease succeeds
    // and returns the canonical stored lease_member_key ("Ada").
    let confirmed = repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "  ada  ", now + 1.0)
        .await
        .unwrap()
        .expect("confirmed target for lease owner");
    assert_eq!(confirmed.member_id, "Ada");
    let target = &confirmed.target;
    assert_eq!(target["lease_confirmed"], true);
    assert_eq!(target["task_id"], "task");
    assert_eq!(target["node_id"], "leaf");
    assert_eq!(
        target["target_key"],
        pm_domain::points_proof_target_key("task", "leaf")
    );
    assert_eq!(target["difficulty"], "hard");
    assert_eq!(target["blocked_descendants"], 2);
    assert_eq!(target["parent_author"], "member-a");

    // Different member must fail closed.
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Bob", now + 1.0)
        .await
        .unwrap()
        .is_none());

    // Stale or future lease_epoch must fail closed.
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch - 1, "Ada", now + 1.0)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch + 1, "Ada", now + 1.0)
        .await
        .unwrap()
        .is_none());

    // Wrong task_id must fail closed while lease is active.
    assert!(repo
        .point_confirmed_lease_quote_target("other", "leaf", lease.lease_epoch, "Ada", now + 1.0)
        .await
        .unwrap()
        .is_none());

    // Expired lease relative to PostgreSQL clock_timestamp() must fail closed.
    sqlx::query(
        "UPDATE nodes SET lease_expires_at = extract(epoch FROM clock_timestamp())::float8 - 1.0
         WHERE node_id = 'leaf'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now)
        .await
        .unwrap()
        .is_none());

    // Restore an active lease before verifying inactive tasks fail closed.
    sqlx::query(
        "UPDATE nodes SET lease_expires_at = extract(epoch FROM clock_timestamp())::float8 + 600.0
         WHERE node_id = 'leaf'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Inactive task must fail closed.
    sqlx::query("UPDATE tasks SET status = 'MERGED' WHERE task_id = 'task'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now + 1.0)
        .await
        .unwrap()
        .is_none());

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn point_confirmed_lease_quote_target_rejects_aged_renewed_lease_past_freshness_window() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_confirmed_freshness").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "leaf", "OPEN").await;

    let repo = PgRepositories::new(pool.clone());
    let now = pg_now(&pool).await;
    let lease = claim_leaf(&repo, "leaf", "Ada", now).await;

    // Fresh lease (within 120s of contribution_sessions.started_at) succeeds.
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now)
        .await
        .unwrap()
        .is_some());

    // Extend lease past 4h (simulating repeated renew_lease calls without changing lease_epoch).
    sqlx::query(
        "UPDATE nodes SET lease_expires_at = extract(epoch FROM clock_timestamp())::float8 + 18000.0
         WHERE node_id = 'leaf'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Still within PG's authoritative 120s freshness window (110s old) -> succeeds.
    sqlx::query(
        "UPDATE contribution_sessions
         SET started_at = extract(epoch FROM clock_timestamp())::float8 - 110.0
         WHERE node_id = 'leaf' AND lease_epoch = $1",
    )
    .bind(lease.lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now)
        .await
        .unwrap()
        .is_some());

    // Backdate contribution_sessions.started_at past 120s on PG clock -> MUST fail closed!
    sqlx::query(
        "UPDATE contribution_sessions
         SET started_at = extract(epoch FROM clock_timestamp())::float8 - 121.0
         WHERE node_id = 'leaf' AND lease_epoch = $1",
    )
    .bind(lease.lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(
        repo.point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now)
            .await
            .unwrap()
            .is_none(),
        "aged renewed lease past freshness window must fail closed"
    );

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn point_confirmed_lease_quote_target_ignores_host_clock_skew_for_freshness() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_confirmed_skew").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "leaf", "OPEN").await;

    let repo = PgRepositories::new(pool.clone());
    let now = pg_now(&pool).await;
    let lease = claim_leaf(&repo, "leaf", "Ada", now).await;

    // 1. Fresh lease in PG: positive (+300s) and negative (-300s) Host clock skew
    // MUST NOT falsely fail PG's authoritative 120s freshness check.
    let pg_t = pg_now(&pool).await;
    assert!(
        repo.point_confirmed_lease_quote_target(
            "task",
            "leaf",
            lease.lease_epoch,
            "Ada",
            pg_t + 300.0,
        )
        .await
        .unwrap()
        .is_some(),
        "Host clock +300s fast must not falsely reject a genuinely fresh PG lease"
    );
    assert!(
        repo.point_confirmed_lease_quote_target(
            "task",
            "leaf",
            lease.lease_epoch,
            "Ada",
            pg_t - 300.0,
        )
        .await
        .unwrap()
        .is_some(),
        "Host clock -300s slow must not falsely reject a genuinely fresh PG lease"
    );

    // 2. Aged lease in PG (125s old): negative (-300s / -30s) and positive (+300s)
    // Host clock skew MUST NOT bypass PG's authoritative 120s cutoff.
    sqlx::query(
        "UPDATE contribution_sessions
         SET started_at = extract(epoch FROM clock_timestamp())::float8 - 125.0
         WHERE node_id = 'leaf' AND lease_epoch = $1",
    )
    .bind(lease.lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    let pg_t = pg_now(&pool).await;
    for skewed_now in [pg_t - 300.0, pg_t - 30.0, pg_t + 300.0] {
        assert!(
            repo.point_confirmed_lease_quote_target(
                "task",
                "leaf",
                lease.lease_epoch,
                "Ada",
                skewed_now,
            )
            .await
            .unwrap()
            .is_none(),
            "Host clock skew ({skewed_now}) must not bypass PG 120s freshness cutoff"
        );
    }

    // 3. Future-dated session in PG (+15s): positive (+300s) Host clock skew MUST NOT accept it.
    sqlx::query(
        "UPDATE contribution_sessions
         SET started_at = extract(epoch FROM clock_timestamp())::float8 + 15.0
         WHERE node_id = 'leaf' AND lease_epoch = $1",
    )
    .bind(lease.lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    let pg_t = pg_now(&pool).await;
    assert!(
        repo.point_confirmed_lease_quote_target(
            "task",
            "leaf",
            lease.lease_epoch,
            "Ada",
            pg_t + 300.0,
        )
        .await
        .unwrap()
        .is_none(),
        "Host clock +300s fast must not accept a future-dated contribution session"
    );

    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn point_confirmed_lease_quote_target_requires_active_matching_contribution_session() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "points_confirmed_session").await;
    insert_task(&pool, "task").await;
    insert_node(&pool, "task", "leaf", "OPEN").await;

    let repo = PgRepositories::new(pool.clone());
    let now = 1_800_000_000.0;
    let lease = claim_leaf(&repo, "leaf", "Ada", now).await;

    // Active matching session within 120s succeeds.
    assert!(repo
        .point_confirmed_lease_quote_target("task", "leaf", lease.lease_epoch, "Ada", now + 10.0)
        .await
        .unwrap()
        .is_some());

    // Ended session (outcome != 'ACTIVE') must fail closed.
    sqlx::query("UPDATE contribution_sessions SET outcome = 'RELEASED' WHERE node_id = 'leaf'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(
        repo.point_confirmed_lease_quote_target(
            "task",
            "leaf",
            lease.lease_epoch,
            "Ada",
            now + 10.0
        )
        .await
        .unwrap()
        .is_none(),
        "non-ACTIVE contribution session must fail closed"
    );

    // Missing contribution_sessions row altogether must ALSO fail closed (positive EXISTS)!
    sqlx::query("DELETE FROM contribution_sessions WHERE node_id = 'leaf'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(
        repo.point_confirmed_lease_quote_target(
            "task",
            "leaf",
            lease.lease_epoch,
            "Ada",
            now + 10.0
        )
        .await
        .unwrap()
        .is_none(),
        "missing contribution session row must fail closed"
    );

    drop_schema(&dsn, &schema, pool).await;
}

#[path = "pg_points_microservice/first_proof.rs"]
mod first_proof;

#[path = "pg_points_microservice/budget_guard.rs"]
mod budget_guard;
