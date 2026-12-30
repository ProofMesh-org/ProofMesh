use super::*;
use crate::PgPoolConfig;
use sqlx::Connection;

mod scenarios;
use scenarios::{run_ceiling_test, run_mutation_equivalence, run_singleflight_test};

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
