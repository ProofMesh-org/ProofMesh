use super::*;

#[tokio::test]
async fn reflector_exact_signed_codes_replay_but_compiler_diagnostics_are_not_codes() {
    for detail in [
        "REFLECTOR_EQUIVALENT_TO_PARENT",
        "REFLECTOR_DUPLICATE_CHILD",
        "REFLECTOR_TRIVIAL_CHILD",
        "REFLECTOR_UNUSED_CHILD",
        "REFLECTOR_PROBE_INCONCLUSIVE",
        "Target.lean:5:2: error: REFLECTOR_UNUSED_CHILD",
        "REFLECTOR_UNUSED_CHILD\n",
        "REFLECTOR_UNKNOWN",
    ] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = FakeApi::new(
            true,
            Ok(TrustedJobStatus::Completed {
                outcome: "failed".into(),
                trusted: true,
                verified: false,
                failure_class: Some("proof_rejected".into()),
                receipt_json: json!({
                    "outcome":"failed", "trusted":true, "failure_class":"proof_rejected",
                    "capability":"lean4:l1", "detail":detail
                }),
            }),
        );
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO);
        let input = sample_decomp_input("submit_refinement", Some("probe"), &"c".repeat(64));
        let expected = match detail {
            "REFLECTOR_EQUIVALENT_TO_PARENT"
            | "REFLECTOR_DUPLICATE_CHILD"
            | "REFLECTOR_TRIVIAL_CHILD"
            | "REFLECTOR_UNUSED_CHILD" => detail,
            _ => "COMPILE_ERROR",
        };
        for _ in 0..2 {
            let outcome = bridge
                .dispatch_mcp_decomposition(input.clone())
                .await
                .unwrap();
            let McpDecompositionOutcome::Rejected(result) = outcome else {
                panic!("unexpected outcome {outcome:?}");
            };
            assert_eq!(result["error_code"], expected);
        }
        assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
        assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
    }
}

#[tokio::test]
async fn reflector_inconclusive_is_an_infrastructure_fault_not_a_split_rejection() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "infra_fault".into(),
            trusted: true,
            verified: false,
            failure_class: Some("environment".into()),
            receipt_json: json!({
                "outcome":"infra_fault","trusted":true,"failure_class":"environment",
                "capability":"lean4:l1","detail":"REFLECTOR_PROBE_INCONCLUSIVE"
            }),
        }),
    );
    let bridge =
        ExternalVerifierBridge::new(repo.clone(), api).with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("probe-budget"), &"f".repeat(64));
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let state = repo.0.lock().unwrap();
    assert!(state.committed_decomps.is_empty());
    let stored = state.jobs.values().next().unwrap();
    let result: Value = serde_json::from_str(stored.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["execution_class"], "ENV_FAULT");
    assert_eq!(result["retryable"], true);
    assert!(result.get("error_code").is_none());
}

#[tokio::test]
async fn decomposition_commits_on_trusted_pass_and_replays_after_decomposed() {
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
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("skel-1"), &"b".repeat(64));

    for (op, statement, code) in [
        ("submit_skeleton", "(2+2 = 4)", "REFLECTOR_PARENT_COPY"),
        ("submit_refinement", "True", "REFLECTOR_EMPTY_GOAL"),
    ] {
        let mut bad = sample_decomp_input(op, Some("bad-split"), &"a".repeat(64));
        bad.commit_req.children[0].statement = statement.into();
        let err = bridge.dispatch_mcp_decomposition(bad).await.unwrap_err();
        assert!(
            matches!(err, DomainError::BadRequest(ref msg) if msg.contains(code)),
            "{err:?}"
        );
        assert!(api.trusted_enqueues.lock().unwrap().is_empty());
    }

    let first = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let McpDecompositionOutcome::Committed { outcome, .. } = first else {
        panic!("expected committed decomposition, got {first:?}");
    };
    assert_eq!(outcome.status, "DECOMPOSED");
    assert!(!outcome.replayed);
    assert_eq!(outcome.children.len(), 1);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    // Inherited Mathlib imports applied to both parent and child when omitted.
    let committed = repo.0.lock().unwrap().committed_decomps[0].clone();
    assert_eq!(committed.parent_imports, vec!["Mathlib".to_string()]);
    assert_eq!(committed.children[0].imports, vec!["Mathlib".to_string()]);

    // Replay after parent transitioned to DECOMPOSED returns replayed=true without re-enqueueing.
    let replay = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Committed {
        outcome: replayed,
        did_commit,
    } = replay
    else {
        panic!("expected replayed committed outcome, got {replay:?}");
    };
    assert!(!did_commit);
    assert!(replayed.replayed);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Decompose, ImportProfile::MathlibRoot),
        1
    );
}

#[tokio::test]
async fn decomposition_rejects_broken_glue_with_diagnostics_without_committing() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Completed {
            outcome: "failed".into(),
            trusted: true,
            failure_class: Some("lean_error".into()),
            verified: false,
            receipt_json: json!({
                "outcome": "failed",
                "trusted": true,
                "detail": "Target.lean:1:0: warning: unused\nTarget.lean:5:2: error: type mismatch"
            }),
        }),
    );
    let bridge =
        ExternalVerifierBridge::new(repo.clone(), api).with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("skel-bad"), &"c".repeat(64));

    let res = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Rejected(payload) = res else {
        panic!("expected rejected glue outcome, got {res:?}");
    };
    assert_eq!(payload["ok"], false);
    assert_eq!(payload["execution_class"], "PROOF_REJECTED");
    assert!(payload["diagnostic"]
        .as_str()
        .unwrap()
        .contains("type mismatch"));
    assert_eq!(
        payload["errors"],
        json!(["Target.lean:5:2: error: type mismatch"])
    );
    assert_eq!(payload["warning_count"], 1);
    // Node must remain LEASED and uncommitted.
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
    assert_eq!(
        repo.0.lock().unwrap().leaf.as_ref().unwrap().status,
        "LEASED"
    );
}

#[tokio::test]
async fn implicit_refinement_replays_the_successful_retry_after_parent_settlement() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(true, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_refinement", None, &"f".repeat(64));
    let err = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::ServiceUnavailable(ref m) if m.contains("infrastructure")));
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome": "passed", "trusted": true}),
    });
    for replayed in [false, true] {
        let result = bridge
            .dispatch_mcp_decomposition(input.clone())
            .await
            .unwrap();
        let McpDecompositionOutcome::Committed { outcome, .. } = result else {
            panic!("expected committed outcome, got {result:?}");
        };
        assert_eq!(outcome.replayed, replayed);
    }
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 2);
    assert_eq!(repo.0.lock().unwrap().committed_decomps.len(), 1);
}

#[tokio::test]
async fn decomposition_returns_pending_when_slow_then_settles_on_retry() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "running".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_refinement", None, &"d".repeat(64));

    // First call times out inline wait -> returns retryable pending error without committing.
    let pending_err = bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(pending_err, DomainError::ServiceUnavailable(ref m) if m.contains("glue verification pending")),
        "unexpected error: {pending_err:?}"
    );
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());

    // Trusted verifier finishes and background sweep settles the job.
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"outcome": "passed", "trusted": true}),
    });
    assert_eq!(bridge.reconcile_pending_mcp_jobs(110.0).await, 1);
    assert_eq!(repo.0.lock().unwrap().committed_decomps.len(), 1);

    // Caller retries with the exact original implicit args -> receives committed outcome.
    let settled = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    let McpDecompositionOutcome::Committed {
        outcome,
        did_commit,
    } = settled
    else {
        panic!("expected committed outcome on retry, got {settled:?}");
    };
    assert!(!did_commit);
    assert!(outcome.replayed);
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn decomposition_fails_closed_when_external_verifier_unconfigured() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(false, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_decomp_input("submit_skeleton", Some("skel-untrusted"), &"e".repeat(64));

    let err = bridge.dispatch_mcp_decomposition(input).await.unwrap_err();
    assert!(matches!(err, DomainError::ServiceUnavailable(_)));
    assert!(api.trusted_enqueues.lock().unwrap().is_empty());
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
}

#[tokio::test]
async fn decomposition_keep_hole_populates_allowed_tiers_from_parent_model() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.backend = "mock".into();
    leaf.model_id = "unknown".into();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    let mut input = sample_decomp_input("submit_skeleton", Some("sub-keep-tier"), &"a".repeat(64));
    input.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    input.commit_req.allowed_tiers.clear();

    let outcome = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed { .. }));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].allowed_tiers, vec!["C".to_string()]);
}

#[tokio::test]
async fn refinement_keep_child_populates_allowed_tiers_from_parent_model() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.backend = "mock".into();
    leaf.model_id = "unknown".into();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    let mut input =
        sample_decomp_input("submit_refinement", Some("ref-keep-tier"), &"a".repeat(64));
    input.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    input.commit_req.allowed_tiers.clear();

    let outcome = bridge.dispatch_mcp_decomposition(input).await.unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed { .. }));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].operation, "submit_refinement");
    assert_eq!(
        committed[0].keep_child_id.as_deref(),
        Some("micro_0123456789abcdef_1")
    );
    assert_eq!(committed[0].allowed_tiers, vec!["C".to_string()]);

    // An empty persisted model_id is treated as unknown (tier C) as well.
    repo.0
        .lock()
        .unwrap()
        .leaf
        .as_mut()
        .unwrap()
        .model_id
        .clear();
    let mut empty_model = sample_decomp_input(
        "submit_refinement",
        Some("ref-keep-empty-model"),
        &"b".repeat(64),
    );
    empty_model.commit_req.keep_child_id = Some("micro_0123456789abcdef_1".into());
    empty_model.commit_req.allowed_tiers.clear();
    let outcome = bridge
        .dispatch_mcp_decomposition(empty_model)
        .await
        .unwrap();
    assert!(matches!(outcome, McpDecompositionOutcome::Committed { .. }));
    let committed = repo.0.lock().unwrap().committed_decomps.clone();
    assert_eq!(committed.len(), 2);
    assert_eq!(committed[1].operation, "submit_refinement");
    assert_eq!(committed[1].allowed_tiers, vec!["C".to_string()]);
}

#[tokio::test]
async fn decomposition_inline_wait_caps_total_budget_and_preserves_job_id() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = Arc::new(FakeApi {
        draft: None,
        trusted_enabled: true,
        trusted_status: Mutex::new(Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })),
        trusted_enqueues: Mutex::new(vec![]),
        enqueued_payloads: Mutex::new(vec![]),
        fail_enqueue: false,
        enqueue_gate: Some(tokio::sync::Notify::new()),
    });
    let api_trigger = api.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        api_trigger.enqueue_gate.as_ref().unwrap().notify_one();
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api)
        .with_glue_inline_wait(Duration::from_millis(40));
    let err = bridge
        .dispatch_mcp_decomposition(sample_decomp_input(
            "submit_skeleton",
            Some("sub-budget-cap"),
            &"b".repeat(64),
        ))
        .await
        .unwrap_err();
    match err {
        DomainError::ServiceUnavailable(msg) => {
            assert!(msg.contains("job_id=vj_"), "expected job_id in: {msg}");
            assert!(
                msg.contains("lease_epoch=2"),
                "expected lease_epoch in: {msg}"
            );
        }
        other => panic!("expected ServiceUnavailable with job_id, got {other:?}"),
    }
}

#[test]
fn commit_decomposition_request_deserializes_with_defaulted_optional_fields() {
    let minimal_legacy_json = json!({
        "operation": "submit_skeleton",
        "parent_node_id": "n-1",
        "agent_id": "Ada:1",
        "member_key": "Ada",
        "glue_proof": "by exact h1",
        "lease_ttl_seconds": 1800.0,
        "initial_activity_ttl_seconds": 600.0
    })
    .to_string();
    let parsed: CommitDecompositionRequest = serde_json::from_str(&minimal_legacy_json).unwrap();
    assert_eq!(parsed.operation, "submit_skeleton");
    assert_eq!(parsed.parent_node_id, "n-1");
    assert!(parsed.authenticated_member.is_none());
    assert!(!parsed.authenticated_admin);
    assert!(parsed.lease_epoch.is_none());
    assert!(parsed.expected_version.is_none());
    assert!(parsed.glue_helpers.is_empty());
    assert!(parsed.parent_imports.is_empty());
    assert!(parsed.children.is_empty());
    assert!(parsed.shared_child_ids.is_empty());
    assert!(parsed.keep_child_id.is_none());
    assert!(parsed.keep_fallback.is_empty());
    assert!(parsed.allowed_tiers.is_empty());
    assert!(parsed.max_active_leases_per_member.is_none());
    assert_eq!(parsed.input_tokens, 0);
    assert_eq!(parsed.output_tokens, 0);
    assert_eq!(parsed.total_tokens, 0);
    assert!(parsed.submission_id.is_none());
    assert!(parsed.request_digest.is_none());

    // Truly corrupt / missing required identity fields still fail deserialization.
    assert!(serde_json::from_str::<CommitDecompositionRequest>("{}").is_err());
    assert!(serde_json::from_str::<CommitDecompositionRequest>("{broken").is_err());
}

#[tokio::test]
async fn decomposition_checks_assembled_utf8_bytes_before_reserving_or_probing() {
    // The small hole would be eligible for a draft probe on its own.
    let skeleton = |padding| {
        let proof = format!(
            "by\n  have h1 : (4 = 2 + 2) := by sorry\n  have h2 : (∀ α{} : Nat, 1 = 1) := by sorry\n  exact h1.symm",
            "x".repeat(padding)
        );
        let expanded =
            crate::mcp::skeleton::expand_skeleton(&proof, "normal", &[], "micro_0123456789abcdef")
                .unwrap();
        let mut input = sample_decomp_input("submit_skeleton", Some("size"), &"a".repeat(64));
        input.commit_req.children = expanded.children;
        input.commit_req.glue_proof = expanded.glue;
        input
    };
    let req = skeleton(0).commit_req;
    let base = crate::verifier::assembly::assemble_glue_obligation(
        &DecompositionVerificationContext {
            leaf: sample_leaf(),
            shared_children: vec![],
        },
        &req.children,
        &req.glue_proof,
        "",
        None,
    )
    .unwrap()
    .signature
    .len();

    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let mut api = FakeApi::new(true, Ok(formal_result(true)));
    Arc::get_mut(&mut api).unwrap().draft = Some(TrustedJobStatus::Exhausted);
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let oversized = skeleton(65537 - base);
    let err = bridge
        .dispatch_mcp_decomposition(oversized)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::BadRequest(ref msg)
        if msg.contains("SIGNATURE_TOO_LARGE") && msg.contains("signature_bytes=65537")
        && msg.contains("limit_bytes=65536")),
        "{err:?}"
    );
    assert!(repo.0.lock().unwrap().jobs.is_empty());
    assert!(api.trusted_enqueues.lock().unwrap().is_empty());

    let result = bridge
        .dispatch_mcp_decomposition(skeleton(65536 - base))
        .await
        .unwrap();
    assert!(matches!(result, McpDecompositionOutcome::Committed { .. }));
    let sent = api.enqueued_payloads.lock().unwrap();
    assert_eq!(sent.len(), 2); // Only the small hole fits the draft lane.
    assert_eq!(sent[0].request.capability, "lean4:l1-draft");
    assert_eq!(sent[1].request.capability, "lean4:l1");
    assert_eq!(sent[1].signatures[0].len(), 65536);
}

#[tokio::test]
async fn decomposition_rejects_oversized_encoded_body_before_reservation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let mut input = sample_decomp_input("submit_refinement", Some("size"), &"a".repeat(64));
    input.commit_req.glue_proof = format!("by\n  -- {}\n  trivial", "\\".repeat(1_320_000));
    let err = bridge.dispatch_mcp_decomposition(input).await.unwrap_err();
    assert!(matches!(err, DomainError::BadRequest(msg) if msg.contains("2621440")));
    assert!(repo.0.lock().unwrap().jobs.is_empty());
    assert!(api.trusted_enqueues.lock().unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_unsent_decomposition_releases_reservation_but_a_404_does_not() {
    let unsent = DomainError::ServiceUnavailable(crate::verifier::client::UNSENT_UPSTREAM.into());
    let timeout = DomainError::ServiceUnavailable("timeout".into());
    let missing = DomainError::NotFound("still writing".into());
    for (send, probe) in [
        (unsent.clone(), missing.clone()),
        (timeout.clone(), unsent.clone()),
        (timeout.clone(), missing),
    ] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let retained = matches!(probe, DomainError::NotFound(_)) && send == timeout;
        let bridge = ExternalVerifierBridge::new(
            repo.clone(),
            Arc::new(race_tests::FailingApi {
                enqueue_err: send,
                poll_res: Err(probe),
            }),
        )
        .with_glue_inline_wait(Duration::ZERO);
        let input = sample_decomp_input("submit_refinement", Some("not-sent"), &"a".repeat(64));
        assert!(matches!(
            bridge.dispatch_mcp_decomposition(input).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        if retained {
            let id = repo.0.lock().unwrap().jobs.keys().next().unwrap().clone();
            assert!(
                bridge
                    .poll_mcp_job(&id, 150.)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending
            );
            let restarted = ExternalVerifierBridge::new(
                repo.clone(),
                Arc::new(race_tests::FailingApi {
                    enqueue_err: timeout.clone(),
                    poll_res: Err(unsent.clone()),
                }),
            );
            assert_eq!(restarted.reconcile_pending_mcp_jobs(151.).await, 1);
        }
        let state = repo.0.lock().unwrap();
        assert_eq!(state.aborted_jobs.len() + state.jobs.len(), 1);
        assert!(state.jobs.values().all(|j| j.is_retryable_failure()));
        assert!(state.committed_decomps.is_empty());
    }
}
