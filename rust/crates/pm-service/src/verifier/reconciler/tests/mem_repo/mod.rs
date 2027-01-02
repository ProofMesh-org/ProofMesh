mod delivery;
mod replan;
mod settlement;

use super::*;

#[async_trait]
impl ExternalVerifierRepository for MemRepo {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        let delay = self.0.lock().unwrap().context_delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(self
            .0
            .lock()
            .unwrap()
            .leaf
            .clone()
            .filter(|c| c.node_id == node_id))
    }

    async fn load_decomposition_verification_context(
        &self,
        node_id: &str,
        shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        let state = self.0.lock().unwrap();
        let Some(leaf) = state.leaf.clone().filter(|c| c.node_id == node_id) else {
            return Ok(None);
        };
        let mut shared_children = Vec::new();
        for sid in shared_child_ids {
            let found = state
                .shared_children
                .iter()
                .find(|s| &s.node_id == sid)
                .cloned()
                .ok_or_else(|| DataError::NotFound(format!("shared child {sid}")))?;
            shared_children.push(found);
        }
        Ok(Some(DecompositionVerificationContext {
            leaf,
            shared_children,
        }))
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
        Ok(self
            .0
            .lock()
            .unwrap()
            .jobs
            .values()
            .find(|j| {
                j.operation == operation
                    && j.member_id == member_id
                    && j.agent_id == agent_id
                    && j.node_id == node_id
                    && j.lease_epoch == lease_epoch
                    && j.submission_id == submission_id
            })
            .cloned())
    }

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(existing) = state.jobs.values().find(|j| {
            j.operation == req.operation
                && j.member_id == req.member_id
                && j.agent_id == req.agent_id
                && j.node_id == req.node_id
                && j.lease_epoch == req.lease_epoch
                && j.submission_id == req.submission_id
        }) {
            return Ok(ReserveExternalJobOutcome {
                record: existing.clone(),
                inserted: false,
            });
        }
        if let Some(leaf) = state.leaf.as_mut().filter(|l| l.node_id == req.node_id) {
            if req.operation == "verify_draft" {
                if let Some(max) = leaf.max_verify_attempts {
                    if leaf.verify_attempts_used >= max {
                        return Err(DataError::Conflict("max_verify_attempts exhausted".into()));
                    }
                }
            }
            if req.operation == "verify_draft" {
                leaf.verify_attempts_used += 1;
            }
        }
        if req.is_pmev_large_job() {
            let member_inflight = state
                .jobs
                .values()
                .filter(|j| {
                    j.pending
                        && j.verifier_channel == "pmev"
                        && j.member_id == req.member_id
                        && j.payload_meta
                            .as_ref()
                            .and_then(|m| m.get("is_large_job"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                })
                .count() as i64;
            if member_inflight >= pm_domain::DEFAULT_PMEV_MAX_MEMBER_LARGE_INFLIGHT {
                return Err(DataError::TooManyRequests(format!(
                    "{}: member {} already has {} in-flight PMEV large job(s)",
                    pm_domain::PMEV_INFLIGHT_LIMIT_CODE,
                    req.member_id,
                    member_inflight
                )));
            }
            if req.is_pmev_multifile() {
                let global_dag = state
                    .jobs
                    .values()
                    .filter(|j| {
                        j.pending
                            && j.verifier_channel == "pmev"
                            && j.payload_meta
                                .as_ref()
                                .and_then(|m| m.get("is_multifile"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                    })
                    .count() as i64;
                if global_dag >= pm_domain::DEFAULT_PMEV_MAX_GLOBAL_DAG_INFLIGHT {
                    return Err(DataError::TooManyRequests(format!(
                        "{}: cluster already has {} in-flight PMEV multi-file DAG job(s)",
                        pm_domain::PMEV_INFLIGHT_LIMIT_CODE,
                        global_dag
                    )));
                }
            }
        }
        let rec = ExternalVerificationJobRecord {
            job_id: req.job_id.clone(),
            operation: req.operation.clone(),
            node_id: req.node_id.clone(),
            task_id: req.task_id.clone(),
            node_version: req.node_version,
            lease_epoch: req.lease_epoch,
            agent_id: req.agent_id.clone(),
            member_id: req.member_id.clone(),
            authenticated_member: req.authenticated_member.clone(),
            instance_session: req.instance_session.clone(),
            submission_id: req.submission_id.clone(),
            explicit_submission: req.explicit_submission,
            request_digest: req.request_digest.clone(),
            payload_json: req.payload_json.clone(),
            verifier_channel: req.verifier_channel.clone(),
            payload_zst: req.payload_zst.clone(),
            payload_meta: req.payload_meta.clone(),
            verifier_target: req.verifier_target.clone(),
            verifier_request_id: req.verifier_request_id.clone(),
            verifier_request_json: req.verifier_request_json.clone(),
            status: "QUEUED".into(),
            pending: true,
            result_json: None,
            created_at: req.now,
            updated_at: req.now,
        };
        state.jobs.insert(rec.job_id.clone(), rec.clone());
        Ok(ReserveExternalJobOutcome {
            record: rec,
            inserted: true,
        })
    }

    async fn replace_decomposition_plan(
        &self,
        job: &ExternalVerificationJobRecord,
        request_id: &str,
        request_json: &str,
        payload_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let stored = state.jobs.get_mut(&job.job_id).unwrap();
        if !stored.pending || stored.verifier_request_json != job.verifier_request_json {
            return Ok(None);
        }
        stored.verifier_request_id = request_id.into();
        stored.verifier_request_json = request_json.into();
        stored.payload_json = payload_json.into();
        stored.updated_at = now;
        Ok(Some(stored.clone()))
    }

    async fn attach_external_job_request(
        &self,
        job_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let Some(job) = state.jobs.get_mut(job_id) else {
            return Ok(None);
        };
        job.verifier_request_id = verifier_request_id.to_owned();
        job.verifier_request_json = verifier_request_json.to_owned();
        job.updated_at = now;
        Ok(Some(job.clone()))
    }

    async fn abort_reserved_external_job(
        &self,
        job_id: &str,
        node_id: &str,
        _lease_epoch: i32,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(job) = state.jobs.remove(job_id) {
            state.aborted_jobs.push(job_id.to_owned());
            if let Some(leaf) = state.leaf.as_mut().filter(|l| l.node_id == node_id) {
                if job.operation == "verify_draft" {
                    leaf.verify_attempts_used = (leaf.verify_attempts_used - 1).max(0);
                }
            }
        }
        Ok(())
    }

    async fn get_external_job(
        &self,
        job_id: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(self.0.lock().unwrap().jobs.get(job_id).cloned())
    }

    async fn list_pending_external_jobs(
        &self,
        limit: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        let mut pending: Vec<ExternalVerificationJobRecord> = self
            .0
            .lock()
            .unwrap()
            .jobs
            .values()
            .filter(|j| j.pending)
            .cloned()
            .collect();
        pending.sort_by(|a, b| {
            a.updated_at
                .total_cmp(&b.updated_at)
                .then_with(|| a.job_id.cmp(&b.job_id))
        });
        pending.truncate(limit.clamp(1, 256) as usize);
        Ok(pending)
    }

    async fn touch_external_job(&self, job_id: &str, now: f64) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(job) = state.jobs.get_mut(job_id) {
            job.updated_at = now;
        }
        state.touched_jobs.push(job_id.to_owned());
        Ok(())
    }

    async fn claim_replan_resend(
        &self,
        job: &ExternalVerificationJobRecord,
        now: f64,
        cutoff: f64,
    ) -> Result<bool, DataError> {
        self.claim_resend(job, now, cutoff)
    }

    async fn expire_missing_replan_job(
        &self,
        job: &ExternalVerificationJobRecord,
        cutoff: f64,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        self.expire_missing_job(job, cutoff, result_json, now)
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        expected_request_json: &str,
        result_json: &str,
        refund_verify_attempt: bool,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        self.settle_job(
            job_id,
            expected_request_json,
            result_json,
            refund_verify_attempt,
            now,
        )
    }

    // This fixture has no stored decisions. A pilot verdict must follow the
    // same missing-decision path as PG on both settlement routes.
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
            return Err(DataError::Conflict(pm_data::FORMAL_RECEIPT_MISMATCH.into()));
        }
        self.settle_job(
            job_id,
            expected_request_json,
            result_json,
            refund_verify_attempt,
            now,
        )
    }

    async fn commit_verified_proof_with_decision(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        receipt: Option<&Value>,
        _metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        if receipt.is_some() {
            return Err(DataError::Conflict(pm_data::FORMAL_RECEIPT_MISMATCH.into()));
        }
        self.commit_proof(commit_req, job_id, submission_id, verifier_worker_id, now)
    }

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        self.commit_proof(commit_req, job_id, submission_id, verifier_worker_id, now)
    }

    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        _verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        self.commit_decomposition_with_status(commit_req, job_id, expected_request_json, now)
            .map(|(record, _)| record)
    }

    async fn commit_decomposition_with_metrics_status(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        _verifier_worker_id: Option<&str>,
        _metrics: &pm_domain::VerificationMetrics,
        now: f64,
    ) -> Result<(ExternalVerificationJobRecord, bool), DataError> {
        self.commit_decomposition_with_status(commit_req, job_id, expected_request_json, now)
    }

    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        self.mock_decomposition(commit_req)
    }

    async fn skip_superseded_delivery_verifications(
        &self,
        capability: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<u64, DataError> {
        self.skip_superseded_deliveries(capability, project_id, build_tier)
    }

    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        environment: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
        _limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        self.active_deliveries(capability, environment, project_id, build_tier)
    }

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        self.touch_delivery(project_id, delivery_id)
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
        self.mark_dispatched(
            project_id,
            delivery_id,
            environment_id,
            request_id,
            request_json,
            verifier_content_sha256,
        )
    }

    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        _outcome: Option<&str>,
        _receipt_json: Option<&Value>,
    ) -> Result<(), DataError> {
        self.record_delivery_outcome(project_id, delivery_id, dispatch_state, verification_status)
    }
}
