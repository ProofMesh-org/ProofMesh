//! Exercise request cancellation after PostgreSQL has opened a transaction,
//! while SQLx is still awaiting the response to the BEGIN message.
use super::*;
use sqlx::Connection;
use tokio::time::{sleep, timeout};

// A second statement in the same simple-query message lets the test hold
// ReadyForQuery without timers, extra server extensions, or user tables.
const BLOCKED_READ: &str = "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
    SELECT pg_advisory_xact_lock_shared(890, pg_backend_pid())";

#[tokio::test]
async fn cancelled_begin_does_not_leave_the_next_borrower_read_only() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_DATABASE_URL is required for the cancellation contract"
        );
        return;
    };
    let mut config = PgPoolConfig::new(&dsn);
    config.max_connections = 1;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let mut blocker = pool.dedicated_connection().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock(890, $1)")
        .bind(pid)
        .execute(&mut blocker)
        .await
        .unwrap();

    // Only drop the BEGIN future once this exact backend is blocked on us.
    let wait = async {
        loop {
            let blocked: bool =
                sqlx::query_scalar("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                    .bind(pid)
                    .fetch_one(&mut blocker)
                    .await
                    .unwrap();
            if blocked {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = pool.begin_transaction(&pool.pool, Some(BLOCKED_READ)) =>
            panic!("transaction finished before the lock was released: {result:?}"),
        result = timeout(Duration::from_secs(8), wait) =>
            result.expect("the read never reached the PostgreSQL lock"),
    }
    blocker.close().await.unwrap();

    // The next checkout must be a new transaction on the same backend. A
    // leaked read-only snapshot cannot run the verifier's SELECT FOR UPDATE.
    let mut writer = pool.begin_read_write().await.unwrap();
    let (next_pid, read_only): (i32, bool) = sqlx::query_as(
        "SELECT pg_backend_pid(), current_setting('transaction_read_only')::boolean",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    assert_eq!(next_pid, pid);
    assert!(
        !read_only,
        "cancelled BEGIN leaked a read-only transaction into the pool"
    );
    sqlx::query("CREATE TEMP TABLE pm_cancel_fixture(id integer) ON COMMIT DROP")
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM pm_cancel_fixture FOR UPDATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    let mut reader = pool.begin_read_only().await.unwrap();
    let (ro, isolation): (bool, String) = sqlx::query_as(
        "SELECT current_setting('transaction_read_only')::boolean, current_setting('transaction_isolation')"
    ).fetch_one(&mut *reader).await.unwrap();
    assert!(ro);
    assert_eq!(isolation, "repeatable read");
    reader.rollback().await.unwrap();
    pool.close().await;
}

#[test]
fn schema_names() {
    for name in ["pm_test_1", "_private", "CaseSensitive"] {
        assert!(PgPoolConfig::default().with_schema(name).validate().is_ok());
    }
    for name in [
        "",
        "a b",
        "a\"b",
        "x; DROP TABLE tasks",
        "0schema",
        "a.b",
        &"s".repeat(64),
    ] {
        assert!(PgPoolConfig::default()
            .with_schema(name)
            .validate()
            .is_err());
    }
}

#[test]
fn statement_timeout_rejects_zero_and_overflow() {
    let mut cfg = PgPoolConfig::default();
    assert!(cfg.validate().is_ok());

    cfg.statement_timeout = Some(Duration::ZERO);
    let err = cfg
        .validate()
        .expect_err("Duration::ZERO must not silently disable PostgreSQL statement_timeout");
    assert!(
        err.to_string().contains("greater than zero"),
        "unexpected error: {err}"
    );
    assert!(
        PgPoolHandle::connect_lazy(&cfg).is_err(),
        "connect_lazy must reject statement_timeout = Some(Duration::ZERO)"
    );

    // Sub-millisecond non-zero values round up to 1ms via div_ceil and remain valid.
    cfg.statement_timeout = Some(Duration::from_nanos(1));
    assert!(cfg.validate().is_ok());

    cfg.statement_timeout = Some(Duration::from_millis(5_000));
    assert!(cfg.validate().is_ok());

    cfg.statement_timeout = Some(Duration::from_millis(i32::MAX as u64 + 1));
    assert!(cfg.validate().is_err());
}

#[test]
fn read_pool_size_defaults_to_shared_and_rejects_zero() {
    let mut cfg = PgPoolConfig::default();
    assert_eq!(cfg.read_max_connections, None);
    assert!(cfg.validate().is_ok());

    cfg.read_max_connections = Some(2);
    assert!(cfg.validate().is_ok());

    cfg.read_max_connections = Some(0);
    let error = cfg
        .validate()
        .expect_err("zero read pool size must be rejected");
    assert!(error.to_string().contains("invalid read pool size"));
    assert!(PgPoolHandle::connect_lazy(&cfg).is_err());
}
