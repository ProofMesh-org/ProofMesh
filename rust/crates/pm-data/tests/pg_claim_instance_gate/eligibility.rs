#[tokio::test]
async fn owner_index_collisions_keep_exact_lease_ownership_and_quota() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_owner").await else {
        return;
    };
    // Same first 64 characters, including an embedded delimiter and LIKE metacharacters.
    let prefix = "甲".repeat(64);
    let member = format!("{prefix}A:team%_");
    let agent = format!("{member}:prover-1");
    let sibling = format!("{prefix}B:team%_:prover-1");
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('t','new','OPEN','True','[]'),('t','other','OPEN','True','[]');",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES ($1,1,$2,1,'session','issuer',1000)",
    )
    .bind(&member)
    .bind(&agent)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,claimed_by,lease_expires_at)
         VALUES ('t','bare','LEASED','True','[]',$1,1050),
                ('t','sibling','LEASED','True','[]',$2,1200),
                ('t','expired','LEASED','True','[]',$3,1000)",
    )
    .bind(&member)
    .bind(&sibling)
    .bind(&agent)
    .execute(pool.pool())
    .await
    .unwrap();

    let req = |node, limit| claim_node_req(node, &member, &agent, 1000., limit, false);
    assert_conflict_contains(
        repo.claim_node(&req("new", Some(1)), &|_| false).await,
        "LEASE_LIMIT_REACHED",
    );
    repo.claim_node(&req("new", Some(2)), &|_| false)
        .await
        .unwrap();
    assert_conflict_contains(
        repo.claim_node(&req("other", None), &|_| false).await,
        "INSTANCE_BUSY",
    );
    let active = repo.list_active_leases(&member, 1000.).await.unwrap();
    let ids: Vec<_> = active.iter().map(|lease| lease.node_id.as_str()).collect();
    assert_eq!(ids, ["bare", "new"]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn disabled_instance_blocks_claims_while_non_instance_and_planner_override_pass() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_stop").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Ada',1,'Ada:prover-1',0,'sess-1','pat-1',1000.0),
                  ('Ada',2,'Ada:prover-2',1,'sess-2','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Disabled slot cannot claim via claim_node or claim_next_node.
    let err_direct = repo
        .claim_node(
            &claim_node_req("n1", "Ada", "Ada:prover-1", 1000.0, None, false),
            &|_| false,
        )
        .await;
    assert_conflict_contains(err_direct, "INSTANCE_STOPPING");

    let err_next = repo
        .claim_next_node(&claim_next_req(
            &["n1", "n2"],
            "Ada",
            "Ada:prover-1",
            1000.0,
            None,
        ))
        .await;
    assert_conflict_contains(err_next, "INSTANCE_STOPPING");

    let open_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE status = 'OPEN'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(open_count, 3);

    // Enabled sibling slot succeeds.
    let slot2 = repo
        .claim_node(
            &claim_node_req("n1", "Ada", "Ada:prover-2", 1000.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(slot2.node_id, "n1");
    assert_eq!(slot2.claimed_by, "Ada:prover-2");

    // Non-instance agent_id (no row in prover_instances) is unaffected.
    let manual = repo
        .claim_next_node(&claim_next_req(
            &["n2", "n3"],
            "Bob",
            "Bob:manual",
            1000.0,
            None,
        ))
        .await
        .unwrap()
        .expect("non-instance agent should claim n2");
    assert_eq!(manual.node_id, "n2");
    assert_eq!(manual.claimed_by, "Bob:manual");

    // Planner override bypasses instance gate cleanly.
    let override_lease = repo
        .claim_node(
            &claim_node_req("n3", "Ada", "Ada:prover-1", 1000.0, None, true),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(override_lease.node_id, "n3");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn single_slot_busy_allows_sibling_slot_and_ignores_expired_leases() {
    let Some((dsn, schema, pool, repo)) = setup_fixture("pm_claim_inst_busy").await else {
        return;
    };

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n1','OPEN','True','[]'),
                  ('t1','n2','OPEN','True','[]'),
                  ('t1','n3','OPEN','True','[]'),
                  ('t1','n4','OPEN','True','[]');
           INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
           VALUES ('Bob',1,'Bob:prover-1',1,'sess-1','pat-1',1000.0),
                  ('Bob',2,'Bob:prover-2',1,'sess-2','pat-1',1000.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Slot 1 claims n1 (initial_activity_ttl = 600s -> expires at 1600.0).
    let l1 = repo
        .claim_node(
            &claim_node_req("n1", "Bob", "Bob:prover-1", 1000.0, Some(4), false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l1.node_id, "n1");
    assert_eq!(l1.lease_expires_at, 1600.0);

    // Same slot blocked on both claim_node and claim_next_node even when
    // max_active_leases_per_member is None or > 1.
    for limit in [None, Some(4)] {
        let err_direct = repo
            .claim_node(
                &claim_node_req("n2", "Bob", "Bob:prover-1", 1050.0, limit, false),
                &|_| false,
            )
            .await;
        assert_conflict_contains(err_direct, "INSTANCE_BUSY");

        let err_next = repo
            .claim_next_node(&claim_next_req(
                &["n2", "n3"],
                "Bob",
                "Bob:prover-1",
                1050.0,
                limit,
            ))
            .await;
        assert_conflict_contains(err_next, "INSTANCE_BUSY");
    }

    // Sibling slot 2 of the same member can claim concurrently.
    let l2 = repo
        .claim_node(
            &claim_node_req("n2", "Bob", "Bob:prover-2", 1050.0, Some(4), false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l2.node_id, "n2");
    assert_eq!(l2.claimed_by, "Bob:prover-2");

    // Slot 2 is now busy as well.
    let err_slot2 = repo
        .claim_next_node(&claim_next_req(
            &["n3", "n4"],
            "Bob",
            "Bob:prover-2",
            1060.0,
            Some(4),
        ))
        .await;
    assert_conflict_contains(err_slot2, "INSTANCE_BUSY");

    // Once slot 1's lease expires (now = 1600.0 >= 1600.0), it is NOT busy and can claim n3.
    let l3 = repo
        .claim_node(
            &claim_node_req("n3", "Bob", "Bob:prover-1", 1600.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(l3.node_id, "n3");

    // Once slot 2's lease expires (1050 + 600 = 1650.0), slot 2 can reclaim n2 itself
    // and later claim via claim_next_node once expired again.
    let reclaimed = repo
        .claim_node(
            &claim_node_req("n2", "Bob", "Bob:prover-2", 1650.0, None, false),
            &|_| false,
        )
        .await
        .unwrap();
    assert_eq!(reclaimed.node_id, "n2");
    assert_eq!(reclaimed.lease_epoch, l2.lease_epoch + 1);

    let next_after_expiry = repo
        .claim_next_node(&claim_next_req(
            &["n4"],
            "Bob",
            "Bob:prover-2",
            2250.0,
            None,
        ))
        .await
        .unwrap()
        .expect("slot 2 should claim n4 once its lease on n2 expired");
    assert_eq!(next_after_expiry.node_id, "n4");

    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
