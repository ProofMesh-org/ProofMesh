use super::*;

#[tokio::test]
async fn formal_dispatch_persists_binding_and_missing_decision_defers_both_verdicts() {
    let pilot = crate::formal_compute::FormalComputeConfig {
        project_id: "t-1".into(),
        center_id: "center".into(),
        worker_id: "canonical".into(),
        reviewer_member: "Reviewer".into(),
        reviewer_worker: "draft-123456789abc".into(),
    };
    let trusted = crate::verifier::TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "fixture-submit-token-00000000000000".into(),
        receipt_key: "fixture-primary-receipt-key-00000000".into(),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec!["fixture-original-pmev-receipt-key-000".into()],
        worker_id: "*".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        required_modules: Default::default(),
        same_host_plans: None,
    };
    for (enabled, channel, marked) in [
        (false, VerifierChannel::Pmev, false),
        (true, VerifierChannel::Default, false),
        (true, VerifierChannel::Pmev, true),
    ] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = FakeApi::new(
            true,
            Ok(TrustedJobStatus::Pending {
                state: "queued".into(),
            }),
        );
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_formal_compute(enabled.then_some(&pilot), Some(&trusted))
            .unwrap();
        let mut input = sample_dispatch("submit_proof", Some("sub"), &"a".repeat(64));
        input.verifier_channel = channel;
        let job = bridge.dispatch_mcp_proof(input).await.unwrap();
        let sent = api.enqueued_payloads.lock().unwrap()[0].clone();
        let stored = repo.0.lock().unwrap().jobs[&job.job_id].clone();
        let payload: Value = serde_json::from_str(&stored.payload_json).unwrap();
        assert_eq!(sent.request.request_id.starts_with("pmformal-"), marked);
        assert_eq!(sent.request.delivery_id, job.job_id);
        assert_eq!(
            serde_json::to_string(&sent.request).unwrap(),
            stored.verifier_request_json
        );
        assert_eq!(payload["formal_compute"].is_object(), marked);
        if !marked {
            continue;
        }
        assert_eq!(payload["formal_compute"]["worker_id"], "canonical");
        assert!(!stored.payload_json.contains(&trusted.pmev_receipt_keys[0]));
        let restarted = ExternalVerifierBridge::new(repo.clone(), api.clone());
        for passed in [true, false] {
            *api.trusted_status.lock().unwrap() = Ok(formal_result(passed));
            assert!(
                restarted
                    .poll_mcp_job(&job.job_id, 105.0)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending
            );
        }
        let state = repo.0.lock().unwrap();
        assert_eq!(state.touched_jobs, vec![job.job_id.clone(), job.job_id]);
        assert!(state.committed_nodes.is_empty());
        assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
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
    let offline = ExternalVerifierBridge::new(
        repo.clone(),
        FakeApi::new(false, Ok(TrustedJobStatus::Exhausted)),
    );
    for peer in [&bridge, &offline] {
        let job = peer
            .poll_mcp_job(&first.job_id, 104.)
            .await
            .unwrap()
            .unwrap();
        assert!(job.pending && job.result_json.is_none());
    }
    *api.trusted_status.lock().unwrap() = Err(DomainError::Internal("bad receipt".into()));
    let unconfirmed = bridge
        .poll_mcp_job(&first.job_id, 104.2)
        .await
        .unwrap()
        .unwrap();
    assert!(unconfirmed.pending);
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
