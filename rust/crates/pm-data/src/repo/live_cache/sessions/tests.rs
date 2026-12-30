use super::*;
use crate::PgPoolConfig;
use sqlx::Connection;

pub(super) fn scope(
    source: &str,
    filenode: i64,
    xmin: i64,
    xmax: i64,
    xip: &[i64],
) -> SessionScope {
    let mut sorted = xip.to_vec();
    sorted.sort_unstable();
    let xip_text = sorted
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    SessionScope {
        source: source.into(),
        filenode,
        snapshot_text: format!("{xmin}:{xmax}:{xip_text}"),
        xmin,
        xmax,
        xip: sorted,
    }
}

#[test]
fn session_scope_delta_monotonicity_and_wraparound_guards() {
    let base = scope("db/1/f/10/100", 100, 50, 60, &[50, 55]);
    // Equal or strictly advancing snapshot is delta-compatible.
    assert!(base.can_delta_to(&base));
    assert!(base.can_delta_to(&scope("db/1/f/10/100", 100, 50, 65, &[50, 62])));
    assert!(base.can_delta_to(&scope("db/1/f/10/100", 100, 55, 65, &[55])));
    assert!(base.can_delta_to(&scope("db/1/f/10/100", 100, 65, 65, &[])));

    // Backward xmin or xmax must be rejected.
    assert!(!base.can_delta_to(&scope("db/1/f/10/100", 100, 49, 60, &[49, 50, 55])));
    assert!(!base.can_delta_to(&scope("db/1/f/10/100", 100, 50, 59, &[50, 55])));

    // In-progress XID below old.xmax that was already committed in `base` means
    // `next` is NOT a superset of `base` -> rejected.
    assert!(!base.can_delta_to(&scope("db/1/f/10/100", 100, 50, 60, &[50, 54, 55])));

    // Relation / filenode mismatch -> rejected.
    assert!(!base.can_delta_to(&scope("db/1/f/10/101", 101, 60, 65, &[])));
    assert!(!base.can_delta_to(&scope("other/1/f/10/100", 100, 60, 65, &[])));

    // Wraparound across 2^32 is allowed when bounded well under 2^30.
    let epoch = 1_i64 << 32;
    let pre_wrap = scope("db", 100, epoch - 10, epoch - 2, &[epoch - 10]);
    let post_wrap = scope("db", 100, epoch + 5, epoch + 12, &[]);
    assert!(pre_wrap.can_delta_to(&post_wrap));

    // Distance >= MAX_DELTA_XID_AGE must fall back to full scan.
    assert!(!base.can_delta_to(&scope(
        "db/1/f/10/100",
        100,
        50,
        50 + MAX_DELTA_XID_AGE,
        &[]
    )));

    // Special 32-bit XIDs (< 3) must fall back to full scan.
    assert!(!scope("db", 100, 2, 10, &[]).can_delta_to(&scope("db", 100, 10, 11, &[])));
    assert!(
        !scope("db", 100, epoch + 2, epoch + 10, &[]).can_delta_to(&scope(
            "db",
            100,
            epoch + 10,
            epoch + 11,
            &[]
        ))
    );
}

async fn read_sessions_pair(
    cache: &SessionsCache,
    pool: &PgPoolHandle,
    dashboard: bool,
) -> (SessionsLoaded, SessionsLoaded) {
    let mut tx = pool.begin_read_only().await.unwrap();
    let compact = cache.load(&mut tx, dashboard, false).await.unwrap();
    let raw = cache.load(&mut tx, dashboard, true).await.unwrap();
    tx.commit().await.unwrap();
    (compact, raw)
}

async fn assert_matches_cold(cache: &SessionsCache, pool: &PgPoolHandle) {
    let cold = SessionsCache::default();
    for dashboard in [true, false] {
        let (cached_compact, cached_raw) = read_sessions_pair(cache, pool, dashboard).await;
        let (fresh_compact, fresh_raw) = read_sessions_pair(&cold, pool, dashboard).await;
        assert_eq!(cached_raw.sessions, fresh_raw.sessions);
        assert_eq!(cached_compact.session_rollup, fresh_compact.session_rollup);
        assert_eq!(cached_compact.usage, fresh_compact.usage);
        assert_eq!(cached_raw.usage, fresh_raw.usage);
        assert_eq!(
            cached_compact.active_seconds.to_bits(),
            fresh_compact.active_seconds.to_bits()
        );
        assert_eq!(cached_compact.recent.len(), fresh_compact.recent.len());
        for (a, b) in cached_compact
            .recent
            .iter()
            .zip(fresh_compact.recent.iter())
        {
            assert_eq!(a.node_id, b.node_id);
            assert_eq!(a.task_id, b.task_id);
            assert_eq!(a.member_key, b.member_key);
            assert_eq!(a.model_id, b.model_id);
            assert_eq!(a.harness, b.harness);
            assert_eq!(a.outcome, b.outcome);
            assert_eq!(a.ended_at.map(f64::to_bits), b.ended_at.map(f64::to_bits));
            assert_eq!(a.active_seconds.to_bits(), b.active_seconds.to_bits());
            assert_eq!(a.reported_total_tokens, b.reported_total_tokens);
        }
    }
}

async fn create_isolated_pool(dsn: &str, prefix: &str) -> (String, PgPoolHandle) {
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("{prefix}_{suffix}");
    crate::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect_isolated(&PgPoolConfig {
        max_connections: 10,
        ..PgPoolConfig::new(dsn).with_schema(&schema)
    })
    .await
    .unwrap();
    crate::apply_schema_migrations(&pool, &crate::load_schema_bundle().unwrap(), 1_700_000_000.)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('t','Demo','True','[]','lean')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports,contributor,version)
         VALUES ('t','n1','VERIFIED','True','[]','author:1',2),
                ('t','n2','DECOMPOSED','True','[]','author:2',1)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    (schema, pool)
}

async fn drop_schema(dsn: &str, schema: &str) {
    let mut conn = PgConnection::connect(dsn).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
}

#[tokio::test]
async fn pg_sessions_cache_exact_equivalence_across_mutations_rollbacks_and_repeatable_read() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let (schema, pool) = create_isolated_pool(&dsn, "pm_sess_cache").await;
    let res = tokio::spawn(run_mutation_equivalence(pool.clone())).await;
    pool.close().await;
    drop_schema(&dsn, &schema).await;
    res.unwrap();
}

async fn run_mutation_equivalence(pool: PgPoolHandle) {
    sqlx::query(
        "INSERT INTO contribution_sessions(session_id,task_id,node_id,node_version,agent_id,member_key,
           model_id,harness,started_at,last_activity_at,ended_at,active_seconds,verify_calls,
           compile_ms,saved_checkpoint,reported_input_tokens,reported_output_tokens,
           reported_total_tokens,outcome)
         SELECT i,'t',CASE WHEN i%2=0 THEN 'n1' ELSE 'n2' END,1,'m'||(i%5)||':1','m'||(i%5),
           'model-'||(i%3),'codex',0,i,
           CASE WHEN i NOT IN (1,20) THEN 50.0 + (i%4) END,
           i * 1.25, i % 4, i * 100, CASE WHEN i%3=0 THEN 1 ELSE 0 END,
           i * 10, i * 5, i * 15,
           CASE WHEN i=20 THEN 'ACTIVE' WHEN i=19 THEN 'FAILED_FALSE'
                WHEN i%2=0 THEN 'DECOMPOSED' ELSE 'VERIFIED' END
         FROM generate_series(1,20) i",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let cache = SessionsCache::default();

    // 1. Cold read -> 1 full scan; re-reads inside the same snapshot hit exact_hits.
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(cache.stats.full_scans.load(Ordering::Relaxed), 1);
    assert!(cache.stats.exact_hits.load(Ordering::Relaxed) >= 2);

    // 2. Unrelated write advances cluster XID without modifying contribution_sessions:
    //    delta scan runs with 0 extra full scans. When no older concurrent write
    //    transaction holds pg_snapshot_xmin behind the initial insert XID, the
    //    delta scan also observes 0 changed rows and 0 patches.
    let (snap_xmin, max_row_xmin): (i64, i64) = sqlx::query_as(
        "SELECT pg_snapshot_xmin(pg_current_snapshot())::text::bigint,
                coalesce(max(xmin::text::bigint), 0)
         FROM contribution_sessions",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    let delta_before = cache.stats.delta_scans.load(Ordering::Relaxed);
    let patches_before_unrelated = cache.stats.delta_patches.load(Ordering::Relaxed);
    sqlx::query("UPDATE tasks SET priority = 99 WHERE task_id = 't'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(cache.stats.full_scans.load(Ordering::Relaxed), 1);
    assert!(cache.stats.delta_scans.load(Ordering::Relaxed) > delta_before);
    if snap_xmin > max_row_xmin {
        let patches = cache.stats.delta_patches.load(Ordering::Relaxed);
        assert_eq!(patches, patches_before_unrelated);
    }

    // 3. Open an older REPEATABLE READ transaction BEFORE mutations to test
    //    snapshot isolation when the cache later advances past it.
    let mut old_tx = pool.begin_read_only().await.unwrap();
    let _: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(&mut *old_tx)
        .await
        .unwrap();
    let pre_mutation_raw = read_sessions_pair(&SessionsCache::default(), &pool, true)
        .await
        .1
        .sessions;

    // 4. Historical updates, reopenings, completions, checkpoint flips, wide u128
    //    tokens, NaN/Inf ended_at, and a new insert -> delta patch (no full scan!).
    let patches_before = cache.stats.delta_patches.load(Ordering::Relaxed);
    for sql in [
        "UPDATE contribution_sessions
         SET member_key='corrected', model_id='model-new', harness='claude',
             active_seconds=777.5, ended_at=999.0, saved_checkpoint=1,
             reported_input_tokens=18446744073709551616.00,
             reported_total_tokens=18446744073709551620.00
         WHERE session_id=3",
        "UPDATE contribution_sessions SET outcome='ACTIVE', ended_at=NULL WHERE session_id=1",
        "UPDATE contribution_sessions SET outcome='VERIFIED', ended_at='NaN'::double precision WHERE session_id=20",
        "UPDATE contribution_sessions SET outcome='FAILED_FALSE' WHERE session_id=5",
        "INSERT INTO contribution_sessions(session_id,task_id,node_id,node_version,agent_id,
           member_key,model_id,harness,started_at,last_activity_at,ended_at,active_seconds,
           reported_input_tokens,reported_output_tokens,reported_total_tokens,outcome)
         VALUES (21,'t','n1',2,'new:1','new_member','model-0','codex',10,20,1000.0,12.5,1,2,3,'VERIFIED')",
    ] {
        sqlx::query(sql).execute(pool.pool()).await.unwrap();
    }
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(
        cache.stats.full_scans.load(Ordering::Relaxed),
        1,
        "updates + inserts must use incremental delta patch without full scan"
    );
    assert!(
        cache.stats.delta_patches.load(Ordering::Relaxed) > patches_before,
        "updates + inserts must apply at least one incremental delta patch"
    );

    // 5. The older REPEATABLE READ transaction must still observe its exact
    //    pre-mutation state AND must NOT roll back the newer cached snapshot.
    let old_view = cache.load(&mut old_tx, true, true).await.unwrap();
    old_tx.commit().await.unwrap();
    assert_eq!(old_view.sessions, pre_mutation_raw);
    assert_matches_cold(&cache, &pool).await;

    // 6. Rolled-back transaction must leave cached state untouched and exact.
    let mut rolled_back = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE contribution_sessions SET member_key='ghost' WHERE session_id=2")
        .execute(&mut *rolled_back)
        .await
        .unwrap();
    sqlx::query("DELETE FROM contribution_sessions WHERE session_id=4")
        .execute(&mut *rolled_back)
        .await
        .unwrap();
    rolled_back.rollback().await.unwrap();
    assert_matches_cold(&cache, &pool).await;

    // 7. Delete + insert in the same window (total row count unchanged!):
    //    must STILL detect deletion via `old_len + new_ids - total_rows > 0`
    //    and reload cleanly.
    let full_before_del = cache.stats.full_scans.load(Ordering::Relaxed);
    sqlx::query("DELETE FROM contribution_sessions WHERE session_id=14")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(session_id,task_id,node_id,node_version,agent_id,
           member_key,model_id,harness,started_at,last_activity_at,ended_at,active_seconds,outcome)
         VALUES (22,'t','n2',1,'m22:1','m22','model-1','codex',10,20,1005.0,5.0,'VERIFIED')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(
        cache.stats.full_scans.load(Ordering::Relaxed),
        full_before_del + 1,
        "delete+insert with identical row count must trigger full reload"
    );

    // 8. Pure deletion without insert must also reload cleanly.
    let full_before_del2 = cache.stats.full_scans.load(Ordering::Relaxed);
    sqlx::query("DELETE FROM contribution_sessions WHERE session_id=10")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(
        cache.stats.full_scans.load(Ordering::Relaxed),
        full_before_del2 + 1
    );
}

#[tokio::test]
async fn pg_sessions_cache_singleflight_coalesces_concurrent_readers() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let (schema, pool) = create_isolated_pool(&dsn, "pm_sess_sf").await;
    let res = tokio::spawn(run_singleflight_test(pool.clone())).await;
    pool.close().await;
    drop_schema(&dsn, &schema).await;
    res.unwrap();
}

async fn run_singleflight_test(pool: PgPoolHandle) {
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,
           last_activity_at,ended_at,active_seconds,reported_total_tokens,outcome)
         SELECT 't','n1','m'||(i%5)||':1','m'||(i%5),i,i+10,i+10,10.0,100,'VERIFIED'
         FROM generate_series(1,1000) i",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let cache = Arc::new(SessionsCache::default());

    // Export one deterministic REPEATABLE READ snapshot across all 8 concurrent
    // readers so parallel test transactions in other schemas cannot drift their
    // snapshots between connections.
    let mut exporter = pool.begin_read_only().await.unwrap();
    let snap_id: String = sqlx::query_scalar("SELECT pg_export_snapshot()")
        .fetch_one(&mut *exporter)
        .await
        .unwrap();

    // Cold burst: 8 concurrent readers enter SessionsCache::load simultaneously
    // on the same snapshot -> exactly 1 full scan + 7 exact hits!
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let cache = Arc::clone(&cache);
        let pool = pool.clone();
        let barrier = Arc::clone(&barrier);
        let snap_id = snap_id.clone();
        handles.push(tokio::spawn(async move {
            let mut tx = pool.begin_read_only().await.unwrap();
            sqlx::query(&format!("SET TRANSACTION SNAPSHOT '{snap_id}'"))
                .execute(&mut *tx)
                .await
                .unwrap();
            barrier.wait().await;
            let loaded = cache.load(&mut tx, i % 2 == 0, false).await.unwrap();
            tx.commit().await.unwrap();
            loaded
        }));
    }
    let mut results = Vec::new();
    for h in handles {
        results.push(h.await.unwrap());
    }
    exporter.commit().await.unwrap();
    assert_eq!(
        cache.stats.full_scans.load(Ordering::Relaxed),
        1,
        "8 concurrent cold readers must coalesce to 1 full scan"
    );
    assert_eq!(cache.stats.exact_hits.load(Ordering::Relaxed), 7);
    for loaded in &results {
        assert_eq!(loaded.active_seconds, 10_000.0);
        assert_eq!(loaded.session_rollup, results[0].session_rollup);
    }

    // Update 2 rows, then fire another 8 concurrent readers -> 1 delta scan, 0 full scans!
    sqlx::query(
        "UPDATE contribution_sessions SET active_seconds = active_seconds + 50.0
         WHERE session_id IN (1, 500)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut exporter2 = pool.begin_read_only().await.unwrap();
    let snap_id2: String = sqlx::query_scalar("SELECT pg_export_snapshot()")
        .fetch_one(&mut *exporter2)
        .await
        .unwrap();
    let barrier2 = Arc::new(tokio::sync::Barrier::new(8));
    let mut handles2 = Vec::new();
    for i in 0..8 {
        let cache = Arc::clone(&cache);
        let pool = pool.clone();
        let barrier = Arc::clone(&barrier2);
        let snap_id2 = snap_id2.clone();
        handles2.push(tokio::spawn(async move {
            let mut tx = pool.begin_read_only().await.unwrap();
            sqlx::query(&format!("SET TRANSACTION SNAPSHOT '{snap_id2}'"))
                .execute(&mut *tx)
                .await
                .unwrap();
            barrier.wait().await;
            let loaded = cache.load(&mut tx, i % 2 == 0, false).await.unwrap();
            tx.commit().await.unwrap();
            loaded
        }));
    }
    for h in handles2 {
        let loaded = h.await.unwrap();
        assert_eq!(loaded.active_seconds, 10_100.0);
    }
    exporter2.commit().await.unwrap();
    assert_eq!(cache.stats.full_scans.load(Ordering::Relaxed), 1);
    assert_eq!(cache.stats.delta_scans.load(Ordering::Relaxed), 1);
    assert_eq!(cache.stats.delta_patches.load(Ordering::Relaxed), 1);
    assert_eq!(cache.stats.exact_hits.load(Ordering::Relaxed), 14);
}

#[test]
fn delta_plan_never_patches_a_truncated_id_list_or_exceeds_capacity() {
    let store = SessionsStore::new(scope("db", 1, 5, 6, &[]));
    let ids: Vec<_> = (1..=4096).collect();
    assert_eq!(store.plan(5000, 4096, ids.clone()), Refresh::Patch(ids));
    assert_eq!(
        store.plan(5000, 4097, (1..=4097).collect()),
        Refresh::Stream
    );
    assert_eq!(
        store.plan(5000, 4999, (1..=4097).collect()),
        Refresh::Stream
    );
    assert_eq!(store.plan(1, 2, vec![1, 2]), Refresh::Stream);
}

#[tokio::test]
async fn pg_session_ceiling_preserves_exact_rollups_and_bounds_bulk_deltas() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let (schema, pool) = create_isolated_pool(&dsn, "pm_sess_limit").await;
    let res = tokio::spawn(run_ceiling_test(pool.clone())).await;
    pool.close().await;
    drop_schema(&dsn, &schema).await;
    res.unwrap();
}

async fn run_ceiling_test(pool: PgPoolHandle) {
    // Reverse insertion order, duplicate refs, non-associative float sums,
    // wide tokens, equal completion times, NULLs and non-completions.
    let insert = "INSERT INTO contribution_sessions(session_id,task_id,node_id,agent_id,
        member_key,model_id,harness,started_at,last_activity_at,ended_at,active_seconds,
        verify_calls,compile_ms,saved_checkpoint,reported_input_tokens,
        reported_output_tokens,reported_total_tokens,outcome)
        SELECT i,'t','n1','a','m'||(i%2),'model'||(i%3),'cli',0,i,
            CASE WHEN i>1 THEN i%4 END, CASE WHEN i=1 THEN 1e16 ELSE 0.1 END,
            i, i*10, (i%2), i, 18446744073709551616, 18446744073709551616+i,
            CASE WHEN i%7=0 THEN 'FAILED_FALSE' WHEN i%3=0 THEN 'DECOMPOSED'
                 ELSE 'VERIFIED' END
        FROM generate_series($1::int,$2::int,-1) i";
    sqlx::query(insert)
        .bind(20)
        .bind(1)
        .execute(pool.pool())
        .await
        .unwrap();
    let cache = SessionsCache {
        row_limit: Some(21),
        ..Default::default()
    };
    assert_matches_cold(&cache, &pool).await;
    sqlx::query("UPDATE contribution_sessions SET member_key='corrected', ended_at='NaN' WHERE session_id=4")
        .execute(pool.pool()).await.unwrap();
    sqlx::query(insert)
        .bind(21)
        .bind(21)
        .execute(pool.pool())
        .await
        .unwrap();
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(cache.refresh.lock().await.as_ref().unwrap().rows.len(), 21);
    assert!(cache.stats.delta_patches.load(Ordering::Relaxed) > 0);
    assert_eq!(cache.stats.grouped_scans.load(Ordering::Relaxed), 0);

    sqlx::query(insert)
        .bind(22)
        .bind(22)
        .execute(pool.pool())
        .await
        .unwrap();
    // Cross the cap with a one-row delta and with a cold compact read.
    let cold = SessionsCache {
        row_limit: Some(21),
        ..Default::default()
    };
    for bounded in [&cache, &cold] {
        let mut tx = pool.begin_read_only().await.unwrap();
        let board = bounded.load(&mut tx, false, false).await.unwrap();
        let live = bounded.load(&mut tx, true, false).await.unwrap();
        tx.commit().await.unwrap();
        assert!(live.sessions.is_empty());
        assert!(board.recent.is_empty());
        assert_eq!(live.recent.len(), 10);
        assert!(live.recent[0].ended_at.unwrap().is_nan());
        assert!(Arc::ptr_eq(
            board.session_rollup.as_ref().unwrap(),
            live.session_rollup.as_ref().unwrap()
        ));
        assert!(bounded.refresh.lock().await.is_none());
        assert_eq!(bounded.stats.grouped_scans.load(Ordering::Relaxed), 1);
        assert_matches_cold(bounded, &pool).await;
    }

    let previous = cache.current_published().unwrap();
    sqlx::query("UPDATE tasks SET priority=88 WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_matches_cold(&cache, &pool).await;
    let newest: i64 =
        sqlx::query_scalar("SELECT max(xmin::text::bigint) FROM contribution_sessions")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    // Concurrent PG test writers may keep the cutoff behind the latest row.
    if previous.scope.xmin > newest {
        assert!(Arc::ptr_eq(
            &previous.rollup,
            &cache.current_published().unwrap().rollup
        ));
    }
    sqlx::query("DELETE FROM contribution_sessions WHERE session_id>=21")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_matches_cold(&cache, &pool).await;
    assert_eq!(cache.refresh.lock().await.as_ref().unwrap().rows.len(), 20);

    // Well below the production cap, exceed the delta budget alone.
    let bulk = SessionsCache::default();
    let _ = read_sessions_pair(&bulk, &pool, true).await;
    let cutoff = bulk.current_published().unwrap().scope.xmin as u32;
    sqlx::query(insert)
        .bind(5020)
        .bind(21)
        .execute(pool.pool())
        .await
        .unwrap();
    let (_, total, ids, _): (i32, i64, Vec<i64>, i64) = sqlx::query_as(DELTA_SCAN)
        .bind(cutoff.to_string())
        .bind((MAX_DELTA_ROWS + 1) as i64)
        .bind((bulk.limit() + 1) as i64)
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(total, 5020);
    assert_eq!(ids.len(), 4097);
    let mut tx = pool.begin_read_only().await.unwrap();
    let result = bulk.load(&mut tx, true, false).await.unwrap();
    tx.commit().await.unwrap();
    assert!(result.sessions.is_empty());
    assert!(bulk.refresh.lock().await.is_none());
    assert_eq!(bulk.stats.grouped_scans.load(Ordering::Relaxed), 1);
    assert_eq!(bulk.stats.delta_patches.load(Ordering::Relaxed), 0);
    assert_matches_cold(&bulk, &pool).await;
}
