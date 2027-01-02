use super::*;

impl MemRepo {
    pub(super) fn settle_job(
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
        job.payload_zst = None;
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

    pub(super) fn commit_proof(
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
        job.payload_zst = None;
        job.result_json = Some(result_json);
        job.updated_at = now;
        Ok(job.clone())
    }

    pub(super) fn commit_decomposition_with_status(
        &self,
        commit_req: &CommitDecompositionRequest,
        job_id: &str,
        expected_request_json: &str,
        now: f64,
    ) -> Result<(ExternalVerificationJobRecord, bool), DataError> {
        let mut state = self.0.lock().unwrap();
        if state.fail_commit_job_ids.contains(job_id) {
            return Err(DataError::Query(format!(
                "injected commit failure for {job_id}"
            )));
        }
        if let Some(existing) = state.jobs.get(job_id) {
            if !existing.pending || existing.verifier_request_json != expected_request_json {
                return Ok((existing.clone(), false));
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
        job.payload_zst = None;
        job.result_json = Some(result_json);
        job.updated_at = now;
        Ok((job.clone(), true))
    }

    pub(super) fn mock_decomposition(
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
}
