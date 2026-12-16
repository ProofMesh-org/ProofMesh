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
        has_merged_source: false,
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

    let a = candidate("race", "preflight_passed");
    let (first, second) = tokio::join!(
        repo.upsert_patrol_candidate(&a, 10.),
        repo.upsert_patrol_candidate(&a, 10.)
    );
    assert_ne!(first.unwrap().is_new, second.unwrap().is_new);
    let b = candidate("race", "merged");
    let c = candidate("race", "goldbach_proved");
    let (l, r) = tokio::join!(
        repo.upsert_patrol_candidate(&b, 20.),
        repo.upsert_patrol_candidate(&c, 20.)
    );
    assert!(l.unwrap().status_changed && r.unwrap().status_changed);
    let row = repo
        .list_patrol_candidates()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.task_id == "race")
        .unwrap();
    assert_eq!(row.seen_count, 4);
    assert_eq!(row.status_history.len(), 3);
    assert_eq!(row.status_history.last().unwrap().status, row.status_class);

    // A failed row rolls back preceding writes in this scan.
    let batch = [
        candidate("a-first", "merged"),
        candidate("z-bad", "invalid"),
    ];
    assert!(repo.upsert_patrol_batch(&batch, 42.).await.is_err());
    assert!(!repo
        .list_patrol_candidates()
        .await
        .unwrap()
        .iter()
        .any(|r| r.task_id == "a-first"));
    sqlx::query("UPDATE tasks SET status='ACTIVE' WHERE task_id='L-patrol'")
        .execute(pool.pool())
        .await
        .unwrap();
    let active = repo.patrol_snapshot().await.unwrap();
    assert!(active.tasks[0].merged_source.is_none());

    // 5. Reviewing an unknown candidate is NotFound.
    let err = repo
        .record_patrol_review("L-missing", "", PatrolReviewState::Reviewed, "", 600.0)
        .await
        .unwrap_err();
    assert!(matches!(err, DataError::NotFound(_)));

    pool.close().await;
}
