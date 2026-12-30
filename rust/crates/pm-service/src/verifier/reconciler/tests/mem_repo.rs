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
        let mut state = self.0.lock().unwrap();
        let current = &state.jobs[&job.job_id];
        if !current.pending || !current.verifier_request_id.starts_with("pending-") {
            return Ok(false);
        }
        let last = state
            .replan_resends
            .entry(job.job_id.clone())
            .or_insert(job.created_at);
        if *last >= cutoff {
            return Ok(false);
        }
        *last = now;
        Ok(true)
    }

    async fn expire_missing_replan_job(
        &self,
        job: &ExternalVerificationJobRecord,
        cutoff: f64,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let last = state
            .replan_resends
            .get(&job.job_id)
            .copied()
            .unwrap_or(job.created_at);
        let current = state.jobs.get_mut(&job.job_id).unwrap();
        if current.pending
            && current.verifier_request_id.starts_with("pending-")
            && current.verifier_request_json == job.verifier_request_json
            && last < cutoff
        {
            current.status = "DONE".into();
            current.pending = false;
            current.result_json = Some(result_json.into());
            current.updated_at = now;
        }
        Ok(Some(current.clone()))
    }

    async fn complete_external_job(
        &self,
        job_id: &str,
        expected_request_json: &str,
        result_json: &str,
        refund_verify_attempt: bool,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let Some(job) = state.jobs.get_mut(job_id) else {
            return Ok(None);
        };
        if !job.pending || job.verifier_request_json != expected_request_json {
            return Ok(Some(job.clone()));
        }
        job.status = "DONE".into();
        job.pending = false;
        job.result_json = Some(result_json.to_owned());
        job.updated_at = now;
        let settled = job.clone();
        if refund_verify_attempt && settled.operation == "verify_draft" {
            if let Some(leaf) = state
                .leaf
                .as_mut()
                .filter(|l| l.node_id == settled.node_id && l.lease_epoch == settled.lease_epoch)
            {
                leaf.verify_attempts_used = (leaf.verify_attempts_used - 1).max(0);
            }
        }
        Ok(Some(settled))
    }

    async fn commit_verified_proof_and_complete_job(
        &self,
        commit_req: &CommitVerifiedProofRequest,
        job_id: &str,
        submission_id: &str,
        verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        let mut state = self.0.lock().unwrap();
        if state.fail_commit_job_ids.contains(job_id) {
            return Err(DataError::Query(format!(
                "injected commit failure for {job_id}"
            )));
        }
        if let Some(existing) = state.jobs.get(job_id) {
            if !existing.pending {
                return Ok(existing.clone());
            }
        }
        state.committed_nodes.push(commit_req.node_id.clone());
        if let Some(leaf) = state
            .leaf
            .as_mut()
            .filter(|l| l.node_id == commit_req.node_id)
        {
            leaf.status = "VERIFIED".into();
        }
        let mut result_val = json!({
            "ok": true,
            "verified": true,
            "status": "VERIFIED",
            "submission_id": submission_id,
        });
        if let Some(wid) = verifier_worker_id {
            result_val["verifier_worker_id"] = json!(wid);
        }
        let result_json = result_val.to_string();
        let job = state
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| DataError::NotFound(job_id.into()))?;
        job.status = "DONE".into();
        job.pending = false;
        job.result_json = Some(result_json);
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn commit_decomposition_and_complete_job(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        _verifier_worker_id: Option<&str>,
        now: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        let mut state = self.0.lock().unwrap();
        if state.fail_commit_job_ids.contains(job_id) {
            return Err(DataError::Query(format!(
                "injected commit failure for {job_id}"
            )));
        }
        if let Some(existing) = state.jobs.get(job_id) {
            if !existing.pending || existing.verifier_request_json != expected_request_json {
                return Ok(existing.clone());
            }
        }
        state.committed_decomps.push(commit_req.clone());
        let mut version = 1;
        let mut epoch = commit_req.lease_epoch.unwrap_or(1);
        let mut task_id = "task-1".to_string();
        if let Some(leaf) = state
            .leaf
            .as_mut()
            .filter(|l| l.node_id == commit_req.parent_node_id)
        {
            leaf.status = "DECOMPOSED".into();
            version = leaf.node_version;
            epoch = leaf.lease_epoch;
            task_id = leaf.task_id.clone();
        }
        let outcome = CommitDecompositionOutcome {
            node_id: commit_req.parent_node_id.clone(),
            task_id,
            version,
            lease_epoch: epoch,
            status: "DECOMPOSED".into(),
            children: commit_req
                .children
                .iter()
                .map(|c| DecomposedChildOutcome {
                    node_id: c.node_id.clone(),
                    hole_name: c.hole_name.clone(),
                    leaf_check: "UNVERIFIED".into(),
                })
                .collect(),
            shared_child_ids: commit_req.shared_child_ids.clone(),
            kept_claim: None,
            keep_status: None,
            keep_reason: None,
            replayed: false,
        };
        let result_json = json!({
            "ok": true,
            "verified": true,
            "trusted": true,
            "compiler_checked": true,
            "decomposition": outcome,
        })
        .to_string();
        let job = state
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| DataError::NotFound(job_id.into()))?;
        job.status = "DONE".into();
        job.pending = false;
        job.result_json = Some(result_json);
        job.updated_at = now;
        Ok(job.clone())
    }

    async fn commit_mock_decomposition(
        &self,
        commit_req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        let mut state = self.0.lock().unwrap();
        state.committed_decomps.push(commit_req.clone());
        Ok(CommitDecompositionOutcome {
            node_id: commit_req.parent_node_id.clone(),
            task_id: "task-mock".into(),
            version: 1,
            lease_epoch: commit_req.lease_epoch.unwrap_or(1),
            status: "DECOMPOSED".into(),
            children: commit_req
                .children
                .iter()
                .map(|c| DecomposedChildOutcome {
                    node_id: c.node_id.clone(),
                    hole_name: c.hole_name.clone(),
                    leaf_check: "UNVERIFIED".into(),
                })
                .collect(),
            shared_child_ids: commit_req.shared_child_ids.clone(),
            kept_claim: None,
            keep_status: None,
            keep_reason: None,
            replayed: false,
        })
    }

    async fn skip_superseded_delivery_verifications(
        &self,
        capability: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<u64, DataError> {
        let mut state = self.0.lock().unwrap();
        let mut skipped = 0u64;
        let mut to_record = Vec::new();
        for d in &mut state.deliveries {
            if d.capability == capability
                && project_id.is_none_or(|p| p == d.project_id)
                && build_tier.is_none_or(|tier| d.work_spec["build_tier"] == tier)
                && d.dispatch_state == "pending_dispatch"
                && (d.review_status == "needs_revision" || d.work_version != d.current_work_version)
            {
                d.dispatch_state = "skipped".into();
                skipped += 1;
                to_record.push((d.project_id.clone(), d.delivery_id.clone()));
            }
        }
        for key in to_record {
            state
                .delivery_outcomes
                .insert(key, ("skipped".into(), "unverified".into()));
        }
        Ok(skipped)
    }

    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        environment: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
        _limit: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .deliveries
            .iter()
            .filter(|d| {
                d.capability == capability
                    && project_id.is_none_or(|p| p == d.project_id)
                    && ((d.dispatch_state == "dispatched" && d.environment_id == environment)
                        || (d.dispatch_state == "pending_dispatch"
                            && build_tier.is_none_or(|tier| d.work_spec["build_tier"] == tier)
                            && d.bench_enabled
                            && d.work_version == d.current_work_version
                            && matches!(
                                (d.review_status.as_str(), d.work_status.as_str()),
                                ("pending", "SUBMITTED") | ("accepted", "ACCEPTED")
                            )))
            })
            .cloned()
            .collect())
    }

    async fn touch_delivery_verification(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        self.0
            .lock()
            .unwrap()
            .touched_deliveries
            .push((project_id.to_owned(), delivery_id.to_owned()));
        Ok(())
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
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.environment_id = environment_id.to_owned();
            d.verifier_request_id = request_id.to_owned();
            d.verifier_request_json = Some(request_json.to_owned());
            d.verifier_content_sha256 = Some(verifier_content_sha256.to_owned());
            d.dispatch_state = "dispatched".into();
        }
        Ok(())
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
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.dispatch_state = dispatch_state.to_owned();
        }
        state.delivery_outcomes.insert(
            (project_id.to_owned(), delivery_id.to_owned()),
            (dispatch_state.to_owned(), verification_status.to_owned()),
        );
        Ok(())
    }
}
