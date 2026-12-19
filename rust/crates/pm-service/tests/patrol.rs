//! #642: result patrol run — dedupe, upgrade history, review persistence.

#[path = "common/pg.rs"]
mod pg;

use pg::PgTestDb;
use pm_data::PatrolRepository;
use pm_domain::patrol::{PatrolNodeRow, PatrolReviewState, PatrolSnapshotInput, PatrolTaskRow};
use pm_service::{run_result_patrol, PatrolRunReport};

fn task(id: &str, status: &str) -> PatrolTaskRow {
    PatrolTaskRow {
        task_id: id.into(),
        frozen_statement: format!("stmt-{id}"),
        status: status.into(),
        merged_source: None,
        merge_version: None,
    }
}

fn node(id: &str, task_id: &str, status: &str, deps: &[&str], body: bool) -> PatrolNodeRow {
    PatrolNodeRow {
        task_id: task_id.into(),
        node_id: id.into(),
        statement: format!("stmt-{id}"),
        status: status.into(),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        has_verified_body: body,
        ..Default::default()
    }
}

fn snapshot(tasks: Vec<PatrolTaskRow>, nodes: Vec<PatrolNodeRow>) -> PatrolSnapshotInput {
    PatrolSnapshotInput { tasks, nodes }
}

#[tokio::test]
async fn first_run_emits_candidates_and_second_run_dedupes() {
    let Some(db) = PgTestDb::open("pat_dedupe").await else {
        return;
    };
    db.seed_patrol_snapshot(snapshot(
        vec![
            task("L-merged", "MERGED"),
            task("L-preflight", "PREFLIGHT_PASSED"),
            task("L-active", "ACTIVE"),
        ],
        vec![
            node("n-dep", "L-active", "VERIFIED", &[], true),
            node("n-leaf", "L-active", "VERIFIED", &["n-dep"], true),
            node("n-open", "L-active", "OPEN", &[], true),
        ],
    ))
    .await;

    let first = run_result_patrol(db.repo.as_ref(), 100.0).await.unwrap();
    assert_eq!(first.total, 4);
    assert_eq!(first.new_candidates.len(), 4);
    assert_eq!(first.reappeared, 0);
    assert!(first.status_upgrades.is_empty());
    assert_eq!(db.patrol_len().await, 4);

    let second = run_result_patrol(db.repo.as_ref(), 200.0).await.unwrap();
    assert_eq!(second.total, 4);
    assert_eq!(second.new_candidates.len(), 0);
    assert_eq!(second.reappeared, 4);
    assert_eq!(db.patrol_len().await, 4);
    let stored = db.patrol_get("L-merged", "").await.unwrap();
    assert_eq!(stored.seen_count, 2);
    assert_eq!(stored.last_seen_at, 200.0);
    assert_eq!(stored.first_seen_at, 100.0);
    db.finish().await;
}

#[tokio::test]
async fn status_upgrade_reports_and_keeps_history() {
    let Some(db) = PgTestDb::open("pat_upgrade").await else {
        return;
    };
    db.seed_patrol_snapshot(snapshot(
        vec![task("L-preflight", "PREFLIGHT_PASSED")],
        Vec::new(),
    ))
    .await;

    let first = run_result_patrol(db.repo.as_ref(), 100.0).await.unwrap();
    assert_eq!(first.new_candidates.len(), 1);

    let mut upgraded = task("L-preflight", "MERGED");
    upgraded.merged_source = Some("Proofs.LPreflight".into());
    upgraded.merge_version = Some(2);
    db.seed_patrol_snapshot(snapshot(vec![upgraded], Vec::new()))
        .await;

    let second = run_result_patrol(db.repo.as_ref(), 300.0).await.unwrap();
    assert_eq!(second.new_candidates.len(), 0);
    assert_eq!(second.reappeared, 1);
    assert_eq!(second.status_upgrades.len(), 1);
    assert_eq!(second.status_upgrades[0].from, "preflight_passed");
    assert_eq!(second.status_upgrades[0].to, "merged");

    let stored = db.patrol_get("L-preflight", "").await.unwrap();
    assert_eq!(stored.status_class, "merged");
    assert!(stored.has_merged_source);
    assert!(stored.merged_source.is_none());
    assert_eq!(stored.merge_version, Some(2));
    assert_eq!(stored.status_history.len(), 2);
    assert_eq!(stored.status_history[0].status, "preflight_passed");
    assert_eq!(stored.status_history[1].status, "merged");
    db.finish().await;
}

#[tokio::test]
async fn review_conclusion_survives_rerun() {
    let Some(db) = PgTestDb::open("pat_review").await else {
        return;
    };
    db.seed_patrol_snapshot(snapshot(vec![task("L-merged", "MERGED")], Vec::new()))
        .await;
    run_result_patrol(db.repo.as_ref(), 100.0).await.unwrap();

    db.repo
        .record_patrol_review(
            "L-merged",
            "",
            PatrolReviewState::LiteratureCovered,
            "covered by known result",
            200.0,
        )
        .await
        .unwrap();

    run_result_patrol(db.repo.as_ref(), 300.0).await.unwrap();
    let stored = db.patrol_get("L-merged", "").await.unwrap();
    assert_eq!(stored.review_state, PatrolReviewState::LiteratureCovered);
    assert_eq!(stored.review_note, "covered by known result");
    assert_eq!(stored.reviewed_at, Some(200.0));
    assert_eq!(stored.seen_count, 2);
    db.finish().await;
}

#[tokio::test]
async fn active_task_with_open_nodes_emits_nothing() {
    let Some(db) = PgTestDb::open("pat_empty").await else {
        return;
    };
    db.seed_patrol_snapshot(snapshot(
        vec![task("L-active", "ACTIVE")],
        vec![
            node("n-open", "L-active", "OPEN", &[], true),
            node("n-nobody", "L-active", "VERIFIED", &[], false),
        ],
    ))
    .await;
    let report = run_result_patrol(db.repo.as_ref(), 100.0).await.unwrap();
    assert_eq!(report, PatrolRunReport::default());
    assert_eq!(db.patrol_len().await, 0);
    db.finish().await;
}
