//! Phase 4 Slice 2 PostgreSQL 16 integration tests for `PgRuntimeSettingsRepository` (#336)
//! and `PlannerWriteRepository` against the canonical Python-bootstrapped schema.

use pm_data::{
    DataError, PgPoolConfig, PgPoolHandle, PgRepositories, PgRuntimeSettingsRepository,
    PlannerWriteRepository,
};
use pm_domain::*;
use sqlx::Row;
use std::{
    env,
    path::Path,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

async fn exercise_planner_and_settings(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone());

    // 1. runtime_settings (#336) optimistic CAS lifecycle
    assert!(repo.read_runtime_setting("policy").await.unwrap().is_none());
    let v1 = repo
        .save_runtime_setting_cas("policy", 0, r#"{"enabled":true,"mode":"auto"}"#)
        .await
        .unwrap();
    assert_eq!(v1.version, 1);

    // Duplicate insert with expected_version=0 fails with Conflict
    assert!(matches!(
        repo.save_runtime_setting_cas("policy", 0, r#"{"enabled":false}"#)
            .await
            .unwrap_err(),
        DataError::Conflict(_)
    ));

    // Update with current version succeeds and bumps version to 2
    let v2 = repo
        .save_runtime_setting_cas("policy", 1, r#"{"enabled":false,"mode":"manual"}"#)
        .await
        .unwrap();
    assert_eq!(v2.version, 2);

    // Stale update fails with Conflict
    assert!(matches!(
        repo.save_runtime_setting_cas("policy", 1, r#"{"enabled":true}"#)
            .await
            .unwrap_err(),
        DataError::Conflict(_)
    ));

    let batch = repo
        .read_runtime_settings(&["policy", "missing"])
        .await
        .unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch["policy"].version, 2);

    // 2. Planner create_root_task + update_task_policy (+ expected_tags CAS)
    let task = repo
        .create_root_task(&CreateTaskDbParams {
            task_id: "L-goldbach-pg-1".into(),
            root_node_id: "root_pg_1".into(),
            module_name: "Conjectures.Demo.PgSlice2".into(),
            frozen_statement: "theorem pg_ok : True := by trivial".into(),
            imports: vec!["Mathlib".into()],
            backend: "lean".into(),
            allowed_imports: vec!["Mathlib".into()],
            shared_prelude: String::new(),
            owner_planner: Some("Alice".into()),
            co_planners: vec!["Bob".into()],
            priority: 15,
            tags: vec!["demo".into()],
            dispatch_enabled: true,
        })
        .await
        .unwrap();
    assert_eq!(task.status, "ACTIVE");
    assert_eq!(task.priority, 15);

    let updated = repo
        .update_task_policy(&UpdateTaskPolicyDbParams {
            task_id: "L-goldbach-pg-1".into(),
            priority: Some(42),
            tags: Some(vec!["demo".into(), "urgent".into()]),
            expected_tags: Some(vec!["demo".into()]),
            co_planners: None,
            dispatch_enabled: Some(false),
            owner_planner: None,
        })
        .await
        .unwrap();
    assert_eq!(updated.priority, 42);
    assert!(!updated.dispatch_enabled);
    assert_eq!(updated.tags, vec!["demo", "urgent"]);

    // Stale expected_tags rejected with Conflict
    assert!(matches!(
        repo.update_task_policy(&UpdateTaskPolicyDbParams {
            task_id: "L-goldbach-pg-1".into(),
            priority: None,
            tags: Some(vec!["other".into()]),
            expected_tags: Some(vec!["demo".into()]),
            co_planners: None,
            dispatch_enabled: None,
            owner_planner: None,
        })
        .await
        .unwrap_err(),
        DataError::Conflict(_)
    ));

    // 3. Node guidance & routing
    let g = repo
        .set_node_guidance("root_pg_1", "split by parity")
        .await
        .unwrap();
    assert_eq!(g.planner_guidance, "split by parity");

    let r = repo
        .set_node_routing(&SetNodeRoutingDbParams {
            node_id: "root_pg_1".into(),
            difficulty: "hard".into(),
            min_tier: Some("A".into()),
            preferred_tier: Some("S".into()),
        })
        .await
        .unwrap();
    assert_eq!(r.difficulty, "hard");
    assert_eq!(r.min_tier.as_deref(), Some("A"));

    // 4. Lease node, test set_node_dispatch(force_release=true) + dispatch_events
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "UPDATE nodes SET status = 'LEASED', claimed_by = 'Ada:1', lease_epoch = 1, \
             lease_expires_at = 9999.0 WHERE node_id = 'root_pg_1'",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let disp = repo
        .set_node_dispatch(&SetNodeDispatchDbParams {
            node_ids: vec!["root_pg_1".into()],
            paused: true,
            reason: "blocked by missing lemma".into(),
            category: "HARD_WALL".into(),
            force_release: true,
            actor: "Alice".into(),
            now: 3000.0,
        })
        .await
        .unwrap();
    assert!(disp.force_released);
    assert_eq!(disp.released_node_ids, vec!["root_pg_1"]);

    let ev_cnt: i64 = sqlx::query("SELECT COUNT(*) AS c FROM dispatch_events WHERE node_id = $1")
        .bind("root_pg_1")
        .fetch_one(pool.pool())
        .await
        .unwrap()
        .try_get("c")
        .unwrap();
    assert_eq!(ev_cnt, 1);

    // 5. force_release_node rejects OPEN node, succeeds when LEASED again
    assert!(matches!(
        repo.force_release_node("root_pg_1", "test", 3005.0)
            .await
            .unwrap_err(),
        DataError::Conflict(_)
    ));
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "UPDATE nodes SET status = 'LEASED', claimed_by = 'Ada:2', lease_epoch = 2, \
             lease_expires_at = 9999.0 WHERE node_id = 'root_pg_1'",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let rel = repo
        .force_release_node("root_pg_1", "planner override", 3010.0)
        .await
        .unwrap();
    assert_eq!(rel.status, "OPEN");
    assert!(rel.released);

    // 6. reject_replan_proposal
    {
        let mut tx = pool.begin_read_write().await.unwrap();
        sqlx::query(
            "INSERT INTO replan_proposals \
             (proposal_id, task_id, target_node_id, proposer_member, status, \
              child_specs, glue_proof, rationale, target_version, created_at) \
             VALUES ('prop_pg_1', 'L-goldbach-pg-1', 'root_pg_1', 'Ada', 'PENDING', \
                     '[]', 'trivial', 'split', 1, 3020.0)",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let rej = repo
        .reject_replan_proposal("prop_pg_1", "Alice", "Disposition: false subgoal", 3030.0)
        .await
        .unwrap();
    assert_eq!(rej.status, "REJECTED");
    assert_eq!(rej.reviewed_by, "Alice");

    // Second rejection fails (no longer PENDING)
    assert!(matches!(
        repo.reject_replan_proposal("prop_pg_1", "Alice", "again", 3035.0)
            .await
            .unwrap_err(),
        DataError::NotFound(_)
    ));

    pool.close().await;
}

#[tokio::test]
async fn postgres_phase4_planner_and_runtime_settings_contract() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping Phase 4 Slice 2 PG contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let schema = format!(
        "pm_phase4_s2_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    const BOOTSTRAP: &str = "
import os, sys
from proofmesh.db import ProofMeshDB
ProofMeshDB(dsn=os.environ['PROOFMESH_DATABASE_URL'], schema=sys.argv[1]).close()
";
    let result = tokio::spawn(async move {
        let status =
            Command::new(env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into()))
                .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .arg("-c")
                .arg(BOOTSTRAP)
                .arg(config.schema.as_ref().unwrap())
                .status()
                .expect("launch Python schema bootstrapper");
        assert!(status.success(), "canonical schema bootstrap failed");
        let schema_name = config.schema.clone().unwrap();
        exercise_planner_and_settings(config).await;
        eprintln!("Verified Phase 4 Slice 2 PG 16 contract against schema {schema_name}");
    })
    .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
