#[derive(Default)]
struct RaceState {
    leaf: Option<LeafVerificationContext>,
    jobs: HashMap<String, ExternalVerificationJobRecord>,
    aborted: Vec<String>,
}

#[derive(Clone, Default)]
struct RaceRepo(Arc<Mutex<RaceState>>);

#[async_trait]
impl ExternalVerifierRepository for RaceRepo {
    async fn load_leaf_verification_context(
        &self,
        node_id: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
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
        _shared_child_ids: &[String],
    ) -> Result<Option<DecompositionVerificationContext>, DataError> {
        let Some(leaf) = self
            .0
            .lock()
            .unwrap()
            .leaf
            .clone()
            .filter(|c| c.node_id == node_id)
        else {
            return Ok(None);
        };
        Ok(Some(DecompositionVerificationContext {
            leaf,
            shared_children: vec![],
        }))
    }

    async fn find_external_job_by_key(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: i32,
        _: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }

    async fn reserve_external_job(
        &self,
        req: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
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
            ..Default::default()
        };
        self.0
            .lock()
            .unwrap()
            .jobs
            .insert(rec.job_id.clone(), rec.clone());
        Ok(ReserveExternalJobOutcome {
            record: rec,
            inserted: true,
        })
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
        _node_id: &str,
        _lease_epoch: i32,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if state.jobs.remove(job_id).is_some() {
            state.aborted.push(job_id.to_owned());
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
        _: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        unimplemented!()
    }
    async fn touch_external_job(&self, _: &str, _: f64) -> Result<(), DataError> {
        Ok(())
    }
    async fn replace_decomposition_plan(
        &self,
        _: &ExternalVerificationJobRecord,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        unimplemented!()
    }
    async fn complete_external_job(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        unimplemented!()
    }
    async fn commit_verified_proof_and_complete_job(
        &self,
        _: &CommitVerifiedProofRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unimplemented!()
    }
    async fn commit_decomposition_and_complete_job(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unimplemented!()
    }
    async fn commit_decomposition_with_metrics_status(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &pm_domain::VerificationMetrics,
        _: f64,
    ) -> Result<(ExternalVerificationJobRecord, bool), DataError> {
        unimplemented!()
    }
    async fn commit_mock_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        unimplemented!()
    }
    async fn skip_superseded_delivery_verifications(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<u64, DataError> {
        unimplemented!()
    }
    async fn list_active_delivery_verifications(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        unimplemented!()
    }
    async fn touch_delivery_verification(&self, _: &str, _: &str) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn mark_delivery_dispatched(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
    async fn record_delivery_verification_outcome(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&Value>,
    ) -> Result<(), DataError> {
        unimplemented!()
    }
}
