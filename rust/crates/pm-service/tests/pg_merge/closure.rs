// Run alone against the disposable two-lane fixture in tests/closure_e2e.py.
#[tokio::test]
#[cfg(closure_e2e)]
async fn live_closure_precedes_independent_full() {
    let (admin, pool, schema) = merge_fixture().await.unwrap();
    let repo = PgRepositories::new(pool.clone());
    let env = |name: &str| std::env::var(format!("PM_TEST_L1_{name}")).unwrap();
    let api = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: env("URL"),
            submit_token: env("SUBMIT_TOKEN"),
            receipt_key: env("RECEIPT_KEY"),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: Default::default(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(api));
    // A task whose frozen theorem is itself the only verified leaf exercises
    // the one-module closure path independently of decomposition/glue.
    sqlx::raw_sql(r#"
        UPDATE tasks SET module_name='SingleLeaf',frozen_statement='theorem singleLeaf (n : Nat) : n + 0 = n',
            imports='["Init"]',allowed_imports='["Init"]' WHERE task_id='L-test';
        UPDATE nodes SET statement='theorem singleLeaf (n : Nat) : n + 0 = n',status='VERIFIED',
            verified_body='by simp',glue_proof=NULL WHERE node_id='root';
        INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
            SELECT node_id,lease_epoch,'L1','lean',1,1,0,'','single leaf L1 evidence',1 FROM nodes WHERE task_id='L-test';
    "#).execute(pool.pool()).await.unwrap();
    wait_for_preflight(&bridge, &pool, "L-test").await;

    // The diamond shares one prerequisite between two branches. The closure
    // should contain four modules and still be followed by one independent FULL.
    sqlx::raw_sql(r#"
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,allowed_imports,backend,merge_version)
            VALUES ('D-test','Diamond','theorem diamond (n : Nat) : n = n','["Init"]','["Init"]','lean',1);
        INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body,depends_on) VALUES
            ('D-test','diamond-root',NULL,'DECOMPOSED','theorem diamond (n : Nat) : n = n','[]','by exact @lhs',NULL,'[]'),
            ('D-test','lhs','diamond-root','DECOMPOSED','theorem lhsGoal (n : Nat) : n = n','[]','by exact @base',NULL,'[]'),
            ('D-test','rhs','diamond-root','DECOMPOSED','theorem rhsGoal (n : Nat) : n = n','[]','by exact @base',NULL,'[]'),
            ('D-test','base','lhs','VERIFIED','theorem baseGoal (n : Nat) : n = n','[]',NULL,'by rfl','[]');
        INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('D-test','rhs','base');
        INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked)
            SELECT node_id,lease_epoch,CASE WHEN status='DECOMPOSED' THEN 'GLUE' ELSE 'L1' END,'lean',1,1,0,'','diamond fixture evidence',1 FROM nodes WHERE task_id='D-test';
    "#).execute(pool.pool()).await.unwrap();
    wait_for_preflight(&bridge, &pool, "D-test").await;

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[cfg(closure_e2e)]
async fn wait_for_preflight(
    bridge: &ExternalVerifierBridge<PgRepositories>,
    pool: &PgPoolHandle,
    task_id: &str,
) {
    let mut cursor = String::new();
    for _ in 0..100 {
        bridge.reconcile_merge(&mut cursor).await.unwrap();
        let (status, source) = task_merge_state(pool, task_id).await;
        if status != "ACTIVE" {
            assert_eq!(status, "PREFLIGHT_PASSED", "task {task_id}");
            assert!(
                source.is_some(),
                "task {task_id} should store the FULL-checked source"
            );
            let facts: Vec<String> = sqlx::query_scalar(
                "SELECT v.verifiable_fact FROM verifications v JOIN nodes n ON n.node_id=v.node_id
                 WHERE n.task_id=$1 AND v.tier='FULL'",
            )
            .bind(task_id)
            .fetch_all(pool.pool())
            .await
            .unwrap();
            assert_eq!(facts.len(), 1, "expected one FULL record for {task_id}");
            let fact = &facts[0];
            assert!(fact.starts_with("Trusted full-file Lean preflight merge-"));
            assert!(fact.contains("internal closure closure-"));
            assert!(fact.contains("artifacts=\"sha256:"));
            assert!(fact.contains(" receipt="));
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("task {task_id} did not complete closure and FULL verification");
}

#[tokio::test]
async fn closure_requires_current_counted_evidence_and_fences_replacement() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let insert = "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked,counts_toward_job_outcome)
        SELECT node_id,lease_epoch+$1,$2,'lean',1,1,0,'','synthetic',1,$3 FROM nodes WHERE node_id='root' RETURNING run_id";
    for (delta, tier, counted) in [
        (1, "L1", 1),
        (0, "DRAFT", 1),
        (0, "FULL", 1),
        (0, "GLUE", 1),
        (0, "L1", 0),
    ] {
        sqlx::query(insert)
            .bind(delta)
            .bind(tier)
            .bind(counted)
            .execute(pool.pool())
            .await
            .unwrap();
    }
    let missing = repo.next_merge_task("").await.unwrap().unwrap();
    assert_eq!(missing.nodes[0].verification_run, None);
    assert!(pm_service::verifier::assembly::assemble_closure(
        &missing, "lean436", "manifest", "revision"
    )
    .is_err());
    let mut previous = missing;
    for _ in 0..2 {
        let run: i64 = sqlx::query_scalar(insert)
            .bind(0)
            .bind("L1")
            .bind(1)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        let current = repo.next_merge_task("").await.unwrap().unwrap();
        assert_eq!(current.nodes[0].verification_run, Some(run));
        assert!(!repo
            .finish_merge(&previous, Ok(("old", "expired")))
            .await
            .unwrap());
        assert!(!repo.finish_merge(&previous, Err("expired")).await.unwrap());
        previous = current;
    }
    // Fail after the task update and retry deletion, then replay the same
    // frozen result. Neither side effect may survive the failed FULL insert.
    repo.prepare_merge_retry("L-test", "frozen", 1.0)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE verifications ADD CONSTRAINT block_full CHECK (tier <> 'FULL') NOT VALID",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let failure = repo
        .finish_merge(&previous, Ok(("current", "synthetic")))
        .await
        .unwrap_err();
    assert!(matches!(failure, pm_data::DataError::Query(_)));
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    let retry: String =
        sqlx::query_scalar("SELECT generation FROM task_merge_retries WHERE task_id='L-test'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(retry, "frozen");
    sqlx::query("ALTER TABLE verifications DROP CONSTRAINT block_full")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo
        .finish_merge(&previous, Ok(("current", "synthetic")))
        .await
        .unwrap());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
