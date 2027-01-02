use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    CommitDecompositionOutcome, CommitDecompositionRequest, CommitVerifiedProofRequest,
    CreateExternalVerificationJobRequest, DecompositionVerificationContext,
    DeliveryVerificationCandidate, ExternalVerificationJobRecord, ImplicitSubmission,
    LeafVerificationContext, RefutationScope, ReplanPreflightRequest, ReserveExternalJobOutcome,
};
use serde_json::Value;

/// A durable status probe (status absent) or an idempotent router notification.
pub struct ExternalVerifierFollowup {
    pub job_id: String,
    pub request_json: String,
    pub operation: String,
    pub acknowledged: bool,
    pub refunded: bool,
    pub late: bool,
    pub status: Option<String>,
}

#[async_trait]
pub trait ExternalVerifierRepository: Send + Sync {
    /// Early feedback only. The write path must repeat the decision under lock.
    async fn preflight_first_proof(
        &self,
        _req: &CommitDecompositionRequest,
    ) -> Result<bool, DataError> {
        Ok(false)
    }

    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError>;

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError>;

    /// Test stores without a graph may omit this preflight. PostgreSQL
    /// validates the original proposal before drafts can absorb any children.
    async fn preflight_split(
        &self,
        _task_id: &str,
        _req: &CommitDecompositionRequest,
    ) -> Result<(), DataError> {
        Ok(())
    }

    async fn preflight_replan(&self, _req: &ReplanPreflightRequest) -> Result<(), DataError> {
        Ok(())
    }

    /// Snapshot the work that this plan would replace, alongside the usual
    /// structural checks. Non-persistent test repositories have no subtree.
    async fn preflight_replan_prune(
        &self,
        req: &ReplanPreflightRequest,
    ) -> Result<Option<String>, DataError> {
        self.preflight_replan(req).await?;
        Ok(None)
    }

    /// Approvals use the verifier queue directly, without a local job row.
    /// Revalidate a missing attempt immediately before its first dispatch.
    async fn admit_replan_approval(
        &self,
        req: &ReplanPreflightRequest,
        _target_version: i32,
    ) -> Result<(), DataError> {
        self.preflight_replan(req).await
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
    /// Check the lease and reserve a draft attempt atomically with a new job.
    /// Replays return the existing row without a second charge. Freeze the
    /// proposed expiry here but defer lease activity until acknowledgement.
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

    /// Atomically acknowledge a reserved request and credit the original
    /// submission time to its still-active lease and contribution session.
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

    /// Protect both formal proofs and refutations, including unacknowledged
    /// reservations, without reading payloads or limiting the snapshot to one batch.
    async fn pending_proof_job_ids(&self) -> Result<Vec<String>, DataError> {
        Err(DataError::Unavailable(
            "pending proof lookup unavailable".into(),
        ))
    }

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError>;

    /// Background reconciliation never needs the original input of a draft.
    /// Implementations may return an empty `payload_json` for `verify_draft` only.
    async fn list_pending_jobs_for_reconciliation(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        self.list_pending_external_jobs(limit).await
    }

    /// Rotate a job without claiming proof of execution.
    async fn rotate_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        self.touch_external_job(job_id, now).await
    }

    async fn list_pending_routed_jobs(
        &self,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        self.list_pending_jobs_for_reconciliation(64).await
    }

    async fn reconcile_unconfirmed_draft(
        &self,
        job: &ExternalVerificationJobRecord,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        self.rotate_external_job(&job.job_id, now).await?;
        self.get_external_job(&job.job_id).await
    }

    async fn claim_verifier_followups(
        &self,
        _notifications: bool,
        _now: f64,
    ) -> Result<Vec<ExternalVerifierFollowup>, DataError> {
        Ok(Vec::new())
    }

    async fn record_late_verifier_status(
        &self,
        _job_id: &str,
        _request_json: &str,
        _status: &str,
        _digest: &str,
        _now: f64,
    ) -> Result<(), DataError> {
        Ok(())
    }

    async fn acknowledge_verifier_notification(
        &self,
        _item: &ExternalVerifierFollowup,
        _now: f64,
    ) -> Result<(), DataError> {
        Ok(())
    }

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError>;

    /// Authoritative clock for external verification job age and recovery windows.
    /// PostgreSQL repositories sample the primary clock (preserving debug-only
    /// historical test fixtures via `lease_now`); in-memory test repositories
    /// fall back to the caller's timestamp.
    async fn external_job_clock_now(&self, fallback_now: f64) -> Result<f64, DataError> {
        Ok(fallback_now)
    }

    /// Preserve a pending proof or refutation on an inconclusive probe.
    /// Retirement requires a durable confirmation window and request fencing.
    /// Only formal proofs also lock the lease until settlement.
    async fn reconcile_unconfirmed_proof(
        &self,
        job: &ExternalVerificationJobRecord,
        _result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        self.touch_external_job(&job.job_id, now).await?;
        self.get_external_job(&job.job_id).await
    }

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

    /// The service authenticates the signer. Stores without a decision log must fail closed.
    async fn complete_external_job_with_decision(
        &self,
        job_id: &str,
        expected_request_json: &str,
        result_json: &str,
        refund_verify_attempt: bool,
        receipt: Option<&Value>,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        if receipt.is_some() {
            return Err(DataError::Unavailable("formal receipts unsupported".into()));
        }
        self.complete_external_job(
            job_id,
            expected_request_json,
            result_json,
            refund_verify_attempt,
            now,
        )
        .await
    }

    async fn formal_job_retired(&self, _job_id: &str) -> Result<bool, DataError> {
        Ok(false)
    }

    async fn verify_late_formal_receipt(
        &self,
        _job_id: &str,
        _receipt: &Value,
    ) -> Result<(), DataError> {
        Err(DataError::Unavailable("formal receipts unsupported".into()))
    }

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

    /// The service authenticates the signer. Stores without a decision log must fail closed.
    #[allow(clippy::too_many_arguments)]
    async fn commit_verified_proof_with_decision(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        receipt: Option<&Value>,
        metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        if receipt.is_some() {
            return Err(DataError::Unavailable("formal receipts unsupported".into()));
        }
        self.commit_verified_proof_with_metrics(
            commit_req,
            job_id,
            submission_id,
            verifier_worker_id,
            metrics,
            now,
        )
        .await
    }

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

    async fn commit_verified_proof_with_metrics(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        _metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        self.commit_verified_proof_and_complete_job(
            commit_req,
            job_id,
            submission_id,
            verifier_worker_id,
            now,
        )
        .await
    }

    async fn commit_decomposition_with_metrics(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        verifier_worker_id: Option<&str>,
        _metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        self.commit_decomposition_and_complete_job(
            commit_req,
            job_id,
            expected_request_json,
            verifier_worker_id,
            now,
        )
        .await
    }

    /// Same as [`Self::commit_decomposition_with_metrics`], returning `(record, did_commit)`
    /// where `did_commit` is `true` only for the CAS winner that settled the job.
    async fn commit_decomposition_with_metrics_status(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        verifier_worker_id: Option<&str>,
        metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<(ExternalVerificationJobRecord, bool), DataError>;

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
