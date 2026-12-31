//! Execution follow-up is independent of user settlement and billing.
use super::super::helpers::RECONCILIATION_COLUMNS;
use super::{decode_external_job, fetch_job_unlocked_opt, lock_job_node};
use crate::{DataError, ExternalVerifierFollowup, PgRepositories};
use pm_domain::ExternalVerificationJobRecord;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};

pub(super) fn tracked(job: &ExternalVerificationJobRecord) -> bool {
    job.payload_meta
        .as_ref()
        .is_some_and(|m| m["router_notifications"] == true)
}

pub(super) async fn refund(
    db: &mut PgConnection,
    job: &ExternalVerificationJobRecord,
) -> Result<bool, DataError> {
    let update = sqlx::query(
        "UPDATE nodes SET verify_attempts_used = verify_attempts_used - 1
         WHERE node_id = $1 AND lease_epoch = $2 AND verify_attempts_used > 0",
    )
    .bind(&job.node_id)
    .bind(job.lease_epoch)
    .execute(db)
    .await?;
    Ok(update.rows_affected() == 1)
}

/// Sample time and recheck counters only after locking in settlement order.
/// An intervening ACK changes the request id. A positive probe clears the streak.
pub(in crate::repo::external_verifier) async fn unconfirmed_draft(
    repo: &PgRepositories,
    job: &ExternalVerificationJobRecord,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    lock_job_node(&mut tx, &job.job_id).await?;
    let counters: Option<(i32, Option<f64>)> = sqlx::query_as(
        "SELECT unconfirmed_probes, unconfirmed_since FROM external_verification_jobs
         WHERE job_id = $1 AND pending AND operation = 'verify_draft' AND verifier_target = 'draft'
           AND verifier_request_id = $2 AND verifier_request_json = $3
           AND payload_meta->'router_notifications' = 'true'::jsonb FOR UPDATE",
    )
    .bind(&job.job_id)
    .bind(&job.verifier_request_id)
    .bind(&job.verifier_request_json)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((probes, since)) = counters else {
        let existing = fetch_job_unlocked_opt(&mut tx, &job.job_id).await?;
        tx.commit().await?;
        return Ok(existing);
    };
    let checked = crate::lease_clock::lease_now(&mut tx, now).await?;
    let retire = probes >= 2 && since.is_some_and(|t| t <= checked - 3600.);
    let sql = format!(
        "UPDATE external_verification_jobs SET
             updated_at = GREATEST(updated_at, $2),
             unconfirmed_since = COALESCE(unconfirmed_since, $2),
             unconfirmed_probes = LEAST(unconfirmed_probes + 1, 3),
             pending = NOT $3,
             status = CASE WHEN $3 THEN 'DONE' ELSE status END,
             payload_zst = CASE WHEN $3 THEN NULL ELSE payload_zst END
         WHERE job_id = $1 AND pending RETURNING {RECONCILIATION_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(&job.job_id)
        .bind(checked)
        .bind(retire)
        .fetch_one(&mut *tx)
        .await?;
    let mut current = decode_external_job(&row)?;
    if retire {
        let refunded = refund(&mut tx, &current).await?;
        let result = json!({
            "ok": false, "verified": false, "trusted": false, "draft_only": true,
            "compiler_checked": false, "execution_class": "ENV_FAULT",
            "error_code": "DRAFT_EXECUTION_UNCONFIRMED", "execution_confirmed": false,
            "retryable": false, "verify_attempt_refunded": refunded,
            "error": "Draft execution could not be confirmed. No automatic resubmission."
        })
        .to_string();
        sqlx::query("UPDATE external_verification_jobs SET result_json = $2 WHERE job_id = $1")
            .bind(&current.job_id)
            .bind(&result)
            .execute(&mut *tx)
            .await?;
        current.result_json = Some(result);
        enqueue(&mut tx, &current, None, refunded, checked).await?;
    }
    tx.commit().await?;
    Ok(Some(current))
}

/// Only a validated terminal response has a status. Local faults and timeouts
/// instead leave a probe, which never frees the original execution slot.
pub(super) async fn enqueue(
    db: &mut PgConnection,
    job: &ExternalVerificationJobRecord,
    result: Option<&str>,
    refunded: bool,
    now: f64,
) -> Result<(), DataError> {
    if !tracked(job) {
        return Ok(());
    }
    let terminal = result.and_then(terminal_summary);
    let (status, digest) = terminal.unzip();
    sqlx::query(
        "INSERT INTO external_verifier_followup
          (job_id, request_json, operation, refunded, late, status, received_at, result_sha256, next_attempt_at, acknowledged)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(&job.job_id).bind(&job.verifier_request_json).bind(&job.operation)
    .bind(refunded).bind(status.is_none()).bind(status).bind(status.map(|_| now))
    .bind(digest).bind(now)
    .bind(!job.verifier_request_id.starts_with("pending-"))
    .execute(db).await?;
    Ok(())
}

pub(super) fn terminal_summary(raw: &str) -> Option<(&'static str, String)> {
    let result: Value = serde_json::from_str(raw).ok()?;
    let status = match result["outcome"].as_str()? {
        "passed" => "passed",
        "failed" => "failed",
        "infra_fault" | "not_run" | "exhausted" => "error",
        _ => return None,
    };
    Some((status, format!("{:x}", Sha256::digest(raw.as_bytes()))))
}

/// First valid observation wins. Late proofs are audit-only, with no authority
/// to modify leases, proof rewards, business outcomes or router counters.
pub(in crate::repo::external_verifier) async fn record_late(
    db: &mut PgConnection,
    job_id: &str,
    request_json: &str,
    status: &str,
    digest: &str,
    now: f64,
) -> Result<(), DataError> {
    sqlx::query(
        "UPDATE external_verifier_followup
         SET status = $3, result_sha256 = $4, received_at = $5, attempts = 0,
             next_attempt_at = CASE WHEN operation = 'verify_draft' AND $3 <> 'unsent' THEN $5 ELSE NULL END
         WHERE job_id = $1 AND request_json = $2 AND late AND status IS NULL",
    )
    .bind(job_id)
    .bind(request_json)
    .bind(status)
    .bind(digest)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Reserve before any HTTP operation. A crash or failed reply leaves the same
/// request due again, with bounded exponential backoff and an independent
/// batch for sending receipts so lost jobs cannot starve completed ones.
pub(in crate::repo::external_verifier) async fn claim(
    repo: &PgRepositories,
    notifications: bool,
    now: f64,
) -> Result<Vec<ExternalVerifierFollowup>, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;
    let checked = crate::lease_clock::lease_now(&mut tx, now).await?;
    let rows = sqlx::query(
        "WITH due AS (
            SELECT job_id FROM external_verifier_followup
            WHERE (status IS NOT NULL) = $1 AND next_attempt_at <= $2
            ORDER BY next_attempt_at, job_id LIMIT $3 FOR UPDATE SKIP LOCKED
         )
         UPDATE external_verifier_followup f
         SET attempts = LEAST(f.attempts + 1, 12),
             next_attempt_at = $2 + LEAST(3600.0, 10.0 * power(2.0, f.attempts))
         FROM due WHERE f.job_id = due.job_id
         RETURNING f.job_id, f.request_json, f.operation, f.acknowledged, f.refunded, f.late, f.status",
    )
    .bind(notifications)
    .bind(checked)
    .bind(if notifications { 16_i64 } else { 4 })
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter()
        .map(|row| {
            Ok(ExternalVerifierFollowup {
                job_id: row.try_get("job_id")?,
                request_json: row.try_get("request_json")?,
                operation: row.try_get("operation")?,
                acknowledged: row.try_get("acknowledged")?,
                refunded: row.try_get("refunded")?,
                late: row.try_get("late")?,
                status: row.try_get("status")?,
            })
        })
        .collect()
}
