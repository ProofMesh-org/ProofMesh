// ---------------------------------------------------------------------------
// P0-2: explicit & implicit submission_id retry idempotency / conflicts / budget.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mcp_explicit_submission_replay_conflict_authz_and_pairing() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-exp").await;
    r.open_node("t-exp", "n-exp").await;
    let lease = r.claim("n-exp", "Ada:1", "Ada", T0, 1200.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 4 WHERE node_id = 'n-exp'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let base_args = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );

    // First submission: 1 job, 1 enqueue, no draft quota consumed.
    let first = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 5.0).await,
    );
    assert_eq!(first["pending"], true);
    assert_eq!(first["import_hint"]["broad_mathlib_root"], true);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    // Concurrent + sequential replays with same (lease_epoch, submission_id, payload) dedupe to 1 job & 1 enqueue.
    let (j1, j2, j3, j4) = tokio::join!(
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
        mcp_call_tool(&service, &ada, "submit_proof", base_args.clone(), T0 + 6.0),
    );
    for rep in [j1, j2, j3, j4] {
        let p = assert_tool_ok_json(&rep);
        assert_eq!(
            p["job_id"], first["job_id"],
            "replay returns the original job_id: {p}"
        );
        assert_eq!(p["pending"], true);
        assert_eq!(
            p["result"]["ok"],
            Value::Null,
            "pending replay has null result"
        );
    }
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(
        r.api.enqueue_count(),
        1,
        "replay never re-enqueues externally"
    );
    assert_eq!(
        r.verify_attempts_used("n-exp").await,
        0,
        "final submission replays must not charge the draft budget"
    );

    // Same submission_id with a different proof_body (different digest) -> Conflict tool error, counts unchanged.
    let diff = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by simp",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );
    let diff_msg = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", diff, T0 + 7.0).await,
    );
    assert!(
        diff_msg.contains("submission_id already used with different payload"),
        "{diff_msg}"
    );
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    // Non-authorized caller replaying someone else's submission key -> Forbidden BEFORE digest comparison.
    // Case A: Bob supplies agent_id="Bob:2" -> six-tuple misses; instead use bridge direct input with Bob's
    // authenticated_member but Ada's agent_id/member_id to prove caller_can_read_job runs before digest check.
    let mut bob_input = mcp_dispatch_input(
        "n-exp",
        "by DIFFERENT-body",
        "Ada:1",
        "Ada",
        Some(lease.lease_epoch),
        Some("exp-1"),
        true,
        T0 + 8.0,
    );
    bob_input.authenticated_member = Some("Bob".into());
    bob_input.member_id = "Bob".into();
    // member_id differs -> key misses; to hit find_external_job_by_key and fail caller_can_read_job, use
    // an instance session mismatch on the same member_id, and an unbound caller without role/member match.
    let mut bob_same_key = mcp_dispatch_input(
        "n-exp",
        "by DIFFERENT-body",
        "Ada:1",
        "Ada",
        Some(lease.lease_epoch),
        Some("exp-1"),
        true,
        T0 + 8.0,
    );
    bob_same_key.instance_session = Some("inst-other".into());
    assert!(matches!(
        r.bridge.dispatch_mcp_proof(bob_same_key.clone()).await,
        Err(DomainError::Forbidden(_))
    ));
    // Also same member_id with primary_role=None (not prover/planner/admin) fails caller_can_read_job before digest.
    let mut unbound_caller = bob_same_key.clone();
    unbound_caller.instance_session = None;
    unbound_caller.primary_role = None;
    unbound_caller.authenticated_member = Some("Ada".into());
    assert!(matches!(
        r.bridge.dispatch_mcp_proof(unbound_caller).await,
        Err(DomainError::Forbidden(_))
    ));
    // MCP-level cross-member denial: Bob calls submit_proof with agent_id Ada:1 -> -32003 Forbidden, zero jobs.
    let bob = prover_session("Bob", "2");
    let bob_args = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        Some("exp-1"),
    );
    let bob_reply = mcp_call_tool(&service, &bob, "submit_proof", bob_args, T0 + 8.0).await;
    assert_eq!(bob_reply["error"]["code"], -32003, "{bob_reply}");
    assert_eq!(r.job_count_for_node("n-exp").await, 1);

    // Paired validation: only lease_epoch OR only submission_id -> BadRequest (isError=true), 0 new jobs / enqueues.
    let only_epoch = mcp_submit_args(
        "n-exp",
        "Ada:1",
        "by trivial",
        Some(lease.lease_epoch),
        None,
    );
    let msg1 = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", only_epoch, T0 + 9.0).await,
    );
    assert!(
        msg1.contains("lease_epoch") && msg1.contains("submission_id"),
        "{msg1}"
    );
    let only_sub = mcp_submit_args("n-exp", "Ada:1", "by trivial", None, Some("only-sub"));
    let msg2 = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", only_sub, T0 + 9.0).await,
    );
    assert!(
        msg2.contains("lease_epoch") && msg2.contains("submission_id"),
        "{msg2}"
    );
    assert_eq!(r.job_count_for_node("n-exp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-exp").await, 0);

    let _ = bob_input;
    r.finish().await;
}

#[tokio::test]
async fn mcp_implicit_submission_dedup_retryable_resubmission_budget_and_abort() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-imp").await;
    r.open_node("t-imp", "n-imp").await;
    let _lease = r.claim("n-imp", "Ada:1", "Ada", T0, 3600.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 3 WHERE node_id = 'n-imp'")
        .execute(r.pool.pool())
        .await
        .unwrap();

    let service = r.mcp_service();
    let ada = prover_session("Ada", "1");
    let imp_args = mcp_submit_args("n-imp", "Ada:1", "by trivial", None, None);

    // 5 concurrent implicit submissions of the same payload -> 1 job, 1 enqueue, no draft quota consumed.
    let (a, b, c, d, e) = tokio::join!(
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
        mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 1.0),
    );
    let first = assert_tool_ok_json(&a);
    for rep in [b, c, d, e] {
        assert_eq!(assert_tool_ok_json(&rep)["job_id"], first["job_id"]);
    }
    assert!(first["submission_id"]
        .as_str()
        .unwrap()
        .starts_with("auto_"));
    assert_eq!(r.job_count_for_node("n-imp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-imp").await, 0);
    let (explicit_flag, stored_sub): (bool, String) = sqlx::query_as(
        "SELECT explicit_submission, submission_id FROM external_verification_jobs WHERE job_id = $1",
    ).bind(first["job_id"].as_str().unwrap()).fetch_one(r.pool.pool()).await.unwrap();
    assert!(!explicit_flag);
    assert_eq!(
        stored_sub.as_str(),
        first["submission_id"].as_str().unwrap()
    );
    // Implicit job result strips inner submission_id (none while pending) and keeps top-level submission_id.
    assert!(
        first.get("result").is_none()
            || first["result"].is_null()
            || first["result"].get("submission_id").is_none()
    );

    // Settle job as non-retryable PROOF_REJECTED via repo.complete_external_job -> implicit retry reuses same job.
    let rejected_json = json!({
        "ok": false, "verified": false, "execution_class": "PROOF_REJECTED",
        "retryable": false, "submission_id": stored_sub
    })
    .to_string();
    r.settle_job(first["job_id"].as_str().unwrap(), &rejected_json, T0 + 10.0)
        .await;
    let after_rejected = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", imp_args.clone(), T0 + 11.0).await,
    );
    assert_eq!(
        after_rejected["job_id"], first["job_id"],
        "non-retryable PROOF_REJECTED reuses original job"
    );
    assert_eq!(after_rejected["status"], "DONE");
    assert_eq!(after_rejected["pending"], false);
    assert_eq!(after_rejected["result"]["error_code"], "COMPILE_ERROR");
    assert_eq!(after_rejected["result"]["retryable"], false);
    // Inner submission_id stripped for implicit submissions even though stored result_json contains it!
    assert!(
        after_rejected["result"].get("submission_id").is_none(),
        "inner submission_id stripped for implicit job: {after_rejected}"
    );
    assert_eq!(after_rejected["submission_id"], first["submission_id"]);
    assert_eq!(r.job_count_for_node("n-imp").await, 1);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n-imp").await, 0);

    // Now make a NEW job on a fresh node to exercise retryable ENV_FAULT -> fresh auto_ ID and new job.
    r.task("t-imp2").await;
    r.open_node("t-imp2", "n-imp2").await;
    let l2 = r.claim("n-imp2", "Ada:1", "Ada", T0, 3600.0).await;
    let _ = l2;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 3 WHERE node_id = 'n-imp2'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let mut args2 = mcp_submit_args("n-imp2", "Ada:1", "by trivial", None, None);
    args2["mode"] = json!("draft");
    let imp1 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args2.clone(), T0 + 20.0).await,
    );
    assert_eq!(r.verify_attempts_used("n-imp2").await, 1);

    // Settle with retryable ENV_FAULT (failure_class="timeout" -> TRANSPORT or other -> ENV_FAULT retryable=true).
    let env_fault = json!({
        "ok": false, "verified": false, "execution_class": "ENV_FAULT",
        "retryable": true, "submission_id": imp1["submission_id"]
    })
    .to_string();
    r.settle_job(imp1["job_id"].as_str().unwrap(), &env_fault, T0 + 21.0)
        .await;
    let imp2 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", args2.clone(), T0 + 22.0).await,
    );
    assert_ne!(
        imp2["job_id"], imp1["job_id"],
        "retryable failure allocates a new job"
    );
    assert_ne!(imp2["submission_id"], imp1["submission_id"]);
    assert!(imp2["submission_id"].as_str().unwrap().starts_with("auto_"));
    assert_eq!(r.job_count_for_node("n-imp2").await, 2);
    assert_eq!(r.api.enqueue_count(), 3); // 1 (n-imp) + 2 (n-imp2)
    assert_eq!(r.verify_attempts_used("n-imp2").await, 2);

    // Exhaust remaining budget (max_verify_attempts=3 -> 1 used left): new DIFFERENT payload implicit submission uses it,
    // then another fresh payload hits max_verify_attempts budget exhausted -> Conflict.
    let mut args3 = mcp_submit_args("n-imp2", "Ada:1", "by decide", None, None);
    args3["mode"] = json!("draft");
    let _ =
        assert_tool_ok_json(&mcp_call_tool(&service, &ada, "submit_proof", args3, T0 + 23.0).await);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);
    let mut args4 = mcp_submit_args("n-imp2", "Ada:1", "by aesop", None, None);
    args4["mode"] = json!("draft");
    let budget_msg = assert_tool_error_text(
        &mcp_call_tool(&service, &ada, "submit_proof", args4, T0 + 24.0).await,
    );
    assert!(budget_msg.contains("max_verify_attempts"), "{budget_msg}");
    assert_eq!(r.job_count_for_node("n-imp2").await, 3);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);

    // A final proof remains eligible after all draft checks have been spent.
    let final_args = mcp_submit_args("n-imp2", "Ada:1", "by decide", None, None);
    let submitted = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada, "submit_proof", final_args, T0 + 25.0).await,
    );
    assert_eq!(submitted["operation"], "submit_proof");
    assert_eq!(r.job_count_for_node("n-imp2").await, 4);
    assert_eq!(r.verify_attempts_used("n-imp2").await, 3);

    // enqueue_trusted_lean failure triggers abort_reserved_external_job -> pending job deleted, verify_attempts_used rolled back.
    r.task("t-abort").await;
    r.open_node("t-abort", "n-abort").await;
    r.claim("n-abort", "Ada:1", "Ada", T0, 1200.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2 WHERE node_id = 'n-abort'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let before_enqueue = r.api.enqueue_count();
    r.api.fail_enqueue.store(true, Ordering::SeqCst);
    let mut fail_args = mcp_submit_args("n-abort", "Ada:1", "by trivial", None, None);
    fail_args["mode"] = json!("draft");
    let before = r.lease_activity("n-abort").await;
    assert_eq!(before, (T0 + 1200., Some(T0 + 1200.), T0, 0.));
    let probes = r.api.poll_calls.load(Ordering::SeqCst);
    for elapsed in [30., 300., 1199.] {
        let reply = mcp_call_tool(
            &service,
            &ada,
            "submit_proof",
            fail_args.clone(),
            T0 + elapsed,
        )
        .await;
        assert_tool_error_text(&reply);
        assert_eq!(r.lease_activity("n-abort").await, before);
        assert_eq!(r.verify_attempts_used("n-abort").await, 0);
    }
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), probes + 3);
    r.api.fail_enqueue.store(false, Ordering::SeqCst);
    assert_eq!(
        r.api.enqueue_count(),
        before_enqueue,
        "failed enqueue not recorded"
    );
    assert_eq!(
        r.job_count_for_node("n-abort").await,
        0,
        "aborted reservation deletes the pending job row"
    );
    assert_eq!(
        r.verify_attempts_used("n-abort").await,
        0,
        "abort_reserved_external_job rolls back verify_attempts_used"
    );

    let reply = mcp_call_tool(&service, &ada, "submit_proof", fail_args, T0 + 1199.).await;
    let accepted = assert_tool_ok_json(&reply);
    let created = r
        .repo
        .get_external_job(accepted["job_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap()
        .created_at;
    assert!((T0 + 1199.0..T0 + 1200.0).contains(&created));
    assert_eq!(
        r.lease_activity("n-abort").await,
        (created + 1800., None, created, created - T0)
    );
    assert_eq!(r.verify_attempts_used("n-abort").await, 1);

    r.finish().await;
}

#[tokio::test]
async fn lost_ack_credits_only_the_original_live_lease_at_submission_time() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.api.lost_ack.store(true, Ordering::SeqCst);
    for (node, ttl) in [("live", 120.), ("expired", 40.), ("replaced", 40.)] {
        r.open_node("t", node).await;
        r.claim(node, "Ada:1", "Ada", T0, ttl).await;
        let before = r.lease_activity(node).await;
        let input = mcp_dispatch_input(
            node,
            "by trivial",
            "Ada:1",
            "Ada",
            None,
            None,
            false,
            T0 + 10.,
        );
        let error = r.bridge.dispatch_mcp_proof(input).await.unwrap_err();
        assert!(matches!(error, DomainError::ServiceUnavailable(_)));
        assert_eq!(r.lease_activity(node).await, before);
    }
    supersede(&r, "replaced").await;
    r.claim("replaced", "Bob:1", "Bob", T0 + 50., 300.).await;
    let replacement = r.lease_activity("replaced").await;
    r.api.lost_ack.store(false, Ordering::SeqCst);
    let jobs = r.repo.list_pending_external_jobs(10).await.unwrap();
    assert_eq!(jobs.len(), 3);
    let created = jobs
        .iter()
        .find(|job| job.node_id == "live")
        .unwrap()
        .created_at;
    assert!((T0 + 10.0..T0 + 40.0).contains(&created));
    for job in jobs {
        assert!(job.verifier_request_id.starts_with("pending-"));
        for elapsed in [60., 90.] {
            r.bridge
                .poll_mcp_job(&job.job_id, T0 + elapsed)
                .await
                .unwrap()
                .unwrap();
        }
        let attached = r.repo.get_external_job(&job.job_id).await.unwrap().unwrap();
        assert!(attached.verifier_request_id.starts_with("pmjob-"));
    }
    assert_eq!(
        r.lease_activity("live").await,
        (created + 1800., None, created, created - T0)
    );
    assert_eq!(
        r.lease_activity("expired").await,
        (T0 + 40., Some(T0 + 40.), T0, 0.)
    );
    assert_eq!(r.lease_activity("replaced").await, replacement);
    r.finish().await;
}
