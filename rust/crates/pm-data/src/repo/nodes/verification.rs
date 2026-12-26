//! Verified leaf-proof commits (`pm-data::repo::nodes::verification`).
//!
//! Built-in Verifier queue tables (`verification_jobs`, `public_verification_jobs`)
//! were retired in migration 0026 (#985 / #1018). Enqueueing against the retired
//! built-in queue fails closed with [`DataError::Unavailable`], while trusted
//! proof commits remain intact under strict lease CAS fencing.

use super::{check_receipt_replay, insert_receipt, ReceiptKey, CLOSE_SESSION_ON_TERMINAL};
use crate::repo::external_verifier::check_task_fragment_budget_in_tx;
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::time::Instant;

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
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

pub(super) const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";

pub(super) async fn enqueue_verification_job(
    _repo: &PgRepositories,
    _req: &EnqueueVerificationJobRequest,
) -> Result<PublicVerificationJobRecord, DataError> {
    Err(DataError::Unavailable(
        "built-in verifier queue retired; dispatch verification via external ProofMesh-Verifier"
            .into(),
    ))
}

pub(super) async fn verification_job_owners(
    repo: &PgRepositories,
    ids: &[String],
) -> Result<Vec<VerificationJobOwner>, DataError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = repo.pool.begin_read_only().await?;
    let rows = sqlx::query(
        "SELECT job_id, authenticated_member, instance_session
         FROM external_verification_jobs
         WHERE job_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.into_iter()
        .map(|row| {
            Ok(VerificationJobOwner {
                job_id: row.try_get("job_id")?,
                authenticated_member: row.try_get("authenticated_member")?,
                instance_session: row.try_get("instance_session")?,
            })
        })
        .collect()
}

pub(super) async fn get_verification_job(
    repo: &PgRepositories,
    job_id: &str,
    _now: f64,
) -> Result<Option<PublicVerificationJobRecord>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let row = sqlx::query(
        "SELECT job_id, operation, status, pending, node_id, node_version, lease_epoch,
                submission_id, authenticated_member, instance_session, explicit_submission,
                result_json
         FROM external_verification_jobs
         WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.map(|row| {
        Ok(PublicVerificationJobRecord {
            job_id: row.try_get("job_id")?,
            operation: row.try_get("operation")?,
            status: row.try_get("status")?,
            pending: row.try_get("pending")?,
            node_id: row.try_get("node_id")?,
            node_version: row.try_get("node_version")?,
            lease_epoch: row.try_get("lease_epoch")?,
            submission_id: row.try_get("submission_id")?,
            authenticated_member: row.try_get("authenticated_member")?,
            instance_session: row.try_get("instance_session")?,
            explicit_submission: row.try_get("explicit_submission")?,
            result_json: row.try_get("result_json")?,
            exception_type: None,
        })
    })
    .transpose()
}

/// Recheck the authorized owner, instance and terminal result in the source query.
/// Ordinary status reads must never fetch the private payload.
pub(super) async fn get_refutation_source(
    repo: &PgRepositories,
    job: &PublicVerificationJobRecord,
) -> Result<Option<String>, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    let source = sqlx::query_scalar::<_, Option<String>>(
        "SELECT payload_json::json ->> 'lean_source' FROM external_verification_jobs
         WHERE job_id = $1 AND operation = 'verify_refutation' AND status = 'DONE' AND NOT pending
           AND authenticated_member IS NOT DISTINCT FROM $2
           AND instance_session IS NOT DISTINCT FROM $3 AND result_json = $4",
    )
    .bind(&job.job_id)
    .bind(&job.authenticated_member)
    .bind(&job.instance_session)
    .bind(&job.result_json)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(source.flatten())
}

/// Read-only submission status snapshot for `#870` (`get_verification_job` by
/// `submission_id`). Queries `external_verification_jobs` and immutable
/// `submission_receipts` by the exact six-field receipt key inside one
/// `begin_read_only` transaction. Never polls, touches `updated_at`, or settles.
pub(super) async fn lookup_submission_status(
    repo: &PgRepositories,
    key: &SubmissionReceiptKey,
) -> Result<SubmissionStatusSnapshot, DataError> {
    let mut tx = repo.pool.begin_read_only().await?;
    // Read the receipt first: a job+receipt pair commits in one transaction, so
    // reading the job row afterwards never misses a job whose receipt is visible.
    let receipt_row = sqlx::query(
        "SELECT result_json
         FROM submission_receipts
         WHERE operation = $1 AND member_id = $2 AND agent_id = $3
           AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6",
    )
    .bind(&key.operation)
    .bind(&key.member_id)
    .bind(&key.agent_id)
    .bind(&key.node_id)
    .bind(key.lease_epoch)
    .bind(&key.submission_id)
    .fetch_optional(&mut *tx)
    .await?;
    let receipt_result_json: Option<String> = match receipt_row {
        Some(row) => Some(row.try_get("result_json")?),
        None => None,
    };

    let job_row = sqlx::query(
        "SELECT job_id, operation, status, pending, node_id, node_version, lease_epoch,
                submission_id, authenticated_member, instance_session, explicit_submission,
                result_json, verifier_request_id
         FROM external_verification_jobs
         WHERE operation = $1 AND member_id = $2 AND agent_id = $3
           AND node_id = $4 AND lease_epoch = $5 AND submission_id = $6",
    )
    .bind(&key.operation)
    .bind(&key.member_id)
    .bind(&key.agent_id)
    .bind(&key.node_id)
    .bind(key.lease_epoch)
    .bind(&key.submission_id)
    .fetch_optional(&mut *tx)
    .await?;
    let job = job_row
        .map(|row| -> Result<SubmissionExternalJobSnapshot, DataError> {
            Ok(SubmissionExternalJobSnapshot {
                job_id: row.try_get("job_id")?,
                operation: row.try_get("operation")?,
                status: row.try_get("status")?,
                pending: row.try_get("pending")?,
                node_id: row.try_get("node_id")?,
                node_version: row.try_get("node_version")?,
                lease_epoch: row.try_get("lease_epoch")?,
                submission_id: row.try_get("submission_id")?,
                authenticated_member: row.try_get("authenticated_member")?,
                instance_session: row.try_get("instance_session")?,
                explicit_submission: row.try_get("explicit_submission")?,
                result_json: row.try_get("result_json")?,
                verifier_request_id: row.try_get("verifier_request_id")?,
            })
        })
        .transpose()?;

    tx.commit().await?;
    Ok(SubmissionStatusSnapshot {
        job,
        receipt_result_json,
    })
}

pub(super) async fn commit_verified_proof(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let tx = repo.pool.begin_read_write().await?;
    commit_in_transaction(repo, req, tx).await
}

pub(super) async fn commit_in_transaction(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let outcome = execute_commit_verified_proof_in_tx(repo, req, &mut tx, || req.now).await?;
    tx.commit().await?;
    Ok(outcome)
}

/// Executes the leaf-proof commit inside the caller's open PostgreSQL
/// transaction (or savepoint) without committing the outer transaction.
/// Global lock order: `github_members -> member_quota -> nodes (asc) -> tasks -> external_verification_jobs`.
/// Callers settling `external_verification_jobs` must update it AFTER acquiring
/// `nodes` -> `tasks` here (via savepoint-fenced settlement).
pub(crate) async fn execute_commit_verified_proof_in_tx(
    repo: &PgRepositories,
    req: &CommitVerifiedProofRequest,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    settlement_time: impl FnOnce() -> f64,
) -> Result<CommitVerifiedProofOutcome, DataError> {
    let started = Instant::now();
    let row = sqlx::query(
        "SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at, statement
         FROM nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(&req.node_id)
    .fetch_optional(&mut **tx)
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
    let statement: String = row.try_get("statement")?;

    let cached = if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: "submit_proof",
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.node_id,
            lease_epoch: req.lease_epoch,
            submission_id: sub_id,
        };
        check_receipt_replay(tx, &receipt_key, digest).await
    } else {
        Ok(None)
    };
    let now = settlement_time();
    if let Some(cached_json) = cached? {
        let mut replayed: CommitVerifiedProofOutcome = serde_json::from_str(&cached_json)
            .map_err(|e| DataError::Decode(format!("corrupt proof receipt: {e}")))?;
        replayed.replayed = true;
        return Ok(replayed);
    }

    if status != "LEASED"
        || claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !lease_expires_at.is_some_and(|exp| exp > now)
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
        .execute(&mut **tx)
        .await?;
    if updated.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "concurrent node mutation during commit_verified_proof".into(),
        ));
    }

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    sqlx::query(CLOSE_SESSION_ON_TERMINAL)
        .bind("VERIFIED")
        .bind(now)
        .bind(req.input_tokens.max(0))
        .bind(req.output_tokens.max(0))
        .bind(total_tokens)
        .bind(&req.node_id)
        .bind(current_epoch)
        .execute(&mut **tx)
        .await?;

    // Global lock order `nodes -> tasks`: serialize task-level terminal readiness checks
    // on the single `tasks` row so concurrent completion of the final leaves always sees
    // a fresh READ COMMITTED snapshot and bumps `merge_version` exactly once.
    let current_merge_version: i32 =
        sqlx::query_scalar("SELECT merge_version FROM tasks WHERE task_id = $1 FOR UPDATE")
            .bind(&task_id)
            .fetch_one(&mut **tx)
            .await?;

    check_task_fragment_budget_in_tx(
        tx,
        &task_id,
        std::slice::from_ref(&req.node_id),
        statement.len(),
        req.proof_body.len(),
        req.helpers.len(),
    )
    .await?;

    // Supersede any pending replan proposals targeting the now-VERIFIED node
    // (`nodes -> tasks -> replan_proposals` lock order).
    sqlx::query(
        "UPDATE replan_proposals
         SET status = 'SUPERSEDED'
         WHERE target_node_id = $1 AND status = 'PENDING'",
    )
    .bind(&req.node_id)
    .execute(&mut **tx)
    .await?;

    let non_terminal_exists: bool = sqlx::query_scalar(HAS_NON_TERMINAL_TASK_NODE)
        .bind(&task_id)
        .fetch_one(&mut **tx)
        .await?;
    let task_ready_for_merge = !non_terminal_exists;
    let merge_version: i32 = if task_ready_for_merge {
        sqlx::query_scalar(
            "UPDATE tasks SET merge_version = merge_version + 1
             WHERE task_id = $1 RETURNING merge_version",
        )
        .bind(&task_id)
        .fetch_one(&mut **tx)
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
        insert_receipt(tx, &receipt_key, digest, &encoded).await?;
    }

    emit_notify(
        tx,
        &repo.notify_channel,
        &format!("node_verified:{}", req.node_id),
    )
    .await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.commit_proof.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(outcome.task_id.as_str()))
            .node_id(Some(outcome.node_id.as_str()))
            .lease_epoch(Some(outcome.lease_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some("LEASED"), Some("VERIFIED"))
            .detail_kv("merge_version", json!(outcome.merge_version))
            .detail_kv("task_ready_for_merge", json!(outcome.task_ready_for_merge))
            .detail_kv("replayed", json!(false));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(outcome)
}
