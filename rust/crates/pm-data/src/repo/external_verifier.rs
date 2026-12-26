//! PostgreSQL repository for external `ProofMesh-Verifier` dispatches (`migration 0028`, #985).

mod deliveries;
mod helpers;
mod mcp_jobs;
mod settle;

pub(super) use helpers::load_decomposition_context_in_tx;

use super::PgRepositories;
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DecompositionVerificationContext,
    DeliveryVerificationCandidate, ExternalVerificationJobRecord, ImplicitSubmission,
    LeafVerificationContext, RefutationScope, ReplanPreflightRequest, ReserveExternalJobOutcome,
};
use serde_json::Value;
use sqlx::PgConnection;

pub(super) const MAX_TASK_FRAGMENT_BYTES: usize = 2 * 1024 * 1024;

pub(super) async fn task_other_fragment_bytes_in_tx(
    tx: &mut PgConnection,
    task_id: &str,
    exclude_node_ids: &[String],
) -> Result<usize, DataError> {
    let bytes: i64 = sqlx::query_scalar(
        "SELECT (
             octet_length(t.shared_prelude)::bigint
             + octet_length(t.frozen_statement)::bigint
             + COALESCE((
                 SELECT SUM(
                     octet_length(n.statement)::bigint
                     + COALESCE(octet_length(CASE WHEN n.status = 'VERIFIED' THEN n.verified_body ELSE n.glue_proof END), 0)
                     + octet_length(CASE WHEN n.status = 'VERIFIED' THEN n.verified_helpers ELSE n.glue_helpers END)
                 )
                 FROM nodes n
                 WHERE n.task_id = t.task_id
                   AND n.status IN ('VERIFIED', 'DECOMPOSED')
                   AND NOT (n.node_id = ANY($2))
             ), 0)
         )::bigint
         FROM tasks t
         WHERE t.task_id = $1",
    )
    .bind(task_id)
    .bind(exclude_node_ids)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(0);
    Ok(bytes.max(0) as usize)
}

pub(super) async fn check_task_fragment_budget_in_tx(
    tx: &mut PgConnection,
    task_id: &str,
    exclude_node_ids: &[String],
    statement_bytes: usize,
    proof_body_bytes: usize,
    helpers_bytes: usize,
) -> Result<(), DataError> {
    let other_bytes = task_other_fragment_bytes_in_tx(tx, task_id, exclude_node_ids).await?;
    let submission_bytes = proof_body_bytes.saturating_add(helpers_bytes);
    let projected = other_bytes
        .saturating_add(statement_bytes)
        .saturating_add(submission_bytes);
    if projected > MAX_TASK_FRAGMENT_BYTES {
        return Err(DataError::InvalidInput(format!(
            "submission would push task {task_id} assembled proof size to ~{projected} bytes (existing other fragments: {other_bytes} bytes, submission: {submission_bytes} bytes), exceeding the 2 MiB ({MAX_TASK_FRAGMENT_BYTES} bytes) whole-task merge limit; shorten the proof/helpers or replan oversized nodes"
        )));
    }
    Ok(())
}

#[async_trait]
pub trait ExternalVerifierRepository: Send + Sync {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError>;

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError>;

    async fn preflight_replan(
        &self,
        _req: &ReplanPreflightRequest,
    ) -> Result<Vec<String>, DataError> {
        Ok(Vec::new())
    }

    async fn task_other_fragment_bytes(
        &self,
        _task_id: &str,
        _exclude_node_ids: &[String],
    ) -> Result<usize, DataError> {
        Ok(0)
    }

    /// Resolve the current attempt after the original implicit job has failed
    /// retryably. Stores with historical random retry keys override this lookup.
    async fn resolve_implicit_retry(
        &self,
        base: &ExternalVerificationJobRecord,
    ) -> Result<ImplicitSubmission, DataError> {
        let mut ordinal = 1;
        loop {
            let key = base.retry_submission_id(ordinal);
            let Some(job) = self
                .find_external_job_by_key(
                    &base.operation,
                    &base.member_id,
                    &base.agent_id,
                    &base.node_id,
                    base.lease_epoch,
                    &key,
                )
                .await?
            else {
                return Ok(ImplicitSubmission::Reserve(key));
            };
            if job.explicit_submission
                || job.request_digest != base.request_digest
                || !job.is_retryable_failure()
            {
                return Ok(ImplicitSubmission::Replay(Box::new(job)));
            }
            ordinal += 1;
        }
    }

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Replan glue jobs reserve only a target version, without changing a lease.
    /// For other operations, atomically verifies the active lease + attempt budget, inserts a pending
    /// `external_verification_jobs` row (or returns the conflicting existing row
    /// with `inserted = false`), clears `initial_activity_deadline_at`, extends
    /// the active lease within `session_deadline_at`, increments
    /// `verify_attempts_used`, and touches `contribution_sessions.last_activity_at`.
    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError>;

    /// Keep the selected holes and the formal request binding atomic. Concurrent
    /// reconcilers may both see the same rejection, but only one can switch plans.
    async fn replace_decomposition_plan(
        &self,
        job: &ExternalVerificationJobRecord,
        request_id: &str,
        request_json: &str,
        payload_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Attaches the external `verifier_request_id` / `verifier_request_json`
    /// returned by an external server (e.g. `pm-draft-server`) to a reserved row.
    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Rolls back a freshly reserved row when the immediate outbound dispatch
    /// fails before the external verifier accepts the job.
    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: i32,
    ) -> Result<(), DataError>;

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError>;

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError>;

    /// Claim one missing, unacknowledged replan dispatch. Repositories without
    /// a durable compare-and-set cannot safely re-send an uncertain request.
    async fn claim_replan_resend(
        &self,
        _job: &ExternalVerificationJobRecord,
        _now: f64,
        _cutoff: f64,
    ) -> Result<bool, DataError> {
        Ok(false)
    }

    /// Settle a definitive 404 only if the reservation is still unacknowledged
    /// and no dispatch has been claimed since the probe's safety cutoff.
    async fn expire_missing_replan_job(
        &self,
        _job: &ExternalVerificationJobRecord,
        _cutoff: f64,
        _result_json: &str,
        _now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }

    /// Compare the original scope to a locked snapshot and settle only the
    /// evidence job. Repositories without this fence must not confirm ¬P.
    async fn complete_refutation_job(
        &self,
        _job: &ExternalVerificationJobRecord,
        _scope: &RefutationScope,
        _result: Value,
        _now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        Err(DataError::InvalidInput(
            "refutation settlement is unavailable".into(),
        ))
    }

    /// Atomically settles a pending `external_verification_jobs` row (`pending: TRUE -> FALSE`)
    /// when `verifier_request_json` matches `expected_request_json`, records the audit run, and
    /// when `refund_verify_attempt` is `true` on a budgeted job that actually transitioned
    /// from pending, decrements `nodes.verify_attempts_used` fenced to `(node_id, lease_epoch)`.
    async fn complete_external_job(
        &self,
        job_id: &str,
        expected_request_json: &str,
        result_json: &str,
        refund_verify_attempt: bool,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError>;

    /// Savepoint-fenced atomic settlement following the strictly acyclic lock
    /// order `nodes (asc) -> tasks -> external_verification_jobs`.
    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    /// Savepoint-fenced atomic settlement following the strictly acyclic lock
    /// order `github_members -> member_quota -> prover_instances -> nodes (asc) -> tasks -> external_verification_jobs`.
    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError>;

    /// Direct commit path used ONLY for non-Lean (`backend == "mock"`) tasks.
    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError>;

    /// Marks stale `pending_dispatch` v4 delivery verifications whose delivery
    /// was already rejected (`needs_revision`) or superseded by a newer work
    /// version as `'skipped'` so they never get dispatched or starve the queue.
    async fn skip_superseded_delivery_verifications(
        &self,
        capability: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<u64, DataError>;

    /// Lists active v4 delivery verification rows matching `capability` that are
    /// ready to poll (`dispatched`) or eligible to dispatch (`pending_dispatch`
    /// with an enabled bench, current work version and matching review/work
    /// states of `pending/SUBMITTED` or `accepted/ACCEPTED`).
    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        environment: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError>;

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError>;

    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError>;

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        receipt_json: Option<&Value>,
    ) -> Result<(), DataError>;
}

#[async_trait]
impl ExternalVerifierRepository for PgRepositories {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        helpers::load_leaf_verification_context(self, node_id).await
    }

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        helpers::load_decomposition_verification_context(self, node_id, shared_child_ids).await
    }

    async fn task_other_fragment_bytes(
        &self,
        task_id: &str,
        exclude_node_ids: &[String],
    ) -> Result<usize, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let bytes = task_other_fragment_bytes_in_tx(&mut tx, task_id, exclude_node_ids).await?;
        tx.commit().await?;
        Ok(bytes)
    }

    async fn preflight_replan(
        &self,
        req: &ReplanPreflightRequest,
    ) -> Result<Vec<String>, DataError> {
        super::planner::replanning::dag::preflight_replan_structure(self, req).await
    }

    async fn find_external_job_by_key(
        &self,
        operation: &str,
        member_id: &str,
        agent_id: &str,
        node_id: &str,
        lease_epoch: i32,
        submission_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::find_external_job_by_key(
            self,
            operation,
            member_id,
            agent_id,
            node_id,
            lease_epoch,
            submission_id,
        )
        .await
    }

    async fn resolve_implicit_retry(
        &self,
        base: &ExternalVerificationJobRecord,
    ) -> Result<ImplicitSubmission, DataError> {
        helpers::resolve_implicit_retry(self, base).await
    }

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        mcp_jobs::reserve_external_job(self, req).await
    }

    async fn replace_decomposition_plan(
        &self,
        job: &ExternalVerificationJobRecord,
        request_id: &str,
        request_json: &str,
        payload_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::replace_decomposition_plan(self, job, request_id, request_json, payload_json, now)
            .await
    }

    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::attach_external_job_request(
            self,
            job_id,
            verifier_request_id,
            verifier_request_json,
            now,
        )
        .await
    }

    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        lease_epoch: i32,
    ) -> Result<(), DataError> {
        settle::abort_reserved_external_job(self, job_id, node_id, lease_epoch).await
    }

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::get_external_job(self, job_id).await
    }

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::list_pending_external_jobs(self, limit).await
    }

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        mcp_jobs::touch_external_job(self, job_id, now).await
    }

    async fn claim_replan_resend(
        &self,
        job: &ExternalVerificationJobRecord,
        now: f64,
        cutoff: f64,
    ) -> Result<bool, DataError> {
        mcp_jobs::claim_replan_resend(self, job, now, cutoff).await
    }

    async fn expire_missing_replan_job(
        &self,
        job: &ExternalVerificationJobRecord,
        cutoff: f64,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        settle::expire_missing_replan_job(self, job, cutoff, result_json, now).await
    }

    async fn complete_refutation_job(
        &self,
        job: &ExternalVerificationJobRecord,
        scope: &RefutationScope,
        result: Value,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        settle::complete_refutation_job(self, job, scope, result, now).await
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        expected_request_json: &str,
        result_json: &str,
        refund_verify_attempt: bool,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        settle::complete_external_job(
            self,
            job_id,
            expected_request_json,
            result_json,
            refund_verify_attempt,
            now,
        )
        .await
    }

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        settle::commit_verified_proof_and_complete_job(
            self,
            commit_req,
            job_id,
            submission_id,
            verifier_worker_id,
            now,
        )
        .await
    }

    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        settle::commit_decomposition_and_complete_job(
            self,
            commit_req,
            job_id,
            expected_request_json,
            verifier_worker_id,
            now,
        )
        .await
    }

    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        mcp_jobs::commit_mock_decomposition(self, commit_req).await
    }

    async fn skip_superseded_delivery_verifications(
        &self,
        capability: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<u64, DataError> {
        deliveries::skip_superseded_delivery_verifications(self, capability, project_id, build_tier)
            .await
    }

    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        environment: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
        limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        deliveries::list_active_delivery_verifications(
            self,
            capability,
            environment,
            project_id,
            build_tier,
            limit,
        )
        .await
    }

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        deliveries::touch_delivery_verification(self, project_id, delivery_id).await
    }

    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError> {
        deliveries::mark_delivery_dispatched(
            self,
            project_id,
            delivery_id,
            environment_id,
            request_id,
            request_json,
            verifier_content_sha256,
        )
        .await
    }

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        receipt_json: Option<&Value>,
    ) -> Result<(), DataError> {
        deliveries::record_delivery_verification_outcome(
            self,
            project_id,
            delivery_id,
            dispatch_state,
            verification_status,
            outcome,
            receipt_json,
        )
        .await
    }
}

#[cfg(test)]
mod tests;
