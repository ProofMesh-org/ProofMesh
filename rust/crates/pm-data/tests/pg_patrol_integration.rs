//! #642: Real PostgreSQL 16 integration contract for the result patrol
//! repository — snapshot, dedupe upsert, status-upgrade history, review
//! recording, and unknown-candidate NotFound. Mirrors the mock contract in
//! `mock/patrol.rs` but exercises the production `PgRepositories` SQL.

use pm_data::{
    queue_channel_for_schema, DataError, PatrolRepository, PgPoolConfig, PgPoolHandle,
    PgRepositories,
};
use pm_domain::patrol::{PatrolCandidateRecord, PatrolReviewState, PatrolStatusChange};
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

fn candidate(task_id: &str, status_class: &str) -> PatrolCandidateRecord {
    PatrolCandidateRecord {
        task_id: task_id.into(),
        node_id: String::new(),
        status_class: status_class.into(),
        statement: format!("stmt-{task_id}"),
        merged_source: None,
        merge_version: None,
        depends_on: Vec::new(),
        first_seen_at: 0.0,
        last_seen_at: 0.0,
        seen_count: 1,
        status_history: vec![PatrolStatusChange {
            status: status_class.into(),
            at: 0.0,
        }],
        review_state: PatrolReviewState::Pending,
        review_note: String::new(),
        reviewed_at: None,
    }
}

#[tokio::test]
async fn postgres_patrol_repository_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_patrol_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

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
    let repo = PgRepositories::new(pool.clone())
        .with_notify_channel(queue_channel_for_schema(Some(&schema)));

    // Seed one merged task and one verified node so the snapshot has content.
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version) \
        VALUES('L-patrol','M','stmt-L','[]','lean','MERGED','src.lean',2)")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,depends_on,verified_body) \
        VALUES('n-1','L-patrol','stmt-n','[]','VERIFIED','[]','body')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    // In-flight task with a decomposed node and one child edge: exercises
    // the children projection and the completed-status merged_source gate
    // (issue #660 review).
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version) \
        VALUES('L-active','M','stmt-L-active','[]','lean','ACTIVE','src-active.lean',1)")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,depends_on,verified_body) \
        VALUES('n-dec','L-active','stmt-dec','[]','DECOMPOSED','[]','body')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,depends_on,verified_body) \
        VALUES('n-kid','L-active','stmt-kid','[]','VERIFIED','[]','body')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_edges(task_id,parent_id,child_id) \
        VALUES('L-active','n-dec','n-kid')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. Snapshot surfaces the seeded task and node.
    let snap = repo.patrol_snapshot().await.unwrap();
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.task_id == "L-patrol" && t.status == "MERGED"),
        "snapshot missing seeded merged task"
    );
    assert!(
        snap.nodes
            .iter()
            .any(|n| n.node_id == "n-1" && n.has_verified_body),
        "snapshot missing seeded verified node"
    );
    // Completed statuses keep their merged_source; in-flight tasks do not
    // fetch the (potentially huge) source column at all.
    let merged_task = snap.tasks.iter().find(|t| t.task_id == "L-patrol").unwrap();
    assert_eq!(merged_task.merged_source.as_deref(), Some("src.lean"));
    let active_task = snap.tasks.iter().find(|t| t.task_id == "L-active").unwrap();
    assert_eq!(
        active_task.merged_source, None,
        "in-flight task must not ship merged_source"
    );
    let dec = snap.nodes.iter().find(|n| n.node_id == "n-dec").unwrap();
    assert_eq!(
        dec.children,
        vec!["n-kid".to_string()],
        "node_edges children must project into the snapshot"
    );
    let kid = snap.nodes.iter().find(|n| n.node_id == "n-kid").unwrap();
    assert!(kid.children.is_empty());

    // 2. First upsert is new; a re-run dedupes and bumps seen_count.
    let first = repo
        .upsert_patrol_candidate(&candidate("L-patrol", "merged"), 100.0)
        .await
        .unwrap();
    assert!(first.is_new);
    let second = repo
        .upsert_patrol_candidate(&candidate("L-patrol", "merged"), 200.0)
        .await
        .unwrap();
    assert!(!second.is_new);
    assert!(!second.status_changed);
    let list = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(list.len(), 1, "re-run must not duplicate candidates");
    assert_eq!(list[0].seen_count, 2);
    assert_eq!(list[0].last_seen_at, 200.0);
    assert_eq!(list[0].first_seen_at, 100.0);

    // 3. A status upgrade appends to history and reports the transition.
    let upgraded = repo
        .upsert_patrol_candidate(&candidate("L-patrol", "goldbach_proved"), 300.0)
        .await
        .unwrap();
    assert!(!upgraded.is_new);
    assert!(upgraded.status_changed);
    assert_eq!(upgraded.previous_status.as_deref(), Some("merged"));
    let list = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(list[0].status_class, "goldbach_proved");
    assert_eq!(list[0].status_history.len(), 2);
    assert_eq!(list[0].status_history[0].status, "merged");
    assert_eq!(list[0].status_history[1].status, "goldbach_proved");

    // 4. A review conclusion persists and survives a later upsert.
    repo.record_patrol_review(
        "L-patrol",
        "",
        PatrolReviewState::Reviewed,
        "scope ok",
        400.0,
    )
    .await
    .unwrap();
    repo.upsert_patrol_candidate(&candidate("L-patrol", "goldbach_proved"), 500.0)
        .await
        .unwrap();
    let list = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(list[0].review_state, PatrolReviewState::Reviewed);
    assert_eq!(list[0].review_note, "scope ok");
    assert_eq!(list[0].reviewed_at, Some(400.0));

    // 5. Reviewing an unknown candidate is NotFound.
    let err = repo
        .record_patrol_review("L-missing", "", PatrolReviewState::Reviewed, "", 600.0)
        .await
        .unwrap_err();
    assert!(matches!(err, DataError::NotFound(_)));

    // 6. Batch upsert folds several candidates into one call (issue #660
    // review: one patrol run is one write transaction, not one per candidate).
    let outcomes = repo
        .upsert_patrol_candidates(
            &[
                candidate("L-batch-1", "merged"),
                candidate("L-batch-2", "preflight_passed"),
            ],
            700.0,
        )
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o.is_new));
    let list = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(list.len(), 3);

    pool.close().await;
}

/// Two concurrent patrol runs upserting the same new candidate must not
/// collide on the primary key (issue #660 review: 23505 race). Exactly one
/// run reports the insert as new; the other folds into the committed row
/// under `FOR UPDATE`, so `seen_count` lands on 2 with no error.
#[tokio::test]
async fn postgres_patrol_concurrent_upserts_do_not_collide() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!(
        "pm_patrol_race_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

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
    let repo_a = PgRepositories::new(pool.clone());
    let repo_b = PgRepositories::new(pool.clone());

    let cand_a = candidate("L-race", "merged");
    let cand_b = candidate("L-race", "merged");
    let handle_a =
        tokio::spawn(async move { repo_a.upsert_patrol_candidate(&cand_a, 100.0).await });
    let handle_b =
        tokio::spawn(async move { repo_b.upsert_patrol_candidate(&cand_b, 100.0).await });
    let outcome_a = handle_a.await.unwrap().unwrap();
    let outcome_b = handle_b.await.unwrap().unwrap();

    assert_ne!(
        outcome_a.is_new, outcome_b.is_new,
        "exactly one concurrent run may report the candidate as new"
    );
    let repo_check = PgRepositories::new(pool.clone());
    let list = repo_check.list_patrol_candidates().await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].seen_count, 2);
    assert_eq!(list[0].status_history.len(), 1);

    pool.close().await;
}
