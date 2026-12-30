//! PG16 behavioral coverage for the Points Host boundary.

use pm_data::{
    apply_schema_migrations, load_schema_bundle, PgPoolConfig, PgPoolHandle, PgRepositories,
    PointsRepository,
};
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

async fn insert_task_and_node(pool: &PgPoolHandle, task: &str, node: &str, status: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status)
         VALUES ($1,'Points test','True','[]','lean','ACTIVE')",
    )
    .bind(task)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,statement,imports,status,contributor)
         VALUES ($1,$2,$3,'[]',$4,'member-a')",
    )
    .bind(task)
    .bind(node)
    .bind(format!("theorem {node} : True := by trivial"))
    .bind(status)
    .execute(pool.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn pg_points_evidence_is_frozen_once_and_hydrated_on_delivery() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "pg_points_ev").await;
    insert_task_and_node(&pool, "task", "parent", "DECOMPOSED").await;
    for (id, statement) in [
        ("child-a", "theorem a : True := by trivial"),
        ("child-b", "theorem b : True := by trivial"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,parent_node_id,statement,imports,status)
             VALUES ('task',$1,'parent',$2,'[]','VERIFIED')",
        )
        .bind(id)
        .bind(statement)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO points_decomposition_evidence
             (parent_node_id,parent_version,task_id,sibling_statements)
         VALUES ('parent',1,'task',$1::jsonb)",
    )
    .bind(serde_json::json!([
        "theorem a : True := by trivial",
        "theorem b : True := by trivial"
    ]))
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO points_claim_outbox
             (claim_type,task_id,node_id,node_version,member_id,difficulty,settled_at,
              source_leaf,extra_evidence,wire_key_version,
              evidence_parent_node_id,evidence_parent_version)
         VALUES ('DECOMP_ACCEPTED','task','parent',1,'member-a','normal',1700000000,
                 '', '{}'::jsonb,2,'parent',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone()).with_points_startup_mode("microservice");
    let claim = repo.next_points_claim().await.unwrap().unwrap();
    assert_eq!(
        claim.payload["evidence"]["sibling_statements"],
        serde_json::json!([
            "theorem a : True := by trivial",
            "theorem b : True := by trivial"
        ])
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM points_decomposition_evidence
         WHERE parent_node_id='parent' AND parent_version=1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(count, 1);
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_quotes_deduplicate_members_window_failures_and_cap_growth() {
    let Some(dsn) = dsn() else { return };
    let (schema, pool) = fresh_pool(&dsn, "pg_points_quote").await;
    insert_task_and_node(&pool, "task", "leaf", "OPEN").await;
    let now = 1_800_000_000.0_f64;
    for index in 0..40 {
        let member = format!("member-{index}");
        let job = format!("vj_{index:032x}");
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
        .bind(serde_json::json!({"execution_class":"PROOF_REJECTED"}).to_string())
        .bind(now - 100.0)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    for index in 0..3 {
        let job = format!("vj_{:032x}", 100 + index);
        sqlx::query(
            "INSERT INTO external_verification_jobs
                 (job_id,operation,node_id,task_id,node_version,lease_epoch,agent_id,member_id,
                  submission_id,explicit_submission,request_digest,payload_json,
                  verifier_target,verifier_request_id,verifier_request_json,status,pending,
                  result_json,created_at,updated_at)
             VALUES ($1,'submit_proof','leaf','task',1,0,'agent','repeat',$1,FALSE,'digest','{}',
                    'trusted',$1,'{}','DONE',FALSE,$2,$3,$3)",
        )
        .bind(job)
        .bind(serde_json::json!({"execution_class":"LEAN_DIAG"}).to_string())
        .bind(now - 100.0)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    let old_job = "vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    sqlx::query(
        "INSERT INTO external_verification_jobs
             (job_id,operation,node_id,task_id,node_version,lease_epoch,agent_id,member_id,
              submission_id,explicit_submission,request_digest,payload_json,
              verifier_target,verifier_request_id,verifier_request_json,status,pending,
              result_json,created_at,updated_at)
         VALUES ($1,'submit_proof','leaf','task',1,0,'agent','old',$1,FALSE,'digest','{}',
                'trusted',$1,'{}','DONE',FALSE,$2,$3,$3)",
    )
    .bind(old_job)
    .bind(serde_json::json!({"execution_class":"PROOF_REJECTED"}).to_string())
    .bind(now - 31.0 * 24.0 * 60.0 * 60.0)
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let rows = repo
        .point_quote_targets(&[("task".into(), "leaf".into())], now, false)
        .await
        .unwrap();
    assert_eq!(rows[0]["failed_attempts"], 32);
    drop_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn pg_points_quote_upgrade_keeps_existing_node_age_null() {
    let Some(dsn) = dsn() else { return };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pg_points_upgrade").await;
    admin.close().await;
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut partial = load_schema_bundle().unwrap();
    partial
        .migrations
        .retain(|migration| migration.version <= 26123005);
    apply_schema_migrations(&pool, &partial, 1_700_000_000.)
        .await
        .unwrap();
    insert_task_and_node(&pool, "task", "old-node", "OPEN").await;
    apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1_700_000_001.)
        .await
        .unwrap();
    let value: Option<f64> =
        sqlx::query_scalar("SELECT points_created_at FROM nodes WHERE node_id='old-node'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert!(value.is_none());
    drop_schema(&dsn, &schema, pool).await;
}
