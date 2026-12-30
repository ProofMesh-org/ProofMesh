#[tokio::test]
async fn direct_and_next_claims_share_one_remaining_member_slot() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_member_race").await else {
        return;
    };
    let repo = repo.with_notify_channel(pm_data::queue_channel_for_schema(Some(&schema)));
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t1','Demo','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports,claimed_by,lease_expires_at)
         VALUES ('t1','bare','LEASED','True','[]','Ada',1100),
                ('t1','nested','LEASED','True','[]','Ada:manual:1',1100),
                ('t1','other','LEASED','True','[]','Adam:1',1100),
                ('t1','expired','LEASED','True','[]','Ada:prover-1',1000),
                ('t1','n1','OPEN','True','[]',NULL,NULL),
                ('t1','n2','OPEN','True','[]',NULL,NULL);
         INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES ('Ada',1,'Ada:prover-1',1,'sess-1','pat-1',1000),
                ('Ada',2,'Ada:prover-2',1,'sess-2','pat-1',1000);",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Only bare and nested count. Both instances are idle at the exact
    // expiry boundary, but only one of them can take the last member slot.
    let direct = claim_node_req("n1", "Ada", "Ada:prover-1", 1000.0, Some(3), false);
    let next = claim_next_req(&["n2"], "Ada", "Ada:prover-2", 1000.0, Some(3));
    let results = tokio::join!(
        repo.claim_node(&direct, &|_| false),
        repo.claim_next_node(&next)
    );
    match results {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("LEASE_LIMIT_REACHED"), "{msg}");
        }
        other => panic!("expected exactly one claim and one quota conflict, got {other:?}"),
    }
    let claimed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nodes WHERE node_id IN ('n1','n2') AND status = 'LEASED'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(claimed, 1);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn concurrent_same_slot_claims_serialize_to_strictly_one_active_lease() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_race").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]'),
                  ('t1','n4','OPEN','True','[]'),
                  ('t1','n5','OPEN','True','[]'),
                  ('t1','n6','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Cara',1,'Cara:prover-1',1,'sess-1','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Case A: Two concurrent claim_node calls on two distinct OPEN nodes.
    let barrier_a = Arc::new(Barrier::new(2));
    let (r1, r2) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_a.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n1", "Cara", "Cara:prover-1", 1000.0, None, false),
                    &|_| false,
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_a.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n2", "Cara", "Cara:prover-1", 1000.0, None, false),
                    &|_| false,
                )
                .await
            }
        }
    );
    match (r1, r2) {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(_)) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 Ok and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_a: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 1000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_a, 1);

    // Case B: Two concurrent claim_next_node calls after previous lease expires (now = 2000.0).
    let barrier_b = Arc::new(Barrier::new(2));
    let (n1_res, n2_res) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_b.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n3", "n4"],
                    "Cara",
                    "Cara:prover-1",
                    2000.0,
                    None,
                ))
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_b.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n4", "n3"],
                    "Cara",
                    "Cara:prover-1",
                    2000.0,
                    None,
                ))
                .await
            }
        }
    );
    match (n1_res, n2_res) {
        (Ok(Some(_)), Err(DataError::Conflict(msg)))
        | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 Ok(Some) and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_b: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 2000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_b, 1);

    // Case C: Concurrent claim_node + claim_next_node after previous lease expires (now = 3000.0).
    let barrier_c = Arc::new(Barrier::new(2));
    let (c1, c2) = tokio::join!(
        {
            let repo = repo.clone();
            let b = barrier_c.clone();
            async move {
                b.wait().await;
                repo.claim_node(
                    &claim_node_req("n5", "Cara", "Cara:prover-1", 3000.0, None, false),
                    &|_| false,
                )
                .await
            }
        },
        {
            let repo = repo.clone();
            let b = barrier_c.clone();
            async move {
                b.wait().await;
                repo.claim_next_node(&claim_next_req(
                    &["n6"],
                    "Cara",
                    "Cara:prover-1",
                    3000.0,
                    None,
                ))
                .await
            }
        }
    );
    match (c1, c2) {
        (Ok(_), Err(DataError::Conflict(msg))) | (Err(DataError::Conflict(msg)), Ok(Some(_))) => {
            assert!(msg.contains("INSTANCE_BUSY"), "unexpected conflict: {msg}");
        }
        other => panic!("expected strictly 1 claim success and 1 INSTANCE_BUSY, got {other:?}"),
    }
    let active_c: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM nodes
         WHERE claimed_by = 'Cara:prover-1' AND status = 'LEASED' AND lease_expires_at > 3000.0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(active_c, 1);

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
