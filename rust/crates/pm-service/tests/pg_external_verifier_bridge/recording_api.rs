#[derive(Clone)]
struct RecordingTrustedApi {
    routed: Arc<AtomicBool>,
    notifications: Arc<Mutex<Vec<Value>>>,
    lose_notification_ack: Arc<AtomicBool>,
    confirmed_unsent: Arc<AtomicBool>,
    enqueued: Arc<Mutex<Vec<VerifierLeanPayload>>>,
    pmev_enqueued: Arc<Mutex<Vec<VerifierLeanPayload>>>,
    dag_enqueued: Arc<Mutex<Vec<VerifierDagPayload>>>,
    poll_result: Arc<Mutex<TrustedJobStatus>>,
    reject_enqueue: Arc<AtomicBool>,
    fail_enqueue: Arc<AtomicBool>,
    pmev_503_uncommitted: Arc<AtomicBool>,
    pmev_503_ambiguous_with_404_probe: Arc<AtomicBool>,
    lost_ack: Arc<AtomicBool>,
    poll_calls: Arc<AtomicUsize>,
    poll_delay: Duration,
}

impl RecordingTrustedApi {
    fn new() -> Self {
        Self {
            routed: Arc::new(AtomicBool::new(false)),
            notifications: Arc::new(Mutex::new(Vec::new())),
            lose_notification_ack: Arc::new(AtomicBool::new(false)),
            confirmed_unsent: Arc::new(AtomicBool::new(false)),
            enqueued: Arc::new(Mutex::new(Vec::new())),
            pmev_enqueued: Arc::new(Mutex::new(Vec::new())),
            dag_enqueued: Arc::new(Mutex::new(Vec::new())),
            poll_result: Arc::new(Mutex::new(TrustedJobStatus::Pending {
                state: "queued".into(),
            })),
            reject_enqueue: Arc::new(AtomicBool::new(false)),
            fail_enqueue: Arc::new(AtomicBool::new(false)),
            pmev_503_uncommitted: Arc::new(AtomicBool::new(false)),
            pmev_503_ambiguous_with_404_probe: Arc::new(AtomicBool::new(false)),
            lost_ack: Arc::new(AtomicBool::new(false)),
            poll_calls: Arc::new(AtomicUsize::new(0)),
            poll_delay: Duration::ZERO,
        }
    }

    fn enqueue_count(&self) -> usize {
        self.enqueued.lock().unwrap().len()
    }

    fn set_completed(&self, outcome: &str, verified: bool, failure_class: Option<&str>) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::Completed {
            outcome: outcome.into(),
            trusted: true,
            failure_class: failure_class.map(str::to_string),
            verified,
            receipt_json: json!({"worker_id": "w-test-1", "detail": "recorded verdict"}),
        };
    }

    fn set_draft_completed(&self, outcome: &str, failure_class: Option<&str>, detail: &str) {
        *self.poll_result.lock().unwrap() = TrustedJobStatus::DraftCompleted {
            outcome: outcome.into(),
            failure_class: failure_class.map(str::to_string),
            detail: Some(detail.into()),
            worker_id: Some("w-draft-1".into()),
            peak_rss_mb: None,
        };
    }
}

#[async_trait]
impl ExternalVerifierApi for RecordingTrustedApi {
    fn router_notifications(&self) -> bool {
        self.routed.load(Ordering::SeqCst)
    }

    async fn record_router_terminal(
        &self,
        request: &VerifierRequestEnvelope,
        status: &str,
        late: bool,
        refunded: bool,
    ) -> Result<(), DomainError> {
        self.notifications.lock().unwrap().push(json!({
            "request": request, "status": status, "late": late, "refunded": refunded,
        }));
        if self.lose_notification_ack.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable(
                "lost notification ACK".into(),
            ));
        }
        Ok(())
    }

    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "env-test-1"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if self.reject_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::BadRequest("rejected".into()));
        }
        if self.fail_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("verifier down".into()));
        }
        let req_id = payload.request.request_id.clone();
        self.enqueued.lock().unwrap().push(payload.clone());
        if self.lost_ack.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("response lost".into()));
        }
        Ok(req_id)
    }

    async fn enqueue_pmev_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        if self.pmev_503_uncommitted.load(Ordering::SeqCst) {
            return Err(pm_domain::format_pmev_unavailable_error(
                "beta_lean upstream unavailable",
                true,
            ));
        }
        if self
            .pmev_503_ambiguous_with_404_probe
            .load(Ordering::SeqCst)
        {
            return Err(pm_domain::format_pmev_unavailable_error(
                "beta_lean upstream timed out",
                false,
            ));
        }
        if self.reject_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::BadRequest("rejected".into()));
        }
        if self.fail_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("pmev down".into()));
        }
        let req_id = payload.request.request_id.clone();
        self.pmev_enqueued.lock().unwrap().push(payload.clone());
        Ok(req_id)
    }

    async fn enqueue_trusted_dag(
        &self,
        payload: &VerifierDagPayload,
    ) -> Result<String, DomainError> {
        if self.pmev_503_uncommitted.load(Ordering::SeqCst) {
            return Err(pm_domain::format_pmev_unavailable_error(
                "beta_dag upstream unavailable",
                true,
            ));
        }
        if self
            .pmev_503_ambiguous_with_404_probe
            .load(Ordering::SeqCst)
        {
            return Err(pm_domain::format_pmev_unavailable_error(
                "beta_dag upstream timed out",
                false,
            ));
        }
        if self.reject_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::BadRequest("dag rejected".into()));
        }
        if self.fail_enqueue.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("pmev dag down".into()));
        }
        let req_id = payload.request.request_id.clone();
        self.dag_enqueued.lock().unwrap().push(payload.clone());
        Ok(req_id)
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "non-lean enqueue not expected".into(),
        ))
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.poll_calls.fetch_add(1, Ordering::SeqCst);
        if self.confirmed_unsent.load(Ordering::SeqCst) {
            return Err(pm_domain::format_pmev_unavailable_error("unsent", true));
        }
        if self.lost_ack.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable("status unavailable".into()));
        }
        if !self.poll_delay.is_zero() {
            tokio::time::sleep(self.poll_delay).await;
        }
        let known = self
            .enqueued
            .lock()
            .unwrap()
            .iter()
            .any(|payload| payload.request.request_id == request.request_id)
            || self
                .pmev_enqueued
                .lock()
                .unwrap()
                .iter()
                .any(|payload| payload.request.request_id == request.request_id)
            || self
                .dag_enqueued
                .lock()
                .unwrap()
                .iter()
                .any(|payload| payload.request.request_id == request.request_id);
        if !known {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        Ok(self.poll_result.lock().unwrap().clone())
    }
}
