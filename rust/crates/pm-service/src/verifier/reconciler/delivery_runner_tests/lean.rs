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
