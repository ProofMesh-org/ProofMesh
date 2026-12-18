//! #642: patrol queue/digest/review/run slice — urgency ordering, digest
//! discipline (pending only, no repeat reminders), review marking and run
//! dedupe, exercised through `PatrolService` over PostgreSQL 16.

#[path = "common/pg.rs"]
mod pg;

use pg::PgTestDb;
use pm_domain::patrol::{
    PatrolCandidateRecord, PatrolReviewState, PatrolSnapshotInput, PatrolStatusChange,
    PatrolTaskRow,
};
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use pm_service::patrol::{PatrolQueueQuery, PatrolReviewInput, PatrolService};

fn auth() -> AuthContext {
    AuthContext {
        member_id: Some("Ada".to_string()),
        roles: ["prover".to_string()].into_iter().collect(),
        primary_role: Some("prover".to_string()),
        ..Default::default()
    }
}

fn record(
    task_id: &str,
    node_id: &str,
    status_class: &str,
    review: PatrolReviewState,
    last_seen: f64,
    seen: i32,
    history: &[&str],
) -> PatrolCandidateRecord {
    PatrolCandidateRecord {
        task_id: task_id.to_string(),
        node_id: node_id.to_string(),
        status_class: status_class.to_string(),
        statement: format!("stmt-{task_id}"),
        merged_source: None,
        has_merged_source: false,
        merge_version: None,
        depends_on: Vec::new(),
        first_seen_at: 0.0,
        last_seen_at: last_seen,
        seen_count: seen,
        status_history: history
            .iter()
            .enumerate()
            .map(|(index, status)| PatrolStatusChange {
                status: (*status).to_string(),
                at: 100.0 + index as f64,
            })
            .collect(),
        review_state: review,
        review_note: String::new(),
        reviewed_at: None,
    }
}

async fn seed(db: &PgTestDb, records: Vec<PatrolCandidateRecord>) {
    db.insert_patrol_candidates(records).await;
}

fn task_ids(payload: &serde_json::Value) -> Vec<String> {
    payload
        .as_array()
        .expect("array payload")
        .iter()
        .map(|entry| entry["task_id"].as_str().expect("task_id").to_string())
        .collect()
}

#[tokio::test]
async fn queue_orders_by_status_class_then_pending_then_recency() {
    let Some(db) = PgTestDb::open("pq_order").await else {
        return;
    };
    seed(
        &db,
        vec![
            record(
                "t-gp-old",
                "",
                "goldbach_proved",
                PatrolReviewState::Pending,
                50.0,
                1,
                &["goldbach_proved"],
            ),
            record(
                "t-gp-new",
                "",
                "goldbach_proved",
                PatrolReviewState::Pending,
                90.0,
                1,
                &["goldbach_proved"],
            ),
            record(
                "t-m-a",
                "",
                "merged",
                PatrolReviewState::Pending,
                99.0,
                1,
                &["merged"],
            ),
            record(
                "t-m-b",
                "",
                "merged",
                PatrolReviewState::Reviewed,
                99.0,
                1,
                &["merged"],
            ),
            record(
                "t-pf",
                "",
                "preflight_passed",
                PatrolReviewState::Pending,
                10.0,
                1,
                &["preflight_passed"],
            ),
            record(
                "t-tie-b",
                "",
                "preflight_passed",
                PatrolReviewState::Pending,
                10.0,
                1,
                &["preflight_passed"],
            ),
            record(
                "t-cs",
                "",
                "closed_subtree",
                PatrolReviewState::Pending,
                20.0,
                1,
                &["closed_subtree"],
            ),
        ],
    )
    .await;
    let svc = PatrolService::new(db.repo.clone());

    // Status class weight first, pending before reviewed-in-place, then
    // last_seen_at descending, then task id ascending.
    let payload = svc
        .patrol_queue(&auth(), &PatrolQueueQuery::parse(None, None, None).unwrap())
        .await
        .unwrap();
    assert_eq!(
        task_ids(&payload),
        ["t-gp-new", "t-gp-old", "t-m-a", "t-m-b", "t-pf", "t-tie-b", "t-cs"]
    );

    // The limit truncates the urgency order.
    let payload = svc
        .patrol_queue(
            &auth(),
            &PatrolQueueQuery::parse(None, None, Some("2")).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(task_ids(&payload), ["t-gp-new", "t-gp-old"]);

    // Filters narrow without reordering.
    let payload = svc
        .patrol_queue(
            &auth(),
            &PatrolQueueQuery::parse(Some("reviewed"), None, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(task_ids(&payload), ["t-m-b"]);
    let payload = svc
        .patrol_queue(
            &auth(),
            &PatrolQueueQuery::parse(None, Some("merged"), None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(task_ids(&payload), ["t-m-a", "t-m-b"]);
    db.finish().await;
}

#[tokio::test]
async fn queue_query_rejects_invalid_values() {
    assert!(PatrolQueueQuery::parse(Some("bogus"), None, None).is_err());
    assert!(PatrolQueueQuery::parse(None, Some("bogus"), None).is_err());
    assert!(PatrolQueueQuery::parse(None, None, Some("0")).is_err());
    assert!(PatrolQueueQuery::parse(None, None, Some("abc")).is_err());
    let query = PatrolQueueQuery::parse(Some("pending"), Some("merged"), Some("10")).unwrap();
    assert_eq!(query.review_state, Some(PatrolReviewState::Pending));
    assert_eq!(query.status_class.as_deref(), Some("merged"));
    assert_eq!(query.limit, 10);
}

#[tokio::test]
async fn digest_alerts_only_pending_and_counts_all_states() {
    let Some(db) = PgTestDb::open("pq_digest").await else {
        return;
    };
    seed(
        &db,
        vec![
            record(
                "t-pending",
                "",
                "goldbach_proved",
                PatrolReviewState::Pending,
                10.0,
                1,
                &["goldbach_proved"],
            ),
            // High impact but already reviewed: never reminded again.
            record(
                "t-reviewed",
                "",
                "goldbach_proved",
                PatrolReviewState::Reviewed,
                10.0,
                1,
                &["goldbach_proved"],
            ),
            record(
                "t-lit",
                "",
                "merged",
                PatrolReviewState::LiteratureCovered,
                10.0,
                1,
                &["merged"],
            ),
            record(
                "t-recheck",
                "",
                "merged",
                PatrolReviewState::NeedsRecheck,
                10.0,
                1,
                &["merged"],
            ),
            record(
                "t-hold",
                "",
                "merged",
                PatrolReviewState::HoldPublication,
                10.0,
                1,
                &["merged"],
            ),
        ],
    )
    .await;
    let svc = PatrolService::new(db.repo.clone());
    let digest = svc.patrol_digest(&auth()).await.unwrap();
    assert_eq!(task_ids(&digest["alerts"]), ["t-pending"]);
    assert_eq!(digest["counts"]["pending"], 1);
    assert_eq!(digest["counts"]["reviewed"], 1);
    assert_eq!(digest["counts"]["literature_covered"], 1);
    assert_eq!(digest["counts"]["needs_recheck"], 1);
    assert_eq!(digest["counts"]["hold_publication"], 1);
    assert_eq!(digest["upgrades"].as_array().unwrap().len(), 0);
    // The digest never carries member identity (issue #642 item 6).
    let first = &digest["alerts"][0];
    assert!(first.get("member_id").is_none());
    assert!(first.get("author").is_none());
    db.finish().await;
}

#[tokio::test]
async fn digest_skips_repeat_verification_without_upgrade() {
    let Some(db) = PgTestDb::open("pq_repeat").await else {
        return;
    };
    seed(
        &db,
        vec![
            // Low-impact class seen 3x with no status change: the no-repeat
            // reminder rule applies here (issue #642 item 5).
            record(
                "t-repeat",
                "",
                "closed_subtree",
                PatrolReviewState::Pending,
                10.0,
                3,
                &["closed_subtree"],
            ),
            // High-impact class seen 3x with no status change STILL alerts
            // until a human reviews it (#687 review: a periodic re-scan must
            // not hide an unreviewed goldbach_proved/merged result).
            record(
                "t-rescanned",
                "",
                "goldbach_proved",
                PatrolReviewState::Pending,
                10.0,
                3,
                &["goldbach_proved"],
            ),
            // A first sighting is new even in the lowest class.
            record(
                "t-fresh",
                "",
                "closed_subtree",
                PatrolReviewState::Pending,
                10.0,
                1,
                &["closed_subtree"],
            ),
            // Seen twice but upgraded: still alerted, listed under upgrades.
            record(
                "t-upgraded",
                "",
                "merged",
                PatrolReviewState::Pending,
                10.0,
                2,
                &["preflight_passed", "merged"],
            ),
        ],
    )
    .await;
    let svc = PatrolService::new(db.repo.clone());
    let digest = svc.patrol_digest(&auth()).await.unwrap();
    assert_eq!(
        task_ids(&digest["alerts"]),
        ["t-rescanned", "t-upgraded", "t-fresh"]
    );
    let upgrades = digest["upgrades"].as_array().unwrap();
    assert_eq!(upgrades.len(), 1);
    assert_eq!(upgrades[0]["task_id"], "t-upgraded");
    assert_eq!(upgrades[0]["from"], "preflight_passed");
    assert_eq!(upgrades[0]["to"], "merged");
    db.finish().await;
}

#[tokio::test]
async fn marking_reviewed_removes_candidate_from_digest_alerts() {
    let Some(db) = PgTestDb::open("pq_mark").await else {
        return;
    };
    seed(
        &db,
        vec![record(
            "t-one",
            "",
            "merged",
            PatrolReviewState::Pending,
            10.0,
            1,
            &["merged"],
        )],
    )
    .await;
    let svc = PatrolService::new(db.repo.clone());
    let digest = svc.patrol_digest(&auth()).await.unwrap();
    assert_eq!(task_ids(&digest["alerts"]), ["t-one"]);

    let reviewed = svc
        .patrol_review(
            &PatrolReviewInput {
                task_id: "t-one".to_string(),
                node_id: String::new(),
                state: PatrolReviewState::Reviewed,
                note: "already covered".to_string(),
            },
            50.0,
        )
        .await
        .unwrap();
    assert_eq!(reviewed["ok"], true);
    assert_eq!(reviewed["review_state"], "reviewed");
    assert_eq!(reviewed["reviewed_at"], 50.0);

    let digest = svc.patrol_digest(&auth()).await.unwrap();
    assert_eq!(digest["alerts"].as_array().unwrap().len(), 0);
    assert_eq!(digest["counts"]["pending"], 0);
    assert_eq!(digest["counts"]["reviewed"], 1);
    let stored = db.patrol_get("t-one", "").await.unwrap();
    assert_eq!(stored.review_state, PatrolReviewState::Reviewed);
    assert_eq!(stored.review_note, "already covered");
    assert_eq!(stored.reviewed_at, Some(50.0));
    db.finish().await;
}

#[tokio::test]
async fn review_of_missing_candidate_is_not_found() {
    let Some(db) = PgTestDb::open("pq_missing").await else {
        return;
    };
    let svc = PatrolService::new(db.repo.clone());
    let error = svc
        .patrol_review(
            &PatrolReviewInput {
                task_id: "missing".to_string(),
                node_id: String::new(),
                state: PatrolReviewState::Reviewed,
                note: String::new(),
            },
            1.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, DomainError::NotFound(_)));
    db.finish().await;
}

#[tokio::test]
async fn patrol_run_dedupes_on_rerun() {
    let Some(db) = PgTestDb::open("pq_rerun").await else {
        return;
    };
    db.seed_patrol_snapshot(PatrolSnapshotInput {
        tasks: vec![PatrolTaskRow {
            task_id: "L-merged".to_string(),
            frozen_statement: "stmt-L-merged".to_string(),
            status: "MERGED".to_string(),
            merged_source: None,
            merge_version: None,
        }],
        nodes: Vec::new(),
    })
    .await;
    let svc = PatrolService::new(db.repo.clone());

    let first = svc.patrol_run(100.0).await.unwrap();
    assert_eq!(first["total"], 1);
    assert_eq!(first["new_candidates"].as_array().unwrap().len(), 1);
    assert_eq!(first["reappeared"], 0);
    assert_eq!(first["status_upgrades"].as_array().unwrap().len(), 0);

    // Re-running reports re-appearances without duplicating rows.
    let second = svc.patrol_run(200.0).await.unwrap();
    assert_eq!(second["total"], 1);
    assert_eq!(second["new_candidates"].as_array().unwrap().len(), 0);
    assert_eq!(second["reappeared"], 1);
    assert_eq!(db.patrol_len().await, 1);
    let stored = db.patrol_get("L-merged", "").await.unwrap();
    assert_eq!(stored.seen_count, 2);
    assert_eq!(stored.last_seen_at, 200.0);
    db.finish().await;
}

#[tokio::test]
async fn queue_limit_is_capped_and_shape_carries_no_raw_source() {
    // #687 review: limit is bounded, and queue items carry only the
    // has_merged_source flag — never the raw proof source.
    assert!(matches!(
        PatrolQueueQuery::parse(None, None, Some("201")).unwrap_err(),
        DomainError::BadRequest(_)
    ));
    assert!(matches!(
        PatrolQueueQuery::parse(None, None, Some("0")).unwrap_err(),
        DomainError::BadRequest(_)
    ));
    assert_eq!(
        PatrolQueueQuery::parse(None, None, Some("200"))
            .unwrap()
            .limit,
        200
    );

    let Some(db) = PgTestDb::open("pq_limit").await else {
        return;
    };
    seed(
        &db,
        vec![record(
            "t-shape",
            "",
            "merged",
            PatrolReviewState::Pending,
            10.0,
            1,
            &["merged"],
        )],
    )
    .await;
    let svc = PatrolService::new(db.repo.clone());
    let queue = svc
        .patrol_queue(&auth(), &PatrolQueueQuery::parse(None, None, None).unwrap())
        .await
        .unwrap();
    let first = &queue[0];
    assert_eq!(first["has_merged_source"], serde_json::Value::Bool(false));
    assert!(first.get("merged_source").is_none());
    db.finish().await;
}
