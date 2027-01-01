use super::*;
use crate::formal_compute::FormalComputeConfig;
use crate::verifier::TrustedVerifierConfig;

mod signature;

fn formal_configs(signature_max_bytes: usize) -> (FormalComputeConfig, TrustedVerifierConfig) {
    let pilot = FormalComputeConfig {
        project_id: "t-1".into(),
        signature_max_bytes,
        center_id: "center".into(),
        worker_id: "canonical".into(),
        reviewer_member: "Reviewer".into(),
        reviewer_worker: "draft-123456789abc".into(),
    };
    let trusted = TrustedVerifierConfig {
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
    (pilot, trusted)
}

fn formal_fixture(signature_bytes: usize) -> (MemRepo, Arc<FakeApi>) {
    // Assembly adds the declaration prefix. A three-byte ≤ distinguishes bytes from characters.
    let padding = " ".repeat(signature_bytes - "theorem goal : 2 ≤ 4".len());
    let mut leaf = sample_leaf();
    leaf.statement = format!("2 ≤ {padding}4");
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    (repo, api)
}

#[tokio::test]
async fn formal_signature_limit_checks_outbound_utf8_bytes_before_reservation() {
    for limit in [16_384, 65_536] {
        let (pilot, trusted) = formal_configs(limit);
        for bytes in [limit, limit + 1] {
            let (repo, api) = formal_fixture(bytes);
            let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
                .with_formal_compute(Some(&pilot), Some(&trusted))
                .unwrap();
            let mut input = sample_dispatch("submit_proof", Some("sub"), &"a".repeat(64));
            input.verifier_channel = VerifierChannel::Pmev;
            let result = bridge.dispatch_mcp_proof(input).await;
            let state = repo.0.lock().unwrap();
            assert!(state.aborted_jobs.is_empty());
            if bytes == limit {
                let job = result.unwrap();
                let sent = api.enqueued_payloads.lock().unwrap();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0].signatures[0].len(), limit);
                assert!(sent[0].request.request_id.starts_with("pmformal-"));
                assert!(state.jobs[&job.job_id].pending);
            } else {
                let expected = format!(
                    "PMEV_SIGNATURE_TOO_LARGE: signature_bytes={bytes}, limit_bytes={limit}"
                );
                assert!(matches!(result, Err(DomainError::BadRequest(msg)) if msg == expected));
                assert!(state.jobs.is_empty());
                assert!(api.trusted_enqueues.lock().unwrap().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn formal_limit_rollback_replays_large_jobs_even_after_an_initial_lookup_miss() {
    for (sub, verifying) in [(Some("sub"), false), (Some("sub"), true), (None, false)] {
        let (repo, api) = formal_fixture(16_385);
        let bridge = |limit| {
            let (pilot, trusted) = formal_configs(limit);
            ExternalVerifierBridge::new(repo.clone(), api.clone())
                .with_formal_compute(Some(&pilot), Some(&trusted))
                .unwrap()
        };
        let strict = bridge(16_384);
        let expanded = bridge(65_536);
        let mut input = sample_dispatch("submit_proof", sub, &"a".repeat(64));
        input.verifier_channel = VerifierChannel::Pmev;
        // The explicit lookup misses before the context read yields to the accepting host.
        repo.0.lock().unwrap().context_delay = Duration::from_millis(5);
        let (racing, accepted) = tokio::join!(
            biased;
            strict.dispatch_mcp_proof(input.clone()),
            async {
                repo.0.lock().unwrap().context_delay = Duration::ZERO;
                let accepted = expanded.dispatch_mcp_proof(input.clone()).await;
                if verifying {
                    // PG marks the node before the second Host loads the context.
                    let mut state = repo.0.lock().unwrap();
                    state.leaf.as_mut().unwrap().status = "VERIFYING".into();
                }
                accepted
            }
        );
        let job = accepted.unwrap();
        assert_eq!(racing.unwrap().job_id, job.job_id);
        let replay = strict.dispatch_mcp_proof(input).await.unwrap();
        assert_eq!(replay.job_id, job.job_id);
        assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
        assert_eq!(repo.0.lock().unwrap().jobs.len(), 1);
    }
}

#[tokio::test]
async fn formal_second_lookup_checks_sessions_only_for_the_pilot() {
    let (pilot, trusted) = formal_configs(16_384);
    for (project, marked) in [("t-1", true), ("t-2", false)] {
        let (repo, api) = formal_fixture(128);
        repo.0.lock().unwrap().leaf.as_mut().unwrap().task_id = project.into();
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_formal_compute(Some(&pilot), Some(&trusted))
            .unwrap();
        let mut input = sample_dispatch("submit_proof", Some("sub"), &"a".repeat(64));
        input.verifier_channel = VerifierChannel::Pmev;
        let mut other = input.clone();
        other.instance_session = Some("different".into());
        repo.0.lock().unwrap().context_delay = Duration::from_millis(5);
        let (racing, ()) = tokio::join!(
            biased;
            bridge.dispatch_mcp_proof(other.clone()),
            async {
                repo.0.lock().unwrap().context_delay = Duration::ZERO;
                bridge.dispatch_mcp_proof(input).await.unwrap();
                repo.0.lock().unwrap().leaf.as_mut().unwrap().status = "VERIFYING".into();
            }
        );
        if marked {
            assert!(matches!(racing, Err(DomainError::Forbidden(_))));
        } else {
            assert!(matches!(racing, Err(DomainError::Conflict(_))));
        }
        // The normal, non-racing lookup always authorizes the original caller.
        let retry = bridge.dispatch_mcp_proof(other).await;
        assert!(matches!(retry, Err(DomainError::Forbidden(_))));
        assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
        assert_eq!(repo.0.lock().unwrap().jobs.len(), 1);
    }
}

#[tokio::test]
async fn formal_dispatch_persists_binding_and_missing_decision_defers_both_verdicts() {
    let (pilot, trusted) = formal_configs(16_384);
    for (enabled, channel, project, op, marked) in [
        (false, VerifierChannel::Pmev, "t-1", "submit_proof", false),
        (true, VerifierChannel::Default, "t-1", "submit_proof", false),
        (true, VerifierChannel::Pmev, "t-2", "submit_proof", false),
        (true, VerifierChannel::Pmev, "t-1", "verify_draft", false),
        (true, VerifierChannel::Pmev, "t-1", "submit_proof", true),
    ] {
        let bytes = if channel == VerifierChannel::Default {
            16_385
        } else {
            16_384
        };
        let (repo, api) = formal_fixture(bytes);
        repo.0.lock().unwrap().leaf.as_mut().unwrap().task_id = project.into();
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_formal_compute(enabled.then_some(&pilot), Some(&trusted))
            .unwrap();
        let mut input = sample_dispatch(op, Some("sub"), &"a".repeat(64));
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

// FakeApi merges both enqueue methods. Keep them distinct here to catch a
// silent fallback to the default verifier when a PMEV signature is too long.
#[derive(Default)]
struct SignatureApi {
    capability: Option<&'static str>,
    sent: Mutex<Vec<(VerifierChannel, VerifierLeanPayload)>>,
    polls: Mutex<Vec<VerifierRequestEnvelope>>,
}

#[async_trait]
impl ExternalVerifierApi for SignatureApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some((self.capability.unwrap_or("lean4:l1-glue"), "lean436"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.sent
            .lock()
            .unwrap()
            .push((VerifierChannel::Default, payload.clone()));
        Ok("enqueued".into())
    }

    async fn enqueue_pmev_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.sent
            .lock()
            .unwrap()
            .push((VerifierChannel::Pmev, payload.clone()));
        Ok("enqueued".into())
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        panic!("expected a single-file Lean payload")
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.polls.lock().unwrap().push(request.clone());
        Ok(TrustedJobStatus::Exhausted)
    }
}

#[tokio::test]
async fn formal_signature_expansion_requires_an_actual_pilot_mark() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Case {
        Pilot,
        DefaultChannel,
        Disabled,
        Draft,
        WrongProject,
        AuthenticatedReviewer,
        SubmittingReviewer,
        RequiredModule,
    }
    use Case::*;

    for case in [
        Pilot,
        DefaultChannel,
        Disabled,
        Draft,
        WrongProject,
        AuthenticatedReviewer,
        SubmittingReviewer,
        RequiredModule,
    ] {
        for bytes in [16_384, 16_385] {
            let (repo, _) = formal_fixture(bytes);
            let (mut pilot, mut trusted) = formal_configs(65_536);
            let op = if case == Draft {
                "verify_draft"
            } else {
                "submit_proof"
            };
            let mut input = sample_dispatch(op, Some("sub"), &"a".repeat(64));
            input.verifier_channel = VerifierChannel::Pmev;
            match case {
                DefaultChannel => input.verifier_channel = VerifierChannel::Default,
                WrongProject => pilot.project_id = "t-2".into(),
                AuthenticatedReviewer => input.authenticated_member = Some("rEVIEWER".into()),
                SubmittingReviewer => {
                    // Pass the authenticated-member check but fail mark's submitter check.
                    input.authenticated_member = None;
                    pilot.reviewer_member = "aDa".into();
                }
                RequiredModule => {
                    trusted.required_modules.insert("Mathlib".into());
                }
                Pilot | Disabled | Draft => {}
            }
            let channel = input.verifier_channel;
            let api = Arc::new(SignatureApi {
                capability: Some("lean4:l1"),
                ..Default::default()
            });
            let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
                .with_formal_compute((case != Disabled).then_some(&pilot), Some(&trusted))
                .unwrap();
            let result = bridge.dispatch_mcp_proof(input).await;
            let state = repo.0.lock().unwrap();
            let sent = api.sent.lock().unwrap();
            assert!(state.aborted_jobs.is_empty() && api.polls.lock().unwrap().is_empty());
            if bytes > 16_384 && !matches!(case, Pilot | DefaultChannel) {
                let expected = "PMEV signature is 16385 bytes (maximum 16384 bytes)";
                assert!(matches!(result, Err(DomainError::BadRequest(msg)) if msg == expected));
                assert!(sent.is_empty() && state.jobs.is_empty(), "{case:?}");
                assert_eq!(state.leaf.as_ref().unwrap().verify_attempts_used, 0);
                for path in [ImportPath::SingleNode, ImportPath::Draft] {
                    assert_eq!(
                        bridge
                            .import_metrics
                            .count(path, ImportProfile::MathlibRoot),
                        0
                    );
                }
                continue;
            }
            let job = result.unwrap();
            assert_eq!(sent.len(), 1, "{case:?}");
            let (route, payload) = &sent[0];
            assert_eq!(*route, channel);
            assert_eq!(payload.request.delivery_id, job.job_id);
            assert_eq!(payload.signatures[0].len(), bytes);
            assert_eq!(
                payload.request.request_id.starts_with("pmformal-"),
                case == Pilot
            );
            assert_eq!(state.jobs[&job.job_id].verifier_channel, channel.as_str());
        }
    }
}

fn leaf_with_dependency_signature(bytes: usize) -> LeafVerificationContext {
    let mut leaf = sample_leaf();
    leaf.deps.push(LeafDependencyStatement {
        node_id: "private_hypothesis".into(),
        statement: "1 ≤ 2".into(),
        imports: vec!["Mathlib".into()],
    });
    let base = assemble_leaf_obligation(&leaf, "by decide", "", None).unwrap();
    leaf.deps[0]
        .statement
        .insert_str(1, &" ".repeat(bytes - base.signature.len()));
    leaf
}

fn assert_pmev_signature_error(error: DomainError, bytes: usize) {
    let DomainError::BadRequest(message) = error else {
        panic!("expected a signature rejection, got {error:?}")
    };
    assert!(message.contains("PMEV") && message.contains("signature"));
    assert!(message.contains("16384") && message.contains(&bytes.to_string()));
    assert!(!message.contains("private_hypothesis") && !message.contains("2 + 2 = 4"));
}

#[tokio::test]
async fn pmev_signature_counts_utf8_dependency_binders_for_glue_and_draft() {
    for (op, cap, path) in [
        ("submit_proof", "lean4:l1-glue", ImportPath::SingleNode),
        ("verify_draft", "lean4:l1-draft", ImportPath::Draft),
    ] {
        for (channel, bytes) in [
            (VerifierChannel::Pmev, 16_384),
            (VerifierChannel::Pmev, 16_385),
            (VerifierChannel::Default, 16_385),
        ] {
            let leaf = leaf_with_dependency_signature(bytes);
            assert!(leaf.statement.len() < 16_384 && leaf.deps[0].statement.len() < 16_384);
            let mut input = sample_dispatch(op, None, &"a".repeat(64));
            input.verifier_channel = channel;
            let (assembled, _) = assemble_with_hint(&leaf, &input, false).unwrap();
            assert_eq!(assembled.signature.len(), bytes);
            assert!(assembled.signature.chars().count() < 16_384);
            let repo = MemRepo::default();
            repo.0.lock().unwrap().leaf = Some(leaf);
            let api = Arc::new(SignatureApi::default());
            let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
            let result = bridge.dispatch_mcp_proof(input).await;
            let state = repo.0.lock().unwrap();
            let sent = api.sent.lock().unwrap();
            assert!(state.aborted_jobs.is_empty() && api.polls.lock().unwrap().is_empty());
            let attempts = state.leaf.as_ref().unwrap().verify_attempts_used;
            let imports = bridge
                .import_metrics
                .count(path, ImportProfile::MathlibRoot);
            if channel == VerifierChannel::Pmev && bytes > 16_384 {
                assert_pmev_signature_error(result.unwrap_err(), bytes);
                assert!(state.jobs.is_empty() && sent.is_empty());
                assert_eq!((attempts, imports), (0, 0));
                continue;
            }
            let job = result.unwrap();
            assert_eq!(sent.len(), 1);
            let (route, payload) = &sent[0];
            assert_eq!(*route, channel);
            assert_eq!(payload.request.capability, cap);
            assert_eq!(payload.request.delivery_id, job.job_id);
            assert_eq!(payload.signatures, [assembled.signature]);
            assert_eq!(state.jobs[&job.job_id].verifier_channel, channel.as_str());
            assert_eq!(attempts, i32::from(op == "verify_draft"));
            assert_eq!(imports, 1);
        }
    }
}

#[tokio::test]
async fn pmev_signature_preflight_checks_the_distinct_assembled_imports() {
    for (count, name_size) in [(256, 256), (257, 256), (256, 257)] {
        let mut leaf = sample_leaf();
        // Mathlib is repeated across the node and task. It counts once.
        leaf.allowed_imports = (2..count).map(|i| format!("Fixture{i}")).collect();
        leaf.allowed_imports.push("M".repeat(name_size));
        let mut input = sample_dispatch("submit_proof", None, &"a".repeat(64));
        input.verifier_channel = VerifierChannel::Pmev;
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(leaf);
        let api = Arc::new(SignatureApi::default());
        let result = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .dispatch_mcp_proof(input)
            .await;
        let sent = api.sent.lock().unwrap();
        if count == 256 && name_size == 256 {
            assert!(result.unwrap().pending);
            assert_eq!(sent[0].1.allowed_imports.len(), 256);
        } else {
            assert!(matches!(result, Err(DomainError::BadRequest(msg))
                if msg.contains("allowed_imports") && msg.contains("257")));
            assert!(sent.is_empty());
            let state = repo.0.lock().unwrap();
            assert!(state.jobs.is_empty() && state.aborted_jobs.is_empty());
        }
    }
}

#[tokio::test]
async fn pmev_signature_is_independent_of_the_pilot_source_cutoff() {
    let (pilot, trusted) = formal_configs(65_536);
    for (leaf, oversized, enabled) in [
        (sample_leaf(), false, false),
        (leaf_with_dependency_signature(17_569), true, false),
        (sample_leaf(), false, true),
        (leaf_with_dependency_signature(17_569), true, true),
    ] {
        let mut input = sample_dispatch("submit_proof", Some("long-body"), &"a".repeat(64));
        input.verifier_channel = VerifierChannel::Pmev;
        input.proof_body.push_str(" -- ");
        let (base, _) = assemble_with_hint(&leaf, &input, false).unwrap();
        input
            .proof_body
            .push_str(&"x".repeat(256 * 1024 - base.source.len()));
        let mut payload: Value = serde_json::from_str(&input.payload_json).unwrap();
        payload["proof_body"] = json!(input.proof_body);
        payload["verifier_channel"] = json!("pmev");
        input.payload_json = payload.to_string();
        input.request_digest = crate::mcp::submission_payload_digest(&payload);
        let (assembled, _) = assemble_with_hint(&leaf, &input, false).unwrap();
        assert_eq!(assembled.source.len(), 256 * 1024);
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(leaf);
        let api = FakeApi::new(true, Ok(TrustedJobStatus::Exhausted));
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_formal_compute(enabled.then_some(&pilot), Some(&trusted))
            .unwrap();
        let result = bridge.dispatch_mcp_proof(input).await;
        let state = repo.0.lock().unwrap();
        let sent = api.enqueued_payloads.lock().unwrap();
        if oversized {
            assert_eq!(assembled.signature.len(), 17_569);
            assert_pmev_signature_error(result.unwrap_err(), 17_569);
            assert!(sent.is_empty() && state.jobs.is_empty() && state.aborted_jobs.is_empty());
        } else {
            let stored = &state.jobs[&result.unwrap().job_id];
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].signatures, [assembled.signature]);
            assert!(!sent[0].request.request_id.starts_with("pmformal-"));
            let PmevZstEnvelope::SingleFile { lean_payload, .. } =
                decode_pmev_zst(stored.payload_zst.as_deref().unwrap()).unwrap()
            else {
                panic!("expected a single-file reservation")
            };
            assert_eq!(lean_payload, sent[0]);
        }
    }
}

#[tokio::test]
async fn pmev_signature_replays_first_but_checks_a_fresh_implicit_attempt() {
    for (submission, status) in [
        (Some("key"), "LEASED"),
        (None, "LEASED"),
        (None, "VERIFYING"),
    ] {
        let repo = MemRepo::default();
        repo.0.lock().unwrap().leaf = Some(sample_leaf());
        let api = Arc::new(SignatureApi::default());
        let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
        let mut input = sample_dispatch("submit_proof", submission, &"a".repeat(64));
        input.verifier_channel = VerifierChannel::Pmev;
        let (first, hint) = bridge
            .dispatch_mcp_proof_with_hints(input.clone(), false)
            .await
            .unwrap();
        let original = api.sent.lock().unwrap()[0].1.request.clone();
        assert!(first.pending && hint.is_some());

        // The current context would fail admission and give different import advice.
        let mut changed = leaf_with_dependency_signature(16_385);
        changed.status = status.into();
        repo.0.lock().unwrap().leaf = Some(changed);
        let restarted = ExternalVerifierBridge::new(repo.clone(), api.clone());
        let mut mismatch = input.clone();
        // Keep the implicit lookup key (first 24 hex digits) unchanged.
        mismatch.request_digest.replace_range(24.., &"b".repeat(40));
        let mut intruder = mismatch.clone();
        intruder.instance_session = Some("other-instance".into());
        assert!(matches!(
            restarted.dispatch_mcp_proof(intruder).await,
            Err(DomainError::Forbidden(_))
        ));
        assert!(matches!(
            restarted.dispatch_mcp_proof(mismatch).await,
            Err(DomainError::Conflict(_))
        ));
        assert!(api.polls.lock().unwrap().is_empty());
        let (settled, saved_hint) = restarted
            .dispatch_mcp_proof_with_hints(input.clone(), false)
            .await
            .unwrap();
        assert_eq!(settled.job_id, first.job_id);
        assert_eq!(saved_hint, hint);
        assert!(!settled.pending);
        let old = repo.0.lock().unwrap().jobs[&first.job_id].clone();
        assert!(old.is_retryable_failure());

        if submission.is_some() || status == "VERIFYING" {
            assert_eq!(restarted.dispatch_mcp_proof(input).await.unwrap(), settled);
        } else {
            // A successor gets its own key and must pass the current byte limit.
            let error = restarted
                .dispatch_mcp_proof(input.clone())
                .await
                .unwrap_err();
            assert_pmev_signature_error(error, 16_385);
            {
                let mut state = repo.0.lock().unwrap();
                assert_eq!(state.jobs.len(), 1);
                assert!(state.aborted_jobs.is_empty());
                state.leaf = Some(sample_leaf());
            }
            let retry = restarted.dispatch_mcp_proof(input).await.unwrap();
            assert_eq!(retry.submission_id, old.retry_submission_id(1));
            assert_ne!(retry.job_id, first.job_id);
        }
        assert_eq!(*api.polls.lock().unwrap(), [original]);
        let fresh = submission.is_none() && status == "LEASED";
        assert_eq!(api.sent.lock().unwrap().len(), 1 + usize::from(fresh));
        assert_eq!(
            restarted
                .import_metrics
                .count(ImportPath::SingleNode, ImportProfile::MathlibRoot),
            u64::from(fresh)
        );
    }
}
