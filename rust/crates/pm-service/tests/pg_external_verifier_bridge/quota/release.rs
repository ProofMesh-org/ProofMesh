#[tokio::test]
async fn rejected_enqueue_lost_ack_read_only_lookup_and_disabled_entry() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let before = r.lease_activity("n").await;
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    let args = mcp_submit_args("n", "Ada:1", "by trivial", Some(1), Some("final"));
    r.api.reject_enqueue.store(true, Ordering::SeqCst);
    assert_tool_error_text(&mcp_call_tool(&s, &ada, "submit_proof", args.clone(), T0 + 1.).await);
    assert_eq!(r.job_count_for_node("n").await, 0);
    assert_eq!(r.lease_activity("n").await, before);
    r.api.reject_enqueue.store(false, Ordering::SeqCst);
    r.api.lost_ack.store(true, Ordering::SeqCst);
    assert_tool_error_text(&mcp_call_tool(&s, &ada, "submit_proof", args.clone(), T0 + 2.).await);
    let query =
        json!({"operation":"submit_proof","submission_id":"final","node_id":"n","lease_epoch":1});
    let queued = assert_tool_ok_json(
        &mcp_call_tool(&s, &ada, "get_verification_job", query.clone(), T0 + 3.).await,
    );
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["quota_occupied"], true);
    assert_eq!(queued["can_release_after_submit"], false);
    let id = queued["job_id"].as_str().unwrap();
    assert!(assert_tool_error_text(
        &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 4.).await
    )
    .contains("get_verification_job"));
    assert_locked(&r, "n", T0 + 90.).await;
    r.api.lost_ack.store(false, Ordering::SeqCst);
    let accepted =
        assert_tool_ok_json(&mcp_call_tool(&s, &ada, "submit_proof", args, T0 + 91.).await);
    assert_eq!(accepted["can_release_after_submit"], true);
    assert_eq!(r.api.enqueue_count(), 1);
    let disabled = service(&r, false);
    let waiting = assert_tool_ok_json(
        &mcp_call_tool(&disabled, &ada, "get_verification_job", query, T0 + 92.).await,
    );
    assert_eq!(waiting["can_release_after_submit"], false);
    assert_eq!(waiting["quota_occupied"], true);
    assert_tool_error_text(
        &mcp_call_tool(&disabled, &ada, "manage_lease", release(id), T0 + 93.).await,
    );
    r.api.set_completed("failed", false, Some("proof_rejected"));
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 94.).await, 1);
    r.claim("n", "Bob:1", "Bob", T0 + 95., 60.).await;
    r.finish().await;
}

#[tokio::test]
async fn simultaneous_release_and_duplicate_receipts_close_once_and_fence_reuse() {
    let Some(r) = rig_with_connections(5).await else {
        return;
    };
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    for i in 0..8 {
        let node = format!("race-{i}");
        let (id, deadline) = queued_proof(&r, &node).await;
        let job = r.repo.get_external_job(&id).await.unwrap().unwrap();
        let mut forged = commit_req_for_job(&job, T0 + 2.);
        assert!(matches!(
            r.repo.commit_verified_proof(&forged).await,
            Err(DataError::Conflict(_))
        ));
        forged.request_digest = Some("bad".into());
        assert!(matches!(
            r.repo
                .commit_verified_proof_and_complete_job(&forged, &id, "final", None, T0 + 2.)
                .await,
            Err(DataError::Conflict(_))
        ));
        let rejected = i % 2 == 1;
        if rejected {
            r.api.set_completed("failed", false, Some("proof_rejected"));
        }
        let now = deadline + 100.;
        let race = async {
            tokio::join!(
                mcp_call_tool(&s, &ada, "manage_lease", release(&id), now),
                r.bridge.poll_mcp_job(&id, now),
                r.bridge.poll_mcp_job(&id, now),
                r.repo
                    .release_after_submit("Ada", Some("Ada:1"), None, &id, now)
            )
        };
        let (reply, a, b, other) = tokio::time::timeout(Duration::from_secs(5), race)
            .await
            .unwrap();
        assert_eq!(assert_tool_ok_json(&reply)["quota_occupied"], false);
        other.unwrap();
        assert_eq!(
            a.unwrap().unwrap().result_json,
            b.unwrap().unwrap().result_json
        );
        let row:(String,String,i64,i64,i64)=sqlx::query_as(
            "SELECT n.status,s.outcome,
                (SELECT count(*) FROM verifications WHERE node_id=$1 AND counts_toward_job_outcome=1),
                (SELECT count(*) FROM submission_receipts WHERE node_id=$1),
                (SELECT count(*) FROM proof_quota WHERE node_id=$1)
             FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE n.node_id=$1 AND n.verifying_job_id IS NULL")
            .bind(&node).fetch_one(r.pool.pool()).await.unwrap();
        if rejected {
            assert_eq!(row, ("OPEN".into(), "FAILED".into(), 1, 0, 0));
            r.claim(&node, "Ada:1", "Ada", now + 1., 60.).await;
            assert_tool_ok_json(
                &mcp_call_tool(&s, &ada, "manage_lease", release(&id), now + 2.).await,
            );
            let current = r
                .repo
                .get_lease_status(&node, None, now + 2.)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((current.status, current.lease_epoch), ("LEASED".into(), 2));
        } else {
            assert_eq!(row, ("VERIFIED".into(), "VERIFIED".into(), 1, 1, 0));
        }
    }
    r.finish().await;
}
