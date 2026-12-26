//! Keep schema locks and search paths on the same PostgreSQL backend.
//! A waiting migrator must release its statement snapshot between attempts.

use super::{execute_error, MigrationError, PgPoolHandle};
use sqlx::PgConnection;
use tokio::time::{sleep, Duration, Instant};

pub(super) enum SchemaLock<'a> {
    Bootstrap(&'a str),
    Check,
    Migrate,
}

// Wait in autocommit mode. During index validation PostgreSQL may select
// a waiter's virtual transaction ID while the probe statement is active.
// Releasing its snapshot between statements at READ COMMITTED is insufficient:
// the builder can then wait for the whole transaction to end.
async fn schema_lock(
    conn: &mut PgConnection,
    schema: &str,
    shared: bool,
) -> Result<(), MigrationError> {
    let sql = if shared {
        "SELECT pg_catalog.pg_try_advisory_lock_shared(pg_catalog.hashtext($1))"
    } else {
        "SELECT pg_catalog.pg_try_advisory_lock(pg_catalog.hashtext($1))"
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
pub(super) async fn locked_session(
    pool: &PgPoolHandle,
    mode: SchemaLock<'_>,
    lock_timeout_ms: Option<u32>,
) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, MigrationError> {
    let source = match mode {
        SchemaLock::Check => pool.read_pool().unwrap_or_else(|| pool.pool()),
        _ => pool.pool(),
    };
    let mut conn = source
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
    match mode {
        // Bootstrap may need to create a schema that is not on the search path yet.
        SchemaLock::Bootstrap(schema) => schema_lock(&mut conn, schema, false).await?,
        SchemaLock::Check | SchemaLock::Migrate => {
            let schema = scope_schema(&mut conn).await?;
            schema_lock(&mut conn, &schema, matches!(mode, SchemaLock::Check)).await?;
        }
    }
    Ok(conn)
}

// Never borrow a public ledger or index through a tenant's fallback path.
// The index verifier compares PostgreSQL 16's canonical, minimally quoted DDL.
async fn scope_schema(conn: &mut PgConnection) -> Result<String, MigrationError> {
    let schema: Option<String> = sqlx::query_scalar("SELECT pg_catalog.current_schema()::text")
        .fetch_one(&mut *conn)
        .await
        .map_err(execute_error)?;
    let schema = schema.ok_or_else(|| {
        MigrationError::Execute("PostgreSQL session has no active current_schema()".into())
    })?;
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident($1), false),
                        pg_catalog.set_config('quote_all_identifiers', 'off', false)",
    )
    .bind(&schema)
    .execute(conn)
    .await
    .map_err(execute_error)?;
    Ok(schema)
}
