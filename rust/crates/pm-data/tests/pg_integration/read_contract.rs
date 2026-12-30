mod pages;

use super::*;
use pages::{check_failure_pages, check_note_pages, check_summary_activity};

async fn node_detail_and_guidance(pool: &PgPoolHandle, repo: &PgRepositories) {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{DomainError, GuidanceBaseline, PlannerActor};
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE nodes SET verified_body='by trivial', verified_helpers='lemma h : True := by trivial', draft_checkpoint='private' WHERE node_id IN ('done','paused')")
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(repo.node_detail("wrong", "done").await.unwrap().is_none());
    let solved = repo.node_detail("t", "done").await.unwrap().unwrap();
    assert_eq!(solved.verified_body.as_deref(), Some("by trivial"));
    assert_eq!(
        solved.verified_helpers.as_deref(),
        Some("lemma h : True := by trivial")
    );
    let paused = repo.node_detail("t", "paused").await.unwrap().unwrap();
    assert!(paused.verified_body.is_none() && paused.verified_helpers.is_none());
    let base = GuidanceBaseline {
        version: paused.version,
        planner_guidance: paused.planner_guidance,
    };
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    repo.set_node_guidance(&actor, "paused", "first", Some(&base))
        .await
        .unwrap();
    assert!(matches!(
        repo.set_node_guidance(&actor, "paused", "stale", Some(&base))
            .await,
        Err(DomainError::Conflict(_))
    ));
    let latest = repo.node_detail("t", "paused").await.unwrap().unwrap();
    assert_eq!(latest.planner_guidance, "first");
    let old_version = GuidanceBaseline {
        version: latest.version - 1,
        planner_guidance: latest.planner_guidance,
    };
    assert!(matches!(
        repo.set_node_guidance(&actor, "paused", "", Some(&old_version))
            .await,
        Err(DomainError::Conflict(_))
    ));
}

async fn check_overview_fragment_bytes(pool: &PgPoolHandle, repo: &PgRepositories) {
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('capacity','Capacity','True','[]','lean')",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,
                           verified_body,verified_helpers,glue_proof,glue_helpers)
         VALUES ('capacity','cap-root',NULL,'DECOMPOSED','True','[]','old','old','∀','α'),
                ('capacity','cap-child','cap-root','VERIFIED','True','[]','λ','β','old','old'),
                ('capacity','cap-old','cap-root','PRUNED','True','[]','old','old','old','old')",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let sizes = |bundle: pm_domain::TaskOverviewBundle| {
        bundle
            .nodes
            .iter()
            .map(|n| n.assembly_fragment_bytes)
            .collect::<Vec<_>>()
    };
    let before = repo
        .get_task_overview_bundle("capacity", 100.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sizes(before), [5, 4, 0]);
    sqlx::query("UPDATE nodes SET version=version+1, status='OPEN' WHERE node_id='cap-child'")
        .execute(pool.pool())
        .await
        .unwrap();
    let after = repo
        .get_task_overview_bundle("capacity", 101.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sizes(after), [5, 0, 0]);
}

pub(super) async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pool.health_check().await.unwrap();
    let mut tx = pool.begin_read_only().await.unwrap();
    let settings = sqlx::query(
        "SELECT current_schema()::text AS schema_name, setting FROM pg_settings WHERE name=$1",
    )
    .bind("statement_timeout")
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        settings.get::<String, _>("schema_name"),
        config.schema.as_deref().unwrap()
    );
    assert_eq!(settings.get::<String, _>("setting"), "5000");
    tx.commit().await.unwrap();
    seed(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    common::check(&repo).await;
    node_detail_and_guidance(&pool, &repo).await;
    let open = repo.list_open_nodes("t", 100.).await.unwrap();
    assert_eq!(open[0].node_id, "expired");
    assert!(!open[0].has_checkpoint);
    for draft in [
        "by trivial",
        r#"{"note":"handoff","partial_code":"","helpers":""}"#,
    ] {
        sqlx::query("UPDATE nodes SET draft_checkpoint=$1 WHERE node_id='expired'")
            .bind(draft)
            .execute(pool.pool())
            .await
            .unwrap();
        let listed = repo.list_open_nodes("t", 100.).await.unwrap();
        let entry = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(entry["has_checkpoint"], true);
        assert!(entry.get("draft_checkpoint").is_none());
    }
    let tasks = repo.dispatch_tasks("lean").await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "t");
    let batch = repo
        .dispatch_read_batch(&["t".into()], 100., true, true)
        .await
        .unwrap();
    let nodes = &batch.nodes["t"];
    assert_eq!(nodes.len(), 5);
    assert_eq!(
        nodes
            .iter()
            .find(|n| n.node_id == "expired")
            .unwrap()
            .status,
        "OPEN"
    );
    assert_eq!(
        nodes.iter().find(|n| n.node_id == "live").unwrap().status,
        "LEASED"
    );
    assert!(batch.cache_families.is_empty());
    assert!(batch.holes.is_empty());
    check_note_pages(&pool, &repo).await;
    live_snapshot::consistent_across_write(&pool).await;

    // Legacy reads must still complete when projection-only tables are unavailable.
    let mut projection_lock = pool.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE negative_cache IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *projection_lock)
        .await
        .unwrap();
    let legacy = repo.cluster_live_snapshot(100., 10.).await.unwrap();
    projection_lock.rollback().await.unwrap();
    assert_eq!(legacy.tasks.len(), 1);
    assert_eq!(legacy.usage.proof_tokens, 1500);
    assert_eq!(legacy.contributions, Default::default());
    assert!(legacy.recent_notes.is_empty());
    assert!(legacy.task_nodes.is_empty());
    assert!(legacy.task_failures.is_empty());

    // NUMERIC preserves the scale of an imported whole value, even in SUM.
    sqlx::query(
        "UPDATE contribution_sessions
         SET reported_total_tokens = 340282366920938463463374607431768211455.00,
             reported_input_tokens = 8.00, reported_output_tokens = 0.000
         WHERE node_id = 'done'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let scaled = repo.live_projection(100., 10., true).await.unwrap();
    assert_eq!(scaled.usage.proof_tokens, u128::MAX);
    assert_eq!(scaled.usage.input_tokens, 8);
    assert_eq!(scaled.usage.output_tokens, 0);
    assert_eq!(
        scaled.recent_completions[0].reported_total_tokens,
        u128::MAX
    );
    assert_eq!(
        scaled.contributions.sessions[0].reported_total_tokens,
        u128::MAX
    );

    for invalid in [
        "0.01",
        "-1.00",
        "340282366920938463463374607431768211456.00",
    ] {
        sqlx::query(
            "UPDATE contribution_sessions SET reported_total_tokens = $1::text::numeric
             WHERE node_id = 'done'",
        )
        .bind(invalid)
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            repo.cluster_live_snapshot(100., 10.).await,
            Err(DataError::Decode(_))
        ));
    }

    let mut tx = pool.begin_read_only().await.unwrap();
    let stored: String = sqlx::query("SELECT status FROM nodes WHERE node_id=$1")
        .bind("expired")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("status");
    assert_eq!(stored, "LEASED");
    let e = sqlx::query("UPDATE nodes SET status='OPEN' WHERE node_id=$1")
        .bind("expired")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    tx.rollback().await.unwrap();

    let mut tx = pool.begin_read_only().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout = '10ms'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let e = sqlx::query("SELECT pg_sleep(0.2)")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
    assert!(matches!(DataError::from(e), DataError::Unavailable(_)));
    tx.rollback().await.unwrap();

    let mut tx = pool.begin_read_write().await.unwrap();
    let e = sqlx::query("INSERT INTO host_maintenance(singleton) VALUES ($1)")
        .bind(1)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("23505")
    );
    assert!(matches!(DataError::from(e), DataError::Conflict(_)));
    tx.rollback().await.unwrap();

    check_summary_activity(&pool, &repo).await;
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE tasks SET imports=$1 WHERE task_id=$2")
        .bind("bad json")
        .bind("t")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        repo.get_task("t").await,
        Err(DataError::Decode(_))
    ));
    check_failure_pages(&pool, &repo).await;
    check_overview_fragment_bytes(&pool, &repo).await;
    pool.close().await;

    // Opening the connection shares the 100 ms acquire budget, which a loaded host can exceed.
    // Connect lazily and retry until the only connection is held; only the next acquire must time out.
    let limited = PgPoolHandle::connect_lazy(&PgPoolConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(100),
        ..config
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let held = loop {
        match limited.pool().acquire().await {
            Ok(conn) => break conn,
            Err(sqlx::Error::PoolTimedOut) if Instant::now() < deadline => {}
            Err(e) => panic!("acquire the pool's only connection: {e}"),
        }
    };
    assert!(matches!(
        limited.begin_read_only().await,
        Err(DataError::PoolTimeout(_))
    ));
    drop(held);
    limited.close().await;
}
