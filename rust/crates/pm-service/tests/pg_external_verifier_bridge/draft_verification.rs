#[tokio::test]
async fn delayed_draft_ack_and_transient_404_keep_one_attempt_and_one_owner() {
    let Some(r) = rig_with_connections(3).await else {
        return;
    };
    let node = "n-draft-delayed";
    r.task("t-delayed").await;
    r.open_node("t-delayed", node).await;
    r.claim(node, "Ada:1", "Ada", T0, 1200.).await;
    let before = r.lease_activity(node).await;
    let mut input = mcp_dispatch_input(
        node,
        "by trivial",
        "Ada:1",
        "Ada",
        None,
        None,
        false,
        T0 + 1.,
    );
    input.operation = "verify_draft".into();
    r.api.lost_ack.store(true, Ordering::SeqCst);
    let first = r.bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
    assert!(first.pending);
    let missing = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(RecordingTrustedApi::new()));
    input.now = T0 + 60.;
    let replay = || missing.dispatch_mcp_proof(input.clone());
    let (a, b, sweep) = tokio::join!(
        replay(),
        replay(),
        missing.reconcile_pending_mcp_jobs(T0 + 61.)
    );
    assert_eq!(sweep, 0);
    for same in [a.unwrap(), b.unwrap()] {
        assert!(same.pending);
        assert_eq!(same.job_id, first.job_id);
    }
    assert_eq!(r.job_count_for_node(node).await, 1);
    assert_eq!(r.verify_attempts_used(node).await, 1);
    assert_eq!(r.lease_activity(node).await, before);
    r.api.lost_ack.store(false, Ordering::SeqCst);
    r.api.set_draft_completed("passed", None, "ok");
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 90.).await, 1);
    assert_eq!(missing.reconcile_pending_mcp_jobs(T0 + 91.).await, 0);
    let done = replay().await.unwrap();
    assert!(!done.pending);
    assert_eq!(done.job_id, first.job_id);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used(node).await, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id=$1")
        .bind(node)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 1);
    r.finish().await;
}

#[tokio::test]
async fn implicit_draft_retries_share_one_job_and_charge_after_each_environment_fault() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-retry").await;
    r.open_node("t-retry", "n-retry").await;
    let lease = r.claim("n-retry", "Ada:1", "Ada", T0, 600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-retry'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let mut args = mcp_submit_args("n-retry", "Ada:1", "by decide", None, None);
    args["mode"] = json!("draft");
    // The same clock value for all attempts rules out timestamp-based ordering.
    let submit = || mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 1.0);
    let mut current = assert_tool_ok_json(&submit().await);
    for round in 1..=2 {
        r.api
            .set_draft_completed("infra_fault", Some("environment"), "offline");
        let settled = r
            .bridge
            .poll_mcp_job(current["job_id"].as_str().unwrap(), T0 + 1.0)
            .await
            .unwrap()
            .unwrap();
        assert!(!settled.pending);
        assert_eq!(r.verify_attempts_used("n-retry").await, 0);
        *r.api.poll_result.lock().unwrap() = TrustedJobStatus::Pending {
            state: "queued".into(),
        };
        let (a, b, c) = tokio::join!(submit(), submit(), submit());
        let retry = assert_tool_ok_json(&a);
        assert_ne!(retry["job_id"], current["job_id"]);
        assert_ne!(retry["submission_id"], current["submission_id"]);
        for reply in [b, c, submit().await] {
            let replay = assert_tool_ok_json(&reply);
            assert_eq!(replay["job_id"], retry["job_id"]);
            assert_eq!(replay["submission_id"], retry["submission_id"]);
            assert_eq!(replay["pending"], true);
        }
        assert_eq!(r.api.enqueue_count(), round + 1);
        assert_eq!(r.job_count_for_node("n-retry").await, (round + 1) as i64);
        assert_eq!(r.verify_attempts_used("n-retry").await, 1);
        current = retry;
        if round == 1 {
            // Emulate an in-flight random retry ID issued by a pre-upgrade Host.
            sqlx::query(
                "UPDATE external_verification_jobs SET submission_id = 'auto_000000000000000000000001'
                 WHERE job_id = $1",
            )
            .bind(current["job_id"].as_str().unwrap())
            .execute(r.pool.pool())
            .await
            .unwrap();
            let legacy = assert_tool_ok_json(&submit().await);
            assert_eq!(legacy["job_id"], current["job_id"]);
            assert_eq!(r.api.enqueue_count(), 2);
            current = legacy;
        }
    }

    // The same payload with a distinct explicit key remains a separate request.
    let mut explicit = args.clone();
    explicit["lease_epoch"] = json!(lease.lease_epoch);
    explicit["submission_id"] = json!("caller-selected");
    let independent = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", explicit, T0 + 2.0).await,
    );
    assert_ne!(independent["job_id"], current["job_id"]);
    assert_eq!(r.verify_attempts_used("n-retry").await, 2);
    r.api.set_draft_completed("failed", None, "type mismatch");
    for _ in 0..2 {
        let rejected = assert_tool_ok_json(&submit().await);
        assert_eq!(rejected["job_id"], current["job_id"]);
        assert_eq!(rejected["pending"], false);
        assert_eq!(rejected["result"]["retryable"], false);
    }
    assert_eq!(r.api.enqueue_count(), 4);
    assert_eq!(r.job_count_for_node("n-retry").await, 4);
    assert_eq!(r.verify_attempts_used("n-retry").await, 2);
    r.finish().await;
}

#[tokio::test]
async fn verify_draft_infra_fault_refunds_budget_end_to_end_with_replay_and_epoch_fence() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-763").await;
    r.open_node("t-763", "n-763").await;
    let l1 = r.claim("n-763", "Ada:1", "Ada", T0, 600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'n-763'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");

    // 1. Dispatch verify_draft (via submit_proof mode=draft) -> consumes the sole attempt (1/1).
    let mut draft_args = mcp_submit_args("n-763", "Ada:1", "by decide", None, None);
    draft_args["mode"] = json!("draft");
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", draft_args.clone(), T0 + 1.0).await,
    );
    let first_job_id = first["job_id"].as_str().unwrap().to_string();
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    // 2. Reconcile non-compiler-checked infra_fault -> refunds verify_attempts_used back to 0.
    r.api.set_draft_completed(
        "infra_fault",
        Some("environment"),
        "lean::exception: failed to create thread",
    );
    let settled1 = r
        .bridge
        .poll_mcp_job(&first_job_id, T0 + 5.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled1.pending);
    let res1: Value = serde_json::from_str(settled1.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(res1["compiler_checked"], false);
    assert_eq!(res1["retryable"], true);
    assert_eq!(res1["execution_class"], "ENV_FAULT");
    assert_eq!(
        r.verify_attempts_used("n-763").await,
        0,
        "infra_fault must refund verify_attempts_used so max_verify_attempts=1 can retry"
    );

    // 3. Prover retries the exact same draft under max_verify_attempts=1 -> succeeds and uses 1/1.
    let second = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", draft_args.clone(), T0 + 6.0).await,
    );
    let second_job_id = second["job_id"].as_str().unwrap().to_string();
    assert_ne!(second_job_id, first_job_id);
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    // 4. Replaying the already-settled first infra_fault job (both via bridge and directly via repo)
    //    must NOT double-refund the second draft's attempt.
    let _ = r
        .bridge
        .poll_mcp_job(&first_job_id, T0 + 7.0)
        .await
        .unwrap()
        .unwrap();
    let stored_first = r
        .repo
        .get_external_job(&first_job_id)
        .await
        .unwrap()
        .unwrap();
    let _ = r
        .repo
        .complete_external_job(
            &stored_first.job_id,
            &stored_first.verifier_request_json,
            r#"{"ok":false,"compiler_checked":false,"retryable":true}"#,
            true,
            T0 + 8.0,
        )
        .await
        .unwrap();
    assert_eq!(
        r.verify_attempts_used("n-763").await,
        1,
        "idempotent replay of settled infra_fault must not double-refund"
    );

    // 5. Compiler-checked PROOF_REJECTED on second draft consumes the attempt (no refund),
    //    so a third draft is blocked by max_verify_attempts=1.
    r.api
        .set_draft_completed("failed", None, "type mismatch in tactic");
    let settled2 = r
        .bridge
        .poll_mcp_job(&second_job_id, T0 + 9.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!settled2.pending);
    let res2: Value = serde_json::from_str(settled2.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(res2["compiler_checked"], true);
    assert_eq!(res2["execution_class"], "PROOF_REJECTED");
    assert_eq!(r.verify_attempts_used("n-763").await, 1);

    let mut third_args = mcp_submit_args("n-763", "Ada:1", "by simp", None, None);
    third_args["mode"] = json!("draft");
    let budget_err = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", third_args, T0 + 10.0).await,
    );
    assert!(budget_err.contains("max_verify_attempts"), "{budget_err}");

    // 6. Stale lease_epoch infra_fault receipt must NOT decrement a new claimant's verify_attempts_used.
    r.open_node("t-763", "n-763-epoch").await;
    let old_lease = r.claim("n-763-epoch", "Ada:1", "Ada", T0, 60.0).await;
    let mut old_draft = mcp_submit_args("n-763-epoch", "Ada:1", "by decide", None, None);
    old_draft["mode"] = json!("draft");
    let old_job = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", old_draft, T0 + 1.0).await,
    );
    let old_job_id = old_job["job_id"].as_str().unwrap().to_string();
    assert_eq!(r.verify_attempts_used("n-763-epoch").await, 1);

    // Expire Ada's lease, Bob claims a new lease_epoch and spends 1 draft attempt.
    let new_lease = r
        .claim("n-763-epoch", "Bob:1", "Bob", T0 + 20_000.0, 600.0)
        .await;
    assert_eq!(new_lease.lease_epoch, old_lease.lease_epoch + 1);
    assert_eq!(l1.lease_epoch, 1);
    let bob = prover_session("Bob", "1");
    let mut bob_draft = mcp_submit_args("n-763-epoch", "Bob:1", "by rfl", None, None);
    bob_draft["mode"] = json!("draft");
    let _bob_job = assert_tool_ok_json(
        &mcp_call_tool(&service, &bob, "submit_proof", bob_draft, T0 + 20_001.0).await,
    );
    assert_eq!(r.verify_attempts_used("n-763-epoch").await, 1);

    // Now Ada's stale epoch-1 draft settles with infra_fault -> Bob's epoch-2 count stays 1!
    r.api.set_draft_completed(
        "infra_fault",
        Some("environment"),
        "stale epoch worker fault",
    );
    let stale_settled = r
        .bridge
        .poll_mcp_job(&old_job_id, T0 + 20_002.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!stale_settled.pending);
    assert_eq!(
        r.verify_attempts_used("n-763-epoch").await,
        1,
        "stale infra_fault from old lease_epoch must not decrement new lease's verify_attempts_used"
    );

    r.finish().await;
}

#[tokio::test]
async fn import_hints_mcp_and_http_bind_opt_in_to_the_draft_request() {
    let Some(r) = rig().await else { return };
    r.task("t-import").await;
    r.open_node("t-import", "n-import").await;
    let lease = r.claim("n-import", "Ada:1", "Ada", T0, 600.0).await;
    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let mut args = mcp_submit_args(
        "n-import",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("draft1"),
    );
    args["mode"] = json!("draft");
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 1.0).await,
    );
    assert_eq!(first["import_hint"]["broad_mathlib_root"], true);
    assert_eq!(first["import_hint"]["suggested_imports"], json!([]));
    args["auto_narrow_init"] = json!(true);
    let conflict = mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 2.0).await;
    assert!(assert_tool_error_text(&conflict).contains("submission_id"));
    args["submission_id"] = json!("draft2");
    let next = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args.clone(), T0 + 3.0).await,
    );
    assert_eq!(next["import_hint"]["broad_mathlib_root"], false);
    args.as_object_mut().unwrap().remove("mode");
    args["operation"] = json!("verify_draft");
    let replay = service
        .enqueue_verification_job_http(&ada, &args, T0 + 4.0)
        .await
        .unwrap();
    assert_eq!(replay["job_id"], next["job_id"]);
    assert_eq!(replay["import_hint"], next["import_hint"]);
    assert_eq!(r.verify_attempts_used("n-import").await, 2);
    {
        let sent = r.api.enqueued.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].source,
            format!("import Mathlib\n{}", sent[1].source)
        );
        assert_eq!(sent[0].allowed_imports, sent[1].allowed_imports);
        assert_ne!(
            sent[0].request.content_sha256,
            sent[1].request.content_sha256
        );
    }
    r.finish().await;
}
