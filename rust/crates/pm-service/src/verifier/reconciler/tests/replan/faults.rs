use super::*;

#[tokio::test]
async fn unsent_replan_is_retryable_only_after_confirmed_failure() {
    for lost in [false, true] {
        let (repo, queue, bridge) = replan_fixture();
        let unsent =
            DomainError::ServiceUnavailable(crate::verifier::client::UNSENT_UPSTREAM.into());
        *queue.enqueue_error.lock().unwrap() = Some(if lost {
            DomainError::ServiceUnavailable("lost reply".into())
        } else {
            unsent.clone()
        });
        let first = bridge.verify_replan_glue(execute(100.)).await;
        if lost {
            queued(first.unwrap());
            *queue.probe_error.lock().unwrap() =
                Some(DomainError::ServiceUnavailable("timeout".into()));
            assert_eq!(bridge.reconcile_pending_mcp_jobs(170.).await, 0);
            *queue.probe_error.lock().unwrap() = Some(unsent);
            assert_eq!(bridge.reconcile_pending_mcp_jobs(171.).await, 1);
        } else {
            assert!(matches!(first, Err(DomainError::ServiceUnavailable(_))));
        }
        let fault = assert_fault(&repo, "VERIFIER_DISPATCH_UNSENT", "dispatch", true);
        assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);
        let second = queued(bridge.verify_replan_glue(execute(180.)).await.unwrap());
        assert_ne!(fault["request_id"], second["request_id"]);
        assert_eq!(queue.enqueues.load(Ordering::Relaxed), 2);
    }
}

fn replan_fixture() -> (MemRepo, Arc<Queue>, ExternalVerifierBridge<MemRepo>) {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());
    let queue = Arc::new(Queue::default());
    let bridge = ExternalVerifierBridge::new(repo.clone(), queue.clone())
        .with_glue_inline_wait(Duration::ZERO);
    (repo, queue, bridge)
}

fn proposal() -> ReplanGlueVerifyInput {
    let mut input = execute(100.0);
    input.operation = "propose_replan".into();
    input.actor.role = "prover".into();
    input.actor.member_id = Some("Author".into());
    input.agent_id = Some("Author:1".into());
    input
}

fn assert_fault(repo: &MemRepo, code: &str, stage: &str, retryable: bool) -> Value {
    let state = repo.0.lock().unwrap();
    assert!(state.committed_decomps.is_empty() && state.committed_nodes.is_empty());
    assert_eq!(state.leaf, Some(sample_leaf()));
    assert_eq!(state.jobs.len(), 1);
    let job = state.jobs.values().next().unwrap();
    assert!(!job.pending);
    assert_eq!(job.is_retryable_failure(), retryable);
    let result: Value = serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
    for key in ["ok", "verified", "trusted", "compiler_checked"] {
        assert_eq!(result[key], false, "{key}: {result}");
    }
    assert_eq!(result["error_code"], code);
    assert_eq!(result["stage"], stage);
    let request: VerifierRequestEnvelope =
        serde_json::from_str(&job.verifier_request_json).unwrap();
    assert_eq!(result["request_id"], request.request_id);
    assert!(!result.to_string().contains("sensitive"));
    result
}

fn signed_fault(queue: &Queue, id: &str, class: &str) -> TrustedJobStatus {
    use crate::verifier::client::{tests::sign_view, verify_signed_status};
    let req = queue.jobs.lock().unwrap()[id].0.request.clone();
    let mut receipt = json!(req);
    receipt.as_object_mut().unwrap().extend(
        json!({
            "worker_id": "worker-1", "lease_id": "lease-0000000000000001", "epoch": 1,
            "attempt": 2, "trusted": class == "timeout", "outcome": "infra_fault",
            "failure_class": class, "peak_rss_kb": 2048, "elapsed_ms": 53,
            "detail": "theorem sensitive : True\n/sensitive/path\nBearer sensitive",
            "stage": "sensitive", "reason": "sensitive",
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let mut view = sign_view(&req, &receipt, "test-key");
    view["attempts"] = json!(2);
    verify_signed_status(&view, &req, &["test-key"], "worker-1").unwrap()
}

#[tokio::test]
async fn replan_signed_infra_faults_preserve_safe_evidence_without_verdicts() {
    for input in [proposal(), execute(100.0)] {
        for (class, execution, code) in [
            ("resource_limit", "RESOURCE_LIMIT", "RESOURCE_LIMIT"),
            ("timeout", "TRANSPORT", "TRANSPORT_TIMEOUT"),
            ("environment", "ENV_FAULT", "WORKER_ENV_FAULT"),
            ("invalid_input", "ENV_FAULT", "INVALID_INPUT"),
        ] {
            let (repo, queue, bridge) = replan_fixture();
            let first = queued(bridge.verify_replan_glue(input.clone()).await.unwrap());
            let id = first["request_id"].as_str().unwrap();
            queue.finish(id, signed_fault(&queue, id, class));
            assert_eq!(bridge.reconcile_pending_mcp_jobs(101.0).await, 1);
            let result = assert_fault(&repo, code, "worker", class != "invalid_input");
            assert_eq!(result["failure_class"], class);
            assert_eq!(result["execution_class"], execution);
            assert_eq!(result["attempt"], 2);
            assert_eq!(result["elapsed_ms"], 53);
            assert_eq!(result["peak_rss_mb"], 2.0);
            let replay = bridge.verify_replan_glue(input.clone()).await.unwrap();
            if class == "invalid_input" {
                assert!(matches!(replay, ReplanGlueVerifyOutcome::Rejected(v)
                    if v["error_code"] == code && v["job_id"] == first["job_id"]));
                assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);
            } else {
                assert_ne!(queued(replay)["request_id"], id);
            }
        }
    }
}

#[tokio::test]
async fn replan_unsigned_exhaustion_does_not_invent_worker_failures() {
    for (attempts, reason, code) in [
        (0, "queue_wait_timeout", "VERIFIER_QUEUE_TIMEOUT"),
        (3, "lease_expired", "VERIFIER_LEASE_EXPIRED"),
        (1, "sensitive", "VERIFIER_EXHAUSTED"),
    ] {
        let (repo, queue, bridge) = replan_fixture();
        let first = queued(bridge.verify_replan_glue(proposal()).await.unwrap());
        let id = first["request_id"].as_str().unwrap();
        let request = queue.jobs.lock().unwrap()[id].0.request.clone();
        let view = json!({"state": "exhausted", "request": request,
            "attempts": attempts, "scheduling": {"reason": reason}});
        let status =
            crate::verifier::client::verify_signed_status(&view, &request, &[], "*").unwrap();
        queue.finish(id, status);
        assert_eq!(bridge.reconcile_pending_mcp_jobs(101.0).await, 1);
        let result = assert_fault(&repo, code, "queue", true);
        assert_eq!(result["attempts"], attempts);
        assert!(result["failure_class"].is_null() && result["attempt"].is_null());
    }
}

#[tokio::test]
async fn replan_dispatch_rejection_scope_change_and_expiry_are_distinct() {
    for error in [
        DomainError::BadRequest("sensitive".into()),
        DomainError::Conflict("sensitive".into()),
    ] {
        let (repo, queue, bridge) = replan_fixture();
        let conflict = matches!(error, DomainError::Conflict(_));
        *queue.enqueue_error.lock().unwrap() = Some(error);
        for _ in 0..2 {
            let err = bridge.verify_replan_glue(proposal()).await.unwrap_err();
            assert_eq!(matches!(err, DomainError::Conflict(_)), conflict);
            assert!(!err.to_string().contains("sensitive"));
            assert_fault(&repo, "VERIFIER_DISPATCH_REJECTED", "dispatch", false);
        }
        assert_eq!(queue.enqueues.load(Ordering::Relaxed), 1);
    }
    for (stage, code) in [
        ("scope", "VERIFIER_SCOPE_CHANGED"),
        ("status", "VERIFIER_REQUEST_EXPIRED"),
    ] {
        let (repo, queue, bridge) = replan_fixture();
        queued(bridge.verify_replan_glue(proposal()).await.unwrap());
        if stage == "scope" {
            *queue.replay_scope.lock().unwrap() = json!(["changed"]);
        } else {
            queue.jobs.lock().unwrap().clear();
        }
        assert_eq!(bridge.reconcile_pending_mcp_jobs(101.0).await, 1);
        assert_fault(&repo, code, stage, true);
    }
}

#[tokio::test]
async fn replan_submitter_is_the_author_even_during_independent_review() {
    let (_, queue, bridge) = replan_fixture();
    let mut unnamed = execute(100.0);
    unnamed.actor.member_id = None;
    let mut review = approval();
    review.proposal_proposer = Some("Author".into());
    for (input, expected) in [
        (proposal(), Some("Author")),
        (execute(100.0), Some("Reviewer")),
        (unnamed, None),
        (review.clone(), Some("Author")),
        (approval(), None),
    ] {
        let id = pending(bridge.verify_replan_glue(input).await.unwrap());
        assert_eq!(
            queue.jobs.lock().unwrap()[&id]
                .0
                .submitter_member_id
                .as_deref(),
            expected
        );
    }
    let id = pending(bridge.verify_replan_glue(review.clone()).await.unwrap());
    queue.finish(&id, signed_fault(&queue, &id, "invalid_input"));
    assert!(matches!(bridge.verify_replan_glue(review).await.unwrap(),
        ReplanGlueVerifyOutcome::Rejected(v) if v["retryable"] == false && !v.to_string().contains("sensitive")));
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 5);
}

#[tokio::test]
async fn replan_signature_and_escaped_payload_limits_precede_reservation() {
    let (_, queue, bridge) = replan_fixture();
    let id = pending(bridge.verify_replan_glue(proposal()).await.unwrap());
    let base = queue.jobs.lock().unwrap()[&id].0.signatures[0].len();
    for size in [16385, 65536, 65537] {
        let (repo, queue, bridge) = replan_fixture();
        let mut input = proposal();
        input.children[0]
            .statement
            .push_str(&"x".repeat(size - base - "α".len()));
        input.children[0].statement.push('α');
        let result = bridge.verify_replan_glue(input).await;
        if size <= 65536 {
            let id = pending(result.unwrap());
            assert_eq!(queue.jobs.lock().unwrap()[&id].0.signatures[0].len(), size);
        } else {
            assert!(
                matches!(result, Err(DomainError::BadRequest(msg)) if msg.contains("65537") && msg.contains("65536"))
            );
            assert!(repo.0.lock().unwrap().jobs.is_empty());
            assert_eq!(queue.enqueues.load(Ordering::Relaxed), 0);
        }
    }
    let (repo, queue, bridge) = replan_fixture();
    let mut input = proposal();
    input.glue_proof = format!("by\n  -- {}\n  trivial", "\\".repeat(1_320_000));
    let err = bridge.verify_replan_glue(input).await.unwrap_err();
    assert!(matches!(err, DomainError::BadRequest(msg) if msg.contains("2621440")));
    assert!(repo.0.lock().unwrap().jobs.is_empty());
    assert_eq!(queue.enqueues.load(Ordering::Relaxed), 0);
}
