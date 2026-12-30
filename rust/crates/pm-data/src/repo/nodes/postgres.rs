use super::{
    claim, decomposition, overview, preemption, proof_quota, verification, McpReadRepository,
    NodeWriteRepository,
};
use crate::repo::SkeletonEligibility;
use crate::{DataError, PgRepositories};
use async_trait::async_trait;
use pm_domain::*;

#[async_trait]
impl NodeWriteRepository for PgRepositories {
    async fn proof_quota(
        &self,
        member: Option<&str>,
        agent: Option<&str>,
        instance: Option<&str>,
        job_id: Option<&str>,
    ) -> Result<Vec<ProofQuota>, DataError> {
        proof_quota::read(self, member, agent, instance, job_id).await
    }

    async fn release_after_submit(
        &self,
        member: &str,
        agent: Option<&str>,
        instance: Option<&str>,
        job_id: &str,
        now: f64,
    ) -> Result<ProofQuota, DataError> {
        proof_quota::release(self, member, agent, instance, job_id, now).await
    }

    async fn claim_node(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<ClaimedNodeLease, DataError> {
        claim::claim_node(self, req, eligible).await
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        claim::claim_next_node(self, req).await
    }

    async fn current_schedule_mode(&self, now: f64) -> Result<String, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let policy = crate::repo::cluster::policy(&mut tx, now).await?;
        tx.commit().await?;
        Ok(policy.mode)
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        claim::renew_lease(self, req).await
    }

    async fn request_preemption(
        &self,
        req: &RequestPreemption,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        preemption::request_preemption(self, req, eligible).await
    }

    async fn execute_preemption(
        &self,
        req: &ClaimNodeRequest,
        eligible: &SkeletonEligibility<'_>,
    ) -> Result<PreemptionRecord, DataError> {
        preemption::execute_preemption(self, req, eligible).await
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        claim::get_lease_status(self, node_id, agent_id, now).await
    }

    async fn list_open_nodes_page(
        &self,
        task_id: &str,
        now: f64,
        after_node_id: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        claim::list_open_nodes(self, task_id, now, after_node_id, limit).await
    }

    async fn lean_fragment_usage(
        &self,
        task_id: &str,
    ) -> Result<Option<(usize, String)>, DataError> {
        overview::lean_fragment_usage(self, task_id).await
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        claim::list_active_leases(self, member_key, now).await
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        claim::save_checkpoint(self, req).await
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        claim::report_failure(self, req).await
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        claim::record_or_replay_submission_receipt(self, key, request_digest, result_json).await
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        claim::post_note(self, req).await
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        claim::list_notes(self, query).await
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        claim::report_presence(self, req).await
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        claim::lock_nodes_ascending(self, node_ids).await
    }

    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        verification::enqueue_verification_job(self, req).await
    }

    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        verification::verification_job_owners(self, ids).await
    }

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        verification::get_verification_job(self, job_id, now).await
    }

    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        verification::commit_verified_proof(self, req).await
    }

    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        decomposition::commit_decomposition(self, req).await
    }
}

#[async_trait]
impl McpReadRepository for PgRepositories {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        overview::list_failure_history(self, query, now).await
    }

    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        overview::get_task_scope(self, task_id).await
    }

    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        overview::get_task_overview_bundle(self, task_id, now).await
    }

    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        overview::search_verified_lemmas(self, query).await
    }

    async fn lookup_submission_status(
        &self,
        key: &SubmissionReceiptKey,
    ) -> Result<SubmissionStatusSnapshot, DataError> {
        verification::lookup_submission_status(self, key).await
    }
}
