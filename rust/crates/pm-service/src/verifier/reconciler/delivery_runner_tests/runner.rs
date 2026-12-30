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
