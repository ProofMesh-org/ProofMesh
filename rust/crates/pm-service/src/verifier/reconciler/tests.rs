use super::*;
use crate::verifier::assembly::assemble_leaf_obligation;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionOutcome, CommitDecompositionRequest, DecomposedChildOutcome,
    DecompositionVerificationContext, DeliveryVerificationCandidate, LeafDependencyStatement,
    LeafVerificationContext, ReserveExternalJobOutcome,
};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

#[derive(Default)]
struct MemState {
    context_delay: Duration,
    leaf: Option<LeafVerificationContext>,
    shared_children: Vec<LeafDependencyStatement>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    fail_commit_job_ids: HashSet<String>,
    committed_nodes: Vec<String>,
    committed_decomps: Vec<CommitDecompositionRequest>,
    touched_jobs: Vec<String>,
    replan_resends: HashMap<String, f64>,
    aborted_jobs: Vec<String>,
    deliveries: Vec<DeliveryVerificationCandidate>,
    delivery_outcomes: HashMap<(String, String), (String, String)>,
    touched_deliveries: Vec<(String, String)>,
}

#[derive(Clone, Default)]
struct MemRepo(Arc<Mutex<MemState>>);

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

mod replan;

struct FakeApi {
    draft: Option<TrustedJobStatus>,
    trusted_enabled: bool,
    trusted_status: Mutex<Result<TrustedJobStatus, DomainError>>,
    trusted_enqueues: Mutex<Vec<String>>,
    enqueued_payloads: Mutex<Vec<VerifierLeanPayload>>,
    fail_enqueue: bool,
    enqueue_gate: Option<tokio::sync::Notify>,
}

impl FakeApi {
    fn new(
        trusted_enabled: bool,
        trusted_status: Result<TrustedJobStatus, DomainError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            draft: None,
            trusted_enabled,
            trusted_status: Mutex::new(trusted_status),
            trusted_enqueues: Mutex::new(vec![]),
            enqueued_payloads: Mutex::new(vec![]),
            fail_enqueue: false,
            enqueue_gate: None,
        })
    }
}

#[async_trait]
impl ExternalVerifierApi for FakeApi {
    fn supports_draft(&self) -> bool {
        self.draft.is_some()
    }

    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.trusted_enabled.then_some(("lean4:l1", "lean436"))
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if let Some(gate) = &self.enqueue_gate {
            gate.notified().await;
        }
        if self.fail_enqueue {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        self.trusted_enqueues
            .lock()
            .unwrap()
            .push(payload.request.request_id.clone());
        self.enqueued_payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }
    async fn enqueue_trusted_request(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        if self.fail_enqueue {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        self.trusted_enqueues
            .lock()
            .unwrap()
            .push(request.request_id.clone());
        Ok("enqueued".into())
    }
    async fn poll_trusted_status(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if _request.capability == "lean4:l1-draft" {
            if let Some(status) = &self.draft {
                return Ok(status.clone());
            }
        }
        self.trusted_status.lock().unwrap().clone()
    }
}

fn sample_leaf() -> LeafVerificationContext {
    LeafVerificationContext {
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        node_version: 1,
        lease_epoch: 2,
        status: "LEASED".into(),
        claimed_by: Some("Ada:1".into()),
        lease_expires_at: Some(500.0),
        model_id: "unknown".into(),
        max_verify_attempts: None,
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: "2 + 2 = 4".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        allowed_imports: vec!["Mathlib".into()],
        shared_prelude: String::new(),
        module_name: "Demo".into(),
        backend: "lean".into(),
        deps: vec![],
    }
}

fn sample_dispatch(op: &str, sub: Option<&str>, digest: &str) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: op.into(),
        node_id: "n-1".into(),
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: sub.map(|_| 2),
        submission_id: sub.map(ToOwned::to_owned),
        explicit_submission: sub.is_some(),
        request_digest: digest.into(),
        payload_json:
            json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[10,20,30]})
                .to_string(),
        lease_ttl_seconds: 1800.0,
        now: 100.0,
    }
}

#[tokio::test]
async fn explicit_proof_charges_context_time_once_and_replays_before_admission() {
    let repo = MemRepo::default();
    let delay = Duration::from_millis(30);
    repo.0.lock().unwrap().context_delay = delay;
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = || sample_dispatch("submit_proof", Some("sub"), &"a".repeat(64));

    for session_limit in [false, true] {
        let mut leaf = sample_leaf();
        let deadline = Some(input().now + 0.01);
        if session_limit {
            leaf.session_deadline_at = deadline;
        } else {
            leaf.lease_expires_at = deadline;
        }
        repo.0.lock().unwrap().leaf = Some(leaf);
        assert!(matches!(
            bridge.dispatch_mcp_proof(input()).await,
            Err(DomainError::Conflict(_))
        ));
        assert!(repo.0.lock().unwrap().jobs.is_empty());
    }

    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let started = std::time::Instant::now();
    let job = bridge.dispatch_mcp_proof(input()).await.unwrap();
    let reserved_at = repo.0.lock().unwrap().jobs[&job.job_id].created_at;
    assert!(reserved_at >= input().now + delay.as_secs_f64());
    assert!(reserved_at <= input().now + started.elapsed().as_secs_f64());

    repo.0.lock().unwrap().leaf = None;
    let mut retry = input();
    retry.now = 600.;
    assert_eq!(
        bridge.dispatch_mcp_proof(retry).await.unwrap().job_id,
        job.job_id
    );
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn submit_proof_commits_and_replays_cleanly_even_after_lease_closes() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    let job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert!(job.job_id.starts_with("vj_") && job.job_id.len() == 35);
    assert!(job.pending);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    let sent = api.enqueued_payloads.lock().unwrap()[0].clone();
    assert_eq!(sent.request.capability, "lean4:l1");
    assert!(!sent.allow_sorry);
    assert_eq!(sent.submitter_member_id.as_deref(), Some("Ada"));

    // Different session attempting replay MUST fail with Forbidden BEFORE digest oracle.
    let mut intruder = sample_dispatch("submit_proof", Some("sub-1"), &"b".repeat(64));
    intruder.instance_session = Some("other-session".into());
    assert!(matches!(
        bridge.dispatch_mcp_proof(intruder).await,
        Err(DomainError::Forbidden(_))
    ));

    // Idempotent replay returns same job_id; divergent digest fails with 409.
    let replay = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(replay.job_id, job.job_id);
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "submit_proof",
                Some("sub-1"),
                &"b".repeat(64)
            ))
            .await,
        Err(DomainError::Conflict(_))
    ));

    // Transition trusted receipt to verified pass -> poll commits leaf proof (node -> VERIFIED).
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome":"passed","trusted":true,"worker_id":"draft-402247418ddd"}),
    });
    let done = bridge
        .poll_mcp_job(&job.job_id, 105.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    assert_eq!(done.status, "DONE");
    assert_eq!(repo.0.lock().unwrap().committed_nodes, vec!["n-1"]);
    let done_val: Value = serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(done_val["verifier_worker_id"], "draft-402247418ddd");

    // Post-commit disconnect replay with explicit `(lease_epoch, submission_id)`
    // MUST still return the settled job even though node is now `VERIFIED`.
    let post_commit_replay = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "submit_proof",
            Some("sub-1"),
            &"a".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(post_commit_replay.job_id, job.job_id);
    assert!(!post_commit_replay.pending);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::SingleNode, ImportProfile::MathlibRoot),
        1
    );
}

#[tokio::test]
async fn implicit_proof_survives_404_but_exhaustion_allows_clean_resubmission() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(true, Err(DomainError::NotFound("purged".into())));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    // Implicit submission (submission_id = None).
    let first = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", None, &"d".repeat(64)))
        .await
        .unwrap();
    let pending = bridge
        .poll_mcp_job(&first.job_id, 104.0)
        .await
        .unwrap()
        .unwrap();
    assert!(pending.pending);
    assert!(pending.result_json.is_none());
    // A temporarily unconfigured host or a bad receipt is also inconclusive.
    let offline = ExternalVerifierBridge::new(
        repo.clone(),
        FakeApi::new(false, Ok(TrustedJobStatus::Exhausted)),
    );
    assert!(
        offline
            .poll_mcp_job(&first.job_id, 104.1)
            .await
            .unwrap()
            .unwrap()
            .pending
    );
    *api.trusted_status.lock().unwrap() = Err(DomainError::Internal("bad receipt".into()));
    assert!(
        bridge
            .poll_mcp_job(&first.job_id, 104.2)
            .await
            .unwrap()
            .unwrap()
            .pending
    );
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Exhausted);
    let settled = bridge
        .poll_mcp_job(&first.job_id, 105.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled.pending);

    // Retrying the identical implicit submission allocates a fresh job instead of returning the dead failure.
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let retry = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", None, &"d".repeat(64)))
        .await
        .unwrap();
    assert_ne!(retry.job_id, first.job_id);
    assert!(retry.pending);
    let replay = bridge
        .dispatch_mcp_proof(sample_dispatch("submit_proof", None, &"d".repeat(64)))
        .await
        .unwrap();
    assert_eq!(replay.job_id, retry.job_id);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn implicit_draft_reuses_the_latest_retry_across_restarts_and_rechecks_access() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(LeafVerificationContext {
        max_verify_attempts: Some(1),
        ..sample_leaf()
    });
    let api = FakeApi::new(true, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_dispatch("verify_draft", None, &"e".repeat(64));
    let mut current = bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
    for _ in 0..2 {
        let failed = bridge
            .poll_mcp_job(&current.job_id, 100.0)
            .await
            .unwrap()
            .unwrap();
        assert!(!failed.pending);
        let retry = bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
        assert_ne!(retry.job_id, current.job_id);
        current = retry;
    }
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let restarted = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let replay = restarted.dispatch_mcp_proof(input.clone()).await.unwrap();
    assert_eq!(replay.job_id, current.job_id);
    assert_eq!(replay.submission_id, current.submission_id);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 3);

    // Passing the first job's visibility check does not authorize a later one.
    repo.0
        .lock()
        .unwrap()
        .jobs
        .get_mut(&current.job_id)
        .unwrap()
        .authenticated_member = Some("other".into());
    assert!(matches!(
        restarted.dispatch_mcp_proof(input).await,
        Err(DomainError::Forbidden(_))
    ));
    let state = repo.0.lock().unwrap();
    assert_eq!(state.jobs.len(), 3);
    assert_eq!(state.leaf.as_ref().unwrap().verify_attempts_used, 1);
}

#[tokio::test]
async fn verify_draft_routes_through_unified_l1_draft_and_never_commits() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());

    // Without a unified verifier configured, both submit_proof and verify_draft fail closed.
    let disabled = ExternalVerifierBridge::new(
        repo.clone(),
        FakeApi::new(
            false,
            Ok(TrustedJobStatus::Pending {
                state: "queued".into(),
            }),
        ),
    );
    assert!(matches!(
        disabled
            .dispatch_mcp_proof(sample_dispatch(
                "submit_proof",
                Some("sub-final"),
                &"a".repeat(64)
            ))
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));

    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::DraftCompleted {
            outcome: "passed".into(),
            failure_class: None,
            detail: None,
            worker_id: Some("draft-112233445566".into()),
            peak_rss_mb: None,
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    // Draft verification routes to unified server with capability=lean4:l1-draft & allow_sorry=true and NEVER commits.
    let mut draft = sample_dispatch("verify_draft", Some("sub-draft"), &"c".repeat(64));
    draft.imports = Some(vec!["Mathlib.Data.Nat.Prime.Basic".into()]);
    let job = bridge.dispatch_mcp_proof(draft).await.unwrap();
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Draft, ImportProfile::MathlibSubmoduleOnly),
        1
    );
    {
        let sent = api.enqueued_payloads.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].request.capability, "lean4:l1-draft");
        assert!(sent[0].allow_sorry);
        assert_eq!(sent[0].submitter_member_id.as_deref(), Some("Ada"));
    }
    let done = bridge
        .poll_mcp_job(&job.job_id, 110.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    let parsed: Value = serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["verified"], false);
    assert_eq!(parsed["trusted"], false);
    assert_eq!(parsed["draft_only"], true);
    assert_eq!(parsed["verifier_worker_id"], "draft-112233445566");
    assert_eq!(parsed["errors"], json!([]));
    assert_eq!(
        parsed["verifiable_fact"],
        "Lean elaborated a draft with placeholders permitted"
    );
    assert!(repo.0.lock().unwrap().committed_nodes.is_empty());

    // Rejected drafts surface Lean diagnostics (`errors`, `diagnostic`, `lean_error_digest`).
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::DraftCompleted {
        outcome: "failed".into(),
        failure_class: Some("proof_rejected".into()),
        detail: Some("/tmp/proof.lean:8:4: error: type mismatch\n  expected Nat".into()),
        worker_id: Some("draft-112233445566".into()),
        peak_rss_mb: None,
    });
    let rejected_job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "verify_draft",
            Some("sub-draft-rejected"),
            &"d".repeat(64),
        ))
        .await
        .unwrap();
    let rejected_done = bridge
        .poll_mcp_job(&rejected_job.job_id, 112.0)
        .await
        .unwrap()
        .unwrap();
    let rejected_parsed: Value =
        serde_json::from_str(rejected_done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(rejected_parsed["ok"], false);
    assert_eq!(rejected_parsed["execution_class"], "PROOF_REJECTED");
    assert_eq!(
        rejected_parsed["errors"],
        json!(["/tmp/proof.lean:8:4: error: type mismatch\n  expected Nat"])
    );
    assert_eq!(
        rejected_parsed["lean_error_digest"],
        "/tmp/proof.lean:8:4: error: type mismatch expected Nat"
    );
    assert_eq!(
        rejected_parsed["verifiable_fact"],
        "Lean rejected the generated source"
    );

    // Non-Lean backend tasks MUST be rejected before dispatch.
    repo.0.lock().unwrap().leaf.as_mut().unwrap().backend = "mock".into();
    assert!(matches!(
        bridge
            .dispatch_mcp_proof(sample_dispatch(
                "verify_draft",
                Some("sub-mock"),
                &"e".repeat(64)
            ))
            .await,
        Err(DomainError::BadRequest(_))
    ));
}

#[tokio::test]
async fn v4_delivery_reconciler_anchors_work_spec_skips_stale_and_defers_with_rotation() {
    reconcile_delivery_after_outage(false).await;
}

#[tokio::test]
async fn v4_delivery_accepted_during_outage_dispatches_once_after_recovery() {
    reconcile_delivery_after_outage(true).await;
}

async fn reconcile_delivery_after_outage(accept_during_outage: bool) {
    let spec = json!({
        "frozen_statement": "theorem demo : 2 + 2 = 4",
        "imports": ["Init"],
        "allowed_imports": ["Init"]
    });
    let valid_json = r#"{"frozen_statement":"theorem demo : 2 + 2 = 4","imports":["Init"],"kind":"leaf_proof","proof_body":"by decide","source":null,"verification_status":"unverified","work_version":1}"#;
    let forged_json = r#"{"frozen_statement":"theorem fake : True","imports":["Init"],"kind":"leaf_proof","proof_body":"by trivial","work_version":1}"#;

    let valid_cand = DeliveryVerificationCandidate {
        project_id: "alpha".into(),
        delivery_id: "del-1".into(),
        work_id: "w-1".into(),
        work_version: 1,
        current_work_version: 1,
        bench_id: "lean4-proof".into(),
        manifest_version: "0.1.0".into(),
        delivery_kind: "leaf_proof".into(),
        capability: "lean4:l1".into(),
        environment_id: String::new(),
        verifier_request_id: String::new(),
        verifier_request_json: None,
        delivery_content_sha256: hex::encode(Sha256::digest(valid_json.as_bytes())),
        verifier_content_sha256: None,
        dispatch_state: "pending_dispatch".into(),
        content: valid_json.into(),
        work_spec: spec.clone(),
        work_status: "SUBMITTED".into(),
        review_status: "pending".into(),
        bench_enabled: true,
    };
    let forged_cand = DeliveryVerificationCandidate {
        delivery_id: "del-forged".into(),
        content: forged_json.into(),
        delivery_content_sha256: hex::encode(Sha256::digest(forged_json.as_bytes())),
        ..valid_cand.clone()
    };
    let stale_cand = DeliveryVerificationCandidate {
        delivery_id: "del-stale".into(),
        work_version: 1,
        current_work_version: 2,
        review_status: "needs_revision".into(),
        ..valid_cand.clone()
    };

    let repo = MemRepo::default();
    repo.0
        .lock()
        .unwrap()
        .deliveries
        .extend([stale_cand, forged_cand, valid_cand]);

    // When verifier is down, stale is skipped, forged is rejected/skipped, and valid rotates/defers.
    let down_api = Arc::new(FakeApi {
        draft: None,
        trusted_enabled: true,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        trusted_enqueues: Mutex::new(vec![]),
        enqueued_payloads: Mutex::new(vec![]),
        fail_enqueue: true,
        enqueue_gate: None,
    });
    let bridge_down = ExternalVerifierBridge::new(repo.clone(), down_api);
    assert_eq!(bridge_down.reconcile_delivery_verifications().await, 1);
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-stale".into())),
        Some(&("skipped".into(), "unverified".into()))
    );
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-forged".into())),
        Some(&("skipped".into(), "unverified".into()))
    );
    assert_eq!(
        repo.0.lock().unwrap().touched_deliveries,
        vec![("alpha".into(), "del-1".into())]
    );

    // Manual review finishes during the outage, before the first successful enqueue.
    if accept_during_outage {
        let mut state = repo.0.lock().unwrap();
        let delivery = state
            .deliveries
            .iter_mut()
            .find(|d| d.delivery_id == "del-1")
            .unwrap();
        assert_eq!(delivery.dispatch_state, "pending_dispatch");
        delivery.review_status = "accepted".into();
        delivery.work_status = "ACCEPTED".into();
    }

    // Once verifier recovers, pass 1 dispatches valid delivery, pass 2 marks verified.
    let up_api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome":"passed","trusted":true}),
        }),
    );
    let bridge_up = ExternalVerifierBridge::new(repo.clone(), up_api.clone());
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 1);
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 1);
    assert_eq!(bridge_up.reconcile_delivery_verifications().await, 0);
    assert_eq!(up_api.trusted_enqueues.lock().unwrap().len(), 1);
    assert_eq!(
        bridge_up
            .import_metrics
            .count(ImportPath::Delivery, ImportProfile::StdlibOnly),
        1
    );
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .delivery_outcomes
            .get(&("alpha".into(), "del-1".into())),
        Some(&("completed".into(), "verified".into()))
    );
}

#[tokio::test]
async fn trusted_reservation_waits_for_ack_and_recovers_if_ack_was_lost() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        draft: None,
        trusted_enabled: true,
        trusted_status: Mutex::new(Err(DomainError::NotFound("not yet enqueued".into()))),
        trusted_enqueues: Mutex::new(vec![]),
        enqueued_payloads: Mutex::new(vec![]),
        fail_enqueue: false,
        enqueue_gate: Some(tokio::sync::Notify::new()),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_dispatch("submit_proof", Some("slow"), &"a".repeat(64));
    let (sent, reservation) = tokio::join!(
        biased;
        bridge.dispatch_mcp_proof(input.clone()),
        async {
            // No network acknowledgement yet. Neither the sweep, GET nor a
            // duplicate submission should consume the transient 404.
            let job = repo.list_pending_external_jobs(1).await.unwrap().pop().unwrap();
            assert_eq!(bridge.reconcile_pending_mcp_jobs(102.0).await, 0);
            assert!(bridge.poll_mcp_job(&job.job_id, 103.0).await.unwrap().unwrap().pending);
            assert!(bridge.dispatch_mcp_proof(input).await.unwrap().pending);
            api.enqueue_gate.as_ref().unwrap().notify_one();
            job
        }
    );
    let job = sent.unwrap();
    assert_eq!(job.job_id, reservation.job_id);
    let request_id = api.trusted_enqueues.lock().unwrap()[0].clone();
    let stored = repo.get_external_job(&job.job_id).await.unwrap().unwrap();
    assert_eq!(stored.verifier_request_id, request_id);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);

    // A crash after remote acceptance can leave only the reservation.
    repo.0
        .lock()
        .unwrap()
        .jobs
        .insert(job.job_id.clone(), reservation);
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        verified: true,
        failure_class: None,
        receipt_json: json!({}),
    });
    let recovered = bridge
        .poll_mcp_job(&job.job_id, 140.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!recovered.pending);
    assert_eq!(repo.0.lock().unwrap().committed_nodes.len(), 1);
}

fn sample_decomp_input(
    operation: &str,
    sub_id: Option<&str>,
    digest: &str,
) -> McpDecompositionDispatchInput {
    McpDecompositionDispatchInput {
        commit_req: CommitDecompositionRequest {
            operation: operation.into(),
            parent_node_id: "n-1".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: sub_id.map(|_| 2),
            expected_version: None,
            glue_proof:
                "by\n  have h1 : 4 = 2 + 2 := by exact micro_0123456789abcdef_1\n  exact h1.symm"
                    .into(),
            glue_helpers: String::new(),
            parent_imports: vec![],
            children: vec![ChildNodeSpec {
                node_id: "micro_0123456789abcdef_1".into(),
                hole_name: Some("h1".into()),
                statement: "4 = 2 + 2".into(),
                imports: vec![],
                depends_on: vec![],
                difficulty: "chore".into(),
                ..Default::default()
            }],
            shared_child_ids: vec![],
            keep_child_id: None,
            keep_fallback: "rollback".into(),
            allowed_tiers: vec![],
            max_active_leases_per_member: Some(4),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            submission_id: sub_id.map(str::to_string),
            request_digest: sub_id.map(|_| digest.to_string()),
            now: 100.0,
        },
        submitted_imports: None,
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        explicit_submission: sub_id.is_some(),
        request_digest: digest.to_string(),
        auth: crate::auth::AuthContext::default(),
        model_tiers: crate::live::ModelTierCatalog::default(),
    }
}

fn selected_api() -> Arc<FakeApi> {
    let mut api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    Arc::get_mut(&mut api).unwrap().draft = Some(TrustedJobStatus::DraftCompleted {
        outcome: "passed".into(),
        failure_class: None,
        detail: None,
        worker_id: None,
        peak_rss_mb: None,
    });
    api
}

fn formal_result(pass: bool) -> TrustedJobStatus {
    TrustedJobStatus::Completed {
        outcome: if pass { "passed" } else { "failed" }.into(),
        verified: pass,
        trusted: true,
        failure_class: None,
        receipt_json: json!({}),
    }
}

#[tokio::test]
async fn auto_close_replays_selection_after_restart_and_checks_version() {
    for changed in [false, true] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = selected_api();
        let input = sample_decomp_input("submit_skeleton", Some("sk-auto"), &"c".repeat(64));
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO);
        assert!(matches!(
            bridge.dispatch_mcp_decomposition(input.clone()).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        {
            let state = repo.0.lock().unwrap();
            assert!(state.committed_decomps.is_empty());
            let job = state.jobs.values().next().unwrap();
            assert_eq!(job.request_digest, input.request_digest);
            let selection: Value = serde_json::from_str(&job.payload_json).unwrap();
            assert_eq!(
                selection["original"]["glue_proof"],
                input.commit_req.glue_proof
            );
            assert_eq!(
                selection["auto_close"][0],
                input.commit_req.children[0].node_id
            );
        }
        let sent = api.enqueued_payloads.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].request.capability, "lean4:l1-draft");
        assert!(!sent[0].allow_sorry);
        assert_eq!(sent[1].request.bench_id, "lean4-proof");
        assert!(!sent[1].signatures[0].contains("micro_"));
        if changed {
            repo.0.lock().unwrap().leaf.as_mut().unwrap().node_version += 1;
        }
        let restarted = FakeApi::new(true, Ok(formal_result(true)));
        let bridge = ExternalVerifierBridge::new(repo.clone(), restarted.clone());
        let result = bridge.dispatch_mcp_decomposition(input.clone()).await;
        if changed {
            assert!(matches!(result, Err(DomainError::Conflict(_))));
            assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
        } else {
            assert!(matches!(result, Ok(McpDecompositionOutcome::Committed(_))));
            let replay = bridge.dispatch_mcp_decomposition(input).await.unwrap();
            assert!(matches!(replay, McpDecompositionOutcome::Committed(o) if o.replayed));
            let state = repo.0.lock().unwrap();
            assert_eq!(state.committed_decomps.len(), 1);
            let committed = &state.committed_decomps[0];
            assert!(committed.children.is_empty());
            let rebuilt = assemble_leaf_obligation(
                &sample_leaf(),
                &committed.glue_proof,
                &committed.glue_helpers,
                Some(&committed.parent_imports),
            )
            .unwrap();
            assert_eq!(rebuilt.source, sent[1].source);
        }
        assert!(restarted.trusted_enqueues.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn auto_close_draft_false_positive_requires_fresh_original_verdict() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = selected_api();
    *api.trusted_status.lock().unwrap() = Ok(formal_result(false));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("sk-false"), &"d".repeat(64));
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
    let sent = api.enqueued_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 3);
    assert_ne!(sent[1].request.request_id, sent[2].request.request_id);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Draft, ImportProfile::MathlibRoot),
        1
    );
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Decompose, ImportProfile::MathlibRoot),
        2
    );
    assert!(sent[2].signatures[0].contains("micro_"));
    *api.trusted_status.lock().unwrap() = Ok(formal_result(true));
    bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let state = repo.0.lock().unwrap();
    let committed = &state.committed_decomps[0];
    assert_eq!(committed.children.len(), 1);
    assert_eq!(committed.glue_proof, input.commit_req.glue_proof);
    assert!(committed.glue_helpers.is_empty());
}

#[tokio::test]
async fn auto_close_keeps_shared_and_parent_hypotheses_out_of_drafts() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.deps.push(LeafDependencyStatement {
        node_id: "parentDep".into(),
        statement: "1 ≤ 2".into(),
        imports: vec![],
    });
    repo.0.lock().unwrap().leaf = Some(leaf);
    repo.0
        .lock()
        .unwrap()
        .shared_children
        .push(LeafDependencyStatement {
            node_id: "shared".into(),
            statement: "3 < 5".into(),
            imports: vec![],
        });
    let api = selected_api();
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let mut input = sample_decomp_input("submit_refinement", Some("ref-shared"), &"f".repeat(64));
    input.commit_req.shared_child_ids = vec!["shared".into()];
    input.commit_req.glue_helpers = "theorem inGlue : True := trivial".into();
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let sent = api.enqueued_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    for name in ["inGlue", "shared", "parentDep"] {
        assert!(!sent[0].source.contains(name));
        assert!(sent[1].source.contains(name));
    }
    assert_eq!(sent[1].request.bench_id, "lean4-proof");
    repo.0.lock().unwrap().shared_children.clear();
    *api.trusted_status.lock().unwrap() = Ok(formal_result(true));
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input).await,
        Err(DomainError::Conflict(_))
    ));
    let state = repo.0.lock().unwrap();
    assert!(state.committed_decomps.is_empty());
    assert!(!state.jobs.values().next().unwrap().pending);
}

#[tokio::test]
async fn auto_close_draft_timeout_preserves_original_obligation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let mut api = FakeApi::new(true, Ok(formal_result(true)));
    Arc::get_mut(&mut api).unwrap().draft = Some(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_decomp_input("submit_skeleton", Some("sk-slow"), &"e".repeat(64));
    bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let state = repo.0.lock().unwrap();
    assert_eq!(
        state.committed_decomps[0].glue_proof,
        input.commit_req.glue_proof
    );
    assert_eq!(state.committed_decomps[0].children.len(), 1);
    assert_eq!(api.enqueued_payloads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn decomposition_commits_on_trusted_pass_and_replays_after_decomposed() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome": "passed", "trusted": true}),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("skel-1"), &"b".repeat(64));

    for (op, statement, code) in [
        ("submit_skeleton", "(2+2 = 4)", "REFLECTOR_PARENT_COPY"),
        ("submit_refinement", "True", "REFLECTOR_EMPTY_GOAL"),
    ] {
        let mut bad = sample_decomp_input(op, Some("bad-split"), &"a".repeat(64));
        bad.commit_req.children[0].statement = statement.into();
        let err = bridge.dispatch_mcp_decomposition(bad).await.unwrap_err();
        assert!(
            matches!(err, DomainError::BadRequest(ref msg) if msg.contains(code)),
            "{err:?}"
        );
        assert!(api.trusted_enqueues.lock().unwrap().is_empty());
    }

    let first = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let McpDecompositionOutcome::Committed(outcome) = first else {
        panic!("expected committed decomposition, got {first:?}");
    };
    assert_eq!(outcome.status, "DECOMPOSED");
    assert!(!outcome.replayed);
    assert_eq!(outcome.children.len(), 1);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    // Inherited Mathlib imports applied to both parent and child when omitted.
    let committed = repo.0.lock().unwrap().committed_decomps[0].clone();
    assert_eq!(committed.parent_imports, vec!["Mathlib".to_string()]);
    assert_eq!(committed.children[0].imports, vec!["Mathlib".to_string()]);

    // Replay after parent transitioned to DECOMPOSED returns replayed=true without re-enqueueing.
    let replay = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Committed(replayed) = replay else {
        panic!("expected replayed committed outcome, got {replay:?}");
    };
    assert!(replayed.replayed);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Decompose, ImportProfile::MathlibRoot),
        1
    );
}

#[tokio::test]
async fn decomposition_rejects_broken_glue_with_diagnostics_without_committing() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "failed".into(),
            trusted: true,
            failure_class: Some("lean_error".into()),
            verified: false,
            receipt_json: json!({
                "outcome": "failed",
                "trusted": true,
                "detail": "Target.lean:5:2: error: type mismatch"
            }),
        }),
    );
    let bridge =
        ExternalVerifierBridge::new(repo.clone(), api).with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("skel-bad"), &"c".repeat(64));

    let res = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Rejected(payload) = res else {
        panic!("expected rejected glue outcome, got {res:?}");
    };
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["execution_class"], "PROOF_REJECTED");
    assert!(payload["diagnostic"]
        .as_str()
        .unwrap()
        .contains("type mismatch"));
    assert_eq!(payload["errors"].as_array().unwrap().len(), 1);
    // Node must remain LEASED and uncommitted.
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
    assert_eq!(
        repo.0.lock().unwrap().leaf.as_ref().unwrap().status,
        "LEASED"
    );
}

#[tokio::test]
async fn implicit_refinement_replays_the_successful_retry_after_parent_settlement() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(true, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_refinement", None, &"f".repeat(64));
    let err = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::ServiceUnavailable(ref m) if m.contains("infrastructure")));
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome": "passed", "trusted": true}),
    });
    for replayed in [false, true] {
        let result = bridge
            .dispatch_mcp_decomposition(input.clone())
            .await
            .unwrap();
        let McpDecompositionOutcome::Committed(outcome) = result else {
            panic!("expected committed outcome, got {result:?}");
        };
        assert_eq!(outcome.replayed, replayed);
    }
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 2);
    assert_eq!(repo.0.lock().unwrap().committed_decomps.len(), 1);
}

#[tokio::test]
async fn decomposition_returns_pending_when_slow_then_settles_on_retry() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "running".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_refinement", None, &"d".repeat(64));

    // First call times out inline wait -> returns retryable pending error without committing.
    let pending_err = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(pending_err, DomainError::ServiceUnavailable(ref m) if m.contains("glue verification pending")),
        "unexpected error: {pending_err:?}"
    );
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());

    // Trusted verifier finishes and background sweep settles the job.
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome": "passed", "trusted": true}),
    });
    assert_eq!(bridge.reconcile_pending_mcp_jobs(110.0).await, 1);
    assert_eq!(repo.0.lock().unwrap().committed_decomps.len(), 1);

    // Caller retries with the exact original implicit args -> receives committed outcome.
    let settled = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Committed(outcome) = settled else {
        panic!("expected committed outcome on retry, got {settled:?}");
    };
    assert!(outcome.replayed);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn decomposition_fails_closed_when_external_verifier_unconfigured() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(false, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_decomp_input("submit_skeleton", Some("skel-untrusted"), &"e".repeat(64));

    let err = bridge.dispatch_mcp_decomposition(input).await.unwrap_err();
    assert!(matches!(err, DomainError::ServiceUnavailable(_)));
    assert!(api.trusted_enqueues.lock().unwrap().is_empty());
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
}

#[tokio::test]
async fn verify_draft_never_reports_verified_or_trusted() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome": "passed", "trusted": true}),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let job = bridge
        .dispatch_mcp_proof(sample_dispatch(
            "verify_draft",
            Some("sub-draft-trusted-fallback"),
            &"f".repeat(64),
        ))
        .await
        .unwrap();
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    let done = bridge
        .poll_mcp_job(&job.job_id, 110.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.pending);
    let parsed: Value = serde_json::from_str(done.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["verified"], false);
    assert_eq!(parsed["trusted"], false);
    assert_eq!(parsed["draft_only"], true);
    assert!(repo.0.lock().unwrap().committed_nodes.is_empty());
}

#[tokio::test]
async fn decomposition_keep_hole_populates_allowed_tiers_from_parent_model() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.backend = "mock".into();
    leaf.model_id = "unknown".into();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    let mut input = sample_decomp_input("submit_skeleton", Some("sub-keep-tier"), &"a".repeat(64));
    input.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    input.commit_req.allowed_tiers.clear();

    let outcome = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed(_)));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].allowed_tiers, vec!["C".to_string()]);
}

#[tokio::test]
async fn refinement_keep_child_populates_allowed_tiers_from_parent_model() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.backend = "mock".into();
    leaf.model_id = "unknown".into();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    let mut input =
        sample_decomp_input("submit_refinement", Some("ref-keep-tier"), &"a".repeat(64));
    input.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    input.commit_req.allowed_tiers.clear();

    let outcome = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed(_)));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].operation, "submit_refinement");
    assert_eq!(
        committed[0].keep_child_id.as_deref(),
        Some("micro_0123456789abcdef_1")
    );
    assert_eq!(committed[0].allowed_tiers, vec!["C".to_string()]);

    // An empty persisted model_id is treated as unknown (tier C) as well.
    repo.0
        .lock()
        .unwrap()
        .leaf
        .as_mut()
        .unwrap()
        .model_id
        .clear();
    let mut empty_model = sample_decomp_input(
        "submit_refinement",
        Some("ref-keep-empty-model"),
        &"b".repeat(64),
    );
    empty_model.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    empty_model.commit_req.allowed_tiers.clear();
    let outcome = bridge
        .dispatch_mcp_decomposition(empty_model)
        .await
        .unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed(_)));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 2);
    assert_eq!(committed[1].operation, "submit_refinement");
    assert_eq!(committed[1].allowed_tiers, vec!["C".to_string()]);
}

#[tokio::test]
async fn decomposition_inline_wait_caps_total_budget_and_preserves_job_id() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        draft: None,
        trusted_enabled: true,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        trusted_enqueues: Mutex::new(vec![]),
        enqueued_payloads: Mutex::new(vec![]),
        fail_enqueue: false,
        enqueue_gate: Some(tokio::sync::Notify::new()),
    });
    let api_trigger = api.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        api_trigger.enqueue_gate.as_ref().unwrap().notify_one();
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api)
        .with_glue_inline_wait(Duration::from_millis(40));
    let err = bridge
        .dispatch_mcp_decomposition(sample_decomp_input(
            "submit_skeleton",
            Some("sub-budget-cap"),
            &"b".repeat(64),
        ))
        .await
        .unwrap_err();
    match err {
        DomainError::ServiceUnavailable(msg) => {
            assert!(msg.contains("job_id=vj_"), "expected job_id in: {msg}");
            assert!(
                msg.contains("lease_epoch=2"),
                "expected lease_epoch in: {msg}"
            );
        }
        other => panic!("expected ServiceUnavailable with job_id, got {other:?}"),
    }
}

fn sample_pending_job(
    job_id: &str,
    operation: &str,
    request_id: &str,
    payload_json: &str,
    updated_at: f64,
) -> ExternalVerificationJobRecord {
    let req = VerifierRequestEnvelope {
        schema_version: 1,
        request_id: request_id.into(),
        project_id: "t-1".into(),
        bench_id: if operation == "submit_proof" {
            "lean4-proof".into()
        } else {
            "lean4-glue".into()
        },
        manifest_version: "1".into(),
        work_id: "n-1".into(),
        work_version: 1,
        delivery_id: job_id.into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        content_sha256: "a".repeat(64),
    };
    ExternalVerificationJobRecord {
        job_id: job_id.into(),
        operation: operation.into(),
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        node_version: 1,
        lease_epoch: 2,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        submission_id: format!("sub-{job_id}"),
        explicit_submission: true,
        request_digest: "b".repeat(64),
        payload_json: payload_json.into(),
        verifier_target: "trusted".into(),
        verifier_request_id: request_id.into(),
        verifier_request_json: serde_json::to_string(&req).unwrap(),
        status: "QUEUED".into(),
        pending: true,
        result_json: None,
        created_at: 100.0,
        updated_at,
    }
}

#[tokio::test]
async fn corrupt_payload_json_completes_as_terminal_non_retryable_fault() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());

    let jobs = [
        sample_pending_job(
            "vj_00000000000000000000000000000001",
            "submit_proof",
            "pmjob-proof-corrupt",
            "{not valid json",
            100.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000002",
            "submit_refinement",
            "pmjob-ref-corrupt",
            "{}",
            101.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000003",
            "submit_skeleton",
            "pmjob-skel-corrupt",
            "not-json-at-all",
            102.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000004",
            "submit_skeleton",
            "pminline-corrupt-pass",
            "{corrupt inline plan",
            103.0,
        ),
    ];
    {
        let mut state = repo.0.lock().unwrap();
        for job in &jobs {
            state.jobs.insert(job.job_id.clone(), job.clone());
        }
    }

    let api = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    let settled = bridge.reconcile_pending_mcp_jobs(110.0).await;
    assert_eq!(settled, 4);
    assert!(repo
        .list_pending_external_jobs(64)
        .await
        .unwrap()
        .is_empty());

    // Also cover `settle_inline_plan` entered via `TrustedJobStatus::Exhausted`.
    let exhausted_inline = sample_pending_job(
        "vj_00000000000000000000000000000005",
        "submit_refinement",
        "pminline-corrupt-exhausted",
        "{\"unexpected\":true}",
        104.0,
    );
    repo.0
        .lock()
        .unwrap()
        .jobs
        .insert(exhausted_inline.job_id.clone(), exhausted_inline.clone());
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Exhausted);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(112.0).await, 1);
    assert!(repo
        .list_pending_external_jobs(64)
        .await
        .unwrap()
        .is_empty());

    let state = repo.0.lock().unwrap();
    assert!(state.committed_nodes.is_empty());
    assert!(state.committed_decomps.is_empty());
    for job_id in jobs
        .iter()
        .map(|j| j.job_id.as_str())
        .chain(std::iter::once(exhausted_inline.job_id.as_str()))
    {
        let stored = state.jobs.get(job_id).unwrap();
        assert!(!stored.pending, "job {job_id} must leave pending queue");
        assert_eq!(stored.status, "DONE");
        let result: Value = serde_json::from_str(stored.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["execution_class"], "CORRUPT_PAYLOAD");
        assert_eq!(result["error_code"], "CORRUPT_PAYLOAD");
        assert_eq!(result["retryable"], false);
    }
}

#[tokio::test]
async fn reconcile_pending_mcp_jobs_rotates_failing_jobs_to_prevent_head_of_line_starvation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());

    let valid_payload =
        json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[1,2,3]})
            .to_string();
    {
        let mut state = repo.0.lock().unwrap();
        // Fill the entire LIMIT 64 window with older failing jobs (`updated_at = 100.0`).
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            state.fail_commit_job_ids.insert(job_id.clone());
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-fail-{idx}"),
                    &valid_payload,
                    100.0,
                ),
            );
        }
        // Place two healthy jobs behind the 64 failing jobs (`updated_at = 105.0`).
        for idx in 64..66 {
            let job_id = format!("vj_{idx:032x}");
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-ok-{idx}"),
                    &valid_payload,
                    105.0,
                ),
            );
        }
    }

    let api = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);

    // Sweep 1 hits the 64 failing jobs, touches every one past 105.0, and settles 0.
    assert_eq!(bridge.reconcile_pending_mcp_jobs(110.0).await, 0);
    {
        let state = repo.0.lock().unwrap();
        assert_eq!(state.touched_jobs.len(), 64);
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            assert!(
                state.jobs[&job_id].updated_at >= 110.0,
                "failing job {job_id} must rotate past healthy jobs"
            );
        }
    }

    // Sweep 2 picks the two healthy jobs first (updated_at = 105.0 < 110.0) and settles both.
    assert_eq!(bridge.reconcile_pending_mcp_jobs(111.0).await, 2);
    {
        let state = repo.0.lock().unwrap();
        for idx in 64..66 {
            let job_id = format!("vj_{idx:032x}");
            assert!(
                !state.jobs[&job_id].pending,
                "healthy job {job_id} must not be starved"
            );
            assert_eq!(state.jobs[&job_id].status, "DONE");
        }
    }

    // Even when the caller's clock does not advance (`now <= prev_updated_at`),
    // failing jobs still strictly advance `updated_at` so healthy ties are never starved.
    let same_ts_repo = MemRepo::default();
    same_ts_repo.0.lock().unwrap().leaf = Some(sample_leaf());
    {
        let mut state = same_ts_repo.0.lock().unwrap();
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            state.fail_commit_job_ids.insert(job_id.clone());
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-same-{idx}"),
                    &valid_payload,
                    200.0,
                ),
            );
        }
        let healthy_id = format!("vj_{:032x}", 0xff);
        state.jobs.insert(
            healthy_id.clone(),
            sample_pending_job(
                &healthy_id,
                "submit_proof",
                "pmjob-same-ok",
                &valid_payload,
                200.0,
            ),
        );
    }
    let same_ts_bridge = ExternalVerifierBridge::new(
        same_ts_repo.clone(),
        FakeApi::new(true, Ok(formal_result(true))),
    );
    assert_eq!(same_ts_bridge.reconcile_pending_mcp_jobs(200.0).await, 0);
    assert_eq!(same_ts_bridge.reconcile_pending_mcp_jobs(200.0).await, 1);
    assert!(!same_ts_repo.0.lock().unwrap().jobs[&format!("vj_{:032x}", 0xff)].pending);
}

#[test]
fn commit_decomposition_request_deserializes_with_defaulted_optional_fields() {
    let minimal_legacy_json = json!({
        "operation": "submit_skeleton",
        "parent_node_id": "n-1",
        "agent_id": "Ada:1",
        "member_key": "Ada",
        "glue_proof": "by exact h1",
        "lease_ttl_seconds": 1800.0,
        "initial_activity_ttl_seconds": 600.0
    })
    .to_string();
    let parsed: CommitDecompositionRequest = serde_json::from_str(&minimal_legacy_json).unwrap();
    assert_eq!(parsed.operation, "submit_skeleton");
    assert_eq!(parsed.parent_node_id, "n-1");
    assert!(parsed.lease_epoch.is_none());
    assert!(parsed.expected_version.is_none());
    assert!(parsed.glue_helpers.is_empty());
    assert!(parsed.parent_imports.is_empty());
    assert!(parsed.children.is_empty());
    assert!(parsed.shared_child_ids.is_empty());
    assert!(parsed.keep_child_id.is_none());
    assert!(parsed.keep_fallback.is_empty());
    assert!(parsed.allowed_tiers.is_empty());
    assert!(parsed.max_active_leases_per_member.is_none());
    assert_eq!(parsed.input_tokens, 0);
    assert_eq!(parsed.output_tokens, 0);
    assert_eq!(parsed.total_tokens, 0);
    assert!(parsed.submission_id.is_none());
    assert!(parsed.request_digest.is_none());

    // Truly corrupt / missing required identity fields still fail deserialization.
    assert!(serde_json::from_str::<CommitDecompositionRequest>("{}").is_err());
    assert!(serde_json::from_str::<CommitDecompositionRequest>("{broken").is_err());
}

#[tokio::test]
async fn verify_draft_infra_fault_and_permanent_fault_refund_attempts_while_compiler_checked_and_submit_proof_do_not(
) {
    let cases: [(&str, Result<TrustedJobStatus, DomainError>, i32); 9] = [
        (
            "draft_env_fault",
            Ok(TrustedJobStatus::DraftCompleted {
                outcome: "infra_fault".into(),
                failure_class: Some("environment".into()),
                detail: Some("failed to create thread".into()),
                worker_id: Some("w-1".into()),
                peak_rss_mb: None,
            }),
            0,
        ),
        (
            "draft_resource_limit",
            Ok(TrustedJobStatus::DraftCompleted {
                outcome: "infra_fault".into(),
                failure_class: Some("resource_limit".into()),
                detail: Some("oom".into()),
                worker_id: Some("w-1".into()),
                peak_rss_mb: None,
            }),
            0,
        ),
        (
            "draft_timeout",
            Ok(TrustedJobStatus::DraftCompleted {
                outcome: "infra_fault".into(),
                failure_class: Some("timeout".into()),
                detail: Some("timed out".into()),
                worker_id: Some("w-1".into()),
                peak_rss_mb: None,
            }),
            0,
        ),
        (
            "completed_infra_fault",
            Ok(TrustedJobStatus::Completed {
                outcome: "infra_fault".into(),
                trusted: false,
                failure_class: Some("environment".into()),
                verified: false,
                receipt_json: json!({"detail": "worker env fault"}),
            }),
            0,
        ),
        ("exhausted", Ok(TrustedJobStatus::Exhausted), 0),
        (
            "not_found_404",
            Err(DomainError::NotFound("expired".into())),
            0,
        ),
        (
            "receipt_invalid",
            Err(DomainError::Internal("bad signature".into())),
            0,
        ),
        (
            "draft_failed_compiler_checked",
            Ok(TrustedJobStatus::DraftCompleted {
                outcome: "failed".into(),
                failure_class: None,
                detail: Some("type mismatch".into()),
                worker_id: Some("w-1".into()),
                peak_rss_mb: None,
            }),
            1,
        ),
        (
            "draft_passed_compiler_checked",
            Ok(TrustedJobStatus::DraftCompleted {
                outcome: "passed".into(),
                failure_class: None,
                detail: None,
                worker_id: Some("w-1".into()),
                peak_rss_mb: None,
            }),
            1,
        ),
    ];

    for (label, status, expected_used) in cases {
        let repo = MemRepo::default();
        let mut leaf = sample_leaf();
        leaf.max_verify_attempts = Some(1);
        leaf.verify_attempts_used = 1;
        repo.0.lock().unwrap().leaf = Some(leaf);
        let job_id = format!("vj_{:032x}", 0x7630);
        repo.0.lock().unwrap().jobs.insert(
            job_id.clone(),
            sample_pending_job(&job_id, "verify_draft", "pmjob-763", "{}", 100.0),
        );
        let api = FakeApi::new(true, status);
        let bridge = ExternalVerifierBridge::new(repo.clone(), api);
        let settled = bridge.poll_mcp_job(&job_id, 110.0).await.unwrap().unwrap();
        assert!(!settled.pending, "{label}");
        let used = repo
            .0
            .lock()
            .unwrap()
            .leaf
            .as_ref()
            .unwrap()
            .verify_attempts_used;
        assert_eq!(used, expected_used, "{label}");

        // Replay must never double-refund even if a subsequent draft consumed an attempt.
        repo.0
            .lock()
            .unwrap()
            .leaf
            .as_mut()
            .unwrap()
            .verify_attempts_used = 1;
        let replayed = bridge.poll_mcp_job(&job_id, 111.0).await.unwrap().unwrap();
        assert!(!replayed.pending, "{label} replay");
        assert_eq!(
            repo.0
                .lock()
                .unwrap()
                .leaf
                .as_ref()
                .unwrap()
                .verify_attempts_used,
            1,
            "{label} replay must not decrement"
        );
    }

    // `submit_proof` infra fault must never decrement `verify_attempts_used` spent on prior drafts.
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.verify_attempts_used = 1;
    repo.0.lock().unwrap().leaf = Some(leaf);
    let job_id = format!("vj_{:032x}", 0x7631);
    repo.0.lock().unwrap().jobs.insert(
        job_id.clone(),
        sample_pending_job(&job_id, "submit_proof", "pmjob-763-submit", "{}", 100.0),
    );
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "infra_fault".into(),
            trusted: false,
            failure_class: Some("environment".into()),
            verified: false,
            receipt_json: json!({"detail": "worker env fault"}),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    let settled = bridge.poll_mcp_job(&job_id, 110.0).await.unwrap().unwrap();
    assert!(!settled.pending);
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .leaf
            .as_ref()
            .unwrap()
            .verify_attempts_used,
        1
    );

    // Stale `verify_draft` infra fault from an older lease_epoch must not decrement the new lease.
    let stale_repo = MemRepo::default();
    let mut new_leaf = sample_leaf();
    new_leaf.lease_epoch = 3;
    new_leaf.verify_attempts_used = 1;
    stale_repo.0.lock().unwrap().leaf = Some(new_leaf);
    let stale_job_id = format!("vj_{:032x}", 0x7632);
    let mut stale_job =
        sample_pending_job(&stale_job_id, "verify_draft", "pmjob-stale", "{}", 100.0);
    stale_job.lease_epoch = 2;
    stale_repo
        .0
        .lock()
        .unwrap()
        .jobs
        .insert(stale_job_id.clone(), stale_job);
    let stale_api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::DraftCompleted {
            outcome: "infra_fault".into(),
            failure_class: Some("environment".into()),
            detail: Some("old epoch env fault".into()),
            worker_id: None,
            peak_rss_mb: None,
        }),
    );
    let stale_bridge = ExternalVerifierBridge::new(stale_repo.clone(), stale_api);
    let settled_stale = stale_bridge
        .poll_mcp_job(&stale_job_id, 110.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled_stale.pending);
    assert_eq!(
        stale_repo
            .0
            .lock()
            .unwrap()
            .leaf
            .as_ref()
            .unwrap()
            .verify_attempts_used,
        1
    );
}

#[tokio::test]
async fn auto_close_falls_back_when_rewritten_proof_exceeds_single_node_limit() {
    let repo = MemRepo::default();
    let leaf = sample_leaf();
    let api = selected_api();
    let mut input = sample_decomp_input("submit_skeleton", Some("sk-auto"), &"c".repeat(64));
    let ctx = DecompositionVerificationContext {
        leaf: leaf.clone(),
        shared_children: vec![],
    };
    input.commit_req.glue_helpers = "-- x".into();
    let base_len = crate::verifier::assembly::assemble_glue_obligation(
        &ctx,
        &input.commit_req.children,
        &input.commit_req.glue_proof,
        &input.commit_req.glue_helpers,
        None,
    )
    .unwrap()
    .source
    .len();
    // Pad glue_helpers so the original obligation fits within 2 MiB by 16 bytes,
    // while inlining the auto-closed child adds helpers/bindings that exceed 2 MiB.
    let pad = 2 * 1024 * 1024 - base_len - 16;
    input.commit_req.glue_helpers = format!("-- x{}", "x".repeat(pad));
    let req = input.commit_req.clone();
    {
        let mut state = repo.0.lock().unwrap();
        state.leaf = Some(leaf);
    }
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    {
        let sent = api.enqueued_payloads.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].request.capability, "lean4:l1-draft");
        assert!(sent[1].request.request_id.starts_with("pmjob-"));
        assert_eq!(sent[1].request.bench_id, crate::verifier::LEAN4_BENCH_ID);
    }
    let restarted = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), restarted.clone());
    let result = bridge.dispatch_mcp_decomposition(input.clone()).await;
    assert!(matches!(result, Ok(McpDecompositionOutcome::Committed(_))));
    let state = repo.0.lock().unwrap();
    assert_eq!(state.committed_decomps.len(), 1);
    let committed = &state.committed_decomps[0];
    assert_eq!(committed.children.len(), 1);
    assert_eq!(committed.children[0].node_id, req.children[0].node_id);
    assert_eq!(committed.glue_proof, req.glue_proof);
    assert_eq!(committed.glue_helpers, req.glue_helpers);
    assert!(restarted.trusted_enqueues.lock().unwrap().is_empty());
}

#[tokio::test]
async fn import_hints_preserve_source_digest_permissions_and_submission_replays() {
    let ctx = sample_leaf();
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(ctx.clone());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    for (id, op, imports, auto) in [
        ("inherited", "verify_draft", None, false),
        (
            "explicit",
            "submit_proof",
            Some(vec!["Mathlib".into()]),
            false,
        ),
        (
            "precise",
            "verify_draft",
            Some(vec!["Mathlib.Data.Nat.Prime.Basic".into()]),
            false,
        ),
        ("empty", "verify_draft", Some(vec![]), false),
        ("opt-in", "verify_draft", None, true),
    ] {
        let mut input = sample_dispatch(op, Some(id), &"b".repeat(64));
        input.imports = imports;
        let mut payload = json!({"proof_body":input.proof_body,"helpers":""});
        if let Some(imports) = &input.imports {
            payload["imports"] = json!(imports);
        }
        if auto {
            payload["auto_narrow_init"] = json!(true);
        }
        input.request_digest = crate::mcp::submission_payload_digest(&payload);
        input.payload_json = payload.to_string();
        let expected = assemble_leaf_obligation(
            &ctx,
            &input.proof_body,
            "",
            if auto {
                Some(&[])
            } else {
                input.imports.as_deref()
            },
        )
        .unwrap();
        let (job, hint) = bridge
            .dispatch_mcp_proof_with_hints(input.clone(), auto)
            .await
            .unwrap();
        let sent = api
            .enqueued_payloads
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(sent.source, expected.source);
        if matches!(id, "explicit" | "inherited") {
            assert_eq!(
                sent.request.content_sha256,
                "29bc5cab74884c7fbb072d11ee524c3a218ae502f716a5ae41e3919f349745d9"
            );
        }
        assert_eq!(sent.request.content_sha256, expected.content_sha256);
        assert_eq!(sent.allowed_imports, expected.allowed_imports);
        assert_eq!(sent.signatures, [expected.signature]);
        if matches!(id, "empty" | "precise") {
            assert!(hint.is_none());
        } else {
            let reply = hint.as_ref().unwrap();
            assert_eq!(reply["broad_mathlib_root"], !auto);
            assert_eq!(reply["suggested_imports"], json!([]));
        }
        let stored = repo.0.lock().unwrap().jobs[&job.job_id].clone();
        assert_eq!(stored.request_digest, input.request_digest);
        let saved: Value = serde_json::from_str(&stored.payload_json).unwrap();
        assert_eq!(saved["imports"], json!(expected.effective_imports));
        let (same, replay) = bridge
            .dispatch_mcp_proof_with_hints(input, auto)
            .await
            .unwrap();
        assert_eq!(job.job_id, same.job_id);
        assert_eq!(hint, replay);
    }
    assert_eq!(api.enqueued_payloads.lock().unwrap().len(), 5);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Draft, ImportProfile::None),
        2
    );
}

#[test]
fn import_hints_opt_in_never_rewrites_explicit_final_ambiguous_or_contextual_proofs() {
    let ctx = sample_leaf();
    let mut input = sample_dispatch("verify_draft", None, &"c".repeat(64));
    let unchanged = |ctx: &LeafVerificationContext, input: &McpProofDispatchInput| {
        let (assembled, _) = assemble_with_hint(ctx, input, true).unwrap();
        assert!(assembled.source.starts_with("import Mathlib\n"));
    };
    unchanged(&ctx, &input);
    input.imports = Some(vec!["Secret".into()]);
    assert!(assemble_with_hint(&ctx, &input, true).is_err());
    input.imports = None;
    input.operation = "submit_proof".into();
    unchanged(&ctx, &input);
    input.operation = "verify_draft".into();
    unchanged(
        &LeafVerificationContext {
            shared_prelude: "-- comment".into(),
            ..ctx.clone()
        },
        &input,
    );
    unchanged(
        &LeafVerificationContext {
            deps: vec![LeafDependencyStatement {
                node_id: "d".into(),
                statement: "True".into(),
                imports: vec![],
            }],
            ..ctx.clone()
        },
        &input,
    );
    input.helpers = "-- comment".into();
    unchanged(&ctx, &input);
    input.helpers.clear();
    for body in [
        "by ring",
        "by linarith",
        "by norm_num",
        "by simp [Nat.Prime]",
        "by unknown",
    ] {
        input.proof_body = body.into();
        unchanged(&ctx, &input);
    }
}
