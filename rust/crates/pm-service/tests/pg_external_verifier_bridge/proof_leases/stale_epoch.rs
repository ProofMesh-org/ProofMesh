// ---------------------------------------------------------------------------
// P0-1: stale epoch / expired lease / old claimant submit_proof receipts cannot
// overwrite Bob's newer lease.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn stale_epoch_bridge_receipt_settles_lease_conflict_without_overwriting_new_lease() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-br-old").await;
    r.open_node("t-br-old", "n1").await;

    let l1 = r.claim("n1", "Ada:1", "Ada", T0, 30.0).await;
    assert_eq!(l1.lease_epoch, 1);
    assert_eq!(l1.lease_expires_at, T0 + 30.0);

    // Dispatch an explicit submit_proof job via MCP through real bridge -> reserve -> enqueue.
    let service = r.mcp_service();
    let ada_session = prover_session("Ada", "1");
    let args1 = mcp_submit_args(
        "n1",
        "Ada:1",
        "by trivial",
        Some(l1.lease_epoch),
        Some("old-sub"),
    );
    let payload1 = assert_tool_ok_json(
        &mcp_call_tool(&service, &ada_session, "submit_proof", args1, T0 + 5.0).await,
    );
    assert_eq!(payload1["status"], "QUEUED");
    assert_eq!(payload1["pending"], true);
    assert_eq!(payload1["lease_epoch"], l1.lease_epoch);
    assert_eq!(r.api.enqueue_count(), 1);
    let old_job_id = payload1["job_id"].as_str().unwrap().to_string();
    let stored_old = r.repo.get_external_job(&old_job_id).await.unwrap().unwrap();
    assert!(!stored_old.verifier_request_id.starts_with("pending-"));

    // Model supersession by a planner before a new lease. Expiry alone
    // no longer entitles Bob to take the node while a final is pending.
    supersede(&r, "n1").await;
    let extended_expiry = l1.lease_expires_at.max(stored_old.created_at + 1800.0);
    let reclaim_now = extended_expiry + 5.0;
    let l2 = r.claim("n1", "Bob:2", "Bob", reclaim_now, 60.0).await;
    assert_eq!(l2.lease_epoch, l1.lease_epoch + 1);
    assert_eq!(l2.lease_expires_at, reclaim_now + 60.0);

    let ada_session_before: (String, Option<f64>) = sqlx::query_as(
        "SELECT outcome, ended_at FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    ).bind(l1.lease_epoch).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(ada_session_before.0, "FORCE_RELEASED");

    // External verifier returns verified=true Completed -> bridge reconcile -> commit_and_complete_job.
    r.api.set_completed("passed", true, None);
    let polled = r
        .bridge
        .poll_mcp_job(&old_job_id, reclaim_now + 9.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!polled.pending);
    assert_eq!(polled.status, "DONE");
    let result: Value = serde_json::from_str(polled.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["execution_class"], "LEASE_CONFLICT", "{result}");
    assert_eq!(result["retryable"], false, "{result}");
    assert_eq!(result["verified"], false);

    // Node stays Bob's LEASED lease, epoch e2, verified_body untouched, expiry unchanged.
    let node_row: (String, Option<String>, i32, Option<String>, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, verified_body, lease_expires_at FROM nodes WHERE node_id = 'n1'",
    ).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(
        node_row,
        (
            "LEASED".into(),
            Some("Bob:2".into()),
            l2.lease_epoch,
            None,
            Some(l2.lease_expires_at)
        )
    );

    // No submission_receipts row written for Ada's stale job.
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'n1'")
            .fetch_one(r.pool.pool())
            .await
            .unwrap();
    assert_eq!(receipts, 0);

    // Bob's session is still ACTIVE; Ada's session still FORCE_RELEASED (not closed by commit).
    let bob_session: (String, i64) = sqlx::query_as(
        "SELECT outcome, CAST(reported_total_tokens AS BIGINT) FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    ).bind(l2.lease_epoch).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(bob_session, ("ACTIVE".into(), 0));
    let ada_session_after: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n1' AND lease_epoch = $1",
    )
    .bind(l1.lease_epoch)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(ada_session_after, "FORCE_RELEASED");

    // verifications audit records the LEASE_CONFLICT row with ok=0 and counts_toward_job_outcome=0.
    let verifs: Vec<(i32, i32, Option<String>, i32)> = sqlx::query_as(
        "SELECT lease_epoch, ok, execution_class, counts_toward_job_outcome FROM verifications WHERE node_id = 'n1'",
    ).fetch_all(r.pool.pool()).await.unwrap();
    assert_eq!(
        verifs,
        vec![(l1.lease_epoch, 0, Some("LEASE_CONFLICT".to_string()), 0)]
    );

    // `!pending` settled job short-circuits: commit_and_complete_job and complete_external_job
    // both return the immutable original terminal result without touching nodes or re-recording audits.
    let polls_before = r.api.poll_calls.load(Ordering::SeqCst);
    let again = r
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_for_job(&stored_old, T0 + 50.0),
            &stored_old.job_id,
            &stored_old.submission_id,
            Some("other-worker"),
            T0 + 50.0,
        )
        .await
        .unwrap();
    assert_eq!(again.result_json, polled.result_json);
    let again_complete = r
        .repo
        .complete_external_job(
            &stored_old.job_id,
            &stored_old.verifier_request_json,
            "{\"ok\":true}",
            false,
            T0 + 51.0,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again_complete.result_json, polled.result_json);
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), polls_before);
    assert!(polled_via_bridge_is_still_lease_conflict(&r, &old_job_id, T0 + 52.0).await);
    let verifs_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id = 'n1'")
            .fetch_one(r.pool.pool())
            .await
            .unwrap();
    assert_eq!(verifs_after, 1);

    r.finish().await;
}

async fn polled_via_bridge_is_still_lease_conflict(r: &BridgeRig, job_id: &str, now: f64) -> bool {
    let p = r.bridge.poll_mcp_job(job_id, now).await.unwrap().unwrap();
    let v: Value =
        serde_json::from_str(p.result_json.as_deref().unwrap_or("{}")).unwrap_or(Value::Null);
    !p.pending && v["execution_class"] == "LEASE_CONFLICT"
}
