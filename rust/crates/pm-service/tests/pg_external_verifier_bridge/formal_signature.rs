use super::*;
use pm_service::formal_compute::FormalComputeConfig;
use pm_service::verifier::TrustedVerifierConfig;

fn pilot_service(rig: &BridgeRig, signature_max_bytes: usize) -> McpService<PgRepositories> {
    let pilot = FormalComputeConfig {
        project_id: "t-formal".into(),
        center_id: "center".into(),
        worker_id: "canonical".into(),
        reviewer_member: "Reviewer".into(),
        reviewer_worker: "draft-123456789abc".into(),
        signature_max_bytes,
    };
    let trusted = TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "s".repeat(32),
        receipt_key: "r".repeat(32),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec!["p".repeat(32)],
        worker_id: "*".into(),
        capability: "lean4:l1".into(),
        environment_id: "env-test-1".into(),
        required_modules: BTreeSet::new(),
        same_host_plans: None,
    };
    let bridge = ExternalVerifierBridge::new(rig.repo.clone(), Arc::new(rig.api.clone()))
        .with_formal_compute(Some(&pilot), Some(&trusted))
        .unwrap();
    McpService::new(
        rig.repo.clone(),
        McpConfig::default().with_external_verifier(Arc::new(bridge)),
    )
}

#[tokio::test]
async fn pmev_formal_signature_rejects_before_reservation_and_replays_after_downgrade() {
    let Some(rig) = rig().await else { return };
    let node = "n-formal";
    rig.task("t-formal").await;
    rig.open_node("t-formal", node).await;

    // Only the assembled UTF-8 signature crosses the limit. The raw statement
    // and the character count of the signature both fit.
    let statement = format!("\"{}\".length ≥ 0", "x".repeat(16_355));
    let signature = format!("theorem goal : {statement}");
    assert!(statement.len() < 16_384 && signature.chars().count() < 16_384);
    assert_eq!(signature.len(), 16_385);
    sqlx::query("UPDATE nodes SET statement = $1 WHERE node_id = $2")
        .bind(&statement)
        .bind(node)
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let lease = rig.claim(node, "Ada:1", "Ada", T0, 1800.0).await;
    let before = rig.lease_activity(node).await;
    let ada = prover_session("Ada", "1");
    let args = json!({
        "operation": "submit_proof",
        "verifier_channel": "pmev",
        "node_id": node,
        "agent_id": "Ada:1",
        "proof_body": "by exact Nat.zero_le _",
        "lease_epoch": lease.lease_epoch,
        "submission_id": "formal-retry"
    });

    // Catch even a reservation that would subsequently be aborted.
    sqlx::query("ALTER TABLE external_verification_jobs ADD CONSTRAINT no_reserve CHECK (false)")
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let old = pilot_service(&rig, 16_384);
    let err = old
        .enqueue_verification_job_http(&ada, &args, T0 + 1.0)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, DomainError::BadRequest(msg) if msg ==
            "PMEV_SIGNATURE_TOO_LARGE: signature_bytes=16385, limit_bytes=16384"),
        "{err:?}"
    );
    assert_eq!(rig.job_count_for_node(node).await, 0);
    assert_eq!(rig.api.enqueue_count(), 0);
    assert!(rig.api.pmev_enqueued.lock().unwrap().is_empty());
    assert!(rig.api.dag_enqueued.lock().unwrap().is_empty());
    assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.lease_activity(node).await, before);
    let state: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status, verifying_job_id, verify_attempts_used FROM nodes WHERE node_id = $1",
    )
    .bind(node)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert_eq!(state, ("LEASED".into(), None, 0));

    sqlx::query("ALTER TABLE external_verification_jobs DROP CONSTRAINT no_reserve")
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let accepted = pilot_service(&rig, 65_536)
        .enqueue_verification_job_http(&ada, &args, T0 + 2.0)
        .await
        .unwrap();
    assert_eq!(accepted["pending"], true);
    let job_id = accepted["job_id"].as_str().unwrap();
    let job = rig.repo.get_external_job(job_id).await.unwrap().unwrap();
    assert!(job.verifier_request_id.starts_with("pmformal-"));
    let stored: Value = serde_json::from_str(&job.payload_json).unwrap();
    assert_eq!(stored["formal_compute"]["worker_id"], "canonical");
    {
        let sent = rig.api.pmev_enqueued.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].request.request_id, job.verifier_request_id);
        assert_eq!(sent[0].request.delivery_id, job_id);
        assert_eq!(sent[0].signatures, [signature]);
    }

    let replay = old
        .enqueue_verification_job_http(&ada, &args, T0 + 3.0)
        .await
        .unwrap();
    assert_eq!(replay["job_id"], job_id);
    assert_eq!(replay["pending"], true);
    assert_eq!(rig.job_count_for_node(node).await, 1);
    assert_eq!(rig.api.pmev_enqueued.lock().unwrap().len(), 1);
    assert_eq!(rig.api.enqueue_count(), 0);
    rig.finish().await;
}
