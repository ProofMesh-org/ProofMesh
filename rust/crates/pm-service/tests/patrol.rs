//! #642: result patrol run — dedupe, upgrade history, review persistence
//! against real PostgreSQL 16 (`PgRepositories`).

use pm_data::{PatrolRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::patrol::{PatrolCandidateRecord, PatrolReviewState};
use pm_service::{run_result_patrol, PatrolRunReport};

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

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

async fn fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_patrol_svc_{suffix}");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

async fn seed_task(pool: &PgPoolHandle, id: &str, status: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status) \
         VALUES ($1, $2, $3, '[]', 'lean', $4)",
    )
    .bind(id)
    .bind(format!("Mod.{id}"))
    .bind(format!("stmt-{id}"))
    .bind(status)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn seed_node(
    pool: &PgPoolHandle,
    id: &str,
    task_id: &str,
    status: &str,
    deps: &[&str],
    has_body: bool,
) {
    let depends_on = serde_json::to_string(deps).unwrap();
    let body = has_body.then_some("by trivial");
    sqlx::query(
        "INSERT INTO nodes \
         (node_id, task_id, statement, imports, status, depends_on, verified_body) \
         VALUES ($1, $2, $3, '[]', $4, $5, $6)",
    )
    .bind(id)
    .bind(task_id)
    .bind(format!("stmt-{id}"))
    .bind(status)
    .bind(depends_on)
    .bind(body)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn find_candidate(
    repo: &PgRepositories,
    task_id: &str,
    node_id: &str,
) -> Option<PatrolCandidateRecord> {
    repo.list_patrol_candidates()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.task_id == task_id && c.node_id == node_id)
}

#[tokio::test]
async fn first_run_emits_candidates_and_second_run_dedupes() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_task(&pool, "L-merged", "MERGED").await;
    seed_task(&pool, "L-preflight", "PREFLIGHT_PASSED").await;
    seed_task(&pool, "L-active", "ACTIVE").await;
    seed_node(&pool, "n-dep", "L-active", "VERIFIED", &[], true).await;
    seed_node(&pool, "n-leaf", "L-active", "VERIFIED", &["n-dep"], true).await;
    seed_node(&pool, "n-open", "L-active", "OPEN", &[], true).await;

    let first = run_result_patrol(&repo, 100.0).await.unwrap();
    assert_eq!(first.total, 4); // 2 completed tasks + 2 closed nodes
    assert_eq!(first.new_candidates.len(), 4);
    assert_eq!(first.reappeared, 0);
    assert!(first.status_upgrades.is_empty());
    assert_eq!(repo.list_patrol_candidates().await.unwrap().len(), 4);

    // Re-running the patrol must not duplicate candidates (issue #642).
    let second = run_result_patrol(&repo, 200.0).await.unwrap();
    assert_eq!(second.total, 4);
    assert_eq!(second.new_candidates.len(), 0);
    assert_eq!(second.reappeared, 4);
    assert_eq!(repo.list_patrol_candidates().await.unwrap().len(), 4);
    let stored = find_candidate(&repo, "L-merged", "").await.unwrap();
    assert_eq!(stored.seen_count, 2);
    assert_eq!(stored.last_seen_at, 200.0);
    assert_eq!(stored.first_seen_at, 100.0);
    cleanup.finish().await;
}

#[tokio::test]
async fn status_upgrade_reports_and_keeps_history() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_task(&pool, "L-preflight", "PREFLIGHT_PASSED").await;

    let first = run_result_patrol(&repo, 100.0).await.unwrap();
    assert_eq!(first.new_candidates.len(), 1);

    // The same task later reaches MERGED: the record upgrades, keeps its
    // trail, and the run reports the upgrade (issue #642 acceptance).
    sqlx::query(
        "UPDATE tasks SET status = 'MERGED', merged_source = 'Proofs.LPreflight', \
         merge_version = 2 WHERE task_id = 'L-preflight'",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let second = run_result_patrol(&repo, 300.0).await.unwrap();
    assert_eq!(second.new_candidates.len(), 0);
    assert_eq!(second.reappeared, 1);
    assert_eq!(second.status_upgrades.len(), 1);
    assert_eq!(second.status_upgrades[0].from, "preflight_passed");
    assert_eq!(second.status_upgrades[0].to, "merged");

    let stored = find_candidate(&repo, "L-preflight", "").await.unwrap();
    assert_eq!(stored.status_class, "merged");
    assert!(stored.has_merged_source);
    assert!(stored.merged_source.is_none());
    assert_eq!(stored.merge_version, Some(2));
    assert_eq!(stored.status_history.len(), 2);
    assert_eq!(stored.status_history[0].status, "preflight_passed");
    assert_eq!(stored.status_history[1].status, "merged");

    let persisted_source: Option<String> = sqlx::query_scalar(
        "SELECT merged_source FROM patrol_candidates \
         WHERE task_id = 'L-preflight' AND node_id = ''",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(persisted_source.as_deref(), Some("Proofs.LPreflight"));
    cleanup.finish().await;
}

#[tokio::test]
async fn review_conclusion_survives_rerun() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_task(&pool, "L-merged", "MERGED").await;
    run_result_patrol(&repo, 100.0).await.unwrap();

    repo.record_patrol_review(
        "L-merged",
        "",
        PatrolReviewState::LiteratureCovered,
        "covered by known result",
        200.0,
    )
    .await
    .unwrap();

    // A later patrol run refreshes facts but never resets the human review.
    run_result_patrol(&repo, 300.0).await.unwrap();
    let stored = find_candidate(&repo, "L-merged", "").await.unwrap();
    assert_eq!(stored.review_state, PatrolReviewState::LiteratureCovered);
    assert_eq!(stored.review_note, "covered by known result");
    assert_eq!(stored.reviewed_at, Some(200.0));
    assert_eq!(stored.seen_count, 2);
    cleanup.finish().await;
}

#[tokio::test]
async fn active_task_with_open_nodes_emits_nothing() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_task(&pool, "L-active", "ACTIVE").await;
    seed_node(&pool, "n-open", "L-active", "OPEN", &[], true).await;
    seed_node(&pool, "n-nobody", "L-active", "VERIFIED", &[], false).await;

    let report = run_result_patrol(&repo, 100.0).await.unwrap();
    assert_eq!(report, PatrolRunReport::default());
    assert!(repo.list_patrol_candidates().await.unwrap().is_empty());
    cleanup.finish().await;
}
