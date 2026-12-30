async fn check_single_leaf_commit(f: &QueueCasFixture, t0: f64) {
    // --- Part 1: single-leaf commit, exact side effects, post-expiry replay, digest conflict ---
    f.insert_task("t-vc").await;
    f.insert_open_node("t-vc", "leaf-a").await;
    f.insert_open_node("t-vc", "leaf-a-sibling").await;
    let la = f.claim("leaf-a", "Ada:1", "Ada", t0).await;
    assert_eq!(la.lease_epoch, 1);
    sqlx::query(
        "UPDATE nodes SET max_verify_attempts = 5, token_budget = 5000 WHERE node_id = 'leaf-a'",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member, status,
             child_specs, glue_proof, rationale, target_version, created_at
         ) VALUES ('rp-1', 't-vc', 'leaf-a', 'Ada', 'PENDING', '[]', 'by trivial', 'split', $1, $2)",
    )
    .bind(la.version)
    .bind(t0)
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mv0 = f.merge_version("t-vc").await;
    assert_eq!(mv0, 0);
    let req_a = verified_req(
        "leaf-a",
        "Ada:1",
        "Ada",
        la.lease_epoch,
        la.version,
        "cp-a",
        &"1".repeat(64),
        t0 + 5.0,
    );
    let out_a = f.repo.commit_verified_proof(&req_a).await.unwrap();
    assert_eq!(out_a.status, "VERIFIED");
    assert!(!out_a.task_ready_for_merge);
    assert_eq!(out_a.merge_version, mv0);
    assert!(!out_a.replayed);

    type NodeBudgetRow = (
        String,
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<f64>,
        Option<i32>,
        Option<i64>,
        i32,
    );
    let row_a: NodeBudgetRow = sqlx::query_as(
        "SELECT status, claimed_by, verified_body, lease_expires_at, session_deadline_at,
                    max_verify_attempts, token_budget, verify_attempts_used
             FROM nodes WHERE node_id = 'leaf-a'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(row_a.0, "VERIFIED");
    assert_eq!(row_a.1, None);
    assert_eq!(row_a.2.as_deref(), Some("by trivial"));
    assert_eq!(row_a.3, None);
    assert_eq!(row_a.4, None);
    assert_eq!(row_a.5, None);
    assert_eq!(row_a.6, None);
    assert_eq!(row_a.7, 0);
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );

    let prop_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp-1'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(prop_status, "SUPERSEDED");
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM submission_receipts WHERE node_id = 'leaf-a' AND submission_id = 'cp-a'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(receipts, 1);

    // Replay after lease expiry still hits receipt cache and never re-accumulates tokens.
    let mut replay_req = req_a.clone();
    replay_req.now = t0 + 100_000.0;
    let replay = f.repo.commit_verified_proof(&replay_req).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.merge_version, out_a.merge_version);
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );
    assert_eq!(f.merge_version("t-vc").await, mv0);

    // Same submission_id with a different request digest is a Conflict and leaves DB untouched.
    let mut conflict_req = req_a.clone();
    conflict_req.request_digest = Some("2".repeat(64));
    conflict_req.now = t0 + 100_000.0;
    assert!(matches!(
        f.repo.commit_verified_proof(&conflict_req).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(
        f.session_tokens("leaf-a", la.lease_epoch).await,
        ("VERIFIED".into(), 120, 45, 165)
    );
    let receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'leaf-a'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(receipts, 1);

    // Direct commit guards: expired lease time (without reclaimer), wrong epoch, wrong version.
    f.insert_task("t-guard").await;
    for (nid, exp, wrong_epoch, wrong_ver) in [
        ("g-exp", true, false, false),
        ("g-ep", false, true, false),
        ("g-ver", false, false, true),
    ] {
        f.insert_open_node("t-guard", nid).await;
        let lease = f.claim(nid, "Ada:1", "Ada", t0).await;
        let now = if exp { t0 + 601.0 } else { t0 + 5.0 };
        let mut r = verified_req(
            nid,
            "Ada:1",
            "Ada",
            if wrong_epoch {
                lease.lease_epoch + 1
            } else {
                lease.lease_epoch
            },
            if wrong_ver {
                lease.version + 1
            } else {
                lease.version
            },
            "sub-x",
            &"3".repeat(64),
            now,
        );
        assert!(matches!(
            f.repo.commit_verified_proof(&r).await,
            Err(DataError::Conflict(_))
        ));
        r.lease_epoch = lease.lease_epoch;
        r.expected_version = lease.version;
        // A wrong claimant on an otherwise valid lease is also rejected.
        r.agent_id = "Mallory:9".into();
        assert!(matches!(
            f.repo.commit_verified_proof(&r).await,
            Err(DataError::Conflict(_))
        ));
        let st: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = $1")
            .bind(nid)
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
        assert_eq!(st, "LEASED");
        assert_eq!(f.session_tokens(nid, lease.lease_epoch).await.0, "ACTIVE");
    }
}
