//! Offline, synthetic two-desk transport and disposable PostgreSQL 16 schema.
use async_trait::async_trait;
use pm_data::{
    goldbach_sync::catalogue_cache::{Resolution, Snapshot},
    PgPoolConfig, PgPoolHandle,
};
use pm_host::gateway_scan::{prepare, DeskReader, ScanError};
use pm_service::goldbach::catalogue::ReadError;
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

struct Synthetic {
    calls: AtomicUsize,
    fail: Option<ReadError>,
}
impl Synthetic {
    fn new(fail: Option<ReadError>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail,
        }
    }
}
#[async_trait]
impl DeskReader for Synthetic {
    async fn publication(&self, _: &str) -> Result<(Value, Value), ReadError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok((
            json!({"catalogue_revision":"a".repeat(40),"gaps":[]}),
            json!({"gaps":[]}),
        ))
    }
    async fn page(&self, problem: &str, offset: usize, limit: usize) -> Result<Value, ReadError> {
        assert_eq!(limit, 100);
        if problem == "second" {
            assert_eq!(offset, 0);
            match self.fail {
                Some(ReadError::Unavailable) => return Err(ReadError::Unavailable),
                Some(ReadError::RateLimited(until)) => return Err(ReadError::RateLimited(until)),
                None => {}
                _ => unreachable!(),
            }
            return Ok(json!({"tasks":[{"id":"L-third"}],"available":1}));
        }
        assert_eq!(problem, "first");
        assert!(offset < 2);
        Ok(json!({"tasks":[{"id":format!("L-first{offset}")}],"available":2}))
    }
}
#[tokio::test]
async fn partial_reads_and_durable_backoff_across_restart() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_desks_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let desks = ["first", "second"];
    let good = Synthetic::new(None);
    assert!(prepare(&pool, &good, &["first", "first"], 3, 2.)
        .await
        .is_err());
    assert_eq!(good.calls.load(Ordering::Relaxed), 0);
    assert!(matches!(
        prepare(&pool, &good, &desks, 2, 3.).await,
        Err(ScanError::Read(ReadError::Limit))
    ));
    let unavailable = Synthetic::new(Some(ReadError::Unavailable));
    assert!(matches!(
        prepare(&pool, &unavailable, &desks, 3, 4.).await,
        Err(ScanError::Read(ReadError::Unavailable))
    ));
    let cancelled = prepare(&pool, &good, &desks, 3, 5.).await.unwrap();
    drop(cancelled);
    let pending = prepare(&pool, &good, &desks, 3, 6.).await.unwrap();
    let limited = Synthetic::new(Some(ReadError::RateLimited(30.)));
    assert!(matches!(
        prepare(&pool, &limited, &desks, 3, 7.).await,
        Err(ScanError::Read(ReadError::RateLimited(_)))
    ));
    let exclude = || {
        ["L-first0", "L-first1", "L-third"]
            .map(|id| (id.to_owned(), Resolution::Excluded))
            .into_iter()
            .collect()
    };
    assert!(pending.apply(exclude()).await.is_err());
    let settings: Vec<(String, i64)> = sqlx::query_as(
        "SELECT name,version FROM runtime_settings WHERE name LIKE 'goldbach%' ORDER BY name",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(settings, [("goldbach_gateway_sync_state".to_owned(), 1)]);
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let restarted = Synthetic::new(None);
    assert!(matches!(
        prepare(&pool, &restarted, &desks, 3, 29.).await,
        Err(ScanError::Storage(_))
    ));
    assert_eq!(restarted.calls.load(Ordering::Relaxed), 0);
    let plan = prepare(&pool, &restarted, &desks, 3, 30.).await.unwrap();
    assert_eq!(plan.items().len(), 3);
    let checkpoint = plan.apply(exclude()).await.unwrap();
    assert_eq!(checkpoint.version(), 2);
    assert_eq!(checkpoint.progress().full_sync_runs, 1);
    assert_eq!(checkpoint.progress().rate_limit_deferrals, 1);
    assert_eq!(checkpoint.progress().retry_after, 0.);
    let snapshot = Snapshot::load(&pool, 31.).await.unwrap();
    assert_eq!(snapshot.version(), 1);
    assert_eq!(
        snapshot.document()["first_seen"],
        json!({"L-first0":30.,"L-first1":30.,"L-third":30.})
    );
    pool.close().await;
}
