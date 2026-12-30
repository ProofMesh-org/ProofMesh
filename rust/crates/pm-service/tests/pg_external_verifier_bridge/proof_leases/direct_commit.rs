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
