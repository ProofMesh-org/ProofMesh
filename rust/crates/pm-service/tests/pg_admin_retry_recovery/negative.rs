use super::*;
use pm_data::NodeWriteRepository;
use pm_domain::ClaimNodeRequest;

#[tokio::test]
async fn invalid_evidence_and_changed_inputs_are_skipped_without_dispatch() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let repo = PgRepositories::new(pool.clone());
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let id = failed_submission(&pool, &bridge, &api).await;
    let admin = admin_auth();
    let ids = std::slice::from_ref(&id);
    let original = repo.get_external_job(&id).await.unwrap().unwrap();
    let mut member = admin.clone();
    member.primary_role = Some("prover".into());
    member.roles = ["prover".to_owned()].into();
    assert!(matches!(
        bridge.recover_submissions(&member, ids, true, NOW).await,
        Err(DomainError::Forbidden(_))
    ));
    let preview = bridge
        .recover_submissions(&admin, &[id.clone(), id.clone()], false, NOW)
        .await
        .unwrap();
    assert_eq!(
        preview["items"][1]["reason"], "duplicate_proof",
        "{preview}"
    );
    assert!(!preview.to_string().contains("proof_body"));

    for mutation in [
        "UPDATE external_verification_jobs SET operation='verify_draft'",
        "UPDATE external_verification_jobs SET result_json=jsonb_set(result_json::jsonb,'{outcome}','\"failed\"')::text",
        "UPDATE external_verification_jobs SET payload_json=(payload_json::jsonb - 'proof_body')::text",
        "UPDATE external_verification_jobs SET authenticated_member='wrong-author'",
        "UPDATE nodes SET version=version+1",
        "UPDATE nodes SET statement='False'",
        "UPDATE nodes SET depends_on='[\"missing\"]'",
        "UPDATE nodes SET status='VERIFIED'",
        "UPDATE tasks SET dispatch_enabled=0",
    ] {
        sqlx::query(mutation).execute(pool.pool()).await.unwrap();
        let result = bridge.recover_submissions(&admin, ids, true, NOW).await.unwrap();
        assert_eq!(result["items"][0]["status"],"skipped","{mutation} {result}");
        sqlx::query("UPDATE external_verification_jobs SET operation='submit_proof',authenticated_member='original-author',result_json=$1,payload_json=$2")
            .bind(&original.result_json).bind(&original.payload_json).execute(pool.pool()).await.unwrap();
        sqlx::query("UPDATE nodes SET version=1,statement='True',depends_on='[]',status='OPEN'").execute(pool.pool()).await.unwrap();
        sqlx::query("UPDATE tasks SET dispatch_enabled=1").execute(pool.pool()).await.unwrap();
    }
    assert_eq!(*api.enqueues.lock().unwrap(), 1);
    cleanup.finish().await;
}

fn ordinary_claim(now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: "recovery-node".into(),
        agent_id: "other-agent".into(),
        member_key: "other".into(),
        model_id: "model".into(),
        model_family: "family".into(),
        harness: "cli".into(),
        lease_ttl_seconds: 900.0,
        now,
        ..Default::default()
    }
}

#[tokio::test]
async fn recovery_and_ordinary_claim_are_mutually_exclusive() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let repo = PgRepositories::new(pool.clone());
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let ids = [failed_submission(&pool, &bridge, &api).await];
    let admin = admin_auth();
    let claim = ordinary_claim(NOW + 1.0);
    let (recovery, normal) = tokio::join!(
        bridge.recover_submissions(&admin, &ids, true, NOW + 1.0),
        repo.claim_node(&claim)
    );
    let response = recovery.unwrap();
    assert_ne!(
        response["items"][0]["status"] == "submitted",
        normal.is_ok(),
        "{response} {normal:?}"
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn concurrent_clicks_retry_after_fault_and_fence_stale_results() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let repo = PgRepositories::new(pool.clone());
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let ids = [failed_submission(&pool, &bridge, &api).await];
    let admin = admin_auth();
    let (a, b) = tokio::join!(
        bridge.recover_submissions(&admin, &ids, true, NOW + 1.0),
        bridge.recover_submissions(&admin, &ids, true, NOW + 1.0)
    );
    let items = [a.unwrap(), b.unwrap()];
    let submitted: Vec<_> = items
        .iter()
        .filter_map(|i| i["items"][0]["new_job_id"].as_str())
        .collect();
    assert_eq!(submitted.len(), 1, "{items:?}");
    assert!(repo.claim_node(&ordinary_claim(NOW + 2.0)).await.is_err());
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 3.0).await, 1);
    let old = bridge
        .recover_submissions(&admin, &ids, true, NOW + 4.0)
        .await
        .unwrap();
    assert_eq!(old["items"][0]["status"], "skipped");
    let retry = bridge
        .recover_submissions(&admin, &[submitted[0].into()], true, NOW + 5.0)
        .await
        .unwrap();
    assert_eq!(retry["items"][0]["status"], "submitted", "{retry}");
    *api.fault_on_poll.lock().unwrap() = false;
    sqlx::query("UPDATE nodes SET depends_on='[\"missing\"]'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 6.0).await, 1);
    let state: (String, Option<String>,i64) = sqlx::query_as("SELECT status,verified_body,(SELECT count(*) FROM contribution_sessions WHERE outcome='VERIFIED') FROM nodes WHERE node_id='recovery-node'")
        .fetch_one(pool.pool()).await.unwrap();
    assert_eq!(state, ("OPEN".into(), None, 0));
    cleanup.finish().await;
}

#[tokio::test]
async fn dispatch_failure_can_be_retried_and_timeout_cannot_release_a_new_lease() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let repo = PgRepositories::new(pool.clone());
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    let ids = [failed_submission(&pool, &bridge, &api).await];
    let admin = admin_auth();
    *api.fail_enqueue.lock().unwrap() = true;
    let failed = bridge
        .recover_submissions(&admin, &ids, true, NOW + 1.0)
        .await
        .unwrap();
    assert_eq!(failed["items"][0]["status"], "dispatch_failed", "{failed}");
    *api.fail_enqueue.lock().unwrap() = false;
    let retry = [failed["items"][0]["new_job_id"]
        .as_str()
        .unwrap()
        .to_owned()];
    let batch = bridge
        .recover_submissions(&admin, &retry, true, NOW + 2.0)
        .await
        .unwrap();
    assert_eq!(batch["items"][0]["status"], "submitted", "{batch}");
    let claim = ordinary_claim(NOW + 610.0);
    repo.claim_node(&claim).await.unwrap();
    *api.fault_on_poll.lock().unwrap() = false;
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 620.0).await, 1);
    let owner: String = sqlx::query_scalar("SELECT claimed_by FROM nodes WHERE status='LEASED'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(owner, claim.agent_id);
    cleanup.finish().await;
}

#[tokio::test]
async fn distinct_job_ids_with_identical_proof_share_one_recovery() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = Arc::new(RecordingVerifier::default());
    let bridge = ExternalVerifierBridge::new(PgRepositories::new(pool.clone()), api.clone());
    let id = failed_submission(&pool, &bridge, &api).await;
    let duplicate = format!("vj_{:032x}", 2);
    let req = format!("pmjob-{}", &duplicate[3..]);
    sqlx::query(
        "INSERT INTO external_verification_jobs
         SELECT (jsonb_populate_record(j, jsonb_build_object(
           'job_id',$2::text, 'submission_id','retry', 'verifier_request_id',$3::text,
           'verifier_request_json',(j.verifier_request_json::jsonb ||
             jsonb_build_object('delivery_id',$2::text,'request_id',$3::text))::text,
           'pending',true,'status','QUEUED','result_json',null))).*
         FROM external_verification_jobs j WHERE job_id=$1",
    )
    .bind(&id)
    .bind(&duplicate)
    .bind(&req)
    .execute(pool.pool())
    .await
    .unwrap();
    let admin = admin_auth();
    let blocked = bridge
        .recover_submissions(&admin, std::slice::from_ref(&id), true, NOW + 1.0)
        .await
        .unwrap();
    assert_eq!(blocked["items"][0]["status"], "skipped");
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 2.0).await, 1);
    let batch = bridge
        .recover_submissions(&admin, &[id, duplicate.clone()], true, NOW + 3.0)
        .await
        .unwrap();
    assert_eq!(batch["items"][0]["status"], "submitted");
    assert_eq!(batch["items"][1]["reason"], "duplicate_proof");
    assert_eq!(bridge.reconcile_pending_mcp_jobs(NOW + 4.0).await, 1);
    let repeated = bridge
        .recover_submissions(&admin, &[duplicate], true, NOW + 5.0)
        .await
        .unwrap();
    assert_eq!(
        repeated["items"][0]["reason"], "already_recovered_or_busy",
        "{repeated}"
    );
    assert_eq!(*api.enqueues.lock().unwrap(), 2);
    cleanup.finish().await;
}
