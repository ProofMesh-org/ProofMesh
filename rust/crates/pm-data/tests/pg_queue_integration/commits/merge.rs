async fn check_concurrent_final_leaves(f: &QueueCasFixture, t0: f64) {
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
