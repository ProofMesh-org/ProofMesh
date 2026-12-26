//! Unit tests for `L1_GLUE` (`C-032`) and domain-agnostic `runner-v1`
//! (`C-024`, `R-T05-11`) delivery reconciliation paths.

use super::*;
use crate::verifier::VerifierRunnerPayload;
use pm_domain::{
    CommitDecompositionRequest, DeliveryVerificationCandidate, LeafVerificationContext,
    ReserveExternalJobOutcome,
};
use std::collections::HashMap;
use std::sync::Mutex;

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

#[tokio::test]
async fn project_scoped_runner_bridge_dispatches_runner_v1_and_skips_missing_spec() {
    let spec_with_runner = json!({
        "runner_v1": {
            "runner_kind": "lab_probe",
            "timeout_secs": 30,
            "resource_limits": {
                "max_memory_mb": 256,
                "max_cpus": 1,
                "max_output_bytes": 65536,
                "network": "none"
            },
            "params": {"mode": "even_goldbach_range"},
            "content_param_key": "candidate"
        }
    });
    let runner_content = json!({"candidate": {"start_even": 4, "end_even": 20}}).to_string();
    let excerpt_content = json!({"config_sha256": "a".repeat(64)}).to_string();

    let repo = DeliveryMemRepo::default();
    repo.0.lock().unwrap().deliveries.extend([
        DeliveryVerificationCandidate {
            project_id: "proj-runner".into(),
            delivery_id: "del-run".into(),
            work_id: "w-run".into(),
            work_version: 1,
            current_work_version: 1,
            bench_id: "sample-lab".into(),
            manifest_version: "0.1.0".into(),
            delivery_kind: "probe_report".into(),
            capability: "sample:holdout-check".into(),
            environment_id: String::new(),
            verifier_request_id: String::new(),
            verifier_request_json: None,
            delivery_content_sha256: hex::encode(Sha256::digest(runner_content.as_bytes())),
            verifier_content_sha256: None,
            dispatch_state: "pending_dispatch".into(),
            content: runner_content,
            work_spec: spec_with_runner,
            work_status: "SUBMITTED".into(),
            review_status: "pending".into(),
            bench_enabled: true,
        },
        DeliveryVerificationCandidate {
            project_id: "proj-runner".into(),
            delivery_id: "del-nospec".into(),
            work_id: "w-nospec".into(),
            work_version: 1,
            current_work_version: 1,
            bench_id: "sample-lab".into(),
            manifest_version: "0.1.0".into(),
            delivery_kind: "probe_report".into(),
            capability: "sample:holdout-check".into(),
            environment_id: String::new(),
            verifier_request_id: String::new(),
            verifier_request_json: None,
            delivery_content_sha256: hex::encode(Sha256::digest(excerpt_content.as_bytes())),
            verifier_content_sha256: None,
            dispatch_state: "pending_dispatch".into(),
            content: excerpt_content,
            work_spec: json!({}),
            work_status: "SUBMITTED".into(),
            review_status: "pending".into(),
            bench_enabled: true,
        },
    ]);

    let api = Arc::new(ScopedApi {
        cap: "sample:holdout-check".into(),
        env: "sample-env-1".into(),
        lean_payloads: Mutex::new(vec![]),
        runner_payloads: Mutex::new(vec![]),
        status: TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: false,
            receipt_json: json!({"outcome": "passed", "trusted": true}),
        },
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .for_delivery_project("proj-runner".to_string());

    // Pass 1: dispatches `del-run` via `/v1/enqueue-runner` and skips `del-nospec`.
    assert_eq!(bridge.reconcile_delivery_verifications().await, 2);
    assert_eq!(api.runner_payloads.lock().unwrap().len(), 1);
    assert!(api.lean_payloads.lock().unwrap().is_empty());
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .outcomes
            .get(&("proj-runner".into(), "del-nospec".into())),
        Some(&("skipped".into(), "unverified".into(), None))
    );

    // Pass 2: settles `del-run` as completed/unverified/passed.
    assert_eq!(bridge.reconcile_delivery_verifications().await, 1);
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .outcomes
            .get(&("proj-runner".into(), "del-run".into())),
        Some(&(
            "completed".into(),
            "unverified".into(),
            Some("passed".into())
        ))
    );
}

#[tokio::test]
async fn v4_l1_glue_delivery_dispatches_via_lean_and_settles_completed_unverified() {
    let glue_content = json!({
        "children": [{"node_id": "step_a", "statement": "True"}],
        "glue_proof": "by exact step_a"
    })
    .to_string();
    assert_glue_dispatch_stays_unverified(glue_content).await;
}

#[tokio::test]
async fn v4_l1_glue_dispatches_unmodified_planning_draft_and_keeps_it_unverified() {
    use crate::planning::{build_decomposition_draft, DecompositionDraftInput};

    let draft = build_decomposition_draft(&DecompositionDraftInput {
        project_id: "proj-lean".into(),
        work_id: "w-glue".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-glue".into(),
        prefix: "step".into(),
        difficulty: "chore".into(),
        imports: vec!["Init".into()],
        skeleton_source: "by\n  have h1 : True := by sorry\n  exact h1\n".into(),
        source: None,
    })
    .unwrap();
    assert_glue_dispatch_stays_unverified(draft.content).await;
}

async fn assert_glue_dispatch_stays_unverified(glue_content: String) {
    let repo = DeliveryMemRepo::default();
    repo.0
        .lock()
        .unwrap()
        .deliveries
        .push(DeliveryVerificationCandidate {
            project_id: "proj-lean".into(),
            delivery_id: "del-glue".into(),
            work_id: "w-glue".into(),
            work_version: 1,
            current_work_version: 1,
            bench_id: crate::verifier::LEAN4_BENCH_ID.into(),
            manifest_version: "0.1.0".into(),
            delivery_kind: "decomposition".into(),
            capability: "lean4:l1-glue".into(),
            environment_id: String::new(),
            verifier_request_id: String::new(),
            verifier_request_json: None,
            delivery_content_sha256: hex::encode(Sha256::digest(glue_content.as_bytes())),
            verifier_content_sha256: None,
            dispatch_state: "pending_dispatch".into(),
            content: glue_content,
            work_spec: json!({
                "frozen_statement": "theorem goal_parent : True",
                "imports": ["Init"],
                "allowed_imports": ["Init"]
            }),
            work_status: "SUBMITTED".into(),
            review_status: "pending".into(),
            bench_enabled: true,
        });

    let api = Arc::new(ScopedApi {
        cap: "lean4:l1-glue".into(),
        env: "lean436:l1-glue".into(),
        lean_payloads: Mutex::new(vec![]),
        runner_payloads: Mutex::new(vec![]),
        status: TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"outcome": "passed", "trusted": true}),
        },
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .for_delivery_project("proj-lean".to_string());
    assert_eq!(bridge.reconcile_delivery_verifications().await, 1);
    {
        let payloads = api.lean_payloads.lock().unwrap();
        assert_eq!(payloads.len(), 1);
        let payload = &payloads[0];
        assert_eq!(payload.request.bench_id, crate::verifier::LEAN4_BENCH_ID);
        assert!(!payload.allow_sorry);
        assert_eq!(
            payload.request.content_sha256,
            hex::encode(Sha256::digest(payload.source.as_bytes()))
        );
    }
    assert_eq!(bridge.reconcile_delivery_verifications().await, 1);
    // Per DEC-09 Option A (`VERIFIER_DELIVERY.md`), passing v4 `lean4:l1-glue`
    // settles as `completed` + `outcome="passed"` + `verification_status="unverified"`.
    assert_eq!(
        repo.0
            .lock()
            .unwrap()
            .outcomes
            .get(&("proj-lean".into(), "del-glue".into())),
        Some(&(
            "completed".into(),
            "unverified".into(),
            Some("passed".into())
        ))
    );
}

#[tokio::test]
async fn scope_guard_blocks_unscoped_specialized_and_unknown_project_lean_lanes() {
    let repo = DeliveryMemRepo::default();
    let api_spec = Arc::new(ScopedApi {
        cap: "lean4:axioms".into(),
        env: "lean436:axioms".into(),
        lean_payloads: Mutex::new(vec![]),
        runner_payloads: Mutex::new(vec![]),
        status: TrustedJobStatus::Exhausted,
    });
    // Unscoped specialized Lean bridge must return 0.
    assert_eq!(
        ExternalVerifierBridge::new(repo.clone(), api_spec)
            .reconcile_delivery_verifications()
            .await,
        0
    );

    let api_unknown = Arc::new(ScopedApi {
        cap: "lean4:unknown".into(),
        env: "lean436:unknown".into(),
        lean_payloads: Mutex::new(vec![]),
        runner_payloads: Mutex::new(vec![]),
        status: TrustedJobStatus::Exhausted,
    });
    // Project-scoped unknown `lean4:*` bridge must return 0.
    assert_eq!(
        ExternalVerifierBridge::new(repo, api_unknown)
            .for_delivery_project("proj-lean".to_string())
            .reconcile_delivery_verifications()
            .await,
        0
    );
}
