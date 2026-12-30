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
