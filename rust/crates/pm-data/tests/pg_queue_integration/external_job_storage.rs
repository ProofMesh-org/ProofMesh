//! Run the operator's report against real reservations and settlements (#1229).
use super::{external_reserve_req, queue_cas_fixture, verified_req, QueueCasFixture};
use pm_data::{ExternalVerifierRepository, McpReadRepository, NodeWriteRepository};
use pm_domain::SubmissionReceiptKey;
use sqlx::Row;

const REPORT: &str = include_str!("../../../../../docs/sql/external-verification-storage.sql");

async fn check_report(f: &QueueCasFixture, pending: bool) {
    let mut tx = f.pool.begin_read_only().await.unwrap();
    let rows = sqlx::query(REPORT).fetch_all(&mut *tx).await.unwrap();
    assert_eq!(rows.len(), 2);
    for (row, op) in rows.iter().zip(["submit_proof", "verify_draft"]) {
        assert_eq!(row.get::<&str, _>("operation"), op);
        assert_eq!(row.get::<bool, _>("pending"), pending);
        assert_eq!(
            row.get::<&str, _>("status"),
            if pending { "QUEUED" } else { "DONE" }
        );
        assert_eq!(row.get::<f64, _>("created_days_ago"), 1.0);
        let recently_updated = op == "verify_draft" && !pending;
        assert_eq!(
            row.get::<f64, _>("latest_update_days_ago"),
            if recently_updated { 0.0 } else { 1.0 }
        );
        assert_eq!(row.get::<i64, _>("jobs"), 2);
        assert_eq!(
            row.get::<i64, _>("jobs_with_result"),
            if pending { 0 } else { 2 }
        );

        // Sum individual stored column sizes, independent of TOAST compression.
        let sizes: Vec<(i32, i32, Option<i32>)> = sqlx::query_as(
            "SELECT pg_column_size(payload_json), pg_column_size(verifier_request_json),
                    pg_column_size(result_json)
             FROM external_verification_jobs WHERE operation = $1 ORDER BY 1",
        )
        .bind(op)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(sizes.len(), 2);
        let (small, large) = (sizes[0], sizes[1]);
        assert!(small.0 < large.0);
        assert_eq!(
            row.get::<i64, _>("payload_bytes"),
            i64::from(small.0 + large.0)
        );
        assert_eq!(row.get::<i32, _>("max_payload_bytes"), large.0);
        assert_eq!(
            row.get::<i64, _>("request_bytes"),
            i64::from(small.1 + large.1)
        );
        assert_eq!(
            row.get::<i64, _>("result_bytes"),
            i64::from(small.2.unwrap_or_default() + large.2.unwrap_or_default())
        );
    }
    tx.commit().await.unwrap();
}

async fn check_mixed_windows(f: &QueueCasFixture) {
    // One settled proof and one still queued, both at exactly 24 h. Drafts
    // straddle the same cutoff. Use the transaction clock to avoid a timing race.
    let mut tx = f.pool.begin_read_write().await.unwrap();
    sqlx::query(
        "UPDATE external_verification_jobs
         SET created_at = extract(epoch FROM CURRENT_TIMESTAMP)::float8
                          - CASE WHEN submission_id = 'sub-2' THEN 86399 ELSE 86400 END",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let rows = sqlx::query(REPORT).fetch_all(&mut *tx).await.unwrap();
    let groups: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get::<&str, _>("operation"),
                row.get::<bool, _>("pending"),
                row.get::<f64, _>("created_days_ago"),
                row.get::<i64, _>("jobs"),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("submit_proof", false, 1.0, 1),
            ("submit_proof", true, 1.0, 1),
            ("verify_draft", true, 0.0, 1),
            ("verify_draft", true, 1.0, 1),
        ]
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn external_job_storage_preserves_inputs_receipts_and_late_replays() {
    let Some(f) = queue_cas_fixture("pm_ext_storage", 2).await else {
        return;
    };
    let now: f64 = sqlx::query_scalar("SELECT extract(epoch FROM CURRENT_TIMESTAMP)::float8")
        .fetch_one(f.pool.pool())
        .await
        .unwrap();
    let start = now - 36.0 * 3600.0;
    f.insert_task("storage").await;
    let mut cases = Vec::new();
    for op in ["submit_proof", "verify_draft"] {
        for large in [false, true] {
            let id = cases.len();
            let node = format!("leaf-{id}");
            let actor = format!("actor-{id}");
            f.insert_open_node("storage", &node).await;
            let lease = f.claim(&node, &actor, &actor, start).await;
            let mut req = external_reserve_req(
                op,
                &format!("vj_{id:032x}"),
                &node,
                "storage",
                &actor,
                &actor,
                lease.lease_epoch,
                lease.version,
                &format!("sub-{id}"),
                start + 1.0,
            );
            let mut proof = verified_req(
                &node,
                &actor,
                &actor,
                lease.lease_epoch,
                lease.version,
                &req.submission_id,
                &req.request_digest,
                start + 2.0,
            );
            if large {
                proof.helpers = "-- synthetic helper\n".repeat(8192);
                req.payload_json =
                    serde_json::json!({"proof_body": proof.proof_body, "helpers": proof.helpers})
                        .to_string();
            }
            let reservation = f.repo.reserve_external_job(&req).await.unwrap();
            assert!(reservation.inserted);
            assert_eq!(reservation.record.payload_json, req.payload_json);
            cases.push((req, proof));
        }
    }
    check_report(&f, true).await;
    for (req, proof) in cases {
        let draft = req.operation == "verify_draft";
        let settled = if draft {
            f.repo
                .complete_external_job(
                    &req.job_id,
                    &req.verifier_request_json,
                    r#"{"ok":true}"#,
                    false,
                    now,
                )
                .await
                .unwrap()
                .unwrap()
        } else {
            f.repo
                .commit_verified_proof_and_complete_job(
                    &proof,
                    &req.job_id,
                    &req.submission_id,
                    None,
                    proof.now,
                )
                .await
                .unwrap()
        };
        assert!(!settled.pending);
        assert_eq!(settled.payload_json, req.payload_json);
        if req.submission_id == "sub-0" {
            check_mixed_windows(&f).await;
        }
        let late = f
            .repo
            .complete_external_job(
                &req.job_id,
                &req.verifier_request_json,
                r#"{"ok":false}"#,
                true,
                now + 1.0,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late, settled);
        assert_eq!(f.verify_attempts_used(&req.node_id).await, i32::from(draft));
        let replay = f.repo.reserve_external_job(&req).await.unwrap();
        assert!(!replay.inserted);
        assert_eq!(replay.record, settled);
        let public = f
            .repo
            .get_verification_job(&req.job_id, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(public, settled.to_public());
        let snapshot = f
            .repo
            .lookup_submission_status(&SubmissionReceiptKey {
                operation: req.operation,
                member_id: req.member_id,
                agent_id: req.agent_id,
                node_id: req.node_id,
                lease_epoch: req.lease_epoch,
                submission_id: req.submission_id,
            })
            .await
            .unwrap();
        assert_eq!(snapshot.receipt_result_json.is_some(), !draft);
        assert_eq!(snapshot.job.unwrap().result_json, public.result_json);
    }
    check_report(&f, false).await;
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
        .fetch_one(f.pool.pool())
        .await
        .unwrap();
    assert_eq!(runs, 4, "one audit run per original settlement");
    f.cleanup().await;
}
