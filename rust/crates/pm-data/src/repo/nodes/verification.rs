//! Durable async verification job queueing and verified leaf-proof commits
//! (`pm-data::repo::nodes::verification`).
//!
//! Uses PostgreSQL `gen_random_uuid()` for cryptographically random 32-hex
//! `vj_*` / `sub_*` identifiers and follows the repository-wide `nodes -> tasks`
//! lock ordering when serializing terminal `tasks.merge_version` increments.

use super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, insert_receipt, ReceiptKey,
    CLOSE_SESSION_ON_TERMINAL, TOUCH_SESSION_ACTIVITY,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use sqlx::{postgres::PgRow, Row};

fn decode_public_verification_job(row: &PgRow) -> Result<PublicVerificationJobRecord, DataError> {
    let explicit: i32 = row.try_get("explicit_submission")?;
    let result_json: Option<String> = row.try_get("result_json")?;
    Ok(PublicVerificationJobRecord {
        job_id: row.try_get("job_id")?,
        operation: row.try_get("operation")?,
        status: row.try_get("status")?,
        pending: result_json.is_none(),
        node_id: row.try_get("node_id")?,
        node_version: row.try_get("node_version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        submission_id: row.try_get("submission_id")?,
        authenticated_member: row.try_get("authenticated_member")?,
        instance_session: row.try_get("instance_session")?,
        explicit_submission: explicit != 0,
        result_json,
        exception_type: row.try_get("exception_type")?,
    })
}

pub(super) async fn enqueue_verification_job(
    repo: &PgRepositories,
    req: &EnqueueVerificationJobRequest,
) -> Result<PublicVerificationJobRecord, DataError> {
    if !matches!(req.operation.as_str(), "verify_draft" | "submit_proof") {
        return Err(DataError::Conflict(
            "operation must be verify_draft or submit_proof".into(),
        ));
    }

    let mut tx = repo.pool.begin_read_write().await?;
    let policy = current_schedule_policy(&mut tx, req.now).await?;

    let node_row = sqlx::query(LOCK_NODE_FOR_VERIFY)
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(node_row) = node_row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = node_row.try_get("task_id")?;
    let status: String = node_row.try_get("status")?;
    let version: i32 = node_row.try_get("version")?;
    let current_epoch: i32 = node_row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = node_row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = node_row.try_get("lease_expires_at")?;
    let max_verify_attempts: Option<i32> = node_row.try_get("max_verify_attempts")?;
    let verify_attempts_used: i32 = node_row.try_get("verify_attempts_used")?;

    let effective_epoch = req.lease_epoch.unwrap_or(current_epoch);
    let submission_id = match &req.submission_id {
        Some(explicit_id) => explicit_id.clone(),
        None => {
            sqlx::query_scalar("SELECT 'sub_' || replace(gen_random_uuid()::text, '-', '')")
                .fetch_one(&mut *tx)
                .await?
        }
    };

    // 1. Check existing public_verification_jobs row by composite idempotency key.
    let existing = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_KEY)
        .bind(&req.operation)
        .bind(&req.member_id)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(effective_epoch)
        .bind(&submission_id)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(row) = existing {
        let stored_digest: String = row.try_get("request_digest")?;
        if stored_digest != req.request_digest {
            return Err(DataError::Conflict(
                "SUBMISSION_CONFLICT: submission_id already used with different arguments".into(),
            ));
        }
        let record = decode_public_verification_job(&row)?;
        tx.commit().await?;
        return Ok(record);
    }

    // 2. Check durable submission_receipts BEFORE lease check so post-release retries replay.
    let receipt_key = ReceiptKey {
        operation: &req.operation,
        member_id: &req.member_id,
        agent_id: &req.agent_id,
        node_id: &req.node_id,
        lease_epoch: effective_epoch,
        submission_id: &submission_id,
    };
    if let Some(cached_json) =
        check_receipt_replay(&mut tx, &receipt_key, &req.request_digest).await?
    {
        let ok = serde_json::from_str::<serde_json::Value>(&cached_json)
            .ok()
            .and_then(|v| v.get("ok").and_then(serde_json::Value::as_bool))
            .unwrap_or(false);
        let job_status = if ok { "DONE" } else { "FAILED" };
        let inserted = sqlx::query(INSERT_PUBLIC_VERIFICATION_JOB)
            .bind(&req.operation)
            .bind(&req.member_id)
            .bind(&req.authenticated_member)
            .bind(&req.instance_session)
            .bind(&req.agent_id)
            .bind(&req.node_id)
            .bind(version)
            .bind(effective_epoch)
            .bind(&submission_id)
            .bind(&req.request_digest)
            .bind(Option::<&str>::None)
            .bind(i32::from(req.explicit_submission))
            .bind(job_status)
            .bind(Some(cached_json.as_str()))
            .fetch_one(&mut *tx)
            .await?;
        let record = decode_public_verification_job(&inserted)?;
        tx.commit().await?;
        return Ok(record);
    }

    // 3. Enforce strict active lease CAS fencing.
    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || effective_epoch != current_epoch
    {
        return Err(DataError::Conflict(
            "active lease required for verification submission".into(),
        ));
    }

    let is_draft = req.operation == "verify_draft";
    if is_draft && max_verify_attempts.is_some_and(|max| verify_attempts_used >= max) {
        return Err(DataError::Conflict(
            "verify attempt budget exhausted; call save_checkpoint(release=true) or \
             report_failure"
                .into(),
        ));
    }

    let renewed_until = capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds.max(1.0));
    sqlx::query(TOUCH_NODE_FOR_VERIFY)
        .bind(renewed_until)
        .bind(i32::from(is_draft))
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(version)
        .execute(&mut *tx)
        .await?;

    sqlx::query(TOUCH_SESSION_ACTIVITY)
        .bind(req.now)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut *tx)
        .await?;

    sqlx::query(UPSERT_SUBMISSION_ATTEMPT_QUEUED)
        .bind(&req.operation)
        .bind(&req.member_id)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(&submission_id)
        .bind(&req.request_digest)
        .bind(req.now)
        .bind(i32::from(is_draft))
        .execute(&mut *tx)
        .await?;

    let inserted = sqlx::query(INSERT_PUBLIC_VERIFICATION_JOB)
        .bind(&req.operation)
        .bind(&req.member_id)
        .bind(&req.authenticated_member)
        .bind(&req.instance_session)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(version)
        .bind(current_epoch)
        .bind(&submission_id)
        .bind(&req.request_digest)
        .bind(Some(req.request_json.as_str()))
        .bind(i32::from(req.explicit_submission))
        .bind("QUEUED")
        .bind(Option::<&str>::None)
        .fetch_one(&mut *tx)
        .await?;

    let record = decode_public_verification_job(&inserted)?;
    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("public_verification_queued:{}", record.job_id),
    )
    .await?;
    tx.commit().await?;
    Ok(record)
}

pub(super) async fn get_verification_job(
    repo: &PgRepositories,
    job_id: &str,
) -> Result<Option<PublicVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(SELECT_PUBLIC_VERIFICATION_JOB_BY_ID)
        .bind(job_id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.as_ref().map(decode_public_verification_job).transpose()
}

pub(super) async fn commit_verified_proof(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let mut tx = repo.pool.begin_read_write().await?;

    let row = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DataError::NotFound(format!("node {}", req.node_id)));
    };

    let task_id: String = row.try_get("task_id")?;
    let status: String = row.try_get("status")?;
    let version: i32 = row.try_get("version")?;
    let current_epoch: i32 = row.try_get("lease_epoch")?;
    let claimed_by: Option<String> = row.try_get("claimed_by")?;
    let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "submit_proof",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch,
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: CommitVerifiedProofOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt proof receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(replayed);
        }
    }

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > req.now)
        || current_epoch != req.lease_epoch
        || version != req.expected_version
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for submit_proof".into(),
        ));
    }

    let imports_json = serde_json::to_string(&req.imports)
        .map_err(|e| DataError::Decode(format!("encode imports: {e}")))?;
    let updated = sqlx::query(COMMIT_VERIFIED_LEAF_NODE)
        .bind(&imports_json)
        .bind(&req.proof_body)
        .bind(&req.helpers)
        .bind(&req.agent_id)
        .bind(&req.node_id)
        .bind(current_epoch)
        .bind(version)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "concurrent node mutation during commit_verified_proof".into(),
        ));
    }

    let total_tokens = req
        .input_tokens
        .max(0)
        .saturating_add(req.output_tokens.max(0));
    sqlx::query(CLOSE_SESSION_ON_TERMINAL)
        .bind("VERIFIED")
        .bind(req.now)
        .bind(req.input_tokens.max(0))
        .bind(req.output_tokens.max(0))
        .bind(total_tokens)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut *tx)
        .await?;

    // Global lock order `nodes -> tasks`: serialize task-level terminal readiness checks
    // on the single `tasks` row so concurrent completion of the final leaves always sees
    // a fresh READ COMMITTED snapshot and bumps `merge_version` exactly once.
    let current_merge_version: i32 =
        sqlx::query_scalar("SELECT merge_version FROM tasks WHERE task_id = $1 FOR UPDATE")
            .bind(&task_id)
            .fetch_one(&mut *tx)
            .await?;

    let non_terminal_exists: bool = sqlx::query_scalar(HAS_NON_TERMINAL_TASK_NODE)
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await?;
    let task_ready_for_merge = !non_terminal_exists;
    let merge_version: i32 = if task_ready_for_merge {
        sqlx::query_scalar(
            "UPDATE tasks SET merge_version = merge_version + 1
             WHERE task_id = $1 RETURNING merge_version",
        )
        .bind(&task_id)
        .fetch_one(&mut *tx)
        .await?
    } else {
        current_merge_version
    };

    let outcome = CommitVerifiedProofOutcome {
        node_id: req.node_id.clone(),
        task_id,
        version,
        lease_epoch: current_epoch,
        status: "VERIFIED".into(),
        task_ready_for_merge,
        merge_version,
        replayed: false,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode proof receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: "submit_proof",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: current_epoch,
            submission_id: sub_id,
        };
        insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
    }

    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("node_verified:{}", req.node_id),
    )
    .await?;
    tx.commit().await?;
    Ok(outcome)
}

const LOCK_NODE_FOR_VERIFY: &str = "
SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at,
       max_verify_attempts, verify_attempts_used
FROM nodes
WHERE node_id = $1
FOR UPDATE";

const SELECT_PUBLIC_VERIFICATION_JOB_BY_KEY: &str = "
SELECT job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
       authenticated_member, instance_session, explicit_submission, result_json,
       exception_type, request_digest
FROM public_verification_jobs
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6";

const SELECT_PUBLIC_VERIFICATION_JOB_BY_ID: &str = "
SELECT job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
       authenticated_member, instance_session, explicit_submission, result_json,
       exception_type
FROM public_verification_jobs
WHERE job_id = $1";

const INSERT_PUBLIC_VERIFICATION_JOB: &str = "
INSERT INTO public_verification_jobs(
    job_id, operation, member_id, authenticated_member, instance_session, agent_id,
    node_id, node_version, lease_epoch, submission_id, request_digest, request_json,
    explicit_submission, status, result_json
) VALUES (
    'vj_' || replace(gen_random_uuid()::text, '-', ''),
    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14
)
RETURNING job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
          authenticated_member, instance_session, explicit_submission, result_json,
          exception_type";

const TOUCH_NODE_FOR_VERIFY: &str = "
UPDATE nodes
SET initial_activity_deadline_at = NULL,
    lease_expires_at = $1,
    verify_attempts_used = verify_attempts_used + $2
WHERE node_id = $3 AND lease_epoch = $4 AND version = $5";

const UPSERT_SUBMISSION_ATTEMPT_QUEUED: &str = "
INSERT INTO submission_attempts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, state, error, created_at, updated_at, draft_reserved
) VALUES ($1, $2, $3, $4, $5, $6, $7, 'QUEUED', '', $8, $8, $9)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO UPDATE SET
    state = 'QUEUED',
    error = '',
    updated_at = EXCLUDED.updated_at";

const COMMIT_VERIFIED_LEAF_NODE: &str = "
UPDATE nodes
SET status = 'VERIFIED',
    imports = $1,
    verified_body = $2,
    verified_helpers = $3,
    glue_proof = NULL,
    glue_helpers = '',
    claimed_by = NULL,
    lease_expires_at = NULL,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";
