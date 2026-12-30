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

// #1234. The original 1h lease outlasts the 30m dispatch extension.
async fn queued_proof(r: &BridgeRig, node: &str) -> (String, f64) {
    r.task(node).await;
    r.open_node(node, node).await;
    let lease = r.claim(node, "Ada:1", "Ada", T0, 3600.0).await;
    let job = r
        .bridge
        .dispatch_mcp_proof(mcp_dispatch_input(
            node,
            "by trivial",
            "Ada:1",
            "Ada",
            Some(lease.lease_epoch),
            Some("final"),
            true,
            T0 + 1.0,
        ))
        .await
        .unwrap();
    assert!(job.pending);
    r.api.set_completed("passed", true, None);
    (job.job_id, lease.lease_expires_at)
}

async fn supersede(r: &BridgeRig, node: &str) {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{PlannerActor, ResetNodeReplanRequest};
    r.repo
        .replan_node(
            &PlannerActor {
                role: "admin".into(),
                member_id: None,
            },
            &ResetNodeReplanRequest {
                node_id: node.into(),
                now: T0 + 40.,
            },
        )
        .await
        .unwrap();
}

async fn assert_proof_after_expiry(r: &BridgeRig, job_id: &str, deadline: f64) {
    let job = r.repo.get_external_job(job_id).await.unwrap().unwrap();
    assert!(!job.pending);
    assert!(job.updated_at >= deadline);
    let result: Value = serde_json::from_str(job.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["verified"], true);
    let row: (String, Option<String>, String, Option<f64>, i64) = sqlx::query_as(
        "SELECT n.status, n.verified_body, s.outcome, s.ended_at,
                (SELECT count(*) FROM submission_receipts WHERE node_id = $1)
         FROM nodes n JOIN contribution_sessions s USING (node_id, lease_epoch)
         WHERE n.node_id = $1",
    )
    .bind(&job.node_id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "VERIFIED".into(),
            Some("by trivial".into()),
            "VERIFIED".into(),
            Some(job.updated_at),
            1
        )
    );
}

#[tokio::test]
async fn proof_lease_expires_while_waiting_for_verifier() {
    let Some(r) = rig().await else { return };
    let (job_id, deadline) = queued_proof(&r, "late-verdict").await;
    let mut slow = r.api.clone();
    slow.poll_delay = Duration::from_millis(120);
    let bridge = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(slow));
    bridge
        .poll_mcp_job(&job_id, deadline - 0.03)
        .await
        .unwrap()
        .unwrap();
    assert_proof_after_expiry(&r, &job_id, deadline).await;
    r.finish().await;
}

#[tokio::test]
async fn proof_settlement_checks_time_and_renewal_after_node_lock() {
    let Some(r) = rig().await else { return };
    for (node, renew) in [("late-lock", false), ("renewed", true)] {
        let (job_id, deadline) = queued_proof(&r, node).await;
        let pending = r.repo.get_external_job(&job_id).await.unwrap().unwrap();
        let mut holder = r.pool.begin_read_write().await.unwrap();
        sqlx::query("SELECT 1 FROM nodes WHERE node_id = $1 FOR UPDATE")
            .bind(node)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        if renew {
            // A same-epoch renewal is in flight before polling. It becomes
            // visible to the blocked settlement only when the row unlocks.
            sqlx::query("UPDATE nodes SET lease_expires_at = $2 WHERE node_id = $1")
                .bind(node)
                .bind(deadline + 600.0)
                .execute(&mut *holder)
                .await
                .unwrap();
        }
        let release = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM pg_locks
                     WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                )
                .fetch_one(&mut *holder)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            holder.commit().await.unwrap();
        };
        // Start the repository clock directly to isolate the lock wait from
        // the time spent fetching the job or contacting the verifier.
        let now = deadline - 0.03;
        let req = commit_req_for_job(&pending, now);
        let settle = r.repo.commit_verified_proof_and_complete_job(
            &req,
            &job_id,
            &pending.submission_id,
            Some("w-test-1"),
            now,
        );
        let (result, unlock) = tokio::join!(
            settle,
            tokio::time::timeout(Duration::from_secs(5), release)
        );
        unlock.expect("proof settlement did not wait for the node lock");
        let job = result.unwrap();
        if !renew {
            assert_proof_after_expiry(&r, &job_id, deadline).await;
            continue;
        }
        assert!(!job.pending);
        assert!((deadline..deadline + 600.0).contains(&job.updated_at));
        let replay = r
            .repo
            .commit_verified_proof(&commit_req_for_job(&job, deadline + 700.0))
            .await
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.status, "VERIFIED");
        let again = r
            .bridge
            .poll_mcp_job(&job_id, deadline + 700.0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.result_json, job.result_json);
        let row: (String, f64, i64) = sqlx::query_as(
            "SELECT outcome, ended_at, (SELECT count(*) FROM submission_receipts WHERE node_id = $1)
             FROM contribution_sessions WHERE node_id = $1",
        )
        .bind(node)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
        assert_eq!(row, ("VERIFIED".into(), job.updated_at, 1));
    }
    r.finish().await;
}

#[tokio::test]
async fn commit_verified_proof_direct_rejects_expired_wrong_epoch_and_wrong_version() {
    let Some(r) = rig().await else {
        return;
    };
    r.task("t-direct").await;
    for nid in ["n-exp", "n-ep", "n-ver"] {
        r.open_node("t-direct", nid).await;
    }
    // Lease with TTL 30s, NOT reclaimed.
    let l_exp = r.claim("n-exp", "Ada:1", "Ada", T0, 30.0).await;
    let mut req_exp = commit_req_for_node(
        "n-exp",
        "Ada:1",
        "Ada",
        l_exp.lease_epoch,
        l_exp.version,
        "d-exp",
        T0 + 31.0,
    );
    req_exp.expected_version = l_exp.version;
    assert!(matches!(
        r.repo.commit_verified_proof(&req_exp).await,
        Err(DataError::Conflict(_))
    ));

    r.claim("n-ver", "Ada:1", "Ada", T0, 30.0).await;
    let l_ep = r.claim("n-ep", "Ada:1", "Ada", T0, 60.0).await;
    let mut req_ep = commit_req_for_node(
        "n-ep",
        "Ada:1",
        "Ada",
        l_ep.lease_epoch + 1,
        l_ep.version,
        "d-ep",
        T0 + 5.0,
    );
    assert!(matches!(
        r.repo.commit_verified_proof(&req_ep).await,
        Err(DataError::Conflict(_))
    ));
    req_ep.lease_epoch = l_ep.lease_epoch;
    req_ep.expected_version = l_ep.version + 1;
    assert!(matches!(
        r.repo.commit_verified_proof(&req_ep).await,
        Err(DataError::Conflict(_))
    ));
    // Old claimant agent_id mismatch on current epoch/version.
    let mut req_agent = commit_req_for_node(
        "n-ep",
        "Ada:OLD",
        "Ada",
        l_ep.lease_epoch,
        l_ep.version,
        "d-ag",
        T0 + 5.0,
    );
    assert!(matches!(
        r.repo.commit_verified_proof(&req_agent).await,
        Err(DataError::Conflict(_))
    ));
    req_agent.agent_id = "Ada:1".into();

    // Verify none of the three failed commits wrote receipts, verifications, or changed node status.
    let leased_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE task_id = 't-direct' AND status = 'LEASED' AND verified_body IS NULL",
    ).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(leased_cnt, 3);
    let rec_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(rec_cnt, 0);
    let ver_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(ver_cnt, 0);

    // `commit_verified_proof_and_complete_job` on a stale lease settles LEASE_CONFLICT (Conflict branch),
    // whereas a non-Conflict DB error rolls back and keeps job pending (covered in pm-data rollback test).
    r.finish().await;
}

fn commit_req_for_node(
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    expected_version: i32,
    sub_id: &str,
    now: f64,
) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member_key.into(),
        lease_epoch,
        expected_version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 30,
        submission_id: Some(sub_id.into()),
        request_digest: Some(format!("{:064x}", sub_id.len())),
        now,
    }
}
