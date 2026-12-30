//! PostgreSQL 16, actual leases, simulated verifier and router replies.
use super::*;

#[tokio::test]
async fn late_unsent_confirmation_stops_probing_without_a_second_credit() {
    let Some(r) = rig().await else { return };
    let (id, _) = start(&r, "unsent", true).await;
    for offset in [60., 70., 3700.] {
        r.bridge.poll_mcp_job(&id, T0 + offset).await.unwrap();
    }
    r.api.confirmed_unsent.store(true, Ordering::SeqCst);
    let before = r.api.poll_calls.load(Ordering::SeqCst);
    for offset in [3800., 4000.] {
        r.bridge.reconcile_pending_mcp_jobs(T0 + offset).await;
    }
    let done: bool = sqlx::query_scalar(
        "SELECT status='unsent' AND refunded AND next_attempt_at IS NULL
         FROM external_verifier_followup WHERE job_id=$1",
    )
    .bind(&id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert!(done);
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), before + 1);
    assert!(r.api.notifications.lock().unwrap().is_empty());
    assert_eq!(r.verify_attempts_used("unsent").await, 0);
    r.finish().await;
}

#[tokio::test]
async fn contradictory_draft_status_cannot_settle_or_release_a_route() {
    let Some(r) = rig().await else { return };
    let (id, _) = start(&r, "invalid", false).await;
    for (offset, outcome, class) in [
        (60., "unexpected", None),
        (70., "failed", Some("timeout")),
        (3700., "passed", Some("proof_rejected")),
    ] {
        r.api.set_draft_completed(outcome, class, "contradictory");
        let seen = r
            .bridge
            .poll_mcp_job(&id, T0 + offset)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen.pending, offset < 3700.);
    }
    r.bridge.reconcile_pending_mcp_jobs(T0 + 3800.).await;
    let unknown: bool = sqlx::query_scalar(
        "SELECT late AND status IS NULL AND refunded FROM external_verifier_followup WHERE job_id=$1"
    ).bind(&id).fetch_one(r.pool.pool()).await.unwrap();
    assert!(unknown);
    assert!(r.api.notifications.lock().unwrap().is_empty());
    assert_eq!(r.verify_attempts_used("invalid").await, 0);
    r.finish().await;
}

#[tokio::test]
async fn passing_receipt_already_in_flight_is_audited_after_retirement() {
    let Some(r) = rig().await else { return };
    r.api.routed.store(true, Ordering::SeqCst);
    let (id, _) = queued_proof(&r, "concurrent").await;
    let missing = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(RecordingTrustedApi::new()));
    for offset in [50., 70.] {
        missing.poll_mcp_job(&id, T0 + offset).await.unwrap();
    }
    let mut slow = r.api.clone();
    slow.poll_delay = Duration::from_millis(400);
    let other = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(slow));
    let retire = async {
        while r.api.poll_calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        missing
            .poll_mcp_job(&id, T0 + 4000.)
            .await
            .unwrap()
            .unwrap()
    };
    let (receipt, retired) = tokio::join!(other.poll_mcp_job(&id, T0 + 4001.), retire);
    assert_eq!(receipt.unwrap().unwrap().result_json, retired.result_json);
    let passed: bool = sqlx::query_scalar(
        "SELECT late AND status='passed' AND next_attempt_at IS NULL
         FROM external_verifier_followup WHERE job_id=$1",
    )
    .bind(&id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert!(passed);
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), 1);
    r.finish().await;
}

#[tokio::test]
async fn stale_lease_and_racing_receipt_never_change_the_replacement_budget() {
    let Some(r) = rig().await else { return };
    let (id, _) = start(&r, "replaced", true).await;
    for offset in [60., 120.] {
        r.bridge.poll_mcp_job(&id, T0 + offset).await.unwrap();
    }
    let stale = r.repo.get_external_job(&id).await.unwrap().unwrap();
    let bob = r
        .claim("replaced", "Bob:1", "Bob", T0 + 20_000., 600.)
        .await;
    assert_eq!(bob.lease_epoch, stale.lease_epoch + 1);
    r.api.lost_ack.store(false, Ordering::SeqCst);
    let mut new = mcp_dispatch_input(
        "replaced",
        "by decide",
        "Bob:1",
        "Bob",
        None,
        None,
        false,
        T0 + 20_001.,
    );
    new.operation = "verify_draft".into();
    r.bridge.dispatch_mcp_proof(new).await.unwrap();
    let retired = r
        .repo
        .reconcile_unconfirmed_draft(&stale, T0 + 20_002.)
        .await
        .unwrap()
        .unwrap();
    assert!(!retired.pending);
    for outcome in ["passed", "failed"] {
        let returned = r
            .repo
            .complete_external_job(
                &id,
                &stale.verifier_request_json,
                &json!({"outcome":outcome}).to_string(),
                false,
                T0 + 20_003.,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(returned.result_json, retired.result_json);
    }
    let row: (bool, bool, String) = sqlx::query_as(
        "SELECT refunded, late, status FROM external_verifier_followup WHERE job_id=$1",
    )
    .bind(&id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(row, (false, true, "passed".into()));
    assert_eq!(r.verify_attempts_used("replaced").await, 1);
    r.finish().await;
}

#[tokio::test]
async fn formal_job_behind_64_drafts_is_polled_and_late_proof_is_audit_only() {
    let Some(r) = rig().await else { return };
    r.api.routed.store(true, Ordering::SeqCst);
    let (id, _) = queued_proof(&r, "formal").await;
    // Simulate a full, older draft batch without charging the proof's lease.
    sqlx::query(
        "INSERT INTO external_verification_jobs
           (job_id, operation, node_id, task_id, node_version, lease_epoch, agent_id, member_id,
            submission_id, request_digest, payload_json, verifier_target, verifier_request_id,
            verifier_request_json, created_at, updated_at)
         SELECT 'vj_' || md5(i::text), 'verify_draft', node_id, task_id, node_version,
            lease_epoch, agent_id, member_id, i::text, request_digest, '{}', 'draft',
            'pending-' || md5(i::text), '{}', created_at-1, created_at-1
         FROM external_verification_jobs, generate_series(1,64) i WHERE job_id=$1",
    )
    .bind(&id)
    .execute(r.pool.pool())
    .await
    .unwrap();
    let batch = r.repo.list_pending_routed_jobs().await.unwrap();
    assert_eq!(batch.len(), 64);
    assert_eq!(batch[0].job_id, id);
    r.api.lost_ack.store(true, Ordering::SeqCst);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 5.).await, 0);
    assert_eq!(probes(&r, &id).await, 1);
    r.bridge.poll_mcp_job(&id, T0 + 60.).await.unwrap();
    let result = r
        .bridge
        .poll_mcp_job(&id, T0 + 4000.)
        .await
        .unwrap()
        .unwrap();
    assert!(!result.pending);
    assert!(r.repo.pending_proof_job_ids().await.unwrap().contains(&id));
    r.api.lost_ack.store(false, Ordering::SeqCst);
    r.bridge.reconcile_pending_mcp_jobs(T0 + 4001.).await;
    let status: String = sqlx::query_scalar(
        "SELECT status FROM external_verifier_followup WHERE job_id = $1 AND next_attempt_at IS NULL"
    ).bind(&id).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(status, "passed");
    assert!(r.repo.pending_proof_job_ids().await.unwrap().is_empty());
    assert!(r.api.notifications.lock().unwrap().is_empty());
    let after = r.repo.get_external_job(&id).await.unwrap().unwrap();
    assert_eq!(result.result_json, after.result_json);
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(receipts, 0);
    r.finish().await;
}

async fn start(r: &BridgeRig, node: &str, lost: bool) -> (String, McpProofDispatchInput) {
    r.task(node).await;
    r.open_node(node, node).await;
    r.claim(node, "Ada:1", "Ada", T0, 7200.).await;
    r.api.routed.store(true, Ordering::SeqCst);
    r.api.lost_ack.store(lost, Ordering::SeqCst);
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
    let first = r.bridge.dispatch_mcp_proof(input.clone()).await.unwrap();
    assert!(first.pending);
    (first.job_id, input)
}

async fn probes(r: &BridgeRig, id: &str) -> i32 {
    sqlx::query_scalar("SELECT unconfirmed_probes FROM external_verification_jobs WHERE job_id=$1")
        .bind(id)
        .fetch_one(r.pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn retired_draft_has_one_refund_no_retry_and_late_result_only_in_audit() {
    let Some(r) = rig().await else { return };
    let (id, mut input) = start(&r, "lost", true).await;
    let job = r.repo.get_external_job(&id).await.unwrap().unwrap();
    let original: Value = serde_json::from_str(&job.verifier_request_json).unwrap();
    assert!(job.verifier_request_id.starts_with("pending-"));
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 10.).await, 0);
    assert_eq!(probes(&r, &id).await, 0);
    for offset in [60., 80., 3659.] {
        assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + offset).await, 0);
    }
    assert_eq!(r.verify_attempts_used("lost").await, 1);
    assert_eq!(probes(&r, &id).await, 3);
    r.repo.rotate_external_job(&id, T0 + 3660.).await.unwrap();
    assert_eq!(probes(&r, &id).await, 3);
    let restarted = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(r.api.clone()));
    let (one, two) = tokio::join!(
        restarted.poll_mcp_job(&id, T0 + 3661.),
        r.bridge.poll_mcp_job(&id, T0 + 3661.)
    );
    let first = one.unwrap().unwrap();
    assert!(!first.pending);
    assert_eq!(first.result_json, two.unwrap().unwrap().result_json);
    let result: Value = serde_json::from_str(first.result_json.as_ref().unwrap()).unwrap();
    assert_eq!(result["verify_attempt_refunded"], true);
    assert_eq!(result["retryable"], false);
    assert_eq!(result["execution_confirmed"], false);
    assert_eq!(r.verify_attempts_used("lost").await, 0);
    assert!(r.api.notifications.lock().unwrap().is_empty());
    input.now = T0 + 3662.;
    let replay = restarted.dispatch_mcp_proof(input).await.unwrap();
    assert_eq!(replay.job_id, id);
    assert_eq!(r.api.enqueue_count(), 1);
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id='lost'")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(runs, 0);
    r.api.lost_ack.store(false, Ordering::SeqCst);
    r.api.set_draft_completed("passed", None, "late");
    for offset in [3670., 3671., 3672.] {
        assert_eq!(restarted.reconcile_pending_mcp_jobs(T0 + offset).await, 0);
    }
    assert_eq!(
        *r.api.notifications.lock().unwrap(),
        vec![json!({"request": original, "late": true, "refunded": true, "status": "passed"})]
    );
    let row: (bool, i32, bool) = sqlx::query_as(
        "SELECT notified_at IS NOT NULL, length(result_sha256), next_attempt_at IS NULL
         FROM external_verifier_followup WHERE job_id=$1",
    )
    .bind(&id)
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(row, (true, 64, true));
    let current = r.repo.get_external_job(&id).await.unwrap().unwrap();
    assert_eq!(current.result_json, first.result_json);
    assert_eq!(r.verify_attempts_used("lost").await, 0);
    r.finish().await;
}

#[tokio::test]
async fn ack_fences_stale_probe_and_normal_completion_survives_notification_loss() {
    let Some(r) = rig().await else { return };
    let (id, _) = start(&r, "acked", true).await;
    let stale = r.repo.get_external_job(&id).await.unwrap().unwrap();
    for offset in [60., 70.] {
        r.bridge.poll_mcp_job(&id, T0 + offset).await.unwrap();
    }
    assert_eq!(probes(&r, &id).await, 2);
    r.api.lost_ack.store(false, Ordering::SeqCst);
    r.bridge.poll_mcp_job(&id, T0 + 3700.).await.unwrap();
    r.repo
        .reconcile_unconfirmed_draft(&stale, T0 + 3800.)
        .await
        .unwrap();
    assert_eq!(probes(&r, &id).await, 0);
    r.api.lost_ack.store(true, Ordering::SeqCst);
    r.bridge.poll_mcp_job(&id, T0 + 4000.).await.unwrap();
    assert_eq!(probes(&r, &id).await, 1);
    r.api.lost_ack.store(false, Ordering::SeqCst);
    r.bridge.poll_mcp_job(&id, T0 + 4010.).await.unwrap();
    assert_eq!(probes(&r, &id).await, 0);
    r.api
        .set_draft_completed("failed", Some("proof_rejected"), "rejected");
    let result = r
        .bridge
        .poll_mcp_job(&id, T0 + 4020.)
        .await
        .unwrap()
        .unwrap();
    assert!(!result.pending);
    assert_eq!(r.verify_attempts_used("acked").await, 1);
    assert!(r.api.notifications.lock().unwrap().is_empty());
    r.api.lose_notification_ack.store(true, Ordering::SeqCst);
    r.bridge.reconcile_pending_mcp_jobs(T0 + 4030.).await;
    r.api.lose_notification_ack.store(false, Ordering::SeqCst);
    let restarted = ExternalVerifierBridge::new(r.repo.clone(), Arc::new(r.api.clone()));
    tokio::join!(
        restarted.reconcile_pending_mcp_jobs(T0 + 4050.),
        r.bridge.reconcile_pending_mcp_jobs(T0 + 4050.),
    );
    restarted.reconcile_pending_mcp_jobs(T0 + 4080.).await;
    let notifications = r.api.notifications.lock().unwrap().clone();
    assert_eq!(notifications.len(), 2);
    assert_eq!(notifications[0], notifications[1]);
    assert_eq!(notifications[0]["late"], false);
    assert_eq!(notifications[0]["refunded"], false);
    assert_eq!(notifications[0]["status"], "failed");
    assert_eq!(r.api.enqueue_count(), 1);
    r.finish().await;
}
