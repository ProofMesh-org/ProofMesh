//! Acyclic savepoint-fenced settlement for `external_verification_jobs`
//! (`BLIND-J5-07`, `C-062`).
//!
//! Global lock order:
//! `github_members -> member_quota -> prover_instances -> child ID keys (asc) -> nodes (asc) -> tasks -> external_verification_jobs`.

mod commit;
mod completion;
pub(super) mod followup;
mod refutation;

pub(super) use commit::{
    commit_decomposition_and_complete_job, commit_decomposition_and_complete_job_with_status,
    commit_verified_proof_and_complete_job,
};
pub(super) use completion::{
    abort_reserved_external_job, complete_external_job, expire_missing_replan_job,
    reconcile_unconfirmed_proof,
};
pub(super) use refutation::complete_refutation_job;

use super::helpers::{decode_external_job, SELECT_EXTERNAL_JOB_COLUMNS};
use crate::DataError;
use pm_domain::ExternalVerificationJobRecord;

/// Evidence travelling with a proof, separate from execution metadata.
/// A plain request carries no decision and cannot settle a marked job.
pub(super) struct VerifiedProof<'a> {
    pub(super) request: &'a pm_domain::CommitVerifiedProofRequest,
    pub(super) receipt: Option<&'a serde_json::Value>,
}

impl<'a> From<&'a pm_domain::CommitVerifiedProofRequest> for VerifiedProof<'a> {
    fn from(request: &'a pm_domain::CommitVerifiedProofRequest) -> Self {
        Self {
            request,
            receipt: None,
        }
    }
}

// A valid receipt can lose the settlement race to lease retirement. Only the
// exact durable winner can supply its late audit, never a second business result.
async fn record_late_formal(
    tx: &mut sqlx::PgConnection,
    job: &ExternalVerificationJobRecord,
    receipt: &serde_json::Value,
) -> Result<(), DataError> {
    crate::repo::formal_compute::verify_late(tx, job, receipt).await?;
    if followup::tracked(job) {
        if let Some((status, digest)) = followup::terminal_summary(&receipt.to_string()) {
            let now = crate::lease_clock::primary_now(tx).await?;
            followup::record_late(
                tx,
                &job.job_id,
                &job.verifier_request_json,
                status,
                &digest,
                now,
            )
            .await?;
        }
    }
    Ok(())
}

pub(super) async fn fetch_job_unlocked_opt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
    let sql = format!(
        "SELECT {SELECT_EXTERNAL_JOB_COLUMNS}
         FROM external_verification_jobs
         WHERE job_id = $1"
    );
    let row = sqlx::query(&sql)
        .bind(job_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(decode_external_job).transpose()
}

/// The audit INSERT takes KEY SHARE on nodes through its foreign key. Acquire
/// the parent first, even without a draft refund, so it cannot wait on a
/// transaction that already holds the node and is about to update the job.
async fn lock_job_node(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: &str,
) -> Result<(), DataError> {
    // Only a formal proof can publish (or discard) a first-proof family.
    // Discover the ID via MVCC; never take the job lock ahead of graph locks.
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT node_id,operation FROM external_verification_jobs WHERE job_id=$1 AND pending",
    )
    .bind(job_id)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some((id, operation)) = row {
        if operation == "submit_proof" {
            crate::repo::first_proof_settle::lock_family(tx, &id, false).await?;
        }
        sqlx::query("SELECT 1 FROM nodes WHERE node_id=$1 FOR UPDATE")
            .bind(&id)
            .fetch_optional(&mut **tx)
            .await?;
    }
    Ok(())
}

// Called only by the winner of the pending -> DONE transition, with the
// node already locked. A replan may have detached this particular job.
async fn end_failed_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &ExternalVerificationJobRecord,
    now: f64,
) -> Result<(), DataError> {
    if job.operation != "submit_proof" {
        return Ok(());
    }
    let result = job
        .result_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .unwrap_or_default();
    let class = result["execution_class"].as_str();
    let rejected = class == Some("PROOF_REJECTED");
    // The bridge also maps invalid_input to ENV_FAULT. Neither bad input
    // nor RESOURCE_LIMIT (e.g. Lean OOM) warrants an immediate retry.
    let waive_cooldown = matches!(class, Some("ENV_FAULT" | "TRANSPORT"))
        && result["failure_class"] != "invalid_input"
        && result["error_code"] != "INVALID_INPUT";
    sqlx::query(
        "WITH reopened AS (
            UPDATE nodes SET status = 'OPEN', settlement_mode = NULL, verifying_job_id = NULL, lease_started_at = NULL,
                claimed_by = NULL, lease_expires_at = NULL, lease_released_at = $9,
                initial_activity_deadline_at = NULL, session_deadline_at = NULL,
                max_verify_attempts = NULL, token_budget = NULL, verify_attempts_used = 0
            WHERE node_id = $2 AND verifying_job_id = $3 AND version = $4
              AND lease_epoch = $5 AND claimed_by = $6 AND status = 'VERIFYING'
            RETURNING node_id, lease_epoch
         )
         UPDATE contribution_sessions s
         SET outcome = $7, ended_at = $1,
             active_seconds = GREATEST(0.0, last_activity_at - started_at)
         FROM reopened r WHERE s.node_id = r.node_id AND s.lease_epoch = r.lease_epoch
             AND s.outcome = 'ACTIVE' AND s.agent_id = $6 AND s.member_key = $8",
    )
    .bind(now)
    .bind(&job.node_id)
    .bind(&job.job_id)
    .bind(job.node_version)
    .bind(job.lease_epoch)
    .bind(&job.agent_id)
    .bind(if rejected { "FAILED" } else { "RELEASED" })
    .bind(&job.member_id)
    .bind((!waive_cooldown).then_some(now))
    .execute(&mut **tx)
    .await?;
    crate::repo::first_proof_settle::rollback(tx, &job.node_id, now).await?;
    Ok(())
}
