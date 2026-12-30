#[tokio::test]
async fn both_phases_enforce_tier_and_recheck_dispatch_during_grace() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preempt_gates").await else {
        return;
    };
    seed(&pool, &["n-paused", "dep"]).await;
    // A low-tier requester cannot preempt a high-tier node, and a pause added
    // during the grace period is rechecked at execution time.
    repo.claim_node(&claim("n-paused", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET min_tier='S' WHERE node_id='n-paused'")
        .execute(pool.pool())
        .await
        .unwrap();
    let low_tier_request = request("n-paused", "Bob", "Bob:1", 3700.);
    assert!(matches!(
        repo.request_preemption(&low_tier_request, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("minimum tier")
    ));
    let mut qualified = low_tier_request.clone();
    qualified.claim = claim("n-paused", "Bob", "Bob:1", 3700.);
    repo.request_preemption(&qualified, &|_| false)
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&challenger("n-paused", "Bob", "Bob:1", 3800.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("minimum tier")
    ));
    let execute = claim("n-paused", "Bob", "Bob:1", 3800.);
    sqlx::query("UPDATE tasks SET dispatch_enabled=0 WHERE task_id='t-preempt'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&execute, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("task dispatch")
    ));
    sqlx::query("UPDATE tasks SET dispatch_enabled=1 WHERE task_id='t-preempt'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET dispatch_paused=1 WHERE node_id='n-paused'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.execute_preemption(&execute, &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("node dispatch")
    ));

    for (change, expected) in [
        (r#"UPDATE nodes SET dispatch_paused=0, depends_on='["dep"]' WHERE node_id='n-paused'"#, "dependencies"),
        ("UPDATE nodes SET depends_on='[]' WHERE node_id='n-paused';
          UPDATE nodes SET parent_node_id='n-paused' WHERE node_id='dep'", "active children"),
        ("UPDATE nodes SET parent_node_id=NULL WHERE node_id='dep';
          INSERT INTO global_notices(publisher,request_key,audience,body,level,public,action,created_at,starts_at)
          VALUES ('owner','stop','agent','pause','warning',0,'pause',3750,3750)", "schedule mode"),
    ] {
        sqlx::raw_sql(change).execute(pool.pool()).await.unwrap();
        let err = repo.execute_preemption(&execute, &|_| false).await.unwrap_err();
        assert!(matches!(&err, DataError::Conflict(message) if message.contains(expected)), "{err:?}");
    }
    let unchanged: (String, i32, String, String) = sqlx::query_as(
        "SELECT n.claimed_by, n.lease_epoch, s.outcome, r.status FROM nodes n
         JOIN contribution_sessions s USING(node_id, lease_epoch)
         JOIN lease_preemption_requests r USING(node_id, lease_epoch) WHERE node_id='n-paused'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        unchanged,
        ("Ada:1".into(), 1, "ACTIVE".into(), "PENDING".into())
    );
    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn verifying_preserves_final_job_and_proof_quota_against_both_phases() {
    let Some((dsn, schema, pool, repo)) = setup("pm_preempt_verify").await else {
        return;
    };
    seed(&pool, &["n-verifying"]).await;
    // VERIFYING is outside the lease takeover state machine, even when an
    // otherwise valid request was created before the verifier lock appeared.
    repo.claim_node(&claim("n-verifying", "Ada", "Ada:1", 100.), &|_| false)
        .await
        .unwrap();
    repo.request_preemption(&request("n-verifying", "Bob", "Bob:1", 3700.), &|_| false)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO external_verification_jobs(
             job_id,operation,node_id,task_id,node_version,lease_epoch,agent_id,
             member_id,submission_id,request_digest,payload_json,verifier_target,
             verifier_request_id,verifier_request_json,created_at,updated_at)
         VALUES ('vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','submit_proof','n-verifying',
                 't-preempt',1,1,'Ada:1','Ada','verify','digest','{}','trusted',
                 'accepted-verify','{}',3701,3701)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE nodes SET status='VERIFYING', verifying_job_id='vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
         WHERE node_id='n-verifying'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.request_preemption(&request("n-verifying", "Cara", "Cara:1", 3702.), &|_| false)
            .await,
        Err(DataError::Conflict(message)) if message.contains("VERIFYING")
    ));
    assert!(matches!(
        repo.execute_preemption(&challenger("n-verifying", "Bob", "Bob:1", 3800.), &|_| false).await,
        Err(DataError::Conflict(message)) if message.contains("VERIFYING")
    ));

    let locked: (String, String, bool, bool) = sqlx::query_as(
        "SELECT q.claimed_by, r.status, q.released, q.quota_until = 'Infinity'::float8
         FROM proof_quota q JOIN nodes n USING (node_id)
         JOIN lease_preemption_requests r USING (node_id)
         WHERE q.node_id='n-verifying' AND n.status='VERIFYING' AND q.job_id=n.verifying_job_id
           AND q.job_id='vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND n.lease_epoch=1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(locked, ("Ada:1".into(), "INVALIDATED".into(), false, true));

    teardown(dsn, schema, pool).await;
}

#[tokio::test]
async fn preemption_and_normal_claim_compete_for_one_member_or_instance_slot() {
    for same_instance in [false, true] {
        let Some((dsn, schema, pool, repo)) = setup("pm_preempt_capacity").await else {
            return;
        };
        seed(&pool, &["held", "open"]).await;
        if same_instance {
            sqlx::query(
                "INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Bob',1,'Bob:1')",
            )
            .execute(pool.pool())
            .await
            .unwrap();
        }
        repo.claim_node(&claim("held", "Ada", "Ada:1", 100.), &|_| false)
            .await
            .unwrap();
        repo.request_preemption(&request("held", "Bob", "Bob:1", 3700.), &|_| false)
            .await
            .unwrap();
        let contender = challenger("held", "Bob", "Bob:1", 3800.);
        let normal = challenger(
            "open",
            "Bob",
            if same_instance { "Bob:1" } else { "Bob:2" },
            3800.,
        );
        let (moved, claimed) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            tokio::join!(
                repo.execute_preemption(&contender, &|_| false),
                repo.claim_node(&normal, &|_| false)
            )
        })
        .await
        .expect("claim and preemption should serialize without deadlocking");
        assert_ne!(moved.is_ok(), claimed.is_ok(), "{moved:?} {claimed:?}");
        let error = moved.err().or_else(|| claimed.err()).unwrap();
        let expected = if same_instance {
            "INSTANCE_BUSY"
        } else {
            "LEASE_LIMIT_REACHED"
        };
        assert!(
            matches!(&error,DataError::Conflict(msg) if msg.starts_with(expected)),
            "{error:?}"
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM proof_quota WHERE claimed_by IN ('Bob:1','Bob:2') AND NOT released")
            .fetch_one(pool.pool()).await.unwrap();
        assert_eq!(count, 1);
        teardown(dsn, schema, pool).await;
    }
}
