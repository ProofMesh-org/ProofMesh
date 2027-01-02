use super::super::helpers::{
    decode_external_job, record_external_verification_run, settle_decomposition,
    SELECT_EXTERNAL_JOB_COLUMNS,
};
use super::{end_failed_proof, fetch_job_unlocked_opt, lock_job_node};
use crate::repo::nodes::execute_commit_verified_proof_in_tx;
use crate::{DataError, PgRepositories};
use pm_domain::{
    format_decomposition_job_result, format_verified_proof_job_result, CommitDecompositionRequest,
    ExternalVerificationJobRecord,
};
use sha2::{Digest, Sha256};
use sqlx::Acquire;

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn fetch_job_unlocked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<ExternalVerificationJobRecord, DataError> {
    fetch_job_unlocked_opt(tx, job_id)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("external verification job {job_id}")))
}

async fn update_pending_job(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
    expected_request_json: Option<&str>,
    result_json: &str,
    now: f64,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let update_sql = format!(
        "UPDATE external_verification_jobs
         SET status = 'DONE',
             pending = FALSE,
             payload_zst = NULL,
             result_json = $2,
             updated_at = $3
         WHERE job_id = $1 AND pending = TRUE
           AND ($4::text IS NULL OR verifier_request_json = $4)
         RETURNING {SELECT_EXTERNAL_JOB_COLUMNS}"
    );
    let row = sqlx::query(&update_sql)
        .bind(job_id)
        .bind(result_json)
        .bind(now)
        .bind(expected_request_json)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

/// Savepoint-fenced leaf-proof settlement following the strictly acyclic lock
/// order `nodes (asc) -> tasks -> external_verification_jobs`.
pub(in crate::repo::external_verifier) async fn commit_verified_proof_and_complete_job<'a>(
    repo: &PgRepositories,
    proof: impl Into<super::VerifiedProof<'a>>,
    job_id: &str,
    submission_id: &str,
    verifier_worker_id: Option<&str>,
    metrics: &pm_domain::VerificationMetrics,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    let super::VerifiedProof {
        request: commit_req,
        receipt,
    } = proof.into();
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    // Keep the node lock across rollback of a rejected proof. The conflict
    // result also updates the job and inserts an audit row.
    lock_job_node(&mut tx, job_id).await?;
    let job = fetch_job_unlocked(&mut tx, job_id).await?;
    if !job.pending {
        if let Some(receipt) = receipt {
            super::record_late_formal(&mut tx, &job, receipt).await?;
        }
        tx.commit().await?;
        return Ok(job);
    }
    crate::repo::formal_compute::verify_decision(&mut tx, &job, receipt, true, verifier_worker_id)
        .await?;
    let payload: serde_json::Value = serde_json::from_str(&job.payload_json)
        .map_err(|_| DataError::Decode("invalid proof payload".into()))?;
    let body_matches = match payload
        .get("proof_body")
        .and_then(serde_json::Value::as_str)
    {
        Some(stored_body) => stored_body == commit_req.proof_body,
        None => payload
            .get("proof_body_sha256")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|digest| digest == sha256_hex(commit_req.proof_body.as_bytes())),
    };
    let helpers_matches = match payload.get("helpers").and_then(serde_json::Value::as_str) {
        Some(stored_helpers) => stored_helpers == commit_req.helpers,
        None => match payload
            .get("helpers_sha256")
            .and_then(serde_json::Value::as_str)
        {
            Some(digest) => digest == sha256_hex(commit_req.helpers.as_bytes()),
            None => commit_req.helpers.is_empty(),
        },
    };
    if job.operation != "submit_proof"
        || !body_matches
        || !helpers_matches
        || payload
            .get("imports")
            .is_some_and(|v| v != &serde_json::json!(commit_req.imports))
        || job.verifier_target != "trusted"
        || job.verifier_request_id.starts_with("pending-")
        || job.verifier_request_id.trim().is_empty()
        || job.node_id != commit_req.node_id
        || job.node_version != commit_req.expected_version
        || job.lease_epoch != commit_req.lease_epoch
        || job.member_id != commit_req.member_key
        || job.agent_id != commit_req.agent_id
        || job.submission_id != submission_id
        || commit_req.submission_id.as_deref() != Some(submission_id)
        || commit_req.request_digest.as_deref() != Some(job.request_digest.as_str())
    {
        return Err(DataError::Conflict(
            "proof does not match acknowledged job".into(),
        ));
    }
    let mut sp = tx.begin().await?;
    // Count pool, savepoint and row-lock waits once. Keep the lease decision,
    // contribution session, job and audit on the same logical timestamp.
    let commit_res = execute_commit_verified_proof_in_tx(
        repo,
        commit_req,
        &mut sp,
        Some(job_id),
        || now + started.elapsed().as_secs_f64(),
        false,
    )
    .await;
    let req = Some(job.verifier_request_json.as_str());
    match commit_res {
        Ok((outcome, settled_at)) => {
            let result_json =
                format_verified_proof_job_result(Ok(&outcome), submission_id, verifier_worker_id);
            let result_json = metrics.attach_json(result_json);
            if let Some(settled) =
                update_pending_job(&mut sp, job_id, req, &result_json, settled_at).await?
            {
                repo.enqueue_points_claim(
                    &mut sp,
                    "PROOF_SOLVED",
                    &settled.node_id,
                    &settled.member_id,
                    settled_at,
                )
                .await?;
                record_external_verification_run(&mut sp, &settled, &result_json, settled_at)
                    .await?;
                sp.commit().await?;
                tx.commit().await?;
                return Ok(settled);
            }
            sp.rollback().await?;
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
        Err(DataError::InvalidInput(msg) | DataError::Conflict(msg)) => {
            sp.rollback().await?;
            lock_job_node(&mut tx, job_id).await?;
            let checked_at =
                crate::lease_clock::lease_now(&mut tx, now + started.elapsed().as_secs_f64())
                    .await?;
            let result_json =
                format_verified_proof_job_result(Err(&msg), submission_id, verifier_worker_id);
            let result_json = metrics.attach_json(result_json);
            if let Some(settled) =
                update_pending_job(&mut tx, job_id, req, &result_json, checked_at).await?
            {
                end_failed_proof(&mut tx, &settled, checked_at).await?;
                record_external_verification_run(&mut tx, &settled, &result_json, checked_at)
                    .await?;
                tx.commit().await?;
                return Ok(settled);
            }
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok(settled)
        }
        Err(err) => {
            let _ = sp.rollback().await;
            Err(err)
        }
    }
}

/// Savepoint-fenced decomposition settlement following the strictly acyclic
/// lock order `github_members -> member_quota -> prover_instances -> child ID keys (asc) -> nodes (asc) -> tasks -> external_verification_jobs`.
pub(in crate::repo::external_verifier) async fn commit_decomposition_and_complete_job(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
    job_id: &str,
    expected_request_json: &str,
    verifier_worker_id: Option<&str>,
    metrics: &pm_domain::VerificationMetrics,
    now: f64,
) -> Result<ExternalVerificationJobRecord, DataError> {
    commit_decomposition_and_complete_job_with_status(
        repo,
        commit_req,
        job_id,
        expected_request_json,
        verifier_worker_id,
        metrics,
        now,
    )
    .await
    .map(|(record, _)| record)
}

pub(in crate::repo::external_verifier) async fn commit_decomposition_and_complete_job_with_status(
    repo: &PgRepositories,
    commit_req: &CommitDecompositionRequest,
    job_id: &str,
    expected_request_json: &str,
    verifier_worker_id: Option<&str>,
    metrics: &pm_domain::VerificationMetrics,
    now: f64,
) -> Result<(ExternalVerificationJobRecord, bool), DataError> {
    let started = std::time::Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;
    let existing = fetch_job_unlocked(&mut tx, job_id).await?;
    if !existing.pending || existing.verifier_request_json != expected_request_json {
        tx.commit().await?;
        return Ok((existing, false));
    }

    let mut sp = tx.begin().await?;
    let commit_res = settle_decomposition(repo, commit_req, &existing, &mut sp, || {
        now + started.elapsed().as_secs_f64()
    })
    .await;
    match commit_res {
        Ok((outcome, settled_at)) => {
            let result_json = format_decomposition_job_result(Ok(&outcome), verifier_worker_id);
            let result_json = metrics.attach_json(result_json);
            if let Some(settled) = update_pending_job(
                &mut sp,
                job_id,
                Some(expected_request_json),
                &result_json,
                settled_at,
            )
            .await?
            {
                // The decomposition path handles its own points, including
                // deferred first proofs. Fully inlined jobs are leaf proofs.
                if outcome.status == "VERIFIED" {
                    repo.enqueue_points_claim(
                        &mut sp,
                        "PROOF_SOLVED",
                        &settled.node_id,
                        &settled.member_id,
                        settled_at,
                    )
                    .await?;
                }
                record_external_verification_run(&mut sp, &settled, &result_json, settled_at)
                    .await?;
                sp.commit().await?;
                tx.commit().await?;
                return Ok((settled, true));
            }
            sp.rollback().await?;
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok((settled, false))
        }
        Err(err) => {
            sp.rollback().await?;
            // Only business failures settle the job. In particular, propagate
            // 40P01 as Unavailable so a fresh transaction can retry the pending job.
            let msg = match err {
                DataError::InvalidInput(msg)
                | DataError::Conflict(msg)
                | DataError::NotFound(msg) => msg,
                other => return Err(other),
            };
            // Only after rollback: decomposition acquires member and instance
            // locks before its (ordered) node locks.
            lock_job_node(&mut tx, job_id).await?;
            let checked_at =
                crate::lease_clock::lease_now(&mut tx, now + started.elapsed().as_secs_f64())
                    .await?;
            let result_json = format_decomposition_job_result(Err(&msg), verifier_worker_id);
            let result_json = metrics.attach_json(result_json);
            if let Some(settled) = update_pending_job(
                &mut tx,
                job_id,
                Some(expected_request_json),
                &result_json,
                checked_at,
            )
            .await?
            {
                record_external_verification_run(&mut tx, &settled, &result_json, checked_at)
                    .await?;
                tx.commit().await?;
                return Ok((settled, false));
            }
            let settled = fetch_job_unlocked(&mut tx, job_id).await?;
            tx.commit().await?;
            Ok((settled, false))
        }
    }
}
