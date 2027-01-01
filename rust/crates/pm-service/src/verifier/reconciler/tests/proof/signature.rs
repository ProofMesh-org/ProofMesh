use super::*;

async fn check_formal_dependency_preflight(
    limit: usize,
    bytes: usize,
    count: usize,
    name_bytes: usize,
    rejection: Option<&str>,
) {
    let mut leaf = leaf_with_dependency_signature(bytes);
    assert!(leaf.statement.len() < limit && leaf.deps[0].statement.len() < limit);
    // Mathlib appears on the task, node and dependency. Only the dependency
    // adds FixtureDep, and the long name is allowed but never imported.
    leaf.deps[0].imports.push("FixtureDep".into());
    leaf.allowed_imports = (3..count).map(|i| format!("Fixture{i}")).collect();
    leaf.allowed_imports.push("M".repeat(name_bytes));
    let mut input = sample_dispatch("submit_proof", Some("sub"), &"a".repeat(64));
    input.verifier_channel = VerifierChannel::Pmev;
    let (assembled, _) = assemble_with_hint(&leaf, &input, false).unwrap();
    assert_eq!(assembled.signature.len(), bytes);
    assert!(assembled.signature.chars().count() < limit);
    assert!(assembled.source.len() < 256 * 1024);
    assert_eq!(assembled.allowed_imports.len(), count);
    assert_eq!(assembled.effective_imports.len(), 2);

    let (pilot, trusted) = formal_configs(limit);
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(leaf);
    let api = FakeApi::new(true, Ok(TrustedJobStatus::Exhausted));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_formal_compute(Some(&pilot), Some(&trusted))
        .unwrap();
    let result = bridge.dispatch_mcp_proof(input).await;
    let state = repo.0.lock().unwrap();
    let sent = api.enqueued_payloads.lock().unwrap();
    let accepted = rejection.is_none();
    assert_eq!(state.jobs.len(), usize::from(accepted));
    assert_eq!(sent.len(), usize::from(accepted));
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), sent.len());
    assert!(state.aborted_jobs.is_empty());
    assert_eq!(state.leaf.as_ref().unwrap().verify_attempts_used, 0);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::SingleNode, ImportProfile::MathlibRoot),
        u64::from(accepted)
    );
    if let Some(expected) = rejection {
        let DomainError::BadRequest(message) = result.unwrap_err() else {
            panic!("expected a formal admission error")
        };
        assert_eq!(message, expected);
    } else {
        let job = result.unwrap();
        assert_eq!(state.jobs[&job.job_id].verifier_channel, "pmev");
        assert!(sent[0].request.request_id.starts_with("pmformal-"));
        assert_eq!(sent[0].signatures, [assembled.signature]);
        assert_eq!(sent[0].allowed_imports, assembled.allowed_imports);
    }
}

#[tokio::test]
async fn formal_signature_limit_includes_dependency_binders() {
    for (limit, count) in [(16_384, 256), (65_536, 257)] {
        // The signature error takes precedence even when the allowlist also overflows.
        let bytes = limit + 1;
        let error =
            format!("PMEV_SIGNATURE_TOO_LARGE: signature_bytes={bytes}, limit_bytes={limit}");
        check_formal_dependency_preflight(limit, bytes, count, 256, Some(&error)).await;
    }
    check_formal_dependency_preflight(65_536, 65_536, 256, 256, None).await;
}

#[tokio::test]
async fn formal_signature_expansion_preserves_assembled_import_limits() {
    for (count, name_bytes, error) in [
        (256, 256, None),
        (
            257,
            256,
            Some("PMEV allowed_imports has 257 modules (maximum 256)"),
        ),
        (
            256,
            257,
            Some("PMEV allowed_imports module is 257 bytes (maximum 256 bytes)"),
        ),
    ] {
        check_formal_dependency_preflight(65_536, 16_385, count, name_bytes, error).await;
    }
}

// Dispatch asks for the verifier scope after resolving the submission key.
// Make the winning reservation visible at that point, before preflight.
struct LateProofApi {
    repo: MemRepo,
    winner: Mutex<Option<ExternalVerificationJobRecord>>,
    polls: Mutex<Vec<VerifierRequestEnvelope>>,
}

impl LateProofApi {
    fn publish(&self) {
        if let Some(job) = self.winner.lock().unwrap().take() {
            let mut state = self.repo.0.lock().unwrap();
            assert!(state.jobs.insert(job.job_id.clone(), job).is_none());
        }
    }
}

#[async_trait]
impl ExternalVerifierApi for LateProofApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        self.publish();
        Some(("lean4:l1", "lean436"))
    }

    fn router_notifications(&self) -> bool {
        // Dispatch freezes this policy immediately before reserve_external_job.
        panic!("replay reached reservation setup")
    }

    async fn enqueue_trusted_lean(&self, _: &VerifierLeanPayload) -> Result<String, DomainError> {
        panic!("replay enqueued a second proof")
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        panic!("replay enqueued a second request")
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.polls.lock().unwrap().push(request.clone());
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        })
    }
}

async fn formal_replay_winner(
    repo: &MemRepo,
    api: Arc<FakeApi>,
    input: &McpProofDispatchInput,
) -> (
    ExternalVerificationJobRecord,
    VerifierRequestEnvelope,
    Option<Value>,
) {
    let (pilot, trusted) = formal_configs(65_536);
    let expanded = ExternalVerifierBridge::new(repo.clone(), api.clone())
        .with_formal_compute(Some(&pilot), Some(&trusted))
        .unwrap();
    let (job, hint) = expanded
        .dispatch_mcp_proof_with_hints(input.clone(), false)
        .await
        .unwrap();
    assert_eq!(api.trusted_enqueues.lock().unwrap().len(), 1);
    let original = api.enqueued_payloads.lock().unwrap()[0].request.clone();
    assert!(original.request_id.starts_with("pmformal-") && hint.is_some());
    let saved = repo.0.lock().unwrap().jobs.remove(&job.job_id).unwrap();
    (saved, original, hint)
}

#[tokio::test]
async fn formal_recheck_after_disable_authorizes_before_digest_and_poll() {
    let (repo, api) = formal_fixture(16_385);
    let mut input = sample_dispatch("submit_proof", Some("original"), &"a".repeat(64));
    input.verifier_channel = VerifierChannel::Pmev;
    input.instance_session = Some("owner".into());
    let (saved, original, hint) = formal_replay_winner(&repo, api, &input).await;

    for phase in [
        "preflight",
        "verifying",
        "reassigned",
        "epoch",
        "expired",
        "deadline",
    ] {
        let mut leaf = leaf_with_dependency_signature(16_385);
        let mut winner = saved.clone();
        match phase {
            "preflight" => {}
            "verifying" => {
                leaf.status = "VERIFYING".into();
                // The journal still lacks an ACK. Identify the pilot by its envelope.
                winner.verifier_request_id = format!("pending-{}", &saved.job_id[3..]);
            }
            "reassigned" | "epoch" => {
                if phase == "reassigned" {
                    leaf.claimed_by = Some("Bob:2".into());
                }
                leaf.lease_epoch += 1;
                winner.pending = false;
                winner.status = "DONE".into();
                winner.result_json = Some(json!({"ok": false}).to_string());
                winner.payload_zst = None;
            }
            "expired" => leaf.lease_expires_at = Some(input.now),
            "deadline" => leaf.session_deadline_at = Some(input.now),
            _ => unreachable!(),
        }
        for (foreign, mismatch) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut retry = input.clone();
            if foreign {
                retry.instance_session = Some("other".into());
            }
            if mismatch {
                retry.request_digest.replace_range(63.., "b");
            }
            let reader = MemRepo::default();
            reader.0.lock().unwrap().leaf = Some(leaf.clone());
            let late = Arc::new(LateProofApi {
                repo: reader.clone(),
                winner: Mutex::new(Some(winner.clone())),
                polls: Mutex::default(),
            });
            let off = ExternalVerifierBridge::new(reader.clone(), late.clone());
            let attempt = off.dispatch_mcp_proof_with_hints(retry, false);
            let result = if phase == "preflight" {
                attempt.await
            } else {
                // The initial explicit lookup misses before the context read yields.
                reader.0.lock().unwrap().context_delay = Duration::from_millis(5);
                tokio::join!(biased; attempt, async { late.publish() }).0
            };
            if foreign {
                assert!(matches!(result, Err(DomainError::Forbidden(_))));
            } else if mismatch {
                assert!(matches!(result, Err(DomainError::Conflict(msg))
                    if msg.contains("different payload")));
            } else {
                let (replayed, advice) = result.unwrap();
                assert_eq!(replayed, winner.to_public());
                assert_eq!(advice, hint);
            }
            let polls = late.polls.lock().unwrap();
            if foreign || mismatch || !winner.pending || phase == "verifying" {
                assert!(polls.is_empty(), "{phase}");
            } else {
                assert_eq!(polls.as_slice(), std::slice::from_ref(&original));
            }
            let state = reader.0.lock().unwrap();
            assert_eq!(state.jobs.len(), 1);
            assert!(state.aborted_jobs.is_empty());
            if foreign || mismatch {
                assert!(state.touched_jobs.is_empty());
            }
        }
    }
}

#[tokio::test]
async fn formal_preflight_rechecks_the_resolved_implicit_successor() {
    let (repo, api) = formal_fixture(16_385);
    let mut input = sample_dispatch("submit_proof", None, &"a".repeat(64));
    input.verifier_channel = VerifierChannel::Pmev;
    // Exhaust an ordinary job while the in-memory lease remains active.
    let large = repo.0.lock().unwrap().leaf.replace(sample_leaf());
    let ordinary = ExternalVerifierBridge::new(repo.clone(), Arc::new(SignatureApi::default()));
    let first = ordinary.dispatch_mcp_proof(input.clone()).await.unwrap();
    let done = ordinary.poll_mcp_job(&first.job_id, 101.0).await.unwrap();
    assert!(!done.unwrap().pending);
    input.now = 102.0;
    let successor = {
        let mut state = repo.0.lock().unwrap();
        state.leaf = large;
        let base = &state.jobs[&first.job_id];
        assert!(base.is_retryable_failure());
        base.retry_submission_id(1)
    };

    let (winner, original, hint) = formal_replay_winner(&repo, api, &input).await;
    assert_eq!(winner.submission_id, successor);
    let job = winner.to_public();
    repo.0.lock().unwrap().leaf = Some(leaf_with_dependency_signature(16_385));
    let late = Arc::new(LateProofApi {
        repo: repo.clone(),
        winner: Mutex::new(Some(winner)),
        polls: Mutex::default(),
    });
    let off = ExternalVerifierBridge::new(repo.clone(), late.clone());
    let result = off
        .dispatch_mcp_proof_with_hints(input, false)
        .await
        .unwrap();
    assert_eq!(result, (job, hint));
    assert_eq!(*late.polls.lock().unwrap(), [original]);
    assert_eq!(
        off.import_metrics
            .count(ImportPath::SingleNode, ImportProfile::MathlibRoot),
        0
    );
    let state = repo.0.lock().unwrap();
    assert_eq!(state.jobs.len(), 2);
    assert!(state.aborted_jobs.is_empty());
}
