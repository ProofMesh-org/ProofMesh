use super::*;

#[tokio::test]
async fn primary_unsent_confirmation_after_lost_reply_releases_only_the_pending_attempt() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let mut api = FakeApi::new(true, Err(DomainError::NotFound("not visible".into())));
    Arc::get_mut(&mut api).unwrap().fail_enqueue = true;
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_dispatch("verify_draft", Some("lost"), &"f".repeat(64));
    let first = bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
    assert!(first.pending);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(150.).await, 0);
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

    *api.trusted_status.lock().unwrap() = Err(DomainError::ServiceUnavailable(
        crate::verifier::client::UNSENT_UPSTREAM.into(),
    ));
    let restarted = ExternalVerifierBridge::new(repo.clone(), api);
    for now in [160., 170.] {
        restarted.reconcile_pending_mcp_jobs(now).await;
    }
    let state = repo.0.lock().unwrap();
    assert!(state.jobs.is_empty());
    assert_eq!(state.aborted_jobs, [first.job_id]);
    assert_eq!(state.leaf.as_ref().unwrap().verify_attempts_used, 0);
}

#[tokio::test]
async fn accepted_draft_survives_missing_or_invalid_status_without_resubmission() {
    for channel in [VerifierChannel::Default, VerifierChannel::Pmev] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = FakeApi::new(true, Err(DomainError::NotFound("not visible".into())));
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
        let mut input = sample_dispatch("verify_draft", None, &"d".repeat(64));
        input.verifier_channel = channel;
        let job = bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
        let restarted = ExternalVerifierBridge::new(repo.clone(), api.clone());
        for status in [
            DomainError::NotFound("purged".into()),
            DomainError::Internal("bad receipt".into()),
            DomainError::ServiceUnavailable("timeout".into()),
            pm_domain::format_pmev_unavailable_error("contradictory rejection after ACK", true),
        ] {
            *api.trusted_status.lock().unwrap() = Err(status);
            assert_eq!(restarted.reconcile_pending_mcp_jobs(150.).await, 0);
            let replay = restarted.dispatch_mcp_proof(input.clone()).await.unwrap();
            assert_eq!(replay.job_id, job.job_id);
            assert!(replay.pending);
        }
        assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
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
        *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::DraftCompleted {
            outcome: "passed".into(),
            failure_class: None,
            detail: None,
            worker_id: None,
            peak_rss_mb: None,
        });
        assert_eq!(restarted.reconcile_pending_mcp_jobs(200.).await, 1);
        assert_eq!(restarted.reconcile_pending_mcp_jobs(201.).await, 0);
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
    }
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
async fn verify_draft_infra_fault_and_permanent_fault_refund_attempts_while_compiler_checked_and_submit_proof_do_not(
) {
    let cases: [(&str, Result<TrustedJobStatus, DomainError>, i32); 7] = [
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
