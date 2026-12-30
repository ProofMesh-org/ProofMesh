#[tokio::test]
async fn commit_verified_proof_is_atomic_idempotent_and_cas_safe() {
    let Some(f) = queue_cas_fixture("pm_vc_cas", 8).await else {
        return;
    };
    let t0 = 1_700_100_000.0;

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

    // --- Part 2: concurrent final two leaves -> merge_version exactly +1 per round, 5 rounds ---
    for round in 0..5u32 {
        let task_id = format!("t-race-{round}");
        let na = format!("r{round}-a");
        let nb = format!("r{round}-b");
        f.insert_task(&task_id).await;
        f.insert_open_node(&task_id, &na).await;
        f.insert_open_node(&task_id, &nb).await;
        let ca = f.claim(&na, "Ada:1", "Ada", t0).await;
        let cb = f.claim(&nb, "Bob:2", "Bob", t0).await;
        let mv_before = f.merge_version(&task_id).await;

        let pool_b = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 2,
            acquire_timeout: Duration::from_secs(15),
            ..PgPoolConfig::new(&f.dsn).with_schema(&f.schema)
        })
        .await
        .unwrap();
        let repo_b = PgRepositories::new(pool_b.clone());
        let barrier = Arc::new(Barrier::new(2));
        let b1 = barrier.clone();
        let b2 = barrier;
        let mut ra = verified_req(
            &na,
            "Ada:1",
            "Ada",
            ca.lease_epoch,
            ca.version,
            "sub-a",
            &format!("{round:a>03x}"),
            t0 + 10.0,
        );
        ra.request_digest = Some(format!("{:064x}", round + 10));
        let mut rb = verified_req(
            &nb,
            "Bob:2",
            "Bob",
            cb.lease_epoch,
            cb.version,
            "sub-b",
            "digest-b",
            t0 + 10.0,
        );
        rb.request_digest = Some(format!("{:064x}", round + 100));

        let h1 = tokio::spawn({
            let repo = f.repo.clone();
            async move {
                b1.wait().await;
                repo.commit_verified_proof(&ra).await
            }
        });
        let h2 = tokio::spawn({
            let repo = repo_b.clone();
            async move {
                b2.wait().await;
                repo.commit_verified_proof(&rb).await
            }
        });
        let (r1, r2) = tokio::join!(h1, h2);
        let o1 = r1.unwrap().unwrap();
        let o2 = r2.unwrap().unwrap();
        assert!(
            o1.task_ready_for_merge ^ o2.task_ready_for_merge,
            "round {round}: exactly one final leaf wins merge readiness: {o1:?} {o2:?}"
        );
        let loser_merge = if o1.task_ready_for_merge {
            o2.merge_version
        } else {
            o1.merge_version
        };
        let winner_merge = if o1.task_ready_for_merge {
            o1.merge_version
        } else {
            o2.merge_version
        };
        assert_eq!(
            winner_merge,
            mv_before + 1,
            "round {round}: merge_version bumps exactly once"
        );
        assert_eq!(loser_merge, mv_before);
        assert_eq!(f.merge_version(&task_id).await, mv_before + 1);
        pool_b.close().await;
    }

    // --- Part 3: rollback atomicity of commit_verified_proof_and_complete_job on non-Conflict failure ---
    f.insert_task("t-rb").await;
    f.insert_open_node("t-rb", "rb-leaf").await;
    let lr = f.claim("rb-leaf", "Ada:1", "Ada", t0).await;
    let job_id_rb = format!("vj_{:032x}", 777);
    let rres = f
        .repo
        .reserve_external_job(&external_reserve_req(
            "submit_proof",
            &job_id_rb,
            "rb-leaf",
            "t-rb",
            "Ada:1",
            "Ada",
            lr.lease_epoch,
            lr.version,
            "rb-sub",
            t0 + 1.0,
        ))
        .await
        .unwrap();
    assert!(rres.inserted);
    assert_eq!(f.verify_attempts_used("rb-leaf").await, 0);

    // Failing trigger on external_verification_jobs UPDATE makes the final job settle fail AFTER
    // node/session/receipt writes succeeded inside the savepoint; everything must roll back.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_ext_job_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected job settle failure'; END; $$",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER trg_fail_ext_job_update BEFORE UPDATE ON external_verification_jobs
         FOR EACH ROW EXECUTE FUNCTION fail_ext_job_update()",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let commit_req_rb = verified_req(
        "rb-leaf",
        "Ada:1",
        "Ada",
        lr.lease_epoch,
        lr.version,
        "rb-sub",
        &rres.record.request_digest,
        t0 + 2.0,
    );
    let err = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 2.0,
        )
        .await
        .expect_err("trigger failure must fail the transaction");
    assert!(
        !matches!(err, DataError::Conflict(_)),
        "non-Conflict rollback path, got {err:?}"
    );

    let job_after = f.repo.get_external_job(&job_id_rb).await.unwrap().unwrap();
    assert!(
        job_after.pending,
        "job stays pending for retry after rollback"
    );
    assert_eq!(job_after.status, "QUEUED");
    assert!(job_after.result_json.is_none());
    let rb_node: (String, Option<String>) =
        sqlx::query_as("SELECT status, verified_body FROM nodes WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_node, ("VERIFYING".into(), None));
    assert_eq!(
        f.session_tokens("rb-leaf", lr.lease_epoch).await,
        ("ACTIVE".into(), 0, 0, 0)
    );
    let rb_receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(
        rb_receipts, 0,
        "no partial receipt survives rolled-back settlement"
    );
    let rb_verifs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_verifs, 0);

    sqlx::query("DROP TRIGGER trg_fail_ext_job_update ON external_verification_jobs")
        .execute(f.pool.pool())
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION fail_ext_job_update()")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // After dropping the trigger the same pending job settles cleanly (recovery control).
    let settled = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 3.0,
        )
        .await
        .unwrap();
    assert!(!settled.pending);
    assert_eq!(settled.status, "DONE");

    f.cleanup().await;
}

#[tokio::test]
async fn concurrent_leaf_commits_succeed_above_single_file_merge_threshold() {
    let Some(f) = queue_cas_fixture("pm_merge_budget_race", 8).await else {
        return;
    };
    let task_id = "t-budget-race";
    let base_body = "x".repeat(1_900_000);
    f.insert_task(task_id).await;
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, status, statement, imports, verified_body)
         VALUES ('budget-base', $1, 'VERIFIED', 'theorem t : True', '[\"Mathlib\"]', $2)",
    )
    .bind(task_id)
    .bind(&base_body)
    .execute(f.pool.pool())
    .await
    .unwrap();
    f.insert_open_node(task_id, "budget-a").await;
    f.insert_open_node(task_id, "budget-b").await;

    let ca = f.claim("budget-a", "Ada:1", "Ada", 1_700_000_000.0).await;
    let cb = f.claim("budget-b", "Bob:2", "Bob", 1_700_000_000.0).await;
    let proof_body = "p".repeat(120_000);

    let barrier = Arc::new(Barrier::new(2));
    let request_a = verified_req(
        "budget-a",
        "Ada:1",
        "Ada",
        ca.lease_epoch,
        ca.version,
        "budget-sub-a",
        "a".repeat(64).as_str(),
        1_700_000_001.0,
    );
    let request_b = verified_req(
        "budget-b",
        "Bob:2",
        "Bob",
        cb.lease_epoch,
        cb.version,
        "budget-sub-b",
        "b".repeat(64).as_str(),
        1_700_000_001.0,
    );
    let h1 = tokio::spawn({
        let repo = f.repo.clone();
        let barrier = barrier.clone();
        let mut request = request_a;
        request.proof_body = proof_body.clone();
        async move {
            barrier.wait().await;
            repo.commit_verified_proof(&request).await
        }
    });
    let h2 = tokio::spawn({
        let repo = f.repo.clone();
        let mut request = request_b;
        request.proof_body = proof_body;
        async move {
            barrier.wait().await;
            repo.commit_verified_proof(&request).await
        }
    });
    let (result_a, result_b) = tokio::join!(h1, h2);
    assert!(result_a.unwrap().is_ok());
    assert!(result_b.unwrap().is_ok());

    let statuses: Vec<(String, String)> = sqlx::query_as(
        "SELECT node_id, status FROM nodes
         WHERE node_id IN ('budget-a', 'budget-b') ORDER BY node_id",
    )
    .fetch_all(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        statuses
            .iter()
            .filter(|(_, status)| status == "VERIFIED")
            .count(),
        2
    );

    f.cleanup().await;
}
