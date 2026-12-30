#[tokio::test]
async fn preflight_recovers_terminal_dag_and_fences_stale_results() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("merge_{}", hex::encode(nonce));
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,merge_version)
         VALUES ('L-test','Conjectures.Erdos.Test','True','[]','lean',1)",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,glue_proof,verified_body) VALUES
         ('L-test','root',NULL,'DECOMPOSED','True','[]','by exact branch',NULL),
         ('L-test','branch','root','DECOMPOSED','True','[]','by exact shared',NULL),
         ('L-test','shared','root','VERIFIED','True','[]',NULL,'by trivial'),
         ('L-test','old','root','PRUNED','False','[]',NULL,NULL)",
        "INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('L-test','branch','shared')",
    ] {sqlx::query(statement).execute(pool.pool()).await.unwrap();}
    let mut stale = repo.next_merge_task("").await.unwrap().unwrap();
    stale.merge_version += 1;
    assert!(!repo.finish_merge(&stale, Err("stale")).await.unwrap());
    let verifier = Arc::new(Verifier::default());
    let bridge = || ExternalVerifierBridge::new(repo.clone(), verifier.clone());
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert!(task_merge_state(&pool, "L-test").await.1.is_none());
    let payload = verifier.0.lock().unwrap().clone().unwrap();
    assert_eq!(
        payload.signatures,
        ["theorem Conjectures.Erdos.Test : (True)"]
    );
    assert_eq!(payload.source.matches("theorem goal").count(), 3);
    assert!(!payload.source.contains("False"));
    if let Ok(lean) = std::env::var("PROOFMESH_TEST_LEAN") {
        use std::io::Write;
        let mut child = std::process::Command::new(lean)
            .arg("--stdin")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.source.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    let current = repo.next_merge_task("").await.unwrap().unwrap();
    // Persisted `task_merge_retries` enforces `PENDING_POLL_MIN_INTERVAL` across
    // fresh bridge instances (restarts / sibling replicas) before allowing retry.
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    bridge().reconcile_merge(&mut String::new()).await.unwrap();
    assert!(!repo.finish_merge(&current, Err("late")).await.unwrap());
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert_eq!(source.as_ref(), Some(&payload.source));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn next_merge_task_skips_nodeless_or_all_pruned_tasks_without_failing() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let verifier = Arc::new(Verifier::default());
    ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 0);
    let status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id='L-test'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(status, "ACTIVE");
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn revoked_node_fences_even_identical_source() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let stale = repo.next_merge_task("").await.unwrap().unwrap();
    sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(!repo
        .finish_merge(&stale, Ok(("old", "expired")))
        .await
        .unwrap());
    assert!(!repo
        .finish_merge(&stale, Err("old rejection"))
        .await
        .unwrap());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    // A concurrent promotion can preserve the graph and merge version.
    let current = repo.next_merge_task("").await.unwrap().unwrap();
    sqlx::query("UPDATE tasks SET merge_mode='multi_file' WHERE task_id='L-test'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(!repo
        .finish_merge(&current, Ok(("old", "expired")))
        .await
        .unwrap());
    assert!(!repo.finish_merge(&current, Err("late")).await.unwrap());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "ACTIVE");
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn preflight_recovers_historical_merged_task_into_preflight_passed() {
    let Some((admin, pool, schema)) = merge_fixture().await else {
        return;
    };
    sqlx::query(
        "UPDATE tasks SET status='MERGED', merged_source='-- old unverified merge' WHERE task_id='L-test'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    assert_eq!(task_merge_state(&pool, "L-test").await.0, "MERGED");
    let task = repo
        .next_merge_task("")
        .await
        .unwrap()
        .expect("historical MERGED task must be queued for trusted preflight");
    // Historical candidates must pass the same frozen-graph check as active tasks.
    let mut stale = task.clone();
    stale.nodes[0].lease_epoch += 1;
    assert!(!repo.finish_merge(&stale, Err("stale graph")).await.unwrap());
    let expected = pm_service::verifier::assembly::assemble_task(&task).unwrap();
    let verifier = Arc::new(Verifier(
        Mutex::new(None),
        vec![completed(None, true)],
        AtomicUsize::new(0),
    ));
    ExternalVerifierBridge::new(repo.clone(), verifier.clone())
        .reconcile_merge(&mut String::new())
        .await
        .unwrap();
    assert_eq!(verifier.2.load(Ordering::SeqCst), 1);
    assert!(repo.next_merge_task("").await.unwrap().is_none());
    let (status, source) = task_merge_state(&pool, "L-test").await;
    assert_eq!(status, "PREFLIGHT_PASSED");
    assert_eq!(source.as_deref(), Some(expected.source.as_str()));
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
