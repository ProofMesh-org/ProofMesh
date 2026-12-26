//! Keep schema locks and search paths on the same PostgreSQL backend.
//! A waiting migrator must release its statement snapshot between attempts.

use super::{execute_error, MigrationError, PgPoolHandle};
use sqlx::PgConnection;
use tokio::time::{sleep, Duration, Instant};

pub(super) enum SchemaLock {
    Bootstrap,
    Check,
    Migrate,
}

// Never block on an advisory lock while holding a statement snapshot.
// CREATE INDEX CONCURRENTLY must wait for old snapshots, including the
// snapshot of a second migrator (or preflight) waiting for this same lock.
// Run each try in its own statement and wait on the client between tries.
pub(super) async fn schema_lock(
    conn: &mut PgConnection,
    mode: SchemaLock,
    schema: &str,
) -> Result<(), MigrationError> {
    let sql = match mode {
        SchemaLock::Bootstrap => {
            "SELECT pg_catalog.pg_try_advisory_xact_lock(pg_catalog.hashtext($1))"
        }
        SchemaLock::Check => {
            "SELECT pg_catalog.pg_try_advisory_xact_lock_shared(pg_catalog.hashtext($1))"
        }
        SchemaLock::Migrate => "SELECT pg_catalog.pg_try_advisory_lock(pg_catalog.hashtext($1))",
    };
    // Honor both limits that a single blocking lock statement would have
    // seen. pg_settings reports milliseconds, including inherited settings.
    let ms: i64 = sqlx::query_scalar(
        "SELECT COALESCE(min(NULLIF(setting::bigint, 0)), 0)
           FROM pg_catalog.pg_settings WHERE name IN ('lock_timeout','statement_timeout')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(execute_error)?;
    let deadline = (ms > 0).then(|| Instant::now() + Duration::from_millis(ms as u64));
    loop {
        if sqlx::query_scalar::<_, bool>(sql)
            .bind(schema)
            .fetch_one(&mut *conn)
            .await
            .map_err(execute_error)?
        {
            return Ok(());
        }
        let mut delay = Duration::from_millis(25);
        if let Some(end) = deadline {
            delay = delay.min(end.saturating_duration_since(Instant::now()));
        }
        sleep(delay).await;
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(MigrationError::Execute(
                "schema advisory lock timeout".into(),
            ));
        }
    }
}

// A concurrent index build cannot run in a transaction. Keep the same
// advisory-lock key as the bootstrap and read-only check, but hold it until
// this single-use session ends. Never return session settings or a lock to
// the pool, including on cancellation, timeout or a failed BEGIN.
pub(super) async fn migration_session(
    pool: &PgPoolHandle,
    lock_timeout_ms: Option<u32>,
) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, MigrationError> {
    let mut conn = pool
        .pool()
        .acquire()
        .await
        .map_err(|error| MigrationError::Connect(error.to_string()))?;
    conn.close_on_drop();
    if let Some(ms) = lock_timeout_ms {
        sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, false)")
            .bind(format!("{ms}ms"))
            .execute(&mut *conn)
            .await
            .map_err(execute_error)?;
    }
    let schema = scope_schema(&mut conn, false).await?;
    schema_lock(&mut conn, SchemaLock::Migrate, &schema).await?;
    Ok(conn)
}

// Never borrow a public ledger or index through a tenant's fallback path.
// The index verifier compares PostgreSQL 16's canonical, minimally quoted DDL.
pub(super) async fn scope_schema(
    conn: &mut PgConnection,
    local: bool,
) -> Result<String, MigrationError> {
    let schema: Option<String> = sqlx::query_scalar("SELECT pg_catalog.current_schema()::text")
        .fetch_one(&mut *conn)
        .await
        .map_err(execute_error)?;
    let schema = schema.ok_or_else(|| {
        MigrationError::Execute("PostgreSQL session has no active current_schema()".into())
    })?;
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident($1), $2),
                        pg_catalog.set_config('quote_all_identifiers', 'off', $2)",
    )
    .bind(&schema)
    .bind(local)
    .execute(conn)
    .await
    .map_err(execute_error)?;
    Ok(schema)
}
