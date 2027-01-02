use super::*;

#[tokio::test]
async fn original_fallback_survives_lost_ack_and_stale_inline_rejection() {
    let unsent = DomainError::ServiceUnavailable(crate::verifier::client::UNSENT_UPSTREAM.into());
    for lost in [false, true] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let bridge = ExternalVerifierBridge::new(repo.clone(), selected_api())
            .with_glue_inline_wait(Duration::ZERO);
        let input = sample_decomp_input("submit_skeleton", Some("inline-unsent"), &"f".repeat(64));
        assert!(matches!(
            bridge.dispatch_mcp_decomposition(input).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        let mut old = repo
            .list_pending_external_jobs(1)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(old.verifier_request_id.starts_with("pminline-"));
        let failed = ExternalVerifierBridge::new(
            repo.clone(),
            Arc::new(race_tests::FailingApi {
                enqueue_err: if lost {
                    DomainError::ServiceUnavailable("lost response".into())
                } else {
                    unsent.clone()
                },
                poll_res: Ok(formal_result(false)),
            }),
        );
        assert_eq!(
            failed.reconcile_pending_mcp_jobs(142.).await,
            usize::from(!lost)
        );
        let fallback = repo.get_external_job(&old.job_id).await.unwrap().unwrap();
        assert!(fallback.verifier_request_id.starts_with("pending-"));
        assert!(fallback.verifier_request_json.contains("pmjob-"));
        if !lost {
            assert!(fallback.is_retryable_failure());
            assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
            continue;
        }
        // Simulate a stale poll that started before the original replaced
        // the unacknowledged inline request. It must not retire the fallback.
        old.verifier_request_id = fallback.verifier_request_id;
        let stale =
            ExternalVerifierBridge::new(repo.clone(), FakeApi::new(true, Err(unsent.clone())));
        assert!(
            stale
                .reconcile_trusted_mcp_job(old, 143., false)
                .await
                .unwrap()
                .record
                .pending
        );
        let accepted = FakeApi::new(true, Ok(formal_result(true)));
        let restarted = ExternalVerifierBridge::new(repo.clone(), accepted.clone());
        assert_eq!(restarted.reconcile_pending_mcp_jobs(144.).await, 1);
        assert!(accepted.trusted_enqueues.lock().unwrap().is_empty());
        let state = repo.0.lock().unwrap();
        assert_eq!(state.committed_decomps.len(), 1);
        assert_eq!(state.committed_decomps[0].children.len(), 1);
    }
}

fn selected_api() -> Arc<FakeApi> {
    let mut api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    Arc::get_mut(&mut api).unwrap().draft = Some(TrustedJobStatus::DraftCompleted {
        outcome: "passed".into(),
        failure_class: None,
        detail: None,
        worker_id: None,
        peak_rss_mb: None,
    });
    api
}

#[tokio::test]
async fn auto_close_replays_selection_after_restart_and_checks_version() {
    for changed in [false, true] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = selected_api();
        let input = sample_decomp_input("submit_skeleton", Some("sk-auto"), &"c".repeat(64));
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO);
        assert!(matches!(
            bridge.dispatch_mcp_decomposition(input.clone()).await,
            Err(DomainError::ServiceUnavailable(_))
        ));
        {
            let state = repo.0.lock().unwrap();
            assert!(state.committed_decomps.is_empty());
            let job = state.jobs.values().next().unwrap();
            assert_eq!(job.request_digest, input.request_digest);
            let selection: Value = serde_json::from_str(&job.payload_json).unwrap();
            assert_eq!(
                selection["original"]["glue_proof"],
                input.commit_req.glue_proof
            );
            assert_eq!(
                selection["auto_close"][0],
                input.commit_req.children[0].node_id
            );
        }
        let sent = api.enqueued_payloads.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].request.capability, "lean4:l1-draft");
        assert!(!sent[0].allow_sorry);
        assert_eq!(sent[1].request.bench_id, "lean4-proof");
        assert!(!sent[1].signatures[0].contains("micro_"));
        if changed {
            repo.0.lock().unwrap().leaf.as_mut().unwrap().node_version += 1;
        }
        let restarted = FakeApi::new(true, Ok(formal_result(true)));
        let bridge = ExternalVerifierBridge::new(repo.clone(), restarted.clone());
        let result = bridge.dispatch_mcp_decomposition(input.clone()).await;
        if changed {
            assert!(matches!(result, Err(DomainError::Conflict(_))));
            assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
        } else {
            assert!(matches!(
                result,
                Ok(McpDecompositionOutcome::Committed { .. })
            ));
            let replay = bridge.dispatch_mcp_decomposition(input).await.unwrap();
            assert!(matches!(
                replay,
                McpDecompositionOutcome::Committed {
                    outcome: o,
                    did_commit: false
                } if o.replayed
            ));
            let state = repo.0.lock().unwrap();
            assert_eq!(state.committed_decomps.len(), 1);
            let committed = &state.committed_decomps[0];
            assert!(committed.children.is_empty());
            let rebuilt = assemble_leaf_obligation(
                &sample_leaf(),
                &committed.glue_proof,
                &committed.glue_helpers,
                Some(&committed.parent_imports),
            )
            .unwrap();
            assert_eq!(rebuilt.source, sent[1].source);
        }
        assert!(restarted.trusted_enqueues.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn auto_close_draft_false_positive_requires_fresh_original_verdict() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let api = selected_api();
    *api.trusted_status.lock().unwrap() = Ok(formal_result(false));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let input = sample_decomp_input("submit_skeleton", Some("sk-false"), &"d".repeat(64));
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(repo.0.lock().unwrap().committed_decomps.is_empty());
    let sent = api.enqueued_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 3);
    assert_ne!(sent[1].request.request_id, sent[2].request.request_id);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Draft, ImportProfile::MathlibRoot),
        1
    );
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Decompose, ImportProfile::MathlibRoot),
        2
    );
    assert!(sent[2].signatures[0].contains("micro_"));
    *api.trusted_status.lock().unwrap() = Ok(formal_result(true));
    bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let state = repo.0.lock().unwrap();
    let committed = &state.committed_decomps[0];
    assert_eq!(committed.children.len(), 1);
    assert_eq!(committed.glue_proof, input.commit_req.glue_proof);
    assert!(committed.glue_helpers.is_empty());
}

#[tokio::test]
async fn auto_close_keeps_shared_and_parent_hypotheses_out_of_drafts() {
    let repo = MemRepo::default();
    let mut leaf = sample_leaf();
    leaf.deps.push(LeafDependencyStatement {
        node_id: "parentDep".into(),
        statement: "1 ≤ 2".into(),
        imports: vec![],
    });
    repo.0.lock().unwrap().leaf = Some(leaf);
    repo.0
        .lock()
        .unwrap()
        .shared_children
        .push(LeafDependencyStatement {
            node_id: "shared".into(),
            statement: "3 < 5".into(),
            imports: vec![],
        });
    let api = selected_api();
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    let mut input = sample_decomp_input("submit_refinement", Some("ref-shared"), &"f".repeat(64));
    input.commit_req.shared_child_ids = vec!["shared".into()];
    input.commit_req.glue_helpers = "theorem inGlue : True := trivial".into();
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let sent = api.enqueued_payloads.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    for name in ["inGlue", "shared", "parentDep"] {
        assert!(!sent[0].source.contains(name));
        assert!(sent[1].source.contains(name));
    }
    assert_eq!(sent[1].request.bench_id, "lean4-proof");
    repo.0.lock().unwrap().shared_children.clear();
    *api.trusted_status.lock().unwrap() = Ok(formal_result(true));
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input).await,
        Err(DomainError::Conflict(_))
    ));
    let state = repo.0.lock().unwrap();
    assert!(state.committed_decomps.is_empty());
    assert!(!state.jobs.values().next().unwrap().pending);
}

#[tokio::test]
async fn auto_close_draft_timeout_preserves_original_obligation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let mut api = FakeApi::new(true, Ok(formal_result(true)));
    Arc::get_mut(&mut api).unwrap().draft = Some(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let input = sample_decomp_input("submit_skeleton", Some("sk-slow"), &"e".repeat(64));
    bridge
        .dispatch_mcp_decomposition(input.clone())
        .await
        .unwrap();
    let state = repo.0.lock().unwrap();
    assert_eq!(
        state.committed_decomps[0].glue_proof,
        input.commit_req.glue_proof
    );
    assert_eq!(state.committed_decomps[0].children.len(), 1);
    assert_eq!(api.enqueued_payloads.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn auto_close_falls_back_when_rewritten_proof_exceeds_single_node_limit() {
    let repo = MemRepo::default();
    let leaf = sample_leaf();
    let api = selected_api();
    let mut input = sample_decomp_input("submit_skeleton", Some("sk-auto"), &"c".repeat(64));
    let ctx = DecompositionVerificationContext {
        leaf: leaf.clone(),
        shared_children: vec![],
    };
    input.commit_req.glue_helpers = "-- x".into();
    let base_len = crate::verifier::assembly::assemble_glue_obligation(
        &ctx,
        &input.commit_req.children,
        &input.commit_req.glue_proof,
        &input.commit_req.glue_helpers,
        None,
    )
    .unwrap()
    .source
    .len();
    // Pad glue_helpers so the original obligation fits within 2 MiB by 16 bytes,
    // while inlining the auto-closed child adds helpers/bindings that exceed 2 MiB.
    let pad = 2 * 1024 * 1024 - base_len - 16;
    input.commit_req.glue_helpers = format!("-- x{}", "x".repeat(pad));
    let req = input.commit_req.clone();
    {
        let mut state = repo.0.lock().unwrap();
        state.leaf = Some(leaf);
    }
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_glue_inline_wait(Duration::ZERO);
    assert!(matches!(
        bridge.dispatch_mcp_decomposition(input.clone()).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    {
        let sent = api.enqueued_payloads.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].request.capability, "lean4:l1-draft");
        assert!(sent[1].request.request_id.starts_with("pmjob-"));
        assert_eq!(sent[1].request.bench_id, crate::verifier::LEAN4_BENCH_ID);
    }
    let restarted = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), restarted.clone());
    let result = bridge.dispatch_mcp_decomposition(input.clone()).await;
    assert!(matches!(
        result,
        Ok(McpDecompositionOutcome::Committed { .. })
    ));
    let state = repo.0.lock().unwrap();
    assert_eq!(state.committed_decomps.len(), 1);
    let committed = &state.committed_decomps[0];
    assert_eq!(committed.children.len(), 1);
    assert_eq!(committed.children[0].node_id, req.children[0].node_id);
    assert_eq!(committed.glue_proof, req.glue_proof);
    assert_eq!(committed.glue_helpers, req.glue_helpers);
    assert!(restarted.trusted_enqueues.lock().unwrap().is_empty());
}
