use super::*;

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
