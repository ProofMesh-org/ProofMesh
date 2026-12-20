//! Backoff closed-loop coverage for the goldbach sync discovery loop.
//! Review P1 on #733: the loop must honor the upstream `retry_after`, the
//! wired reader must surface a 429 instead of flattening it, and the loop
//! body needs tests.

use crate::background::goldbach_sync_scan_once;
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, RuntimeSettingsRepository};
use pm_host::host_sync::Reader;
use pm_service::goldbach::catalogue::ReadError;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(60);

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn pg_fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_syncback_{suffix}");
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        pm_router::now_seconds(),
    )
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

struct MockReader {
    calls: Arc<AtomicUsize>,
    rate_limit_until: f64,
}

#[async_trait::async_trait]
impl Reader for MockReader {
    async fn catalogue(&self) -> Result<Value, ReadError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            return Err(ReadError::RateLimited(self.rate_limit_until));
        }
        Ok(json!({"gaps": []}))
    }
    async fn detail(&self, _id: &str) -> Result<Value, ReadError> {
        Err(ReadError::Unavailable)
    }
}

#[test]
fn rate_limit_hint_surfaces_the_retry_window() {
    assert_eq!(
        pm_host::gateway_status::rate_limit_hint(b"HTTP 429 Too Many Requests\nRetry-After: 120\n"),
        Some(120)
    );
    assert_eq!(
        pm_host::gateway_status::rate_limit_hint(b"error: 429 rate limited"),
        Some(60)
    );
    assert_eq!(
        pm_host::gateway_status::rate_limit_hint(b"retry after 0 seconds"),
        None
    );
    assert_eq!(
        pm_host::gateway_status::rate_limit_hint(b"HTTP 429 retry after 30"),
        Some(30)
    );
}

#[tokio::test]
async fn sync_scan_loop_honors_upstream_retry_window() {
    let Some((pool, repo, cleanup)) = pg_fixture().await else {
        return;
    };
    let until = pm_router::now_seconds() + 100.;
    let reader = MockReader {
        calls: Arc::new(AtomicUsize::new(0)),
        rate_limit_until: until,
    };
    // First tick: upstream 429 -> the loop adopts the retry window as backoff.
    let backoff = goldbach_sync_scan_once(&repo, &reader, until - 99., 0., INTERVAL, &[]).await;
    assert_eq!(backoff, until);
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    // A staggered replica has no local backoff and must read the shared deadline.
    assert_eq!(
        pm_data::goldbach_sync::scan::goldbach_sync_health_retry_after(&pool)
            .await
            .unwrap(),
        until
    );
    // Tick inside the window: skipped, no extra catalogue call.
    let backoff = goldbach_sync_scan_once(&repo, &reader, until - 25., 0., INTERVAL, &[]).await;
    assert_eq!(backoff, until);
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    // After the window: scan again and clear the backoff.
    let backoff = goldbach_sync_scan_once(&repo, &reader, until + 1., backoff, INTERVAL, &[]).await;
    assert_eq!(backoff, 0.);
    assert_eq!(reader.calls.load(Ordering::SeqCst), 2);
    cleanup.finish().await;
}

#[tokio::test]
async fn staggered_replicas_reload_shared_backoff_and_claim_only_one_catalogue_read() {
    let Some((_pool, first, cleanup)) = pg_fixture().await else {
        return;
    };
    let second = first.clone();
    let reader = MockReader {
        calls: Arc::new(AtomicUsize::new(0)),
        rate_limit_until: 300.,
    };
    // Both replicas started with a zero local deadline. A gets a 429 and B
    // wakes after the regular cadence, still inside the newly persisted wait.
    let a = goldbach_sync_scan_once(&first, &reader, 100., 0., INTERVAL, &[]).await;
    assert_eq!(a, 300.);
    for now in [165., 225., 299.] {
        let b = goldbach_sync_scan_once(&second, &reader, now, 0., INTERVAL, &[]).await;
        assert_eq!(b, 300.);
    }
    assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
    // Both can wake as the upstream window ends. Only one owns this interval.
    let b = goldbach_sync_scan_once(&second, &reader, 300., 0., INTERVAL, &[]).await;
    assert_eq!(b, 0.);
    goldbach_sync_scan_once(&first, &reader, 301., a, INTERVAL, &[]).await;
    assert_eq!(reader.calls.load(Ordering::SeqCst), 2);
    goldbach_sync_scan_once(&first, &reader, 360., a, INTERVAL, &[]).await;
    assert_eq!(reader.calls.load(Ordering::SeqCst), 3);
    cleanup.finish().await;
}

#[tokio::test]
async fn invalid_shared_health_never_opens_the_upstream_gate() {
    let Some((_pool, repo, cleanup)) = pg_fixture().await else {
        return;
    };
    repo.save_runtime_setting_cas(pm_data::goldbach_sync::scan::HEALTH_KEY, 0, "invalid")
        .await
        .unwrap();
    let reader = MockReader {
        calls: Arc::new(AtomicUsize::new(0)),
        rate_limit_until: 300.,
    };
    goldbach_sync_scan_once(&repo, &reader, 100., 0., INTERVAL, &[]).await;
    assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
    cleanup.finish().await;
}

#[tokio::test]
async fn delayed_success_after_a_second_replicas_429_keeps_the_deadline() {
    use tokio::sync::Notify;

    #[derive(Default)]
    struct DelayedReader {
        started: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl Reader for DelayedReader {
        async fn catalogue(&self) -> Result<Value, ReadError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(json!({"gaps":[], "catalogue_revision":"late"}))
        }
        async fn detail(&self, _: &str) -> Result<Value, ReadError> {
            panic!("discovery must never fetch a detail")
        }
    }

    let Some((_pool, repo, cleanup)) = pg_fixture().await else {
        return;
    };
    let slow = DelayedReader::default();
    let fast = MockReader {
        calls: Arc::new(AtomicUsize::new(0)),
        rate_limit_until: 500.,
    };
    let old = goldbach_sync_scan_once(&repo, &slow, 100., 0., INTERVAL, &[]);
    let newer = async {
        slow.started.notified().await;
        // The first scanner has exceeded the full reader timeout.
        let until = goldbach_sync_scan_once(&repo, &fast, 221., 0., INTERVAL, &[]).await;
        slow.release.notify_one();
        until
    };
    let deadlines =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(old, newer) })
            .await
            .unwrap();
    assert_eq!(deadlines, (500., 500.));
    let next = goldbach_sync_scan_once(&repo, &fast, 400., 0., INTERVAL, &[]).await;
    assert_eq!(next, 500.);
    assert_eq!(fast.calls.load(Ordering::SeqCst), 1);
    cleanup.finish().await;
}
