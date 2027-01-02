#[derive(Default)]
struct DeliveryMemState {
    deliveries: Vec<DeliveryVerificationCandidate>,
    outcomes: HashMap<(String, String), (String, String, Option<String>)>,
}

#[derive(Clone, Default)]
struct DeliveryMemRepo(Arc<Mutex<DeliveryMemState>>);

#[async_trait]
impl ExternalVerifierRepository for DeliveryMemRepo {
    async fn load_leaf_verification_context(
        &self,
        _: &str,
    ) -> Result<Option<LeafVerificationContext>, DataError> {
        Ok(None)
    }
    async fn load_decomposition_verification_context(
        &self,
        _: &str,
        _: &[String],
    ) -> Result<Option<pm_domain::DecompositionVerificationContext>, DataError> {
        Ok(None)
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
        _: &CreateExternalVerificationJobRequest,
    ) -> Result<ReserveExternalJobOutcome, DataError> {
        unreachable!()
    }
    async fn attach_external_job_request(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        unreachable!()
    }
    async fn abort_reserved_external_job(&self, _: &str, _: &str, _: i32) -> Result<(), DataError> {
        Ok(())
    }
    async fn get_external_job(
        &self,
        _: &str,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }
    async fn list_pending_external_jobs(
        &self,
        _: i64,
    ) -> Result<Vec<ExternalVerificationJobRecord>, DataError> {
        Ok(vec![])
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
        Ok(None)
    }
    async fn complete_external_job(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: bool,
        _: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        Ok(None)
    }
    async fn commit_verified_proof_and_complete_job(
        &self,
        _: &pm_domain::CommitVerifiedProofRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unreachable!()
    }
    async fn commit_decomposition_and_complete_job(
        &self,
        _: &CommitDecompositionRequest,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: f64,
    ) -> Result<ExternalVerificationJobRecord, DataError> {
        unreachable!()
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
        unreachable!()
    }
    async fn commit_mock_decomposition(
        &self,
        _: &CommitDecompositionRequest,
    ) -> Result<pm_domain::CommitDecompositionOutcome, DataError> {
        unreachable!()
    }
    async fn list_active_delivery_verifications(
        &self,
        capability: &str,
        _: &str,
        project_id: Option<&str>,
        _: Option<&str>,
        _: i64,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .deliveries
            .iter()
            .filter(|c| {
                c.capability == capability
                    && project_id.is_none_or(|p| p == c.project_id)
                    && matches!(c.dispatch_state.as_str(), "pending_dispatch" | "dispatched")
            })
            .cloned()
            .collect())
    }
    async fn skip_superseded_delivery_verifications(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<u64, DataError> {
        Ok(0)
    }
    async fn mark_delivery_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        verifier_request_id: &str,
        verifier_request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError> {
        let mut guard = self.0.lock().unwrap();
        if let Some(c) = guard
            .deliveries
            .iter_mut()
            .find(|c| c.project_id == project_id && c.delivery_id == delivery_id)
        {
            c.dispatch_state = "dispatched".into();
            c.environment_id = environment_id.into();
            c.verifier_request_id = verifier_request_id.into();
            c.verifier_request_json = Some(verifier_request_json.into());
            c.verifier_content_sha256 = Some(verifier_content_sha256.into());
        }
        Ok(())
    }
    async fn touch_delivery_verification(&self, _: &str, _: &str) -> Result<(), DataError> {
        Ok(())
    }
    async fn record_delivery_verification_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
        outcome: Option<&str>,
        _: Option<&Value>,
    ) -> Result<(), DataError> {
        let mut guard = self.0.lock().unwrap();
        if let Some(c) = guard
            .deliveries
            .iter_mut()
            .find(|c| c.project_id == project_id && c.delivery_id == delivery_id)
        {
            c.dispatch_state = dispatch_state.into();
        }
        guard.outcomes.insert(
            (project_id.into(), delivery_id.into()),
            (
                dispatch_state.into(),
                verification_status.into(),
                outcome.map(ToOwned::to_owned),
            ),
        );
        Ok(())
    }
}

struct ScopedApi {
    cap: String,
    env: String,
    lean_payloads: Mutex<Vec<VerifierLeanPayload>>,
    runner_payloads: Mutex<Vec<VerifierRunnerPayload>>,
    status: TrustedJobStatus,
}

#[async_trait]
impl ExternalVerifierApi for ScopedApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some((&self.cap, &self.env))
    }
    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.lean_payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }
    async fn enqueue_trusted_runner(
        &self,
        payload: &VerifierRunnerPayload,
    ) -> Result<String, DomainError> {
        self.runner_payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }
    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        panic!("delivery reconciler must not use bare /v1/enqueue for runner or lean deliveries");
    }
    async fn poll_trusted_status(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        Ok(self.status.clone())
    }
}
