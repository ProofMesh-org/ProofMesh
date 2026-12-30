use super::{deliveries, helpers, mcp_jobs, settle, ExternalVerifierRepository};
use crate::{DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DecompositionVerificationContext,
    DeliveryVerificationCandidate, ExternalVerificationJobRecord, ImplicitSubmission,
    LeafVerificationContext, ReplanPreflightRequest, ReserveExternalJobOutcome,
};
use serde_json::Value;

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

    async fn preflight_replan(&self, req: &ReplanPreflightRequest) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        crate::repo::planner::replanning::dag::preflight_replan_structure(&mut tx, req).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn preflight_replan_prune(
        &self,
        req: &ReplanPreflightRequest,
    ) -> Result<Option<String>, DataError> {
        use crate::repo::planner::replanning::{dag, verified};
        let mut tx = self.pool.begin_read_only().await?;
        let pruned = dag::preflight_replan_structure(&mut tx, req).await?;
        let snapshot = verified::affected_work(&mut tx, &req.target_node_id, &pruned)
            .await
            .map_err(dag::domain_to_data)?;
        tx.commit().await?;
        Ok(snapshot)
    }

    async fn admit_replan_approval(
        &self,
        req: &ReplanPreflightRequest,
        target_version: i32,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let task_id: String = sqlx::query_scalar(
            "SELECT task_id FROM nodes WHERE node_id=$1 AND version=$2
             AND status NOT IN ('PRUNED','VERIFIED') FOR SHARE",
        )
        .bind(&req.target_node_id)
        .bind(target_version)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::Conflict("stale replan approval target".into()))?;
        mcp_jobs::admit_replan(&mut tx, &task_id, req).await?;
        tx.commit().await?;
        Ok(())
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

    async fn pending_proof_job_ids(&self) -> Result<Vec<String>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let ids = sqlx::query_scalar(
            "SELECT job_id FROM external_verification_jobs WHERE pending AND operation = 'submit_proof'",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ids)
    }

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::list_pending_external_jobs(self, limit, helpers::SELECT_EXTERNAL_JOB_COLUMNS)
            .await
    }

    async fn list_pending_jobs_for_reconciliation(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        mcp_jobs::list_pending_external_jobs(self, limit, helpers::RECONCILIATION_COLUMNS).await
    }

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        mcp_jobs::touch_external_job(self, job_id, now).await
    }

    async fn external_job_clock_now(&self, fallback_now: f64) -> Result<f64, DataError> {
        mcp_jobs::external_job_clock_now(self, fallback_now).await
    }

    async fn reconcile_unconfirmed_proof(
        &self,
        job: &ExternalVerificationJobRecord,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        settle::reconcile_unconfirmed_proof(self, job, result_json, now).await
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
