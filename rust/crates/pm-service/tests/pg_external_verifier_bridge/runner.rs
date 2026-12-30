//! Synthetic project deliveries through real admission, dispatch and polling.
use super::*;
use pm_data::ProjectRepository;
use pm_domain::projects::{Claim, ProjectAction as Action, ProjectVisibility, Submission};
use pm_service::verifier::{
    lanes::runner::RunnerRoutes, ExternalVerifierConfig, TrustedVerifierConfig,
    VerifierRunnerPayload,
};

const CAP: &str = "sample:holdout-check";

#[derive(Default)]
struct Recorder(Mutex<Vec<VerifierRunnerPayload>>);

#[async_trait]
impl ExternalVerifierApi for Recorder {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some((CAP, "sample-env"))
    }

    async fn enqueue_trusted_lean(&self, _: &VerifierLeanPayload) -> Result<String, DomainError> {
        unreachable!()
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!()
    }

    async fn enqueue_trusted_runner(
        &self,
        payload: &VerifierRunnerPayload,
    ) -> Result<String, DomainError> {
        self.0.lock().unwrap().push(payload.clone());
        Ok(payload.request.request_id.clone())
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        assert!(self
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|job| &job.request == request));
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: false,
            receipt_json: json!({"request_id": request.request_id}),
        })
    }
}

async fn act(repo: &PgRepositories, action: Action) -> Result<Value, DomainError> {
    action.validate("alpha")?;
    repo.project_action(
        "alpha",
        Some("owner"),
        &action,
        Duration::from_secs(600),
        None,
    )
    .await
}

fn create(work: &str, spec: &Value) -> Action {
    Action::CreateWork(
        serde_json::from_value(json!({
            "work_id": work, "bench_id":"lab", "manifest_version":"v1",
            "kind":"probe", "title":"Synthetic probe", "spec":spec
        }))
        .unwrap(),
    )
}

fn submit(work: &str, content: &str) -> Action {
    Action::Submit(
        work.into(),
        Submission {
            work_version: 1,
            lease_epoch: 1,
            request_id: "attempt".into(),
            kind: "report".into(),
            input_fingerprint: "sample".into(),
            config_sha256: "a".repeat(64),
            evidence_level: "observation".into(),
            content: content.into(),
        },
    )
}

#[tokio::test]
async fn runner_admission_preserves_manual_excerpts_leases_and_original_receipts() {
    let Some((pool, base, cleanup)) = fixture(4).await else {
        return;
    };
    let config = ExternalVerifierConfig {
        reconcile_interval: Duration::from_secs(1),
        trusted: Some(TrustedVerifierConfig {
            capability: CAP.into(),
            environment_id: "sample-env".into(),
            worker_id: "sample-worker".into(),
            url: "https://example.invalid".into(),
            submit_token: String::new(),
            receipt_key: String::new(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
    };
    let repo = base
        .clone()
        .with_runner_preflight(RunnerRoutes::from_config(
            true,
            None,
            &[("alpha".into(), config)],
        ));
    let offline = base.with_runner_preflight(RunnerRoutes::from_config(true, None, &[]));
    act(
        &repo,
        Action::Create {
            title: "Sample".into(),
            members: vec![],
            visibility: ProjectVisibility::Private,
        },
    )
    .await
    .unwrap();
    act(
        &repo,
        Action::Bind(
            "lab".into(),
            serde_json::from_value(json!({
                "expected_revision": 0, "enabled": true,
                "manifest": {
                    "schema_version": 1, "bench_id":"lab", "version":"v1", "display_name":"Sample",
                    "work_kinds": {"probe":{}},
                    "delivery_kinds": {"report":{"auto_verify_capability":CAP}}
                }
            }))
            .unwrap(),
        ),
    )
    .await
    .unwrap();

    let inline = json!({
        "runner_verification":"automatic",
        "runner_v1":{
            "runner_kind":"sample_probe", "timeout_secs":30, "params":{},
            "resource_limits":{"max_memory_mb":256,"max_cpus":1,"max_output_bytes":65536},
            "content_param_key":"candidate"
        }
    });
    let mut frozen = inline.clone();
    frozen["runner_v1"]
        .as_object_mut()
        .unwrap()
        .remove("content_param_key");
    frozen["runner_v1"]["params"]["candidate_path"] = json!("fixtures/sample.json");
    let manual = json!({"runner_verification":"manual"});
    assert!(matches!(act(&offline, create("inline", &inline)).await,
        Err(DomainError::Conflict(code)) if code == "runner_route_missing"));
    assert!(
        matches!(act(&repo, create("inline", &json!({"runner_verification":"automatic"}))).await,
        Err(DomainError::BadRequest(code)) if code == "runner_v1_required")
    );
    for (work, spec) in [
        ("manual", &manual),
        ("inline", &inline),
        ("frozen", &frozen),
    ] {
        let created = act(&repo, create(work, spec)).await.unwrap();
        assert_eq!(act(&offline, create(work, spec)).await.unwrap(), created);
        act(
            &repo,
            Action::Claim(
                work.into(),
                Claim {
                    work_version: 1,
                    expected_epoch: 0,
                },
            ),
        )
        .await
        .unwrap();
    }

    let excerpt = r#"{"summary":"example"}"#;
    let content = r#"{"candidate":{"n":2}}"#;
    let manual_receipt = act(&offline, submit("manual", excerpt)).await.unwrap();
    let manual_id = manual_receipt["delivery_id"].as_str().unwrap();
    let detail = act(&repo, Action::Delivery(manual_id.into()))
        .await
        .unwrap();
    assert_eq!(detail["runner_verification"], "manual");
    assert_eq!(detail["verification_status"], "unverified");
    assert!(matches!(act(&offline, submit("inline", content)).await,
        Err(DomainError::Conflict(code)) if code == "runner_route_missing"));
    assert!(matches!(act(&repo, submit("inline", excerpt)).await,
        Err(DomainError::BadRequest(code)) if code == "runner_content_param_missing.candidate"));
    let lease = act(&repo, Action::Work("inline".into())).await.unwrap();
    assert_eq!(lease["status"], "LEASED");
    assert_eq!(lease["lease_epoch"], 1);
    let receipts = [
        (
            "inline",
            content,
            act(&repo, submit("inline", content)).await.unwrap(),
        ),
        (
            "frozen",
            excerpt,
            act(&repo, submit("frozen", excerpt)).await.unwrap(),
        ),
    ];
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pm_delivery_verifications")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 2);
    let api = Arc::new(Recorder::default());
    let bridge =
        ExternalVerifierBridge::new(repo.clone(), api.clone()).for_delivery_project("alpha".into());
    assert_eq!(bridge.reconcile_delivery_verifications().await, 2);
    assert_eq!(bridge.reconcile_delivery_verifications().await, 2);
    for (work, body, receipt) in receipts {
        assert_eq!(act(&offline, submit(work, body)).await.unwrap(), receipt);
        let id = receipt["delivery_id"].as_str().unwrap();
        let detail = act(&repo, Action::Delivery(id.into())).await.unwrap();
        assert_eq!(detail["runner_dispatch_state"], "completed");
        assert_eq!(detail["runner_outcome"], "passed");
        assert_eq!(detail["verification_status"], "unverified");
        assert_eq!(detail["review_status"], "pending");
    }
    assert_eq!(bridge.reconcile_delivery_verifications().await, 0);
    {
        let jobs = api.0.lock().unwrap();
        assert_eq!(jobs.len(), 2);
        assert_ne!(jobs[0].request.request_id, jobs[1].request.request_id);
        for job in jobs.iter() {
            let payload: Value = serde_json::from_str(&job.job_json).unwrap();
            match job.request.work_id.as_str() {
                "inline" => assert_eq!(payload["params"], json!({"candidate":{"n":2}})),
                "frozen" => assert_eq!(
                    payload["params"],
                    json!({"candidate_path":"fixtures/sample.json"})
                ),
                _ => panic!("unexpected Runner request"),
            }
        }
    }
    cleanup.finish().await;
}
