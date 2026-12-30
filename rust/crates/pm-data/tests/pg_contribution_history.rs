//! PostgreSQL 16 dashboard history equivalence and scan budget.
use pm_data::{
    ClusterRepository, DataError, PgPoolConfig, PgPoolHandle, PgRepositories, TaskRepository,
};
use pm_domain::{ClusterLiveRaw, TaskListFilter};
use std::{env, future::Future, time::Instant};

#[path = "common/test_schema.rs"]
mod test_schema;

async fn run_case<F: Future<Output = ()> + Send + 'static>(case: fn(PgPoolHandle) -> F) {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(), Ok("1"));
        eprintln!("Skipping dashboard history test (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_history").await;
    // Commit the reads and flush their statistics on the same backend.
    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    let result = tokio::spawn(case(pool.clone())).await;
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
    result.unwrap();
}

async fn setup(pool: &PgPoolHandle) {
    for sql in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean')",
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,contributor)
         VALUES ('t','n','VERIFIED','True','[]','author:1')",
        "INSERT INTO member_presence(member_key,role,roles,harness,model_id,last_seen_at,last_action)
         VALUES ('m1','prover','[]','cli','model',90,'heartbeat')",
        "INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
         VALUES ('t','m1','prover','question','peer','example',1)",
    ] {
        sqlx::query(sql).execute(pool.pool()).await.unwrap();
    }
}

async fn check_views(repo: &PgRepositories, window: f64) -> ClusterLiveRaw {
    // The summary-only API still uses PostgreSQL SUM and ORDER BY ... LIMIT 10.
    let summary = repo.cluster_live_snapshot(100., window).await.unwrap();
    let public = repo
        .live_projection_with_details(100., window, false, false)
        .await
        .unwrap();
    let private = repo.live_projection(100., window, true).await.unwrap();
    let board = repo.leaderboard_projection(100., window).await.unwrap();
    let online = repo.online_projection(100., window).await.unwrap();
    for view in [&public, &private] {
        assert_eq!(view.usage, summary.usage);
        assert_eq!(view.totals, summary.totals);
        assert_eq!(view.recent_completions, summary.recent_completions);
        assert_eq!(view.contributions, board.contributions);
        assert_eq!(view.presence, online.presence);
    }
    assert_eq!(board.totals, summary.totals);
    assert_eq!(board.usage, Default::default());
    assert!(board.recent_completions.is_empty());
    assert!(public.recent_notes.is_empty());
    assert_eq!(private.recent_notes.len(), 1);
    assert_eq!(public.usage.notes_count, 1);
    assert_eq!(online.contributions, Default::default());
    public
}

#[tokio::test]
async fn contribution_history_includes_old_and_active_sessions_and_tracks_corrections() {
    run_case(check_corrections).await;
}

async fn check_corrections(pool: PgPoolHandle) {
    setup(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    let empty = check_views(&repo, 10.).await;
    assert!(empty.recent_completions.is_empty());
    assert_eq!(empty.usage.proof_tokens, 0);
    sqlx::query(
        "INSERT INTO contribution_sessions(session_id,task_id,node_id,agent_id,member_key,
           started_at,last_activity_at,ended_at,active_seconds,reported_input_tokens,
           reported_output_tokens,reported_total_tokens,outcome,saved_checkpoint)
         SELECT i,'t','n','m'||i||':1','m'||i,0,i,
           CASE WHEN i=15 THEN 99 WHEN i NOT IN (1,16) THEN 20 + i%3 END,i*0.5,i,2,i+2,
           CASE WHEN i=16 THEN 'ACTIVE' WHEN i=15 THEN 'FAILED_FALSE'
                WHEN i%2=0 THEN 'DECOMPOSED' ELSE 'VERIFIED' END,1
         FROM generate_series(16,1,-1) i",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let before = check_views(&repo, 10.).await;
    assert_eq!(before.presence.len(), 1);
    assert_eq!(before.usage.proof_tokens, 168);
    assert_eq!(before.totals.active_seconds_total, 68.);
    assert_eq!(before.contributions.sessions[0].member_key, "m1");
    // Exclude the undated verification (1) and newer failure (15). Ties at
    // each timestamp, including the tenth slot, go to the higher session ID.
    assert_eq!(
        before
            .recent_completions
            .iter()
            .map(|r| r.member_key.as_str())
            .collect::<Vec<_>>(),
        ["m14", "m11", "m8", "m5", "m2", "m13", "m10", "m7", "m4", "m12"]
    );

    // No new high-water ID. Revise an old contributor, reopen a completion,
    // finish the active session, delete a winner and advance the node version.
    for sql in [
        "UPDATE contribution_sessions SET member_key='corrected', ended_at=92, active_seconds=101,
            reported_input_tokens=18446744073709551616.00, reported_total_tokens=18446744073709551618.00
         WHERE session_id=3",
        "UPDATE contribution_sessions SET outcome='ACTIVE' WHERE session_id=1",
        "UPDATE contribution_sessions SET outcome='VERIFIED', ended_at=91 WHERE session_id=16",
        "DELETE FROM contribution_sessions WHERE session_id=14",
        "UPDATE nodes SET version=2, contributor='corrected:2' WHERE node_id='n'",
    ] {
        sqlx::query(sql).execute(pool.pool()).await.unwrap();
    }
    let after = check_views(&repo, 9.).await;
    assert!(after.presence.is_empty());
    assert_eq!(after.contributions.sessions.len(), 15);
    assert_eq!(after.contributions.nodes[0].version, 2);
    assert_eq!(after.contributions.sessions[2].node_version, 1);
    assert_eq!(after.contributions.sessions[2].member_key, "corrected");
    assert_eq!(after.recent_completions[0].member_key, "corrected");
    assert_eq!(after.recent_completions[1].member_key, "m16");
    assert_eq!(after.usage.proof_tokens, (1_u128 << 64) + 149);

    sqlx::query("UPDATE contribution_sessions SET reported_total_tokens=340282366920938463463374607431768211455 WHERE session_id=1")
        .execute(pool.pool()).await.unwrap();
    assert!(matches!(
        repo.live_projection(100., 10., false).await,
        Err(DataError::Decode(_))
    ));
}

async fn session_reads(pool: &PgPoolHandle) -> i64 {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT seq_tup_read + coalesce(idx_tup_fetch,0) FROM pg_stat_all_tables
         WHERE relid='contribution_sessions'::regclass",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn dashboard_scans_history_once_beyond_task_summaries_and_presence() {
    run_case(|pool| check_scan_budget(pool, false)).await;
}

#[tokio::test]
async fn dashboard_allows_stream_fallback_for_an_older_writer() {
    run_case(|pool| check_scan_budget(pool, true)).await;
}

async fn setup_large_history(pool: &PgPoolHandle) {
    setup(pool).await;
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,
           last_activity_at,ended_at,active_seconds,reported_total_tokens,outcome)
         SELECT 't','n','a','m'||(i%7),i,i+30,CASE WHEN i%1000<>999 THEN i+30 END,30,5000,
           CASE WHEN i%1000<84 THEN 'VERIFIED' WHEN i%1000=999 THEN 'ACTIVE' ELSE 'EXPIRED' END
         FROM generate_series(1,100000) i",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("ANALYZE contribution_sessions")
        .execute(pool.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn contribution_recent_completions_use_partial_index() {
    run_case(check_recent_completions_index).await;
}

async fn check_recent_completions_index(pool: PgPoolHandle) {
    setup_large_history(&pool).await;
    // The schema was migrated by run_case. Replay the embedded DDL directly
    // so the migration ledger cannot mask a missing IF NOT EXISTS.
    let bundle = pm_data::load_schema_bundle().unwrap();
    let migration = bundle
        .migrations
        .iter()
        .find(|m| m.version == 26122904)
        .unwrap();
    sqlx::raw_sql(&migration.sql)
        .execute(pool.pool())
        .await
        .unwrap();

    let query = include_str!("../src/repo/recent_completions.sql");
    let plan: serde_json::Value =
        sqlx::query_scalar(&format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {query}"))
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let limit = &plan[0]["Plan"];
    assert_eq!(limit["Node Type"], "Limit", "{plan}");
    let scan = &limit["Plans"][0];
    assert_eq!(scan["Index Name"], "contrib_recent_completions", "{plan}");
    assert_eq!(scan["Actual Rows"], 10, "{plan}");
}

async fn check_scan_budget(pool: PgPoolHandle, pin_xmin: bool) {
    use sqlx::Connection;
    let mut writer;
    let pin = if pin_xmin {
        writer = pool.dedicated_connection().await.unwrap();
        let mut tx = writer.begin().await.unwrap();
        sqlx::query("SELECT pg_current_xact_id()")
            .execute(&mut *tx)
            .await
            .unwrap();
        Some(tx)
    } else {
        None
    };
    setup_large_history(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    // Keep this diagnostic scan outside the measured tuple visits.
    let max_row_xmin: i64 =
        sqlx::query_scalar("SELECT max(xmin::text::bigint) FROM contribution_sessions")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    // Subtract the other two consumers on the same dataset and query plans.
    // Compare logical heap tuple visits, not elapsed time or disk reads.
    let start = session_reads(&pool).await;
    repo.task_summaries(100., &TaskListFilter::default())
        .await
        .unwrap();
    repo.online_projection(100., 10.).await.unwrap();
    let baseline = session_reads(&pool).await;
    let (snap_before, snap_before_xmin): (String, i64) = sqlx::query_as(
        "SELECT pg_current_snapshot()::text, pg_snapshot_xmin(pg_current_snapshot())::text::bigint",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    let timer = Instant::now();
    let view = repo
        .live_projection_with_details(100., 10., false, false)
        .await
        .unwrap();
    let elapsed = timer.elapsed();
    let total = session_reads(&pool).await - baseline;
    let task_and_online = baseline - start;
    eprintln!(
        "dashboard {:?}, session tuple visits {total} (baseline task+online {task_and_online})",
        elapsed
    );
    assert_eq!(view.contributions.sessions.len(), 100_000);
    assert_eq!(view.usage.proof_tokens, 500_000_000);
    assert_eq!(view.totals.active_seconds_total, 3_000_000.);
    assert_eq!(view.recent_completions.len(), 10);
    // `live_projection_with_details` uses `summaries_for_live` (0 session reads)
    // plus one single scan of `contribution_sessions` for history.
    assert_eq!(total, 100_000);

    // Release the old XID to guarantee a snapshot change after the cold load.
    if let Some(tx) = pin {
        assert!(snap_before_xmin <= max_row_xmin);
        tx.rollback().await.unwrap();
    }
    // Compare snapshots across the cold load and warm lookup.
    let before_warm = session_reads(&pool).await;
    let warm_timer = Instant::now();
    let warm = repo
        .live_projection_compact(100., 10., false, false)
        .await
        .unwrap();
    let warm_elapsed = warm_timer.elapsed();
    let warm_reads = session_reads(&pool).await - before_warm;
    let snap_after: String = sqlx::query_scalar("SELECT pg_current_snapshot()::text")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    eprintln!("warm compact hit {warm_elapsed:?}, session tuple visits {warm_reads}");
    if pin_xmin {
        assert_ne!(snap_before, snap_after);
    }
    if snap_before == snap_after {
        assert_eq!(warm_reads, 0, "warm unchanged compact hit must read 0 rows");
    } else if snap_before_xmin > max_row_xmin {
        assert!(
            warm_reads <= 100_000,
            "warm compact delta must scan at most once (got {warm_reads})"
        );
    } else {
        // An older writer can pin xmin across schemas. DELTA_SCAN can then
        // exceed MAX_DELTA_ROWS and stream history plus 10 recent completions.
        assert!(
            warm_reads <= 200_010,
            "warm stream fallback read {warm_reads} rows"
        );
    }
    assert_eq!(warm.usage, view.usage);
    assert_eq!(warm.totals, view.totals);
    assert_eq!(warm.recent_completions, view.recent_completions);
    assert!(warm.contributions.sessions.is_empty());
    assert!(warm.contributions.session_rollup.is_some());

    // Update 3 historical rows: compact delta path must reflect the exact new
    // active_seconds and tokens while staying on the incremental path.
    sqlx::query(
        "UPDATE contribution_sessions
         SET active_seconds = active_seconds + 10, reported_total_tokens = reported_total_tokens + 100
         WHERE session_id IN (1, 50000, 100000)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let delta_timer = Instant::now();
    let after_delta = repo
        .live_projection_compact(100., 10., false, false)
        .await
        .unwrap();
    eprintln!("3-row delta compact refresh {:?}", delta_timer.elapsed());
    assert_eq!(after_delta.usage.proof_tokens, 500_000_300);
    assert_eq!(after_delta.totals.active_seconds_total, 3_000_030.);
}
