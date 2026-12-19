//! #642: patrol queue/digest/review/run slice — urgency ordering, digest
//! discipline (pending only, no repeat reminders), review marking and run
//! dedupe, exercised through `PatrolService` over real PostgreSQL 16
//! (`PgRepositories`).

use std::sync::Arc;

use pm_data::{PatrolRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::patrol::{PatrolCandidateRecord, PatrolReviewState, PatrolStatusChange};
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use pm_service::patrol::{PatrolQueueQuery, PatrolReviewInput, PatrolService};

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
    let schema = format!("pm_patrol_q_{suffix}");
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

async fn seed(pool: &PgPoolHandle, records: Vec<PatrolCandidateRecord>) {
    for record in records {
        let depends_on = serde_json::to_string(&record.depends_on).unwrap();
        let status_history = serde_json::to_string(&record.status_history).unwrap();
        sqlx::query(
            "INSERT INTO patrol_candidates \
             (task_id, node_id, status_class, statement, merged_source, merge_version, \
              depends_on, first_seen_at, last_seen_at, seen_count, status_history, \
              review_state, review_note, reviewed_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(&record.task_id)
        .bind(&record.node_id)
        .bind(&record.status_class)
        .bind(&record.statement)
        .bind(&record.merged_source)
        .bind(record.merge_version)
        .bind(depends_on)
        .bind(record.first_seen_at)
        .bind(record.last_seen_at)
        .bind(record.seen_count)
        .bind(status_history)
        .bind(record.review_state.as_str())
        .bind(&record.review_note)
        .bind(record.reviewed_at)
        .execute(pool.pool())
        .await
        .unwrap();
    }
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
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed(
        &pool,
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
    let svc = PatrolService::new(Arc::new(repo));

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
    cleanup.finish().await;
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
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed(
        &pool,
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
    let svc = PatrolService::new(Arc::new(repo));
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
    cleanup.finish().await;
}

#[tokio::test]
async fn digest_skips_repeat_verification_without_upgrade() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed(
        &pool,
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
    let svc = PatrolService::new(Arc::new(repo));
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
    cleanup.finish().await;
}

#[tokio::test]
async fn marking_reviewed_removes_candidate_from_digest_alerts() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed(
        &pool,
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
    let svc = PatrolService::new(Arc::new(repo.clone()));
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
    let stored = repo
        .list_patrol_candidates()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.task_id == "t-one" && c.node_id.is_empty())
        .unwrap();
    assert_eq!(stored.review_state, PatrolReviewState::Reviewed);
    assert_eq!(stored.review_note, "already covered");
    assert_eq!(stored.reviewed_at, Some(50.0));
    cleanup.finish().await;
}

#[tokio::test]
async fn review_of_missing_candidate_is_not_found() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PatrolService::new(Arc::new(repo));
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
    cleanup.finish().await;
}

#[tokio::test]
async fn patrol_run_dedupes_on_rerun() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status) \
         VALUES ('L-merged', 'Mod.Merged', 'stmt-L-merged', '[]', 'lean', 'MERGED')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let svc = PatrolService::new(Arc::new(repo.clone()));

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
    let stored = repo.list_patrol_candidates().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].task_id, "L-merged");
    assert!(stored[0].node_id.is_empty());
    assert_eq!(stored[0].seen_count, 2);
    assert_eq!(stored[0].last_seen_at, 200.0);
    cleanup.finish().await;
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

    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed(
        &pool,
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
    let svc = PatrolService::new(Arc::new(repo));
    let queue = svc
        .patrol_queue(&auth(), &PatrolQueueQuery::parse(None, None, None).unwrap())
        .await
        .unwrap();
    let first = &queue[0];
    assert_eq!(first["has_merged_source"], serde_json::Value::Bool(false));
    assert!(first.get("merged_source").is_none());
    cleanup.finish().await;
}
