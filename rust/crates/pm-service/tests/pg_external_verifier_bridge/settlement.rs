//! Two-connection settlement regressions. Only the verifier is simulated.
use super::*;

#[tokio::test]
async fn fault_waits_on_node_before_taking_job_lock() {
    let Some(r) = rig_with_connections(2).await else {
        return;
    };
    let (id, _) = queued_proof(&r, "locked").await;
    let job = r.repo.get_external_job(&id).await.unwrap().unwrap();
    let mut holder = r.pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT 1 FROM nodes WHERE node_id = 'locked' FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let fault = r.repo.complete_external_job(
        &id,
        &job.verifier_request_json,
        r#"{"ok":false,"execution_class":"ENV_FAULT","retryable":true}"#,
        false,
        T0 + 55.,
    );
    let check_order = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *holder)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
        // If the other connection updated the job first, NOWAIT fails
        // deterministically instead of relying on PostgreSQL victim selection.
        sqlx::query("SELECT 1 FROM external_verification_jobs WHERE job_id = $1 FOR UPDATE NOWAIT")
            .bind(&id)
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let (result, released) = tokio::join!(
        fault,
        tokio::time::timeout(Duration::from_secs(5), check_order)
    );
    released.unwrap();
    assert!(result.unwrap().unwrap().is_retryable_failure());
    r.finish().await;
}

#[tokio::test]
async fn missing_status_cannot_consume_proof_or_duplicate_its_receipt() {
    let Some(r) = rig_with_connections(2).await else {
        return;
    };
    let missing = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(RecordingTrustedApi::new()));
    for node in ["missing-first", "parallel", "duplicate"] {
        let (id, _) = queued_proof(&r, node).await;
        if node == "missing-first" {
            let pending = missing.poll_mcp_job(&id, T0 + 55.).await.unwrap().unwrap();
            assert!(pending.pending && pending.result_json.is_none());
            assert_eq!(missing.reconcile_pending_mcp_jobs(T0 + 60.).await, 0);
        }
        let peer = if node == "duplicate" {
            r.bridge.as_ref()
        } else {
            &missing
        };
        let (a, b) = tokio::join!(
            r.bridge.poll_mcp_job(&id, T0 + 65.),
            peer.poll_mcp_job(&id, T0 + 65.),
        );
        let settled = a.unwrap().unwrap();
        let other = b.unwrap().unwrap();
        assert!(!settled.pending);
        if !other.pending || node == "duplicate" {
            assert_eq!(settled.result_json, other.result_json);
        }
        let replay = missing.poll_mcp_job(&id, T0 + 70.).await.unwrap().unwrap();
        assert_eq!(replay.result_json, settled.result_json);
        let state: (String, String, i64, i64, String) = sqlx::query_as(
            "SELECT n.status, j.status,
                    (SELECT count(*) FROM verifications WHERE node_id=n.node_id),
                    (SELECT count(*) FROM submission_receipts WHERE node_id=n.node_id), s.outcome
             FROM nodes n JOIN external_verification_jobs j USING(node_id)
             JOIN contribution_sessions s USING(node_id) WHERE j.job_id=$1",
        )
        .bind(&id)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
        assert_eq!(
            state,
            ("VERIFIED".into(), "DONE".into(), 1, 1, "VERIFIED".into())
        );
    }
    r.finish().await;
}

#[tokio::test]
async fn ambiguous_enqueue_requires_sustained_missing_status_after_ack() {
    let Some(r) = rig_with_connections(2).await else {
        return;
    };
    r.task("orphan").await;
    r.open_node("orphan", "orphan").await;
    r.claim("orphan", "Ada:1", "Ada", T0, 3600.).await;
    r.api.fail_enqueue.store(true, Ordering::SeqCst);
    let input = mcp_dispatch_input(
        "orphan",
        "by trivial",
        "Ada:1",
        "Ada",
        None,
        Some("final"),
        true,
        T0 + 1.,
    );
    assert!(matches!(
        r.bridge.dispatch_mcp_proof(input).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let jobs = r.repo.list_pending_external_jobs(2).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert!(job.verifier_request_id.starts_with("pending-"));
    assert_eq!(
        r.repo.pending_proof_job_ids().await.unwrap(),
        std::slice::from_ref(&job.job_id)
    );
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 55.).await, 0);
    let request: VerifierRequestEnvelope =
        serde_json::from_str(&job.verifier_request_json).unwrap();
    // An ACK racing a stale probe changes the identity checked by the CAS.
    r.repo
        .attach_external_job_request(
            &job.job_id,
            &request.request_id,
            &job.verifier_request_json,
            T0 + 60.,
        )
        .await
        .unwrap()
        .unwrap();
    let current = r
        .repo
        .reconcile_unconfirmed_proof(job, "{}", T0 + 3700.)
        .await
        .unwrap()
        .unwrap();
    assert!(current.pending);
    assert_eq!(current.verifier_request_id, request.request_id);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 3701.).await, 0);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 3702.).await, 0);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 7302.).await, 1);
    r.claim("orphan", "Bob:1", "Bob", T0 + 7303., 60.).await;
    let retired = r.repo.get_external_job(&job.job_id).await.unwrap().unwrap();
    assert!(retired.is_retryable_failure());
    assert!(r.repo.pending_proof_job_ids().await.unwrap().is_empty());
    let runs: Vec<(String,i32)> = sqlx::query_as(
        "SELECT execution_class, counts_toward_job_outcome FROM verifications WHERE node_id='orphan'",
    ).fetch_all(r.pool.pool()).await.unwrap();
    assert_eq!(runs, vec![("ENV_FAULT".into(), 0)]);
    r.finish().await;
}

#[tokio::test]
async fn confirmed_rejection_stays_terminal_after_a_missing_poll() {
    let Some(r) = rig_with_connections(2).await else {
        return;
    };
    let (id, _) = queued_proof(&r, "failed").await;
    let missing = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(RecordingTrustedApi::new()));
    assert!(
        missing
            .poll_mcp_job(&id, T0 + 55.)
            .await
            .unwrap()
            .unwrap()
            .pending
    );
    r.api.set_completed("failed", false, None);
    let rejected = r.bridge.poll_mcp_job(&id, T0 + 60.).await.unwrap().unwrap();
    let result: Value = serde_json::from_str(rejected.result_json.as_deref().unwrap()).unwrap();
    assert_eq!(result["execution_class"], "PROOF_REJECTED");
    assert_eq!(result["retryable"], false);
    r.api.set_completed("passed", true, None);
    let replay = r.bridge.poll_mcp_job(&id, T0 + 65.).await.unwrap().unwrap();
    assert_eq!(rejected.result_json, replay.result_json);
    r.finish().await;
}

#[tokio::test]
async fn external_verifier_compacted_replay_preserves_result_digest_and_budget() {
    for op in ["verify_draft", "submit_proof"] {
        let Some(r) = rig().await else { return };
        r.task("cold").await;
        r.open_node("cold", "leaf").await;
        let lease = r.claim("leaf", "Ada:1", "Ada", T0, 1200.0).await;
        let svc = r.mcp_service();
        let ada = prover_session("Ada", "1");
        // Identical comments compress below the marker size under PG TOAST.
        let comments: String = (0..512).map(|n| format!("  -- synthetic {n}\n")).collect();
        let body = format!("by\n{comments}  trivial");
        let mut args = mcp_submit_args(
            "leaf",
            "Ada:1",
            &body,
            Some(lease.lease_epoch),
            Some("cold-1"),
        );
        if op == "verify_draft" {
            args["mode"] = json!("draft");
        }
        let submit = |input| mcp_call_tool(&svc, &ada, "submit_proof", input, T0 + 1.0);
        let first = assert_tool_ok_json(&submit(args.clone()).await);
        let id = first["job_id"].as_str().unwrap();
        assert_eq!(
            r.repo
                .compact_settled_external_job_payloads(60, 1)
                .await
                .unwrap(),
            0
        );
        if op == "verify_draft" {
            r.api
                .set_draft_completed("failed", None, "synthetic diagnostic");
        } else {
            r.api.set_completed("passed", true, None);
        }
        let settled = r.bridge.poll_mcp_job(id, T0 + 2.0).await.unwrap().unwrap();
        assert!(!settled.pending);
        assert_eq!(settled.operation, op);
        let get = |key| mcp_call_tool(&svc, &ada, "get_verification_job", key, T0 + 3.0);
        let key = json!({"operation": op, "node_id":"leaf", "agent_id":"Ada:1",
                         "lease_epoch":lease.lease_epoch, "submission_id":"cold-1"});
        let history = assert_tool_ok_json(&get(key.clone()).await);
        assert_eq!(history["job_id"], id);
        let public = assert_tool_ok_json(&get(json!({"job_id": id})).await);
        let before = assert_tool_ok_json(&submit(args.clone()).await);
        let attempts = r.verify_attempts_used("leaf").await;
        let polls = r.api.poll_calls.load(Ordering::SeqCst);
        assert_eq!(
            r.repo
                .compact_settled_external_job_payloads(60, 1)
                .await
                .unwrap(),
            1
        );
        assert_eq!(assert_tool_ok_json(&submit(args.clone()).await), before);
        assert_eq!(assert_tool_ok_json(&get(key).await), history);
        assert_eq!(
            assert_tool_ok_json(&get(json!({"job_id": id})).await),
            public
        );
        assert_eq!(
            r.bridge.poll_mcp_job(id, T0 + 3.0).await.unwrap().unwrap(),
            settled
        );
        let mut changed = args;
        changed["proof_body"] = json!("by simp");
        assert!(assert_tool_error_text(&submit(changed).await).contains("different payload"));
        assert_eq!(r.api.enqueue_count(), 1);
        assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), polls);
        assert_eq!(r.verify_attempts_used("leaf").await, attempts);
        r.finish().await;
    }
}
