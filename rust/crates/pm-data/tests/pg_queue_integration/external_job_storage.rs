//! Run the operator's report against real reservations and settlements (#1229).
use super::{external_reserve_req, queue_cas_fixture, verified_req, QueueCasFixture};
use pm_data::{ExternalVerifierRepository, McpReadRepository, NodeWriteRepository};
use pm_domain::SubmissionReceiptKey;
use sqlx::Row;

const REPORT: &str = include_str!("../../../../../docs/sql/external-verification-storage.sql");
const RECOVERY: &str = include_str!("../../../../../docs/sql/external-verification-recovery.sql");

async fn recovery_summary(db: &mut sqlx::PgConnection, counts: [i64; 2]) -> [String; 2] {
    let rows = sqlx::query(RECOVERY).fetch_all(db).await.unwrap();
    assert_eq!(rows.len(), 2);
    let names = ["external_verification_jobs", "submission_receipts"];
    std::array::from_fn(|i| {
        let row = &rows[i];
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<&str, _>("table_name"), names[i]);
        assert_eq!(row.get::<i64, _>("row_count"), counts[i]);
        let hash = row.get::<String, _>("content_sha256");
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|c| c.is_ascii_hexdigit()));
        hash
    })
}

async fn check_recovery(f: &QueueCasFixture) {
    let mut tx = f.pool.begin_read_only().await.unwrap();
    let baseline = recovery_summary(&mut tx, [4, 2]).await;
    tx.commit().await.unwrap();

    // Rewriting rows and changing float display precision must not affect the comparison.
    let mut tx = f.pool.begin_read_write().await.unwrap();
    sqlx::query(
        "UPDATE external_verification_jobs SET payload_json = payload_json
         WHERE submission_id = 'sub-0'",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("SET LOCAL extra_float_digits = -1")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert_eq!(recovery_summary(&mut tx, [4, 2]).await, baseline);
    tx.rollback().await.unwrap();

    // Same number of rows and same submission keys in every case. Even swapping
    // two inputs without changing the multiset of proof texts must be visible.
    for (table, mutation) in [
        (
            0,
            "UPDATE external_verification_jobs a SET payload_json = b.payload_json
             FROM external_verification_jobs b WHERE (a.submission_id, b.submission_id)
             IN (('sub-0','sub-1'), ('sub-1','sub-0'))",
        ),
        (
            0,
            "UPDATE external_verification_jobs SET verifier_request_json = '[]'
             WHERE submission_id = 'sub-2'",
        ),
        (
            0,
            "UPDATE external_verification_jobs SET instance_session = ''
             WHERE submission_id = 'sub-0'",
        ),
        (
            0,
            "UPDATE external_verification_jobs SET result_json = '{}'
             WHERE submission_id = 'sub-3'",
        ),
        (
            1,
            "UPDATE submission_receipts SET result_json = '[]' WHERE submission_id = 'sub-0'",
        ),
    ] {
        let mut tx = f.pool.begin_read_write().await.unwrap();
        sqlx::query(mutation).execute(&mut *tx).await.unwrap();
        let after = recovery_summary(&mut tx, [4, 2]).await;
        assert_ne!(after[table], baseline[table], "{mutation}");
        assert_eq!(after[1 - table], baseline[1 - table]);
        tx.rollback().await.unwrap();
    }
}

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
        assert_eq!(row.get::<i64, _>("compressed_payloads"), 1);
        assert_eq!(row.get::<i64, _>("compressed_requests"), 0);
        assert_eq!(row.get::<i64, _>("compressed_results"), 0);
        if pending {
            assert_eq!(row.get::<i64, _>("result_text_bytes"), 0);
        }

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

async fn check_toast(f: &QueueCasFixture) {
    // Exactly one job is DONE. Force its large request out of line without
    // compression, while letting PG compress the input and result normally.
    let mut tx = f.pool.begin_read_write().await.unwrap();
    sqlx::query(
        "ALTER TABLE external_verification_jobs
         ALTER COLUMN verifier_request_json SET STORAGE EXTERNAL",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let payload = serde_json::json!({"helpers": "测试".repeat(8192)}).to_string();
    let request = serde_json::json!({"request": "a".repeat(32768)}).to_string();
    let result = serde_json::json!({"message": "b".repeat(16384)}).to_string();
    sqlx::query(
        "UPDATE external_verification_jobs
         SET payload_json = $1, verifier_request_json = $2, result_json = $3
         WHERE submission_id = 'sub-0'",
    )
    .bind(&payload)
    .bind(&request)
    .bind(&result)
    .execute(&mut *tx)
    .await
    .unwrap();
    let rows = sqlx::query(REPORT).fetch_all(&mut *tx).await.unwrap();
    let done = rows.iter().find(|r| !r.get::<bool, _>("pending")).unwrap();
    assert_eq!(
        done.get::<i64, _>("payload_text_bytes"),
        payload.len() as i64
    );
    assert_eq!(
        done.get::<i64, _>("request_text_bytes"),
        request.len() as i64
    );
    assert_eq!(done.get::<i64, _>("result_text_bytes"), result.len() as i64);
    assert_eq!(done.get::<i64, _>("compressed_payloads"), 1);
    assert_eq!(done.get::<i64, _>("compressed_requests"), 0);
    assert_eq!(done.get::<i64, _>("compressed_results"), 1);
    assert!(done.get::<i64, _>("payload_bytes") < payload.len() as i64);
    assert!(done.get::<i64, _>("result_bytes") < result.len() as i64);
    tx.rollback().await.unwrap();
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
    let mut tx = f.pool.begin_read_only().await.unwrap();
    let empty = recovery_summary(&mut tx, [0, 0]).await;
    tx.commit().await.unwrap();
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
    let mut tx = f.pool.begin_read_only().await.unwrap();
    let pending = recovery_summary(&mut tx, [4, 0]).await;
    assert_ne!(pending[0], empty[0]);
    assert_eq!(pending[1], empty[1]);
    tx.commit().await.unwrap();
    let sweep = f
        .repo
        .list_pending_jobs_for_reconciliation(64)
        .await
        .unwrap();
    let full = f.repo.list_pending_external_jobs(64).await.unwrap();
    assert_eq!(sweep.len(), cases.len());
    assert_eq!(full.len(), cases.len());
    for mut job in full {
        assert!(!job.payload_json.is_empty());
        if job.operation == "verify_draft" {
            job.payload_json.clear();
        }
        assert!(sweep.contains(&job));
    }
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
            check_toast(&f).await;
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
    check_recovery(&f).await;
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
        .fetch_one(f.pool.pool())
        .await
        .unwrap();
    assert_eq!(runs, 4, "one audit run per original settlement");
    f.cleanup().await;
}
